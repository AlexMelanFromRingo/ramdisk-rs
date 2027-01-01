//! Команды SCSI, на которые отвечает блочный диск.

use std::sync::Arc;

use crate::{
    block::{BlockStore, SECTOR},
    error::FsError,
};

/// Самая большая передача за одну команду.
pub const MAX_TRANSFER: usize = 4 * 1024 * 1024;

const SECTORS_PER_CLUSTER: u32 = 8;
const MAX_UNMAP_RANGES: u32 = 256;

/// Причина отказа в формате SCSI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sense {
    key: u8,
    code: u8,
    qualifier: u8,
}

impl Sense {
    pub const INVALID_COMMAND: Self = Self::new(0x5, 0x20, 0x00);
    pub const OUT_OF_RANGE: Self = Self::new(0x5, 0x21, 0x00);
    pub const INVALID_FIELD: Self = Self::new(0x5, 0x24, 0x00);
    pub const NO_SUCH_UNIT: Self = Self::new(0x5, 0x25, 0x00);
    pub const INVALID_PARAMETERS: Self = Self::new(0x5, 0x26, 0x00);
    /// Не удалось выделить память. Windows показывает это как «нет места».
    pub const NO_SPACE: Self = Self::new(0x7, 0x27, 0x07);

    const fn new(key: u8, code: u8, qualifier: u8) -> Self {
        Self {
            key,
            code,
            qualifier,
        }
    }

    pub fn to_bytes(self) -> [u8; 18] {
        let mut bytes = [0; 18];
        bytes[0] = 0x70;
        bytes[2] = self.key;
        bytes[7] = 10;
        bytes[12] = self.code;
        bytes[13] = self.qualifier;
        bytes
    }
}

impl From<FsError> for Sense {
    fn from(error: FsError) -> Self {
        match error {
            FsError::OutOfMemory | FsError::DiskFull => Self::NO_SPACE,
            _ => Self::OUT_OF_RANGE,
        }
    }
}

pub type Cdb = [u8; 16];

pub struct Device {
    store: Arc<BlockStore>,
    /// Постоянный номер, по которому Windows узнаёт диск.
    serial: String,
}

impl Device {
    pub fn new(store: Arc<BlockStore>, serial: String) -> Self {
        Self { store, serial }
    }

    /// Сколько байт команда ожидает от компьютера.
    pub fn incoming(&self, cdb: &Cdb) -> Result<usize, Sense> {
        match cdb[0] {
            0x0A | 0x2A | 0xAA | 0x8A => Ok(self.range(cdb)?.1),
            0x42 => Ok(usize::from(be16(cdb, 7))),
            _ => Ok(0),
        }
    }

    /// Выполняет команду и возвращает данные для компьютера.
    pub fn execute(&self, unit: u64, cdb: &Cdb, input: &[u8]) -> Result<Vec<u8>, Sense> {
        match cdb[0] {
            0x12 => return self.inquiry(unit, cdb),
            0xA0 => return Ok(report_units(cdb)),
            _ if unit != 0 => return Err(Sense::NO_SUCH_UNIT),
            _ => {}
        }
        match cdb[0] {
            0x08 | 0x28 | 0xA8 | 0x88 => self.read(cdb),
            0x0A | 0x2A | 0xAA | 0x8A => {
                let (offset, len) = self.range(cdb)?;
                let data = input.get(..len).ok_or(Sense::INVALID_FIELD)?;
                self.store.write(offset, data)?;
                Ok(Vec::new())
            }
            0x42 => self.unmap(input),
            0x25 => Ok(self.capacity_10()),
            0x9E if cdb[1] & 0x1F == 0x10 => Ok(self.capacity_16(cdb)),
            0x1A => Ok(mode_sense_6(cdb)),
            0x5A => Ok(mode_sense_10(cdb)),
            0x03 => Ok(truncated(
                vec![0x70, 0, 0, 0, 0, 0, 0, 10],
                18,
                cdb[4].into(),
            )),
            // Готовность, запуск, блокировка извлечения, проверка и сброс
            // кэша: в оперативной памяти для них ничего делать не нужно.
            0x00 | 0x1B | 0x1E | 0x2F | 0x35 | 0x91 => Ok(Vec::new()),
            _ => Err(Sense::INVALID_COMMAND),
        }
    }

    fn sectors(&self) -> u64 {
        self.store.size() / SECTOR as u64
    }

    /// Смещение и длина в байтах для команд чтения и записи.
    fn range(&self, cdb: &Cdb) -> Result<(u64, usize), Sense> {
        let (start, count) = match cdb[0] >> 5 {
            0 => {
                let start = u64::from(be32(cdb, 0) & 0x1F_FFFF);
                let count = if cdb[4] == 0 { 256 } else { cdb[4].into() };
                (start, count)
            }
            1 => (be32(cdb, 2).into(), be16(cdb, 7).into()),
            5 => (be32(cdb, 2).into(), be32(cdb, 6)),
            _ => (be64(cdb, 2), be32(cdb, 10)),
        };
        self.bytes(start, count)
            .and_then(|(offset, len)| match usize::try_from(len) {
                Ok(len) if len <= MAX_TRANSFER => Ok((offset, len)),
                _ => Err(Sense::INVALID_FIELD),
            })
    }

    fn bytes(&self, start: u64, count: u32) -> Result<(u64, u64), Sense> {
        let end = start.checked_add(count.into());
        if end.is_none_or(|end| end > self.sectors()) {
            return Err(Sense::OUT_OF_RANGE);
        }
        Ok((start * SECTOR as u64, u64::from(count) * SECTOR as u64))
    }

    fn read(&self, cdb: &Cdb) -> Result<Vec<u8>, Sense> {
        let (offset, len) = self.range(cdb)?;
        let mut data = Vec::new();
        data.try_reserve_exact(len).map_err(|_| Sense::NO_SPACE)?;
        data.resize(len, 0);
        self.store.read(offset, &mut data)?;
        Ok(data)
    }

    fn unmap(&self, input: &[u8]) -> Result<Vec<u8>, Sense> {
        if input.is_empty() {
            return Ok(Vec::new());
        }
        let header = input.get(..8).ok_or(Sense::INVALID_PARAMETERS)?;
        let len = usize::from(be16(header, 2));
        let ranges = input.get(8..8 + len).ok_or(Sense::INVALID_PARAMETERS)?;
        for range in ranges.as_chunks::<16>().0 {
            let (offset, len) = self.bytes(be64(range, 0), be32(range, 8))?;
            self.store.discard(offset, len)?;
        }
        Ok(Vec::new())
    }

    fn capacity_10(&self) -> Vec<u8> {
        let last = u32::try_from(self.sectors() - 1).unwrap_or(u32::MAX);
        [last.to_be_bytes(), (SECTOR as u32).to_be_bytes()].concat()
    }

    fn capacity_16(&self, cdb: &Cdb) -> Vec<u8> {
        let mut data = (self.sectors() - 1).to_be_bytes().to_vec();
        data.extend((SECTOR as u32).to_be_bytes());
        // 8 секторов на физический блок; поддержан TRIM, после него нули.
        data.extend([0, 3, 0xC0, 0]);
        truncated(data, 32, be32(cdb, 10) as usize)
    }

    fn inquiry(&self, unit: u64, cdb: &Cdb) -> Result<Vec<u8>, Sense> {
        let limit = usize::from(be16(cdb, 3));
        if cdb[1] & 1 != 0 {
            if unit != 0 {
                return Err(Sense::NO_SUCH_UNIT);
            }
            let page = self.product_page(cdb[2]).ok_or(Sense::INVALID_FIELD)?;
            let mut data = vec![0, cdb[2]];
            data.extend((page.len() as u16).to_be_bytes());
            data.extend(page);
            return Ok(truncated(data, 0, limit));
        }
        if cdb[2] != 0 {
            return Err(Sense::INVALID_FIELD);
        }
        let mut data = vec![
            if unit == 0 { 0 } else { 0x7F },
            0,
            0x06,
            0x02,
            31,
            0,
            0,
            0x02,
        ];
        data.extend(b"RAMDISK RAM Disk        0001");
        Ok(truncated(data, 0, limit))
    }

    fn product_page(&self, page: u8) -> Option<Vec<u8>> {
        Some(match page {
            0x00 => vec![0x00, 0x80, 0x83, 0xB0, 0xB1, 0xB2],
            0x80 => self.serial.clone().into_bytes(),
            0x83 => {
                let mut data = vec![0x02, 0x01, 0, 8 + self.serial.len() as u8];
                data.extend(b"RAMDISK ");
                data.extend(self.serial.as_bytes());
                data
            }
            0xB0 => {
                let sectors = (MAX_TRANSFER / SECTOR) as u32;
                let mut data = vec![0; 60];
                data[2..4].copy_from_slice(&(SECTORS_PER_CLUSTER as u16).to_be_bytes());
                data[4..8].copy_from_slice(&sectors.to_be_bytes());
                data[8..12].copy_from_slice(&sectors.to_be_bytes());
                data[16..20].copy_from_slice(&u32::MAX.to_be_bytes());
                data[20..24].copy_from_slice(&MAX_UNMAP_RANGES.to_be_bytes());
                data[24..28].copy_from_slice(&SECTORS_PER_CLUSTER.to_be_bytes());
                data
            }
            0xB1 => {
                // Скорость вращения 1 означает твердотельный накопитель.
                let mut data = vec![0; 60];
                data[1] = 1;
                data
            }
            // TRIM поддержан, освобождённое читается нулями, место выделяется
            // по мере записи.
            0xB2 => vec![0, 0x84, 0x02, 0],
            _ => return None,
        })
    }
}

fn report_units(cdb: &Cdb) -> Vec<u8> {
    truncated(vec![0, 0, 0, 8], 16, be32(cdb, 6) as usize)
}

fn mode_sense_6(cdb: &Cdb) -> Vec<u8> {
    let pages = mode_pages(cdb[2]);
    let mut data = vec![3 + pages.len() as u8, 0, 0, 0];
    data.extend(pages);
    truncated(data, 0, cdb[4].into())
}

fn mode_sense_10(cdb: &Cdb) -> Vec<u8> {
    let pages = mode_pages(cdb[2]);
    let mut data = (6 + pages.len() as u16).to_be_bytes().to_vec();
    data.extend([0; 6]);
    data.extend(pages);
    truncated(data, 0, be16(cdb, 7).into())
}

/// Страницы кэширования и управления. Все параметры нулевые: отдельного
/// кэша записи у диска нет, менять нечего.
fn mode_pages(selector: u8) -> Vec<u8> {
    let page = selector & 0x3F;
    let mut data = Vec::new();
    for (code, len) in [(0x08, 18), (0x0A, 10)] {
        if page == code || page == 0x3F {
            data.extend([code, len]);
            data.extend(vec![0; usize::from(len)]);
        }
    }
    data
}

/// Дополняет ответ нулями до min и обрезает до запрошенной длины.
fn truncated(mut data: Vec<u8>, min: usize, limit: usize) -> Vec<u8> {
    data.resize(data.len().max(min), 0);
    data.truncate(limit);
    data
}

fn be16(bytes: &[u8], at: usize) -> u16 {
    u16::from_be_bytes([bytes[at], bytes[at + 1]])
}

fn be32(bytes: &[u8], at: usize) -> u32 {
    u32::from(be16(bytes, at)) << 16 | u32::from(be16(bytes, at + 2))
}

fn be64(bytes: &[u8], at: usize) -> u64 {
    u64::from(be32(bytes, at)) << 32 | u64::from(be32(bytes, at + 4))
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u64 = 64 * 1024 * 1024;

    fn device() -> Device {
        let store = BlockStore::new(SIZE).unwrap();
        Device::new(Arc::new(store), "RAMDISK-R".into())
    }

    fn cdb(bytes: &[u8]) -> Cdb {
        let mut cdb = [0; 16];
        cdb[..bytes.len()].copy_from_slice(bytes);
        cdb
    }

    #[test]
    fn all_command_sizes_address_the_same_sectors() {
        let device = device();
        let data: Vec<u8> = (0..1024).map(|i| (i % 253) as u8 + 1).collect();
        let write = cdb(&[0x2A, 0, 0, 0, 0x12, 0x34, 0, 0, 2, 0]);
        assert_eq!(device.incoming(&write), Ok(1024));
        assert_eq!(device.execute(0, &write, &data), Ok(vec![]));
        for read in [
            cdb(&[0x08, 0, 0x12, 0x34, 2, 0]),
            cdb(&[0x28, 0, 0, 0, 0x12, 0x34, 0, 0, 2, 0]),
            cdb(&[0xA8, 0, 0, 0, 0x12, 0x34, 0, 0, 0, 2, 0, 0]),
            cdb(&[0x88, 0, 0, 0, 0, 0, 0, 0, 0x12, 0x34, 0, 0, 0, 2, 0, 0]),
        ] {
            assert!(
                device.execute(0, &read, &[]) == Ok(data.clone()),
                "{read:?}"
            );
        }
    }

    #[test]
    fn capacity_matches_store() {
        let device = device();
        let last = (SIZE / 512 - 1) as u32;
        let data = device.execute(0, &cdb(&[0x25]), &[]).unwrap();
        assert_eq!(be32(&data, 0), last);
        assert_eq!(be32(&data, 4), 512);
        let mut request = cdb(&[0x9E, 0x10]);
        request[13] = 32;
        let data = device.execute(0, &request, &[]).unwrap();
        assert_eq!(data.len(), 32);
        assert_eq!(be64(&data, 0), u64::from(last));
    }

    #[test]
    fn unmap_returns_memory() {
        let device = device();
        let mut write = cdb(&[0x2A]);
        write[8] = 128;
        device.execute(0, &write, &[5; 64 * 1024]).unwrap();
        assert_eq!(device.store.resident(), 64 * 1024);

        let mut list = vec![0, 22, 0, 16, 0, 0, 0, 0];
        list.extend(0_u64.to_be_bytes());
        list.extend(128_u32.to_be_bytes());
        list.extend([0; 4]);
        let request = cdb(&[0x42, 0, 0, 0, 0, 0, 0, 0, 24]);
        assert_eq!(device.incoming(&request), Ok(24));
        device.execute(0, &request, &list).unwrap();
        assert_eq!(device.store.resident(), 0);
    }

    #[test]
    fn bad_requests_are_refused() {
        let device = device();
        let mut beyond = cdb(&[0x28, 0, 0xFF, 0xFF, 0xFF, 0xFF]);
        beyond[8] = 1;
        let check = |unit, cdb: &Cdb| device.execute(unit, cdb, &[]);
        assert_eq!(check(0, &beyond), Err(Sense::OUT_OF_RANGE));
        assert_eq!(check(0, &cdb(&[0xFF])), Err(Sense::INVALID_COMMAND));
        assert_eq!(check(1, &cdb(&[0x00])), Err(Sense::NO_SUCH_UNIT));
        let huge = cdb(&[0xA8, 0, 0, 0, 0, 0, 0, 0, 0xFF, 0xFF]);
        assert_eq!(check(0, &huge), Err(Sense::INVALID_FIELD));
        let broken = device.execute(0, &cdb(&[0x42]), &[0, 0, 0, 16]);
        assert_eq!(broken, Err(Sense::INVALID_PARAMETERS));
    }

    #[test]
    fn answers_respect_requested_length() {
        let device = device();
        let full = device.execute(0, &cdb(&[0x12, 0, 0, 0, 255]), &[]);
        assert_eq!(full.unwrap().len(), 36);
        let short = device.execute(0, &cdb(&[0x12, 0, 0, 0, 5]), &[]);
        assert_eq!(short.unwrap(), [0, 0, 6, 2, 31]);
        for page in [0x00, 0x80, 0x83, 0xB0, 0xB1, 0xB2] {
            let data = device.execute(0, &cdb(&[0x12, 1, page, 0, 255]), &[]);
            let data = data.unwrap();
            assert_eq!(usize::from(be16(&data, 2)), data.len() - 4, "{page:#x}");
        }
    }
}
