//! Общая оболочка файлов образов: сигнатура, сжатие и контрольная сумма.

use std::{
    fmt,
    fs::{self, File},
    io::{self, BufReader, BufWriter, ErrorKind, Read, Write},
    path::{Path, PathBuf},
};

use crc32fast::Hasher;
use lz4_flex::frame::{FrameDecoder, FrameEncoder};

use crate::{error::FsError, units::format_size};

pub type Magic = [u8; 8];

/// Образ дерева файлов (вариант WinFsp).
pub const FILES: Magic = *b"RAMDSK01";
/// Образ блочного диска (вариант iSCSI).
pub const BLOCKS: Magic = *b"RAMBLK01";

#[derive(Debug)]
pub enum ImageError {
    Io(io::Error),
    Corrupt(&'static str),
    /// Образ создан другим вариантом диска.
    WrongKind,
    /// Блочный образ другого размера; внутри его настоящий размер.
    WrongSize(u64),
    Volume(FsError),
}

impl fmt::Display for ImageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(error) => write!(f, "ошибка чтения образа: {error}"),
            Self::Corrupt(reason) => write!(f, "образ повреждён: {reason}"),
            Self::WrongKind => f.write_str(
                "образ создан другим вариантом диска, укажите --backend winfsp или --backend iscsi",
            ),
            Self::WrongSize(size) => {
                write!(f, "образ создан для диска размером {}", format_size(*size))
            }
            Self::Volume(FsError::DiskFull) => f.write_str("образ не помещается в заданный размер"),
            Self::Volume(error) => write!(f, "не удалось восстановить образ: {error}"),
        }
    }
}

impl std::error::Error for ImageError {}

impl From<io::Error> for ImageError {
    fn from(error: io::Error) -> Self {
        match error.kind() {
            ErrorKind::UnexpectedEof => Self::Corrupt("файл обрезан"),
            ErrorKind::InvalidData => Self::Corrupt("не распаковываются данные"),
            _ => Self::Io(error),
        }
    }
}

impl From<FsError> for ImageError {
    fn from(error: FsError) -> Self {
        match error {
            FsError::DiskFull | FsError::OutOfMemory => Self::Volume(error),
            _ => Self::Corrupt("недопустимая структура"),
        }
    }
}

/// Поток, который попутно считает контрольную сумму.
struct Checksummed<T> {
    inner: T,
    hasher: Hasher,
}

impl<T> Checksummed<T> {
    fn new(inner: T) -> Self {
        Self {
            inner,
            hasher: Hasher::new(),
        }
    }
}

impl<T: Write> Write for Checksummed<T> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let written = self.inner.write(buf)?;
        self.hasher.update(&buf[..written]);
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

impl<T: Read> Read for Checksummed<T> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let read = self.inner.read(buf)?;
        self.hasher.update(&buf[..read]);
        Ok(read)
    }
}

/// Записывает образ. Прежний файл заменяется, только когда новый полностью
/// записан на диск, поэтому сбой в процессе его не испортит.
pub fn save(
    path: &Path,
    magic: Magic,
    body: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let temporary = temporary_path(path);
    let result = write(&temporary, magic, body).and_then(|()| fs::rename(&temporary, path));
    if result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    result
}

/// Читает образ и проверяет его целостность.
pub fn load<T>(
    path: &Path,
    magic: Magic,
    body: impl FnOnce(&mut dyn Read) -> Result<T, ImageError>,
) -> Result<T, ImageError> {
    let mut input = BufReader::new(File::open(path)?);
    if check_kind(array(&mut input)?)? != magic {
        return Err(ImageError::WrongKind);
    }
    let mut reader = Checksummed::new(FrameDecoder::new(input));
    let result = body(&mut reader)?;

    let Checksummed { mut inner, hasher } = reader;
    if u32::from_le_bytes(array(&mut inner)?) != hasher.finalize() {
        return Err(ImageError::Corrupt("не совпала контрольная сумма"));
    }
    Ok(result)
}

/// Определяет вид образа по сигнатуре.
pub fn kind(path: &Path) -> Result<Magic, ImageError> {
    check_kind(array(&mut File::open(path)?)?)
}

fn check_kind(magic: Magic) -> Result<Magic, ImageError> {
    if magic == FILES || magic == BLOCKS {
        Ok(magic)
    } else {
        Err(ImageError::Corrupt("это не образ ramdisk"))
    }
}

pub(crate) fn temporary_path(path: &Path) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(".tmp");
    name.into()
}

fn write(
    path: &Path,
    magic: Magic,
    body: impl FnOnce(&mut dyn Write) -> io::Result<()>,
) -> io::Result<()> {
    let mut output = BufWriter::new(File::create(path)?);
    output.write_all(&magic)?;

    let mut writer = Checksummed::new(FrameEncoder::new(output));
    body(&mut writer)?;

    let Checksummed { mut inner, hasher } = writer;
    inner.write_all(&hasher.finalize().to_le_bytes())?;
    let output = inner.finish().map_err(io::Error::other)?;
    let file = output.into_inner().map_err(|error| error.into_error())?;
    file.sync_all()
}

/// Читает массив фиксированной длины.
pub(crate) fn array<const N: usize>(input: &mut dyn Read) -> io::Result<[u8; N]> {
    let mut bytes = [0; N];
    input.read_exact(&mut bytes)?;
    Ok(bytes)
}
