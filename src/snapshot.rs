//! Снимок диска в файле. Формат описан в docs/IMAGE_FORMAT.md.

use std::{
    io::{self, Read, Write},
    path::Path,
    sync::Arc,
};

use crate::{
    data::{CHUNK, FileData},
    image::{self, ImageError, array},
    names::MAX_NAME,
    volume::{MAX_LABEL, Meta, Node, Volume, WriteMode},
};

const END: u32 = 0x21444E45;
/// Windows не допускает дескрипторы безопасности длиннее 64 КиБ.
const MAX_SECURITY: usize = 64 * 1024;

pub fn save(volume: &Volume, path: &Path) -> io::Result<()> {
    image::save(path, image::FILES, |out| write_volume(volume, out))
}

/// Восстанавливает том. Метка из образа используется, если не задана другая.
pub fn load(path: &Path, limit: u64, label: Option<&[u16]>) -> Result<Volume, ImageError> {
    image::load(path, image::FILES, |input| read_volume(input, limit, label))
}

fn write_volume(volume: &Volume, out: &mut dyn Write) -> io::Result<()> {
    write_units(out, &volume.label())?;
    let tree = volume.tree();
    out.write_all(&(tree.len() as u64).to_le_bytes())?;
    for entry in &tree {
        out.write_all(&(entry.parent as u64).to_le_bytes())?;
        write_units(out, &entry.name)?;
        out.write_all(&[u8::from(entry.node.is_dir())])?;
        write_meta(out, &entry.node.meta())?;
        if !entry.node.is_dir() {
            entry.node.with_data(|data| write_data(out, data))?;
        }
    }
    out.write_all(&END.to_le_bytes())
}

fn write_units(out: &mut dyn Write, units: &[u16]) -> io::Result<()> {
    out.write_all(&(units.len() as u16).to_le_bytes())?;
    units
        .iter()
        .try_for_each(|unit| out.write_all(&unit.to_le_bytes()))
}

fn write_meta(out: &mut dyn Write, meta: &Meta) -> io::Result<()> {
    out.write_all(&meta.attributes.to_le_bytes())?;
    for time in [meta.created, meta.accessed, meta.written, meta.changed] {
        out.write_all(&time.to_le_bytes())?;
    }
    out.write_all(&(meta.security.len() as u32).to_le_bytes())?;
    out.write_all(&meta.security)
}

fn write_data(out: &mut dyn Write, data: &FileData) -> io::Result<()> {
    out.write_all(&data.size().to_le_bytes())?;
    out.write_all(&(data.extents().count() as u64).to_le_bytes())?;
    for (offset, bytes) in data.extents() {
        out.write_all(&offset.to_le_bytes())?;
        out.write_all(&(bytes.len() as u32).to_le_bytes())?;
        out.write_all(bytes)?;
    }
    Ok(())
}

fn read_volume(
    input: &mut dyn Read,
    limit: u64,
    label: Option<&[u16]>,
) -> Result<Volume, ImageError> {
    let saved_label = read_units(input, MAX_LABEL)?;
    let count = u64::from_le_bytes(array(input)?);

    let (_, root_name, root_is_dir) = read_entry(input)?;
    if count == 0 || !root_name.is_empty() || !root_is_dir {
        return Err(ImageError::Corrupt("нет корневого каталога"));
    }
    let meta = read_meta(input)?;
    let volume = Volume::new(limit, label.unwrap_or(&saved_label), meta.clone())?;

    let mut nodes: Vec<(Arc<Node>, Meta)> = vec![(volume.root().clone(), meta)];
    let mut buffer = vec![0; CHUNK];
    for _ in 1..count {
        let (parent, name, is_dir) = read_entry(input)?;
        let meta = read_meta(input)?;
        let (parent, _) = usize::try_from(parent)
            .ok()
            .and_then(|index| nodes.get(index))
            .ok_or(ImageError::Corrupt("неизвестный каталог"))?;
        let node = volume.create_in(parent, &name, is_dir, meta.clone())?;
        if !is_dir {
            read_data(input, &node, &mut buffer)?;
        }
        nodes.push((node, meta));
    }
    if u32::from_le_bytes(array(input)?) != END {
        return Err(ImageError::Corrupt("нет метки конца"));
    }

    // Создание файлов обновило время каталогов, возвращаем сохранённое.
    for (node, meta) in nodes {
        node.update_meta(|current| *current = meta);
    }
    Ok(volume)
}

fn read_entry(input: &mut dyn Read) -> Result<(u64, Vec<u16>, bool), ImageError> {
    let parent = u64::from_le_bytes(array(input)?);
    let name = read_units(input, MAX_NAME)?;
    let is_dir = match array(input)? {
        [0] => false,
        [1] => true,
        _ => return Err(ImageError::Corrupt("неизвестный тип файла")),
    };
    Ok((parent, name, is_dir))
}

fn read_units(input: &mut dyn Read, max: usize) -> Result<Vec<u16>, ImageError> {
    let len = usize::from(u16::from_le_bytes(array(input)?));
    if len > max {
        return Err(ImageError::Corrupt("слишком длинное имя"));
    }
    (0..len)
        .map(|_| Ok(u16::from_le_bytes(array(input)?)))
        .collect()
}

fn read_meta(input: &mut dyn Read) -> Result<Meta, ImageError> {
    let attributes = u32::from_le_bytes(array(input)?);
    let mut times = [0; 4];
    for time in &mut times {
        *time = u64::from_le_bytes(array(input)?);
    }
    let len = u32::from_le_bytes(array(input)?) as usize;
    if len > MAX_SECURITY {
        return Err(ImageError::Corrupt("слишком длинные права доступа"));
    }
    let mut security = vec![0; len];
    input.read_exact(&mut security)?;
    let [created, accessed, written, changed] = times;
    Ok(Meta {
        attributes,
        created,
        accessed,
        written,
        changed,
        security: security.into(),
    })
}

fn read_data(input: &mut dyn Read, node: &Node, buffer: &mut [u8]) -> Result<(), ImageError> {
    let size = u64::from_le_bytes(array(input)?);
    node.set_size(size)?;
    let extents = u64::from_le_bytes(array(input)?);
    for _ in 0..extents {
        let offset = u64::from_le_bytes(array(input)?);
        let len = u32::from_le_bytes(array(input)?) as usize;
        let fits = offset
            .checked_add(len as u64)
            .is_some_and(|end| end <= size);
        let bytes = buffer
            .get_mut(..len)
            .filter(|_| fits)
            .ok_or(ImageError::Corrupt("данные выходят за границы файла"))?;
        input.read_exact(bytes)?;
        node.write(offset, bytes, WriteMode::At)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{error::FsError, image::temporary_path, names::wide};
    use std::{fs, path::PathBuf};

    const MIB: u64 = 1024 * 1024;

    /// Временный каталог, который удаляется вместе с тестом.
    struct Scratch(PathBuf);

    impl Scratch {
        fn new(name: &str) -> Self {
            let path = std::env::temp_dir().join(format!("ramdisk-{}-{name}", std::process::id()));
            fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn image(&self) -> PathBuf {
            self.0.join("disk.img")
        }
    }

    impl Drop for Scratch {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn sample() -> Volume {
        let volume = Volume::new(16 * MIB, &wide("Данные"), Meta::new(0, b"root")).unwrap();
        let create = |path: &str, is_dir| {
            volume
                .create(&wide(path), is_dir, Meta::new(0x20, b"acl"), 0)
                .unwrap()
        };
        create(r"\Папка", true);
        create(r"\Папка\пустая", true);
        create(r"\Папка\empty", false);
        let text = create(r"\Папка\text.txt", false);
        text.write(0, &b"hello ".repeat(20_000), WriteMode::At)
            .unwrap();
        let sparse = create(r"\sparse.bin", false);
        sparse.set_size(5 * MIB).unwrap();
        sparse
            .write(3 * MIB + 17, b"middle", WriteMode::At)
            .unwrap();
        volume
    }

    fn dump(volume: &Volume) -> Vec<(Vec<u16>, Meta, Vec<u8>)> {
        let mut result: Vec<_> = volume
            .tree()
            .iter()
            .map(|entry| {
                let mut bytes = vec![0; entry.node.info().size as usize];
                entry.node.with_data(|data| data.read(0, &mut bytes));
                let path = volume.path_of(&entry.node).unwrap();
                (path, entry.node.meta(), bytes)
            })
            .collect();
        result.sort_by(|a, b| a.0.cmp(&b.0));
        result
    }

    #[test]
    fn round_trip_preserves_everything() {
        let scratch = Scratch::new("round-trip");
        let original = sample();
        save(&original, &scratch.image()).unwrap();
        let restored = load(&scratch.image(), 16 * MIB, None).unwrap();
        assert!(dump(&original) == dump(&restored));
        assert_eq!(restored.label(), wide("Данные"));
        assert_eq!(restored.used(), original.used());
        assert_eq!(restored.stats(), original.stats());
        assert!(!temporary_path(&scratch.image()).exists());
    }

    #[test]
    fn label_can_be_overridden() {
        let scratch = Scratch::new("label");
        save(&sample(), &scratch.image()).unwrap();
        let restored = load(&scratch.image(), 16 * MIB, Some(&wide("NEW"))).unwrap();
        assert_eq!(restored.label(), wide("NEW"));
    }

    #[test]
    fn damage_never_goes_unnoticed() {
        let scratch = Scratch::new("damage");
        let original = sample();
        save(&original, &scratch.image()).unwrap();
        let healthy = fs::read(scratch.image()).unwrap();
        let expected = dump(&original);

        for position in (0..healthy.len()).step_by(11) {
            let mut damaged = healthy.clone();
            damaged[position] ^= 0x10;
            fs::write(scratch.image(), &damaged).unwrap();
            if let Ok(volume) = load(&scratch.image(), 16 * MIB, None) {
                assert!(dump(&volume) == expected, "байт {position}");
            }
        }
        for len in [0, 5, 8, healthy.len() / 2] {
            fs::write(scratch.image(), &healthy[..len]).unwrap();
            assert!(load(&scratch.image(), 16 * MIB, None).is_err(), "{len}");
        }
    }

    #[test]
    fn image_larger_than_disk_is_rejected() {
        let scratch = Scratch::new("limit");
        save(&sample(), &scratch.image()).unwrap();
        let result = load(&scratch.image(), MIB, None);
        assert!(matches!(result, Err(ImageError::Volume(FsError::DiskFull))));
    }
}
