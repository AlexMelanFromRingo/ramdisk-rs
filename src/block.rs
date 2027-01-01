//! Блочный диск: пространство секторов, как у настоящего накопителя.

use std::sync::Arc;

use parking_lot::RwLock;

use crate::{
    data::{CHUNK, pieces},
    error::{FsError, Result},
};

pub const SECTOR: usize = 512;

type Chunk = Arc<Vec<u8>>;

/// Содержимое блочного диска.
///
/// Память выделяется при первой ненулевой записи и освобождается, когда
/// система сообщает, что данные больше не нужны (TRIM). Каждый блок защищён
/// отдельно, поэтому запросы к разным местам диска не ждут друг друга.
pub struct BlockStore {
    chunks: Vec<RwLock<Option<Chunk>>>,
    /// Изменения держат её на чтение, снимок на запись. Поэтому снимок
    /// соответствует одному моменту времени.
    changes: RwLock<()>,
}

impl BlockStore {
    /// Создаёт пустой диск. Размер округляется вверх до целого блока.
    pub fn new(size: u64) -> Result<Self> {
        let count =
            usize::try_from(size.div_ceil(CHUNK as u64)).map_err(|_| FsError::OutOfMemory)?;
        let mut chunks = Vec::new();
        chunks
            .try_reserve_exact(count)
            .map_err(|_| FsError::OutOfMemory)?;
        chunks.resize_with(count, RwLock::default);
        Ok(Self {
            chunks,
            changes: RwLock::new(()),
        })
    }

    pub fn size(&self) -> u64 {
        self.chunks.len() as u64 * CHUNK as u64
    }

    /// Реально выделенная память.
    pub fn resident(&self) -> u64 {
        let used = self.chunks.iter().filter(|chunk| chunk.read().is_some());
        used.count() as u64 * CHUNK as u64
    }

    pub fn read(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        self.check(offset, buf.len() as u64)?;
        for (index, within, range) in pieces(offset, buf.len()) {
            let out = &mut buf[range];
            match &*self.chunks[index].read() {
                Some(chunk) => out.copy_from_slice(&chunk[within..within + out.len()]),
                None => out.fill(0),
            }
        }
        Ok(())
    }

    pub fn write(&self, offset: u64, data: &[u8]) -> Result<()> {
        self.check(offset, data.len() as u64)?;
        let _changes = self.changes.read();
        for (index, within, range) in pieces(offset, data.len()) {
            let source = &data[range];
            let blank = source.iter().all(|&byte| byte == 0);
            let mut slot = self.chunks[index].write();
            if blank && (slot.is_none() || source.len() == CHUNK) {
                *slot = None;
                continue;
            }
            let chunk = writable(&mut slot)?;
            chunk[within..within + source.len()].copy_from_slice(source);
        }
        Ok(())
    }

    /// Освобождает участок. После этого он читается как нули.
    pub fn discard(&self, offset: u64, len: u64) -> Result<()> {
        self.check(offset, len)?;
        let len = usize::try_from(len).map_err(|_| FsError::InvalidParameter)?;
        let _changes = self.changes.read();
        for (index, within, range) in pieces(offset, len) {
            let mut slot = self.chunks[index].write();
            if range.len() == CHUNK {
                *slot = None;
            }
            if slot.is_none() {
                continue;
            }
            let chunk = writable(&mut slot)?;
            chunk[within..within + range.len()].fill(0);
            let empty = chunk.iter().all(|&byte| byte == 0);
            if empty {
                *slot = None;
            }
        }
        Ok(())
    }

    /// Мгновенный снимок: номера блоков и их содержимое. Данные не копируются,
    /// копия блока появится, только если его изменят до сохранения снимка.
    pub fn snapshot(&self) -> Vec<(u64, Chunk)> {
        let _changes = self.changes.write();
        self.chunks
            .iter()
            .enumerate()
            .filter_map(|(index, chunk)| Some((index as u64, chunk.read().clone()?)))
            .collect()
    }

    fn check(&self, offset: u64, len: u64) -> Result<()> {
        match offset.checked_add(len) {
            Some(end) if end <= self.size() => Ok(()),
            _ => Err(FsError::InvalidParameter),
        }
    }
}

/// Даёт доступ к блоку на запись. Если его нет или он занят снимком,
/// создаёт новый.
fn writable(slot: &mut Option<Chunk>) -> Result<&mut Vec<u8>> {
    let usable = match slot {
        Some(chunk) => Arc::get_mut(chunk).is_some(),
        None => false,
    };
    if !usable {
        let mut fresh = Vec::new();
        fresh
            .try_reserve_exact(CHUNK)
            .map_err(|_| FsError::OutOfMemory)?;
        match slot {
            Some(chunk) => fresh.extend_from_slice(chunk),
            None => fresh.resize(CHUNK, 0),
        }
        *slot = Some(Arc::new(fresh));
    }
    slot.as_mut()
        .and_then(Arc::get_mut)
        .ok_or(FsError::OutOfMemory)
}

#[cfg(test)]
mod tests {
    use super::*;

    const SIZE: u64 = 1024 * 1024;

    fn bytes(store: &BlockStore, offset: u64, len: usize) -> Vec<u8> {
        let mut out = vec![0xAA; len];
        store.read(offset, &mut out).unwrap();
        out
    }

    #[test]
    fn reads_back_across_chunks() {
        let store = BlockStore::new(SIZE).unwrap();
        let data: Vec<u8> = (0..200_000).map(|i| (i % 251) as u8).collect();
        store.write(60_000, &data).unwrap();
        assert!(bytes(&store, 60_000, data.len()) == data);
        assert_eq!(bytes(&store, 59_990, 10), [0; 10]);
    }

    #[test]
    fn memory_follows_contents() {
        let store = BlockStore::new(SIZE).unwrap();
        store.write(0, &vec![0; CHUNK * 2]).unwrap();
        assert_eq!(store.resident(), 0);
        store.write(0, &vec![1; CHUNK * 2]).unwrap();
        assert_eq!(store.resident(), 2 * CHUNK as u64);

        // Половины блока освобождаются по отдельности.
        store.discard(0, CHUNK as u64 / 2).unwrap();
        assert_eq!(store.resident(), 2 * CHUNK as u64);
        store.discard(CHUNK as u64 / 2, CHUNK as u64).unwrap();
        assert_eq!(store.resident(), CHUNK as u64);
        store.write(CHUNK as u64, &vec![0; CHUNK]).unwrap();
        assert_eq!(store.resident(), 0);
    }

    #[test]
    fn snapshot_ignores_later_changes() {
        let store = BlockStore::new(SIZE).unwrap();
        store.write(0, &[1; 100]).unwrap();
        let snapshot = store.snapshot();
        store.write(0, &[2; 100]).unwrap();
        store.write(SIZE - 10, &[3; 10]).unwrap();
        assert_eq!(snapshot.len(), 1);
        assert_eq!(snapshot[0].1[..100], [1; 100]);
        assert_eq!(bytes(&store, 0, 100), [2; 100]);
    }

    #[test]
    fn rejects_out_of_range() {
        let store = BlockStore::new(SIZE).unwrap();
        let error = Err(FsError::InvalidParameter);
        assert_eq!(store.write(SIZE - 1, &[1, 2]), error);
        assert_eq!(store.read(u64::MAX, &mut [0]), error);
        assert_eq!(store.discard(1, SIZE), error);
    }
}
