//! Сервер iSCSI для одного диска.
//!
//! Принимает соединения только с этого компьютера. Данные доступны после
//! проверки пароля: иначе любая программа могла бы прочитать диск напрямую,
//! минуя права доступа NTFS.

mod login;
mod pdu;
mod session;

use std::{
    collections::HashMap,
    io::{self, BufReader, BufWriter},
    net::{Ipv4Addr, Shutdown, SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    thread::{self, JoinHandle},
    time::Duration,
};

use parking_lot::Mutex;

use crate::scsi::Device;
use session::Session;

/// Наибольший пакет данных, который принимает сервер.
const MAX_SEGMENT: usize = 256 * 1024;
/// Сколько команд компьютер может отправить, не дожидаясь ответов.
const WINDOW: u32 = 32;
const MAX_CONNECTIONS: usize = 16;
const LOGIN_TIMEOUT: Duration = Duration::from_secs(10);

/// Имя диска и данные для входа.
pub struct Access {
    pub target: String,
    /// Адрес, который сервер сообщает при поиске. Заполняется при запуске.
    pub portal: String,
    pub user: String,
    pub secret: String,
}

impl Access {
    /// Создаёт доступ со случайным паролем. Он живёт, пока подключён диск.
    pub fn new(target: String) -> io::Result<Self> {
        // Клиент Windows принимает пароли длиной от 12 до 16 символов.
        const ALPHABET: &[u8; 32] = b"ABCDEFGHJKLMNPQRSTUVWXYZ23456789";
        let mut random = [0; 16];
        getrandom::fill(&mut random).map_err(io::Error::other)?;
        let secret = random
            .iter()
            .map(|&byte| char::from(ALPHABET[usize::from(byte % 32)]))
            .collect();
        Ok(Self {
            target,
            portal: String::new(),
            user: "ramdisk".into(),
            secret,
        })
    }
}

struct Shared {
    device: Device,
    access: Access,
    stopping: AtomicBool,
    connections: Mutex<HashMap<u64, TcpStream>>,
}

pub struct Server {
    shared: Arc<Shared>,
    address: SocketAddr,
    listener: Option<JoinHandle<()>>,
}

impl Server {
    /// Запускает сервер на свободном порту.
    pub fn start(device: Device, mut access: Access) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))?;
        let address = listener.local_addr()?;
        access.portal = address.to_string();
        let shared = Arc::new(Shared {
            device,
            access,
            stopping: AtomicBool::new(false),
            connections: Mutex::new(HashMap::new()),
        });
        let worker = shared.clone();
        let listener = thread::Builder::new()
            .name("iscsi".into())
            .spawn(move || accept(&listener, &worker))?;
        Ok(Self {
            shared,
            address,
            listener: Some(listener),
        })
    }

    pub fn port(&self) -> u16 {
        self.address.port()
    }

    pub fn access(&self) -> &Access {
        &self.shared.access
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.shared.stopping.store(true, Ordering::Release);
        // Пустое соединение будит поток, который ждёт новых клиентов.
        let woken = TcpStream::connect(self.address).is_ok();
        for stream in self.shared.connections.lock().values() {
            let _ = stream.shutdown(Shutdown::Both);
        }
        if let Some(listener) = self.listener.take()
            && woken
        {
            let _ = listener.join();
        }
    }
}

fn accept(listener: &TcpListener, shared: &Arc<Shared>) {
    for (id, stream) in (0_u64..).zip(listener.incoming()) {
        if shared.stopping.load(Ordering::Acquire) {
            return;
        }
        let Ok(stream) = stream else {
            // Обычно это временная нехватка ресурсов.
            thread::sleep(Duration::from_millis(50));
            continue;
        };
        let Ok(copy) = stream.try_clone() else {
            continue;
        };
        {
            let mut connections = shared.connections.lock();
            if connections.len() >= MAX_CONNECTIONS {
                continue;
            }
            connections.insert(id, copy);
        }
        let worker = shared.clone();
        let started = thread::Builder::new()
            .name(format!("iscsi-{id}"))
            .spawn(move || {
                // Ошибка означает разрыв или нарушение протокола. Соединение
                // закрывается, а Windows при необходимости подключится снова.
                let _ = serve(&stream, &worker);
                let _ = stream.shutdown(Shutdown::Both);
                worker.connections.lock().remove(&id);
            });
        if started.is_err() {
            shared.connections.lock().remove(&id);
        }
    }
}

fn serve(stream: &TcpStream, shared: &Shared) -> io::Result<()> {
    stream.set_nodelay(true)?;
    stream.set_read_timeout(Some(LOGIN_TIMEOUT))?;
    let mut input = BufReader::with_capacity(MAX_SEGMENT, stream);
    let mut output = BufWriter::with_capacity(MAX_SEGMENT, stream);
    let login = login::negotiate(&mut input, &mut output, &shared.access)?;
    stream.set_read_timeout(None)?;
    Session::new(input, output, &shared.device, &shared.access, login).run()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::block::BlockStore;
    use login::{chap_response, from_hex, to_hex};
    use pdu::{Header, Pdu, field, find, parse_keys, request, response, send};

    const TARGET: &str = "iqn.2027-01.local.ramdisk:test";
    const SIZE: u64 = 16 * 1024 * 1024;

    fn start() -> (Arc<BlockStore>, Server) {
        let store = Arc::new(BlockStore::new(SIZE).unwrap());
        let device = Device::new(store.clone(), "TEST".into());
        let server = Server::start(device, Access::new(TARGET.into()).unwrap()).unwrap();
        (store, server)
    }

    /// Минимальный клиент iSCSI.
    struct Client {
        input: BufReader<TcpStream>,
        stream: TcpStream,
        command_number: u32,
        tag: u32,
    }

    impl Client {
        fn connect(server: &Server) -> Self {
            let stream = TcpStream::connect(server.address).unwrap();
            stream
                .set_read_timeout(Some(Duration::from_secs(20)))
                .unwrap();
            stream.set_nodelay(true).unwrap();
            Self {
                input: BufReader::with_capacity(MAX_SEGMENT, stream.try_clone().unwrap()),
                stream,
                command_number: 7,
                tag: 1,
            }
        }

        fn receive(&mut self) -> Option<Pdu> {
            Pdu::read(&mut self.input, MAX_SEGMENT).ok().flatten()
        }

        /// Один шаг входа; возвращает код состояния и ответ.
        fn step(&mut self, flags: u8, keys: &[&str]) -> (u16, Pdu) {
            let mut header = Header::new(request::LOGIN | 0x40, flags);
            header.set_u32(field::COMMAND_NUMBER, self.command_number);
            let text: String = keys.iter().map(|key| format!("{key}\0")).collect();
            send(&mut self.stream, header, text.as_bytes()).unwrap();
            let pdu = self.receive().expect("нет ответа на вход");
            assert_eq!(pdu.header.opcode(), response::LOGIN);
            (pdu.header.u16(36), pdu)
        }

        fn login(&mut self, secret: &str) -> u16 {
            let name = format!("TargetName={TARGET}");
            let first = ["InitiatorName=iqn.test", &name, "AuthMethod=CHAP,None"];
            let (status, pdu) = self.step(0x81, &first);
            assert_eq!(status, 0);
            assert_eq!(pdu.header.flags() & 0x80, 0, "вход без пароля");

            let (_, pdu) = self.step(0x00, &["CHAP_A=5"]);
            let keys = parse_keys(&pdu.data).unwrap();
            let id = find(&keys, "CHAP_I").unwrap().parse().unwrap();
            let challenge = from_hex(find(&keys, "CHAP_C").unwrap()).unwrap();
            let answer = to_hex(&chap_response(id, secret, &challenge));
            let answer = format!("CHAP_R={answer}");
            let (status, _) = self.step(0x81, &["CHAP_N=ramdisk", &answer]);
            if status != 0 {
                return status;
            }
            let options = [
                "HeaderDigest=None,CRC32C",
                "MaxRecvDataSegmentLength=65536",
                "MaxBurstLength=131072",
                "InitialR2T=No",
            ];
            let (status, pdu) = self.step(0x87, &options);
            let keys = parse_keys(&pdu.data).unwrap();
            assert_eq!(find(&keys, "HeaderDigest"), Some("None"));
            assert_eq!(find(&keys, "InitialR2T"), Some("Yes"));
            assert_eq!(pdu.header.flags(), 0x87);
            status
        }

        fn send_command(&mut self, cdb: &[u8], len: u32, output: &[u8]) {
            let direction = if output.is_empty() { 0x40 } else { 0x20 };
            let mut header = Header::new(request::COMMAND, 0x80 | direction);
            header.set_u32(field::TASK_TAG, self.tag);
            header.set_u32(20, len);
            header.set_u32(field::COMMAND_NUMBER, self.command_number);
            header.set(32, cdb);
            self.command_number += 1;
            let immediate = output.len().min(4096);
            send(&mut self.stream, header, &output[..immediate]).unwrap();
        }

        /// Выполняет команду; возвращает состояние и полученные данные.
        fn command(&mut self, cdb: &[u8], len: u32, output: &[u8]) -> (u8, Vec<u8>) {
            self.send_command(cdb, len, output);
            let mut data = Vec::new();
            loop {
                let pdu = self.receive().expect("нет ответа на команду");
                assert_eq!(pdu.header.u32(field::TASK_TAG), self.tag);
                match pdu.header.opcode() {
                    response::READY => {
                        let offset = pdu.header.u32(40) as usize;
                        let len = pdu.header.u32(44) as usize;
                        let mut header = Header::new(request::DATA, 0x80);
                        header.set_u32(field::TASK_TAG, self.tag);
                        header.set_u32(field::TRANSFER_TAG, pdu.header.u32(20));
                        header.set_u32(40, offset as u32);
                        send(&mut self.stream, header, &output[offset..offset + len]).unwrap();
                    }
                    response::DATA => {
                        assert_eq!(pdu.header.u32(40) as usize, data.len());
                        data.extend(&pdu.data);
                        if pdu.header.flags() & 1 != 0 {
                            break;
                        }
                    }
                    response::COMMAND => {
                        self.tag += 1;
                        return (pdu.header.array::<1>(3)[0], data);
                    }
                    other => panic!("неожиданный пакет {other:#x}"),
                }
            }
            self.tag += 1;
            (0, data)
        }
    }

    #[test]
    fn writes_reads_and_discards() {
        let (store, server) = start();
        let mut client = Client::connect(&server);
        assert_eq!(client.login(&server.access().secret), 0);

        // 1 МиБ с сектора 128: больше одной порции в обе стороны.
        let data: Vec<u8> = (0..1 << 20).map(|i: u32| (i % 249) as u8 + 1).collect();
        let len = data.len() as u32;
        let write = [0x2A, 0, 0, 0, 0, 128, 0, 8, 0, 0];
        assert_eq!(client.command(&write, len, &data), (0, vec![]));
        let read = [0x28, 0, 0, 0, 0, 128, 0, 8, 0, 0];
        let (status, received) = client.command(&read, len, &[]);
        assert_eq!(status, 0);
        assert!(received == data);
        assert_eq!(store.resident(), 1 << 20);

        let mut list = vec![0, 22, 0, 16, 0, 0, 0, 0];
        list.extend(128_u64.to_be_bytes());
        list.extend(2048_u32.to_be_bytes());
        list.extend([0; 4]);
        let unmap = [0x42, 0, 0, 0, 0, 0, 0, 0, 24, 0];
        assert_eq!(client.command(&unmap, 24, &list).0, 0);
        assert_eq!(store.resident(), 0);

        // Ошибка команды не разрывает соединение.
        assert_eq!(client.command(&[0xFF], 0, &[]).0, 2);
        assert_eq!(client.command(&[0x00], 0, &[]).0, 0);
    }

    #[test]
    fn wrong_password_is_rejected() {
        let (_, server) = start();
        let mut client = Client::connect(&server);
        assert_eq!(client.login("WRONGPASSWORD123"), 0x0201);
        assert!(client.receive().is_none());
    }

    #[test]
    fn password_cannot_be_skipped() {
        let (_, server) = start();
        let name = format!("TargetName={TARGET}");
        let attempts: [(u8, &[&str]); 3] = [
            (0x87, &["InitiatorName=iqn.test", &name]),
            (0x83, &["InitiatorName=iqn.test", &name, "AuthMethod=None"]),
            (0x83, &["InitiatorName=iqn.test", &name]),
        ];
        for (flags, keys) in attempts {
            let (status, pdu) = Client::connect(&server).step(flags, keys);
            let passed = status == 0 && pdu.header.flags() & 0x80 != 0;
            assert!(!passed, "{flags:#x} {keys:?}");
        }
    }

    #[test]
    fn discovery_lists_disk_but_gives_no_access() {
        let (_, server) = start();
        let mut client = Client::connect(&server);
        let keys = ["InitiatorName=iqn.test", "SessionType=Discovery"];
        assert_eq!(client.step(0x87, &keys).0, 0);

        let mut header = Header::new(request::TEXT, 0x80);
        header.set_u32(field::COMMAND_NUMBER, client.command_number);
        client.command_number += 1;
        send(&mut client.stream, header, b"SendTargets=All\0").unwrap();
        let pdu = client.receive().unwrap();
        let keys = parse_keys(&pdu.data).unwrap();
        assert_eq!(find(&keys, "TargetName"), Some(TARGET));
        let address = format!("127.0.0.1:{},1", server.port());
        assert_eq!(find(&keys, "TargetAddress"), Some(address.as_str()));

        client.send_command(&[0x28, 0, 0, 0, 0, 0, 0, 0, 1, 0], 512, &[]);
        assert!(client.receive().is_none());
    }

    /// Сколько стоит TCP по сравнению с прямым обращением к памяти.
    /// Запуск: cargo test --release speed -- --ignored --nocapture
    #[test]
    #[ignore = "замер скорости, а не проверка"]
    fn speed() {
        const PERIOD: Duration = Duration::from_secs(2);
        let measure = |name: &str, len: usize, work: &mut dyn FnMut(u32)| {
            let started = std::time::Instant::now();
            let mut count = 0;
            while started.elapsed() < PERIOD {
                work(count);
                count += 1;
            }
            let rate = f64::from(count) / started.elapsed().as_secs_f64();
            let speed = rate * len as f64 / f64::from(1 << 20);
            println!("{name:<24} {rate:>10.0} операций/с {speed:>9.0} МиБ/с");
        };

        let (store, server) = start();
        store.write(0, &vec![7; SIZE as usize]).unwrap();
        let mut client = Client::connect(&server);
        assert_eq!(client.login(&server.access().secret), 0);
        for (title, sectors) in [("4 КиБ", 8_u32), ("1 МиБ", 2048)] {
            let len = sectors as usize * 512;
            let mut buffer = vec![9; len];
            // Простой шаг по диску вперемешку, без повторов подряд.
            let place = |i: u32| i.wrapping_mul(7919) % (SIZE as u32 / len as u32) * sectors;
            let cdb = |code: u8, start: u32| {
                let mut cdb = [0; 10];
                cdb[0] = code;
                cdb[2..6].copy_from_slice(&start.to_be_bytes());
                cdb[7..9].copy_from_slice(&(sectors as u16).to_be_bytes());
                cdb
            };
            measure(
                &format!("память, чтение {title}"),
                len,
                &mut |i| {
                    store.read(u64::from(place(i)) * 512, &mut buffer).unwrap();
                },
            );
            measure(&format!("TCP, чтение {title}"), len, &mut |i| {
                let (status, data) = client.command(&cdb(0x28, place(i)), len as u32, &[]);
                assert_eq!((status, data.len()), (0, len));
            });
            measure(&format!("TCP, запись {title}"), len, &mut |i| {
                let (status, _) = client.command(&cdb(0x2A, place(i)), len as u32, &buffer);
                assert_eq!(status, 0);
            });
        }
    }

    #[test]
    fn garbage_does_not_stop_server() {
        let (_, server) = start();
        for garbage in [&[0xFF; 200][..], &[0x43; 48], &[0x43, 0x87, 0]] {
            let mut stream = TcpStream::connect(server.address).unwrap();
            io::Write::write_all(&mut stream, garbage).unwrap();
        }
        let mut client = Client::connect(&server);
        assert_eq!(client.login(&server.access().secret), 0);
    }
}
