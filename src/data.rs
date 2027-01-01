//! Содержимое файла: разреженный список блоков.

use std::{ops::Range, sync::Arc};

use crate::{
    error::{FsError, Result},
    quota::Quota,
};

/// Размер блока данных.
pub const CHUNK: usize = 64 * 1024;
/// Размер кластера: в этих единицах считается занятое место.
pub const CLUSTER: usize = 4096;

/// Данные одного файла.
///
/// Физическая память выделяется при первой ненулевой записи в блок. Первый
/// блок может быть короче CHUNK, чтобы мелкие файлы не занимали по 64 КиБ.
/// Байты за пределами выделенной части читаются как нули.
///
/// Инвариант: внутри выделенных блоков все байты после size равны нулю.
pub struct FileData {
    quota: Arc<Quota>,
    size: u64,
    allocated: u64,
    chunks: Vec<Option<Box<[u8]>>>,
}

impl FileData {
    pub fn new(quota: Arc<Quota>) -> Self {
        Self {
            quota,
            size: 0,
            allocated: 0,
            chunks: Vec::new(),
        }
    }

    pub fn size(&self) -> u64 {
        self.size
    }

    /// Место, зарезервированное в квоте.
    pub fn allocated(&self) -> u64 {
        self.allocated
    }

    /// Реально выделенная память.
    pub fn resident(&self) -> u64 {
        self.chunks.iter().flatten().map(|c| c.len() as u64).sum()
    }

    /// Читает данные и возвращает число байт; за концом файла возвращает 0.
    pub fn read(&self, offset: u64, buf: &mut [u8]) -> usize {
        if offset >= self.size {
            return 0;
        }
        let len = (self.size - offset).min(buf.len() as u64) as usize;
        for (index, within, range) in pieces(offset, len) {
            let out = &mut buf[range];
            let present = self
                .chunk(index)
                .and_then(|chunk| chunk.get(within..))
                .unwrap_or_default();
            let n = present.len().min(out.len());
            out[..n].copy_from_slice(&present[..n]);
            out[n..].fill(0);
        }
        len
    }

    /// Записывает данные, при необходимости увеличивая файл.
    ///
    /// При ошибке размер и содержимое файла не меняются.
    pub fn write(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        if data.is_empty() {
            return Ok(());
        }
        let end = offset
            .checked_add(data.len() as u64)
            .ok_or(FsError::DiskFull)?;
        let old_size = self.size;
        if end > old_size {
            self.set_size(end)?;
        }
        if let Err(error) = self.materialize(offset, data) {
            if end > old_size {
                self.set_size(old_size)?;
            }
            return Err(error);
        }

        for (index, within, range) in pieces(offset, data.len()) {
            // Пропущенный блок означает, что сюда пишутся одни нули.
            let Some(Some(chunk)) = self.chunks.get_mut(index) else {
                continue;
            };
            let Some(room) = chunk.get_mut(within..) else {
                continue;
            };
            let source = &data[range];
            let n = room.len().min(source.len());
            room[..n].copy_from_slice(&source[..n]);
        }
        Ok(())
    }

    /// Меняет размер файла. Новая часть читается как нули.
    pub fn set_size(&mut self, new_size: u64) -> Result<()> {
        if new_size > self.size {
            if new_size > self.allocated {
                self.charge(round_up(new_size)?)?;
            }
            self.size = new_size;
        } else if new_size < self.size {
            self.size = new_size;
            self.drop_tail();
            self.charge(round_up(new_size)?)?;
        }
        Ok(())
    }

    /// Резервирует место заранее. Если его меньше размера файла, файл обрезается.
    pub fn set_allocation(&mut self, bytes: u64) -> Result<()> {
        let target = round_up(bytes)?;
        if bytes < self.size {
            self.set_size(bytes)?;
        }
        self.charge(target)
    }

    /// Возвращает в квоту место, зарезервированное сверх размера файла.
    pub fn trim(&mut self) {
        let target = self.size.next_multiple_of(CLUSTER as u64);
        if target < self.allocated {
            self.quota.release(self.allocated - target);
            self.allocated = target;
        }
    }

    /// Выделенные участки файла: смещение и данные, обрезанные по размеру файла.
    pub fn extents(&self) -> impl Iterator<Item = (u64, &[u8])> {
        self.chunks.iter().enumerate().filter_map(|(index, chunk)| {
            let chunk = chunk.as_deref()?;
            let offset = index as u64 * CHUNK as u64;
            let len = self.size.saturating_sub(offset).min(chunk.len() as u64) as usize;
            (len > 0).then(|| (offset, &chunk[..len]))
        })
    }

    fn chunk(&self, index: usize) -> Option<&[u8]> {
        self.chunks.get(index)?.as_deref()
    }

    fn charge(&mut self, target: u64) -> Result<()> {
        if target > self.allocated {
            self.quota.reserve(target - self.allocated)?;
        } else {
            self.quota.release(self.allocated - target);
        }
        self.allocated = target;
        Ok(())
    }

    /// Выделяет память под все участки, куда пишутся ненулевые данные.
    fn materialize(&mut self, offset: u64, data: &[u8]) -> Result<()> {
        for (index, within, range) in pieces(offset, data.len()) {
            let end = within + range.len();
            let present = self.chunk(index).map_or(0, <[u8]>::len);
            if present < end && data[range].iter().any(|&byte| byte != 0) {
                self.ensure(index, end)?;
            }
        }
        Ok(())
    }

    fn ensure(&mut self, index: usize, end: usize) -> Result<()> {
        let wanted = if index == 0 {
            let visible = self.size.min(CHUNK as u64) as usize;
            end.max(visible).next_multiple_of(CLUSTER)
        } else {
            CHUNK
        };
        if index >= self.chunks.len() {
            self.chunks
                .try_reserve(index + 1 - self.chunks.len())
                .map_err(|_| FsError::OutOfMemory)?;
            self.chunks.resize_with(index + 1, || None);
        }

        let slot = &mut self.chunks[index];
        let mut bytes = slot.take().map(Vec::from).unwrap_or_default();
        // Обычное выделение при нехватке памяти завершило бы весь процесс.
        let result = bytes.try_reserve_exact(wanted.saturating_sub(bytes.len()));
        if result.is_ok() && bytes.len() < wanted {
            bytes.resize(wanted, 0);
        }
        if !bytes.is_empty() {
            *slot = Some(bytes.into_boxed_slice());
        }
        result.map_err(|_| FsError::OutOfMemory)
    }

    /// Освобождает блоки за концом файла и обнуляет остаток последнего.
    fn drop_tail(&mut self) {
        let keep = self.size.div_ceil(CHUNK as u64) as usize;
        if keep == 0 {
            self.chunks = Vec::new();
            return;
        }
        self.chunks.truncate(keep);
        let tail = (self.size % CHUNK as u64) as usize;
        if tail == 0 || self.chunks.len() < keep {
            return;
        }
        let slot = &mut self.chunks[keep - 1];
        let Some(chunk) = slot.take() else {
            return;
        };
        let mut bytes = Vec::from(chunk);
        if keep == 1 {
            bytes.truncate(tail.next_multiple_of(CLUSTER));
        }
        if let Some(rest) = bytes.get_mut(tail..) {
            rest.fill(0);
        }
        *slot = Some(bytes.into_boxed_slice());
    }
}

impl Drop for FileData {
    fn drop(&mut self) {
        self.quota.release(self.allocated);
    }
}

fn round_up(bytes: u64) -> Result<u64> {
    bytes
        .checked_next_multiple_of(CLUSTER as u64)
        .ok_or(FsError::DiskFull)
}

/// Делит диапазон файла по границам блоков: номер блока, смещение в нём и
/// соответствующий участок буфера.
pub(crate) fn pieces(
    offset: u64,
    len: usize,
) -> impl Iterator<Item = (usize, usize, Range<usize>)> {
    let mut done = 0;
    std::iter::from_fn(move || {
        if done >= len {
            return None;
        }
        let position = offset + done as u64;
        let index = (position / CHUNK as u64) as usize;
        let within = (position % CHUNK as u64) as usize;
        let n = (CHUNK - within).min(len - done);
        let range = done..done + n;
        done += n;
        Some((index, within, range))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const MIB: u64 = 1024 * 1024;

    fn file(limit: u64) -> (Arc<Quota>, FileData) {
        let quota = Arc::new(Quota::new(limit));
        (quota.clone(), FileData::new(quota))
    }

    fn contents(data: &FileData) -> Vec<u8> {
        let mut out = vec![0xAA; data.size() as usize];
        assert_eq!(data.read(0, &mut out), out.len());
        out
    }

    #[test]
    fn small_file_uses_one_cluster() {
        let (quota, mut data) = file(MIB);
        data.write(0, b"hello").unwrap();
        assert_eq!(contents(&data), b"hello");
        assert_eq!(data.resident(), CLUSTER as u64);
        assert_eq!(quota.used(), CLUSTER as u64);
    }

    #[test]
    fn zeros_take_no_memory() {
        let (_, mut data) = file(MIB);
        data.write(0, &vec![0; 3 * CHUNK]).unwrap();
        assert_eq!(data.size(), 3 * CHUNK as u64);
        assert_eq!(data.resident(), 0);
        assert!(contents(&data).iter().all(|&b| b == 0));
    }

    #[test]
    fn write_across_chunk_boundary() {
        let (_, mut data) = file(MIB);
        let offset = CHUNK as u64 - 3;
        data.write(offset, b"abcdef").unwrap();
        let mut out = [0; 6];
        assert_eq!(data.read(offset, &mut out), 6);
        assert_eq!(&out, b"abcdef");
    }

    #[test]
    fn shrunk_bytes_do_not_come_back() {
        let (_, mut data) = file(MIB);
        data.write(0, &[7; 10_000]).unwrap();
        data.set_size(5).unwrap();
        data.set_size(10_000).unwrap();
        let out = contents(&data);
        assert_eq!(&out[..5], &[7; 5]);
        assert!(out[5..].iter().all(|&b| b == 0));
    }

    #[test]
    fn failed_write_changes_nothing() {
        let (quota, mut data) = file(2 * CLUSTER as u64);
        data.write(0, &[1; 100]).unwrap();
        let result = data.write(100, &[2; 3 * CLUSTER]);
        assert_eq!(result, Err(FsError::DiskFull));
        assert_eq!(contents(&data), [1; 100]);
        assert_eq!(quota.used(), CLUSTER as u64);
    }

    #[test]
    fn preallocation_is_kept_until_trim() {
        let (quota, mut data) = file(MIB);
        data.set_allocation(10 * CLUSTER as u64).unwrap();
        data.write(0, b"x").unwrap();
        assert_eq!(quota.used(), 10 * CLUSTER as u64);
        data.trim();
        assert_eq!(quota.used(), CLUSTER as u64);
        drop(data);
        assert_eq!(quota.used(), 0);
    }

    /// Случайные операции сравниваются с простой моделью на Vec.
    #[test]
    fn matches_simple_model() {
        let (quota, mut data) = file(8 * MIB);
        let mut model: Vec<u8> = Vec::new();
        let mut state = 0x9E37_79B9_7F4A_7C15_u64;
        let mut random = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };

        for step in 0..1500 {
            if random(4) == 0 {
                let size = random(5 * CHUNK as u64);
                data.set_size(size).unwrap();
                model.resize(size as usize, 0);
            } else {
                let offset = random(4 * CHUNK as u64);
                let len = random(CHUNK as u64 + 500) as usize;
                let value = if random(3) == 0 {
                    0
                } else {
                    (step % 255) as u8 + 1
                };
                let block = vec![value; len];
                data.write(offset, &block).unwrap();
                let end = offset as usize + len;
                if len > 0 {
                    if model.len() < end {
                        model.resize(end, 0);
                    }
                    model[offset as usize..end].copy_from_slice(&block);
                }
            }
            assert_eq!(data.size(), model.len() as u64, "шаг {step}");
            assert!(contents(&data) == model, "данные разошлись на шаге {step}");
            assert_eq!(quota.used(), data.allocated());
            assert!(data.resident() <= data.allocated().next_multiple_of(CHUNK as u64));
        }
    }
}
