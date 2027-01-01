//! Ошибки файловой системы, не привязанные к платформе.

use std::fmt;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FsError {
    /// Последний компонент пути не существует.
    NotFound,
    /// Не существует один из промежуточных каталогов.
    PathNotFound,
    NotADirectory,
    IsADirectory,
    AlreadyExists,
    NotEmpty,
    /// Исчерпан заданный размер диска.
    DiskFull,
    /// Система не смогла выделить память.
    OutOfMemory,
    InvalidName,
    InvalidParameter,
    AccessDenied,
    EndOfFile,
}

pub type Result<T> = std::result::Result<T, FsError>;

impl fmt::Display for FsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::NotFound => "файл не найден",
            Self::PathNotFound => "путь не найден",
            Self::NotADirectory => "компонент пути не является каталогом",
            Self::IsADirectory => "это каталог",
            Self::AlreadyExists => "имя уже занято",
            Self::NotEmpty => "каталог не пуст",
            Self::DiskFull => "на диске нет места",
            Self::OutOfMemory => "системе не хватает памяти",
            Self::InvalidName => "недопустимое имя",
            Self::InvalidParameter => "недопустимый параметр",
            Self::AccessDenied => "доступ запрещён",
            Self::EndOfFile => "конец файла",
        })
    }
}

impl std::error::Error for FsError {}
