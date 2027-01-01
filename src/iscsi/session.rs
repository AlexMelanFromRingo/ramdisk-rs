//! Обмен командами после входа (RFC 7143, раздел 11).

use std::{
    collections::HashMap,
    io::{self, Read, Write},
};

use super::{
    Access, MAX_SEGMENT, WINDOW,
    login::Login,
    pdu::{
        Header, NO_TAG, Pdu, field, find, format_keys, invalid, parse_keys, request, response, send,
    },
};
use crate::scsi::{Cdb, Device, Sense};

const FINAL: u8 = 0x80;
const WRITES: u8 = 0x20;
const OVERFLOW: u8 = 0x04;
const UNDERFLOW: u8 = 0x02;
const HAS_STATUS: u8 = 0x01;
const CHECK_CONDITION: u8 = 0x02;

const CDB: usize = 32;
const EXPECTED_LENGTH: usize = 20;
const SEQUENCE: usize = 36;
const OFFSET: usize = 40;
const LENGTH: usize = 44;

/// Команда записи, данные которой ещё не пришли полностью.
struct Pending {
    unit: u64,
    cdb: Cdb,
    /// Сколько байт объявил компьютер.
    declared: u32,
    /// Сколько байт нужно команде.
    needed: usize,
    data: Vec<u8>,
    transfer_tag: u32,
    /// Граница запрошенной части данных.
    requested: usize,
    requests: u32,
}

pub struct Session<'a, R, W> {
    input: R,
    output: W,
    device: &'a Device,
    access: &'a Access,
    login: Login,
    pending: HashMap<u32, Pending>,
    next_tag: u32,
}

impl<'a, R: Read, W: Write> Session<'a, R, W> {
    pub fn new(input: R, output: W, device: &'a Device, access: &'a Access, login: Login) -> Self {
        Self {
            input,
            output,
            device,
            access,
            login,
            pending: HashMap::new(),
            next_tag: 0,
        }
    }

    /// Обслуживает соединение до выхода или разрыва.
    pub fn run(mut self) -> io::Result<()> {
        while let Some(pdu) = Pdu::read(&mut self.input, MAX_SEGMENT)? {
            let proceed = self.handle(pdu)?;
            self.output.flush()?;
            if !proceed {
                break;
            }
        }
        Ok(())
    }

    fn handle(&mut self, pdu: Pdu) -> io::Result<bool> {
        let opcode = pdu.header.opcode();
        if opcode != request::DATA && !pdu.header.is_immediate() {
            if pdu.header.u32(field::COMMAND_NUMBER) != self.login.expected_command {
                return Err(invalid("нарушен порядок команд"));
            }
            self.login.expected_command = self.login.expected_command.wrapping_add(1);
        }
        match opcode {
            request::PING => self.ping(&pdu)?,
            request::TEXT => self.text(&pdu)?,
            request::LOGOUT => {
                let header = self.reply(response::LOGOUT, FINAL, &pdu.header);
                send(&mut self.output, header, &[])?;
                return Ok(false);
            }
            // Всё, что ниже, даёт доступ к данным. Сеанс поиска входит
            // без пароля, поэтому здесь он обязан быть остановлен.
            _ if self.login.discovery => return Err(invalid("команда запрещена при поиске")),
            request::COMMAND => self.command(pdu)?,
            request::DATA => self.receive(&pdu)?,
            request::TASK => self.manage(&pdu)?,
            _ => return Err(invalid("неизвестный пакет")),
        }
        Ok(true)
    }

    /// Заголовок ответа с очередным номером состояния.
    fn reply(&mut self, opcode: u8, flags: u8, request: &Header) -> Header {
        let mut header = self.numbered(opcode, flags, request.u32(field::TASK_TAG));
        header.set_u32(field::STATUS_NUMBER, self.login.status_number);
        self.login.status_number = self.login.status_number.wrapping_add(1);
        header
    }

    fn numbered(&self, opcode: u8, flags: u8, tag: u32) -> Header {
        let expected = self.login.expected_command;
        let mut header = Header::new(opcode, flags);
        header.set_u32(field::TASK_TAG, tag);
        header.set_u32(field::EXPECTED_COMMAND, expected);
        header.set_u32(field::MAX_COMMAND, expected.wrapping_add(WINDOW - 1));
        header
    }

    fn ping(&mut self, pdu: &Pdu) -> io::Result<()> {
        if pdu.header.u32(field::TASK_TAG) == NO_TAG {
            return Ok(());
        }
        let mut header = self.reply(response::PING, FINAL, &pdu.header);
        header.set_u32(field::TRANSFER_TAG, NO_TAG);
        let len = pdu.data.len().min(self.login.max_send);
        send(&mut self.output, header, &pdu.data[..len])
    }

    /// Отвечает на запрос списка дисков.
    fn text(&mut self, pdu: &Pdu) -> io::Result<()> {
        let keys = parse_keys(&pdu.data)?;
        let mut answer = Vec::new();
        if let Some(name) = find(&keys, "SendTargets")
            && (name.is_empty() || name == "All" || name.eq_ignore_ascii_case(&self.access.target))
        {
            answer.push(("TargetName".to_string(), self.access.target.clone()));
            let address = format!("{},1", self.access.portal);
            answer.push(("TargetAddress".to_string(), address));
        }
        let mut header = self.reply(response::TEXT, FINAL, &pdu.header);
        header.set_u32(field::TRANSFER_TAG, NO_TAG);
        send(&mut self.output, header, &format_keys(&answer))
    }

    /// Отменяет незавершённые записи. Остальные команды выполняются сразу,
    /// и отменять в них уже нечего.
    fn manage(&mut self, pdu: &Pdu) -> io::Result<()> {
        const ABORT_TASK: u8 = 1;
        const NO_SUCH_TASK: u8 = 1;

        let mut header = self.reply(response::TASK, FINAL, &pdu.header);
        if pdu.header.flags() & 0x7F == ABORT_TASK {
            let target = pdu.header.u32(field::TRANSFER_TAG);
            if self.pending.remove(&target).is_none() {
                header.set(2, &[NO_SUCH_TASK]);
            }
        } else {
            self.pending.clear();
        }
        send(&mut self.output, header, &[])
    }

    fn command(&mut self, mut pdu: Pdu) -> io::Result<()> {
        let header = &pdu.header;
        let unit = header.u64(field::UNIT);
        let cdb: Cdb = header.array(CDB);
        let declared = header.u32(EXPECTED_LENGTH);
        let tag = header.u32(field::TASK_TAG);

        let needed = match self.device.incoming(&cdb) {
            Ok(needed) => needed,
            Err(sense) => return self.refuse(header, declared, sense),
        };
        if needed == 0 {
            return self.execute(header, unit, &cdb, declared, &[]);
        }
        if header.flags() & WRITES == 0 || (declared as usize) < needed {
            return self.refuse(header, declared, Sense::INVALID_FIELD);
        }
        if self.pending.len() >= WINDOW as usize || self.pending.contains_key(&tag) {
            return Err(invalid("слишком много незавершённых записей"));
        }

        pdu.data.truncate(needed);
        if pdu.data.len() == needed {
            return self.execute(header, unit, &cdb, declared, &pdu.data);
        }
        let missing = needed - pdu.data.len();
        if pdu.data.try_reserve_exact(missing).is_err() {
            return self.refuse(header, declared, Sense::NO_SPACE);
        }
        let pending = Pending {
            unit,
            cdb,
            declared,
            needed,
            requested: pdu.data.len(),
            data: pdu.data,
            transfer_tag: 0,
            requests: 0,
        };
        self.request(tag, pending)
    }

    /// Просит прислать следующую часть данных.
    fn request(&mut self, tag: u32, mut pending: Pending) -> io::Result<()> {
        let offset = pending.data.len();
        let len = (pending.needed - offset).min(self.login.max_burst);
        pending.requested = offset + len;
        pending.transfer_tag = self.next_tag;
        self.next_tag = (self.next_tag + 1) % NO_TAG;

        let mut header = self.numbered(response::READY, FINAL, tag);
        header.set(field::UNIT, &pending.unit.to_be_bytes());
        header.set_u32(field::TRANSFER_TAG, pending.transfer_tag);
        header.set_u32(field::STATUS_NUMBER, self.login.status_number);
        header.set_u32(SEQUENCE, pending.requests);
        header.set_u32(OFFSET, offset as u32);
        header.set_u32(LENGTH, len as u32);
        pending.requests += 1;
        self.pending.insert(tag, pending);
        send(&mut self.output, header, &[])
    }

    fn receive(&mut self, pdu: &Pdu) -> io::Result<()> {
        let tag = pdu.header.u32(field::TASK_TAG);
        // Данные отменённой команды могли быть уже в пути.
        let Some(mut pending) = self.pending.remove(&tag) else {
            return Ok(());
        };
        let end = pending.data.len() + pdu.data.len();
        if pdu.header.u32(field::TRANSFER_TAG) != pending.transfer_tag
            || pdu.header.u32(OFFSET) as usize != pending.data.len()
            || end > pending.requested
        {
            return Err(invalid("данные пришли не по порядку"));
        }
        pending.data.extend_from_slice(&pdu.data);
        if end < pending.requested {
            self.pending.insert(tag, pending);
            return Ok(());
        }
        if end < pending.needed {
            return self.request(tag, pending);
        }
        self.execute(
            &pdu.header,
            pending.unit,
            &pending.cdb,
            pending.declared,
            &pending.data,
        )
    }

    fn execute(
        &mut self,
        request: &Header,
        unit: u64,
        cdb: &Cdb,
        declared: u32,
        input: &[u8],
    ) -> io::Result<()> {
        match self.device.execute(unit, cdb, input) {
            Ok(output) if output.is_empty() => {
                let unused = declared - (input.len() as u32).min(declared);
                let mut header = self.reply(response::COMMAND, FINAL, request);
                set_residual(&mut header, FINAL, unused, UNDERFLOW);
                send(&mut self.output, header, &[])
            }
            Ok(output) => self.transmit(request, declared, &output),
            Err(sense) => self.refuse(request, declared, sense),
        }
    }

    fn refuse(&mut self, request: &Header, declared: u32, sense: Sense) -> io::Result<()> {
        let sense = sense.to_bytes();
        let mut data = (sense.len() as u16).to_be_bytes().to_vec();
        data.extend(sense);
        let mut header = self.reply(response::COMMAND, FINAL, request);
        set_residual(&mut header, FINAL, declared, UNDERFLOW);
        header.set(3, &[CHECK_CONDITION]);
        send(&mut self.output, header, &data)
    }

    /// Отправляет прочитанные данные. Состояние команды едет в последнем пакете.
    fn transmit(&mut self, request: &Header, declared: u32, data: &[u8]) -> io::Result<()> {
        let total = data.len().min(declared as usize);
        let (residual, direction) = if data.len() > total {
            ((data.len() - total) as u32, OVERFLOW)
        } else {
            (declared - total as u32, UNDERFLOW)
        };
        if total == 0 {
            let mut header = self.reply(response::COMMAND, FINAL, request);
            set_residual(&mut header, FINAL, residual, direction);
            return send(&mut self.output, header, &[]);
        }

        let tag = request.u32(field::TASK_TAG);
        let burst = self.login.max_burst;
        let (mut offset, mut sequence) = (0, 0);
        while offset < total {
            let len = (total - offset)
                .min(self.login.max_send)
                .min(burst - offset % burst);
            let end = offset + len;
            let mut header = if end == total {
                let mut header = self.reply(response::DATA, 0, request);
                set_residual(&mut header, FINAL | HAS_STATUS, residual, direction);
                header
            } else {
                let flags = if end.is_multiple_of(burst) { FINAL } else { 0 };
                self.numbered(response::DATA, flags, tag)
            };
            header.set_u32(field::TRANSFER_TAG, NO_TAG);
            header.set_u32(SEQUENCE, sequence);
            header.set_u32(OFFSET, offset as u32);
            send(&mut self.output, header, &data[offset..end])?;
            offset = end;
            sequence += 1;
        }
        Ok(())
    }
}

/// Сообщает, сколько байт не совпало с объявленной длиной.
fn set_residual(header: &mut Header, flags: u8, residual: u32, direction: u8) {
    let flags = if residual > 0 {
        flags | direction
    } else {
        flags
    };
    header.set(1, &[flags]);
    header.set_u32(LENGTH, residual);
}
