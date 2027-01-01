//! Разбор и вывод размеров, интервалов и букв дисков.

use std::time::Duration;

/// Разбирает размер: 512M, 4G, 4GB, 4GiB. Единицы всегда двоичные.
pub fn parse_size(text: &str) -> Result<u64, String> {
    let (number, unit) = split_unit(text)?;
    let shift = match unit.to_ascii_uppercase().as_str() {
        "K" | "KB" | "KIB" => 10,
        "M" | "MB" | "MIB" => 20,
        "G" | "GB" | "GIB" => 30,
        "T" | "TB" | "TIB" => 40,
        _ => return Err("укажите размер с единицей, например 512M или 4G".into()),
    };
    number
        .checked_mul(1 << shift)
        .filter(|&bytes| bytes >= 1 << 20)
        .ok_or_else(|| "размер должен быть не меньше 1M и не больше 16 миллионов T".into())
}

/// Разбирает интервал: 30s, 5m, 1h.
pub fn parse_duration(text: &str) -> Result<Duration, String> {
    let (number, unit) = split_unit(text)?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3600,
        _ => return Err("укажите интервал с единицей: 30s, 5m или 1h".into()),
    };
    number
        .checked_mul(seconds)
        .filter(|&total| total > 0)
        .map(Duration::from_secs)
        .ok_or_else(|| "недопустимый интервал".into())
}

/// Разбирает букву диска: R, r: или R:\.
pub fn parse_drive(text: &str) -> Result<char, String> {
    let letter = text.trim_end_matches('\\').trim_end_matches(':');
    match letter.as_bytes() {
        [byte] if byte.is_ascii_alphabetic() => Ok(char::from(byte.to_ascii_uppercase())),
        _ => Err("укажите букву диска, например R:".into()),
    }
}

pub fn format_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["Б", "КиБ", "МиБ", "ГиБ", "ТиБ"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if value.fract() < 0.05 {
        format!("{value:.0} {}", UNITS[unit])
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

fn split_unit(text: &str) -> Result<(u64, &str), String> {
    let text = text.trim();
    let digits = text
        .find(|symbol: char| !symbol.is_ascii_digit())
        .unwrap_or(text.len());
    let number = text[..digits]
        .parse()
        .map_err(|_| "ожидалось целое число".to_string())?;
    Ok((number, text[digits..].trim()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sizes() {
        assert_eq!(parse_size("512M"), Ok(512 << 20));
        assert_eq!(parse_size("4 GiB"), Ok(4 << 30));
        assert_eq!(parse_size("2gb"), Ok(2 << 30));
        for bad in ["", "G", "4", "0G", "-1G", "1.5G", "100K", "99999999999T"] {
            assert!(parse_size(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s"), Ok(Duration::from_secs(90)));
        assert_eq!(parse_duration("5m"), Ok(Duration::from_secs(300)));
        for bad in ["5", "0s", "m", "5d"] {
            assert!(parse_duration(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn drives() {
        for good in ["r", "R:", r"r:\"] {
            assert_eq!(parse_drive(good), Ok('R'));
        }
        for bad in ["", ":", "RR:", "1:", "Я:"] {
            assert!(parse_drive(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn readable_sizes() {
        assert_eq!(format_size(0), "0 Б");
        assert_eq!(format_size(1536), "1.5 КиБ");
        assert_eq!(format_size(4 << 30), "4 ГиБ");
    }
}
