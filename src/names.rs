//! Имена и пути в UTF-16, как их видит Windows.

use crate::error::{FsError, Result};

/// Максимальная длина компонента пути.
pub const MAX_NAME: usize = 255;

const SEPARATOR: u16 = b'\\' as u16;

/// Приводит единицу UTF-16 к верхнему регистру.
///
/// Как и NTFS, работает посимвольно и не меняет длину строки, поэтому
/// «ß» не превращается в «SS», а турецкая «ı» не совпадает с «I».
fn fold_unit(unit: u16) -> u16 {
    if unit < 0x80 {
        return match unit {
            0x61..=0x7A => unit - 0x20,
            _ => unit,
        };
    }
    let Some(symbol) = char::from_u32(u32::from(unit)) else {
        return unit;
    };
    let mut upper = symbol.to_uppercase();
    match (upper.next().map(u32::from), upper.next()) {
        (Some(code @ 0x80..=0xFFFF), None) => code as u16,
        _ => unit,
    }
}

/// Ключ для сравнения имён без учёта регистра.
pub fn fold(name: &[u16]) -> Vec<u16> {
    name.iter().copied().map(fold_unit).collect()
}

pub fn components(path: &[u16]) -> Vec<&[u16]> {
    path.split(|&unit| unit == SEPARATOR)
        .filter(|part| !part.is_empty())
        .collect()
}

/// Делит путь на каталоги и последнее имя. Для корня возвращает None.
pub fn split(path: &[u16]) -> Option<(Vec<&[u16]>, &[u16])> {
    let mut parts = components(path);
    let name = parts.pop()?;
    Some((parts, name))
}

pub fn validate(name: &[u16]) -> Result<()> {
    let forbidden = |&unit: &u16| {
        unit < 0x20 || u8::try_from(unit).is_ok_and(|byte| b"\\/:*?\"<>|".contains(&byte))
    };
    let dots = name.len() <= 2 && name.iter().all(|&unit| unit == u16::from(b'.'));
    if name.is_empty() || name.len() > MAX_NAME || dots || name.iter().any(forbidden) {
        return Err(FsError::InvalidName);
    }
    Ok(())
}

/// Собирает полный путь из компонентов.
pub fn join<'a>(parts: impl IntoIterator<Item = &'a [u16]>) -> Vec<u16> {
    let mut path = Vec::new();
    for part in parts {
        path.push(SEPARATOR);
        path.extend_from_slice(part);
    }
    if path.is_empty() {
        path.push(SEPARATOR);
    }
    path
}

pub fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn folding_ignores_case() {
        assert_eq!(fold(&wide("Отчёт.TXT")), fold(&wide("оТЧЁТ.txt")));
        assert_ne!(fold(&wide("ı")), fold(&wide("I")));
        assert_eq!(fold(&wide("ß")), wide("ß"));
    }

    #[test]
    fn surrogates_are_preserved() {
        assert_eq!(fold(&wide("🦀")), wide("🦀"));
        assert_eq!(fold(&[0xD800]), [0xD800]);
    }

    #[test]
    fn splits_paths() {
        assert!(split(&wide(r"\")).is_none());
        let path = wide(r"\a\b\c.txt");
        let (dirs, name) = split(&path).unwrap();
        assert_eq!(dirs, [wide("a"), wide("b")]);
        assert_eq!(name, wide("c.txt"));
        assert_eq!(join(components(&path)), path);
        assert_eq!(join([]), wide(r"\"));
    }

    #[test]
    fn rejects_bad_names() {
        for bad in ["", ".", "..", "a:b", "a*b", "a\u{1}b", "a/b"] {
            assert_eq!(validate(&wide(bad)), Err(FsError::InvalidName), "{bad:?}");
        }
        for good in ["a", "...", ".gitignore", "файл 1.txt"] {
            assert_eq!(validate(&wide(good)), Ok(()), "{good:?}");
        }
        assert_eq!(validate(&[0x61; 256]), Err(FsError::InvalidName));
    }
}
