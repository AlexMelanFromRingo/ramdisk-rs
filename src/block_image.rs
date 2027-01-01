//! Образ блочного диска. Формат описан в docs/IMAGE_FORMAT.md.

use std::{
    io::{self, Read},
    path::Path,
};

use crate::{
    block::BlockStore,
    data::CHUNK,
    image::{self, ImageError, array},
};

/// Сведения об образе без его загрузки в память.
#[derive(Debug, PartialEq, Eq)]
pub struct Summary {
    pub size: u64,
    pub resident: u64,
}

pub fn save(store: &BlockStore, path: &Path) -> io::Result<()> {
    let chunks = store.snapshot();
    image::save(path, image::BLOCKS, |out| {
        out.write_all(&store.size().to_le_bytes())?;
        out.write_all(&(chunks.len() as u64).to_le_bytes())?;
        for (index, bytes) in &chunks {
            out.write_all(&index.to_le_bytes())?;
            out.write_all(bytes)?;
        }
        Ok(())
    })
}

/// Загружает образ. Размер диска должен совпадать с сохранённым: внутри
/// лежит готовая разметка NTFS, которая рассчитана именно на него.
pub fn load(path: &Path, size: u64) -> Result<BlockStore, ImageError> {
    let store = BlockStore::new(size)?;
    image::load(path, image::BLOCKS, |input| {
        let saved = u64::from_le_bytes(array(input)?);
        if saved != store.size() {
            return Err(ImageError::WrongSize(saved));
        }
        read_chunks(
            input,
            saved,
            |offset, bytes| Ok(store.write(offset, bytes)?),
        )?;
        Ok(())
    })?;
    Ok(store)
}

/// Проверяет образ целиком, не выделяя память под его содержимое.
pub fn inspect(path: &Path) -> Result<Summary, ImageError> {
    image::load(path, image::BLOCKS, |input| {
        let size = u64::from_le_bytes(array(input)?);
        let count = read_chunks(input, size, |_, _| Ok(()))?;
        Ok(Summary {
            size,
            resident: count * CHUNK as u64,
        })
    })
}

fn read_chunks(
    input: &mut dyn Read,
    size: u64,
    mut visit: impl FnMut(u64, &[u8]) -> Result<(), ImageError>,
) -> Result<u64, ImageError> {
    let total = size / CHUNK as u64;
    let count = u64::from_le_bytes(array(input)?);
    let mut next = 0;
    let mut bytes = vec![0; CHUNK];
    for _ in 0..count {
        let index = u64::from_le_bytes(array(input)?);
        if index < next || index >= total {
            return Err(ImageError::Corrupt("недопустимый номер блока"));
        }
        next = index + 1;
        input.read_exact(&mut bytes)?;
        visit(index * CHUNK as u64, &bytes)?;
    }
    Ok(count)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{fs, path::PathBuf};

    const SIZE: u64 = 4 * 1024 * 1024;

    struct TempFile(PathBuf);

    impl TempFile {
        fn new(name: &str) -> Self {
            let file = format!("ramdisk-blocks-{}-{name}.img", std::process::id());
            Self(std::env::temp_dir().join(file))
        }
    }

    impl Drop for TempFile {
        fn drop(&mut self) {
            let _ = fs::remove_file(&self.0);
        }
    }

    fn sample() -> BlockStore {
        let store = BlockStore::new(SIZE).unwrap();
        store.write(1000, b"start").unwrap();
        store.write(SIZE - 3, b"end").unwrap();
        store
    }

    #[test]
    fn round_trip() {
        let file = TempFile::new("round-trip");
        let store = sample();
        save(&store, &file.0).unwrap();
        let restored = load(&file.0, SIZE).unwrap();
        assert!(restored.snapshot() == store.snapshot());
        let expected = Summary {
            size: SIZE,
            resident: 2 * CHUNK as u64,
        };
        assert_eq!(inspect(&file.0).unwrap(), expected);
    }

    #[test]
    fn size_and_kind_must_match() {
        let file = TempFile::new("mismatch");
        save(&sample(), &file.0).unwrap();
        assert!(matches!(
            load(&file.0, 2 * SIZE),
            Err(ImageError::WrongSize(SIZE))
        ));
        assert!(matches!(
            crate::snapshot::load(&file.0, SIZE, None),
            Err(ImageError::WrongKind)
        ));
    }

    #[test]
    fn damage_is_detected() {
        let file = TempFile::new("damage");
        save(&sample(), &file.0).unwrap();
        let healthy = fs::read(&file.0).unwrap();
        for position in (0..healthy.len()).step_by(7) {
            let mut damaged = healthy.clone();
            damaged[position] ^= 0x04;
            fs::write(&file.0, &damaged).unwrap();
            if let Ok(store) = load(&file.0, SIZE) {
                assert!(store.snapshot() == sample().snapshot(), "байт {position}");
            }
        }
    }
}
