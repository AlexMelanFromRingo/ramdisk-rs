//! Вход: проверка пароля и согласование параметров (RFC 7143, раздел 6).

use std::io::{self, ErrorKind, Read, Write};

use md5::{Digest, Md5};

use super::{
    Access, MAX_SEGMENT, WINDOW,
    pdu::{Header, Pdu, field, find, format_keys, invalid, parse_keys, request, response, send},
};

/// Параметры входа умещаются в пару килобайт. Лимит не даёт занять память
/// тому, кто ещё не назвал пароль.
const MAX_TEXT: usize = 16 * 1024;
const MAX_STEPS: usize = 32;
const DEFAULT_BURST: u32 = 262_144;
const MAX_BURST: u32 = 1024 * 1024;

const TRANSIT: u8 = 0x80;
const CONTINUE: u8 = 0x40;

const INITIATOR_ERROR: u16 = 0x0200;
const ACCESS_DENIED: u16 = 0x0201;
const NO_SUCH_TARGET: u16 = 0x0203;
const WRONG_VERSION: u16 = 0x0205;
const MISSING_PARAMETER: u16 = 0x0207;
const NO_SUCH_SESSION: u16 = 0x020A;
const TARGET_ERROR: u16 = 0x0300;

type Keys = Vec<(String, String)>;

/// Итог успешного входа.
pub struct Login {
    /// Разрешён только просмотр списка дисков. Пароль не проверялся!
    pub discovery: bool,
    /// Наибольший пакет данных, который принимает компьютер.
    pub max_send: usize,
    pub max_burst: usize,
    pub status_number: u32,
    pub expected_command: u32,
}

pub fn negotiate(
    input: &mut impl Read,
    output: &mut impl Write,
    access: &Access,
) -> io::Result<Login> {
    let mut state = Negotiation::new(access);
    let mut text = Vec::new();
    let mut status_number = 1_u32;

    for _ in 0..MAX_STEPS {
        let pdu = Pdu::read(input, MAX_TEXT)?
            .filter(|pdu| pdu.header.opcode() == request::LOGIN)
            .ok_or_else(|| invalid("ожидался запрос на вход"))?;
        text.extend_from_slice(&pdu.data);
        if text.len() > MAX_TEXT {
            return Err(invalid("слишком много параметров входа"));
        }

        let flags = pdu.header.flags();
        let (stage, next) = (flags >> 2 & 3, flags & 3);
        let result = if flags & CONTINUE != 0 {
            Ok(Vec::new())
        } else {
            let keys = parse_keys(&text)?;
            state.step(&pdu.header, stage, next, &keys)
        };

        let transit = flags & (TRANSIT | CONTINUE) == TRANSIT && result.is_ok() && state.allowed();
        let finished = transit && next == 3;
        let flags = stage << 2 | if transit { TRANSIT | next } else { 0 };
        let expected_command = pdu.header.u32(field::COMMAND_NUMBER);

        let mut header = Header::new(response::LOGIN, flags);
        header.set(8, &pdu.header.array::<6>(8));
        header.set(14, &u16::from(finished).to_be_bytes());
        header.set(field::TASK_TAG, &pdu.header.array::<4>(field::TASK_TAG));
        header.set_u32(field::STATUS_NUMBER, status_number);
        header.set_u32(field::EXPECTED_COMMAND, expected_command);
        header.set_u32(
            field::MAX_COMMAND,
            expected_command.wrapping_add(WINDOW - 1),
        );
        status_number = status_number.wrapping_add(1);

        match result {
            Ok(reply) => send(output, header, &format_keys(&reply))?,
            Err(status) => {
                header.set(36, &status.to_be_bytes());
                send(output, header, &[])?;
                output.flush()?;
                return Err(io::Error::new(ErrorKind::PermissionDenied, "вход отклонён"));
            }
        }
        output.flush()?;

        if finished {
            return Ok(Login {
                discovery: state.discovery,
                max_send: state.max_send as usize,
                max_burst: state.max_burst as usize,
                status_number,
                expected_command,
            });
        }
        if flags & CONTINUE == 0 && pdu.header.flags() & CONTINUE == 0 {
            text.clear();
        }
    }
    Err(invalid("вход не завершён"))
}

struct Negotiation<'a> {
    access: &'a Access,
    started: bool,
    declared: bool,
    discovery: bool,
    authenticated: bool,
    challenge: Option<(u8, [u8; 16])>,
    max_send: u32,
    max_burst: u32,
}

impl<'a> Negotiation<'a> {
    fn new(access: &'a Access) -> Self {
        Self {
            access,
            started: false,
            declared: false,
            discovery: false,
            authenticated: false,
            challenge: None,
            max_send: 8192,
            max_burst: DEFAULT_BURST,
        }
    }

    fn allowed(&self) -> bool {
        self.authenticated || self.discovery
    }

    fn step(
        &mut self,
        header: &Header,
        stage: u8,
        next: u8,
        keys: &[(&str, &str)],
    ) -> Result<Keys, u16> {
        let mut reply = Keys::new();
        if !self.started {
            self.begin(header, keys, &mut reply)?;
        }
        if header.flags() & TRANSIT != 0 && (next <= stage || next == 2) {
            return Err(INITIATOR_ERROR);
        }
        match stage {
            0 => self.authenticate(keys, &mut reply)?,
            1 if self.allowed() => self.configure(keys, &mut reply),
            1 => return Err(ACCESS_DENIED),
            _ => return Err(INITIATOR_ERROR),
        }
        Ok(reply)
    }

    fn begin(
        &mut self,
        header: &Header,
        keys: &[(&str, &str)],
        reply: &mut Keys,
    ) -> Result<(), u16> {
        let lowest_version = header.array::<1>(3)[0];
        if lowest_version != 0 {
            return Err(WRONG_VERSION);
        }
        if header.u16(14) != 0 {
            return Err(NO_SUCH_SESSION);
        }
        find(keys, "InitiatorName").ok_or(MISSING_PARAMETER)?;
        self.discovery = find(keys, "SessionType") == Some("Discovery");
        if !self.discovery {
            let target = find(keys, "TargetName").ok_or(MISSING_PARAMETER)?;
            if !target.eq_ignore_ascii_case(&self.access.target) {
                return Err(NO_SUCH_TARGET);
            }
            put(reply, "TargetPortalGroupTag", "1");
        }
        self.started = true;
        Ok(())
    }

    fn authenticate(&mut self, keys: &[(&str, &str)], reply: &mut Keys) -> Result<(), u16> {
        let offers = |list: &str, name: &str| list.split(',').any(|item| item.trim() == name);

        if let Some(methods) = find(keys, "AuthMethod") {
            let method = if self.discovery && offers(methods, "None") {
                "None"
            } else if offers(methods, "CHAP") {
                "CHAP"
            } else {
                return Err(ACCESS_DENIED);
            };
            put(reply, "AuthMethod", method);
        }
        if let Some(algorithms) = find(keys, "CHAP_A") {
            if !offers(algorithms, "5") {
                return Err(ACCESS_DENIED);
            }
            let mut id = [0; 1];
            let mut challenge = [0; 16];
            getrandom::fill(&mut id).map_err(|_| TARGET_ERROR)?;
            getrandom::fill(&mut challenge).map_err(|_| TARGET_ERROR)?;
            put(reply, "CHAP_A", "5");
            put(reply, "CHAP_I", &id[0].to_string());
            put(reply, "CHAP_C", &to_hex(&challenge));
            self.challenge = Some((id[0], challenge));
        }
        if let Some(answer) = find(keys, "CHAP_R") {
            // Вопрос одноразовый: перебирать ответы на него нельзя.
            let (id, challenge) = self.challenge.take().ok_or(ACCESS_DENIED)?;
            let expected = chap_response(id, &self.access.secret, &challenge);
            let correct = from_hex(answer).is_some_and(|answer| same(&answer, &expected));
            if !correct || find(keys, "CHAP_N") != Some(&self.access.user) {
                return Err(ACCESS_DENIED);
            }
            self.authenticated = true;
        }
        Ok(())
    }

    fn configure(&mut self, keys: &[(&str, &str)], reply: &mut Keys) {
        if let Some(offered) = number(find(keys, "MaxBurstLength")) {
            self.max_burst = offered.clamp(512, MAX_BURST);
        }
        for &(key, value) in keys {
            let answer = match key {
                "InitiatorName" | "InitiatorAlias" | "SessionType" | "TargetName" => continue,
                "MaxRecvDataSegmentLength" => {
                    if let Some(offered) = number(Some(value)) {
                        self.max_send = offered.clamp(512, MAX_SEGMENT as u32);
                    }
                    continue;
                }
                "MaxBurstLength" => self.max_burst.to_string(),
                "FirstBurstLength" => number(Some(value))
                    .unwrap_or(DEFAULT_BURST)
                    .min(MAX_SEGMENT as u32)
                    .min(self.max_burst)
                    .to_string(),
                "DefaultTime2Wait" => number(Some(value)).unwrap_or(2).min(3600).to_string(),
                _ => match key {
                    "HeaderDigest" | "DataDigest" if value.split(',').any(|v| v == "None") => {
                        "None"
                    }
                    "HeaderDigest" | "DataDigest" => "Reject",
                    "InitialR2T" | "DataPDUInOrder" | "DataSequenceInOrder" => "Yes",
                    "ImmediateData" if value == "No" => "No",
                    "ImmediateData" => "Yes",
                    "MaxConnections" | "MaxOutstandingR2T" => "1",
                    "ErrorRecoveryLevel" | "DefaultTime2Retain" => "0",
                    "IFMarker" | "OFMarker" => "No",
                    _ => "NotUnderstood",
                }
                .to_string(),
            };
            put(reply, key, &answer);
        }
        if !self.declared {
            self.declared = true;
            put(reply, "MaxRecvDataSegmentLength", &MAX_SEGMENT.to_string());
        }
    }
}

fn put(reply: &mut Keys, key: &str, value: &str) {
    reply.push((key.to_string(), value.to_string()));
}

fn number(value: Option<&str>) -> Option<u32> {
    value?.parse().ok()
}

/// Ответ CHAP (RFC 1994): MD5 от номера, пароля и случайного вопроса.
pub fn chap_response(id: u8, secret: &str, challenge: &[u8]) -> [u8; 16] {
    let mut hash = Md5::new();
    hash.update([id]);
    hash.update(secret.as_bytes());
    hash.update(challenge);
    hash.finalize().into()
}

/// Сравнивает без раннего выхода, чтобы время не выдавало число совпавших байт.
fn same(left: &[u8], right: &[u8]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .fold(0, |difference, (a, b)| difference | (a ^ b))
            == 0
}

pub fn to_hex(bytes: &[u8]) -> String {
    let digits: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
    format!("0x{digits}")
}

pub fn from_hex(text: &str) -> Option<Vec<u8>> {
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))?;
    if digits.len() % 2 != 0 || !digits.is_ascii() {
        return None;
    }
    (0..digits.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&digits[at..at + 2], 16).ok())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_round_trip() {
        assert_eq!(to_hex(&[0, 0xAB, 0xFF]), "0x00abff");
        assert_eq!(from_hex("0x00ABff"), Some(vec![0, 0xAB, 0xFF]));
        for bad in ["00ab", "0xabc", "0xzz", "0xяя"] {
            assert_eq!(from_hex(bad), None, "{bad}");
        }
    }

    #[test]
    fn comparison_checks_length_and_contents() {
        assert!(same(&[1, 2], &[1, 2]));
        assert!(!same(&[1, 2], &[1, 3]));
        assert!(!same(&[1], &[1, 2]));
        assert!(!same(&[], &[1]));
    }
}
