//! Пакеты iSCSI (RFC 7143, раздел 11).

use std::io::{self, ErrorKind, Read, Write};

const HEADER: usize = 48;

/// Значение тега, которое означает «не задан».
pub const NO_TAG: u32 = u32::MAX;

/// Коды пакетов от компьютера.
pub mod request {
    pub const PING: u8 = 0x00;
    pub const COMMAND: u8 = 0x01;
    pub const TASK: u8 = 0x02;
    pub const LOGIN: u8 = 0x03;
    pub const TEXT: u8 = 0x04;
    pub const DATA: u8 = 0x05;
    pub const LOGOUT: u8 = 0x06;
}

/// Коды пакетов от диска.
pub mod response {
    pub const PING: u8 = 0x20;
    pub const COMMAND: u8 = 0x21;
    pub const TASK: u8 = 0x22;
    pub const LOGIN: u8 = 0x23;
    pub const TEXT: u8 = 0x24;
    pub const DATA: u8 = 0x25;
    pub const LOGOUT: u8 = 0x26;
    pub const READY: u8 = 0x31;
}

/// Смещения общих полей заголовка.
pub mod field {
    pub const UNIT: usize = 8;
    pub const TASK_TAG: usize = 16;
    pub const TRANSFER_TAG: usize = 20;
    pub const COMMAND_NUMBER: usize = 24;
    pub const STATUS_NUMBER: usize = 24;
    pub const EXPECTED_COMMAND: usize = 28;
    pub const MAX_COMMAND: usize = 32;
}

#[derive(Clone)]
pub struct Header([u8; HEADER]);

impl Header {
    pub fn new(opcode: u8, flags: u8) -> Self {
        let mut bytes = [0; HEADER];
        bytes[0] = opcode;
        bytes[1] = flags;
        Self(bytes)
    }

    pub fn opcode(&self) -> u8 {
        self.0[0] & 0x3F
    }

    pub fn is_immediate(&self) -> bool {
        self.0[0] & 0x40 != 0
    }

    pub fn flags(&self) -> u8 {
        self.0[1]
    }

    pub fn array<const N: usize>(&self, at: usize) -> [u8; N] {
        let mut bytes = [0; N];
        bytes.copy_from_slice(&self.0[at..at + N]);
        bytes
    }

    pub fn u16(&self, at: usize) -> u16 {
        u16::from_be_bytes(self.array(at))
    }

    pub fn u32(&self, at: usize) -> u32 {
        u32::from_be_bytes(self.array(at))
    }

    pub fn u64(&self, at: usize) -> u64 {
        u64::from_be_bytes(self.array(at))
    }

    pub fn set(&mut self, at: usize, bytes: &[u8]) {
        self.0[at..at + bytes.len()].copy_from_slice(bytes);
    }

    pub fn set_u32(&mut self, at: usize, value: u32) {
        self.set(at, &value.to_be_bytes());
    }
}

pub struct Pdu {
    pub header: Header,
    pub data: Vec<u8>,
}

impl Pdu {
    /// Читает пакет. Возвращает None, если соединение закрыто между пакетами.
    pub fn read(input: &mut impl Read, limit: usize) -> io::Result<Option<Self>> {
        let mut header = [0; HEADER];
        if input.read(&mut header[..1])? == 0 {
            return Ok(None);
        }
        input.read_exact(&mut header[1..])?;

        let extra = usize::from(header[4]) * 4;
        input.read_exact(&mut vec![0; extra])?;

        let len = u32::from_be_bytes([0, header[5], header[6], header[7]]) as usize;
        if len > limit {
            return Err(invalid("слишком большой пакет"));
        }
        let mut data = vec![0; len.next_multiple_of(4)];
        input.read_exact(&mut data)?;
        data.truncate(len);
        Ok(Some(Self {
            header: Header(header),
            data,
        }))
    }
}

/// Отправляет пакет, дополняя данные до границы в 4 байта.
pub fn send(output: &mut impl Write, mut header: Header, data: &[u8]) -> io::Result<()> {
    let len = (data.len() as u32).to_be_bytes();
    header.set(5, &len[1..]);
    output.write_all(&header.0)?;
    output.write_all(data)?;
    let padding = data.len().next_multiple_of(4) - data.len();
    output.write_all(&[0; 3][..padding])
}

/// Разбирает параметры вида «ключ=значение», разделённые нулями.
pub fn parse_keys(data: &[u8]) -> io::Result<Vec<(&str, &str)>> {
    data.split(|&byte| byte == 0)
        .filter(|part| !part.is_empty())
        .map(|part| {
            std::str::from_utf8(part)
                .ok()
                .and_then(|text| text.split_once('='))
                .ok_or_else(|| invalid("недопустимый параметр"))
        })
        .collect()
}

pub fn find<'a>(keys: &[(&str, &'a str)], name: &str) -> Option<&'a str> {
    keys.iter()
        .find(|(key, _)| *key == name)
        .map(|&(_, value)| value)
}

pub fn format_keys(keys: &[(String, String)]) -> Vec<u8> {
    let mut data = Vec::new();
    for (key, value) in keys {
        data.extend(format!("{key}={value}\0").into_bytes());
    }
    data
}

pub fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(ErrorKind::InvalidData, reason)
}
