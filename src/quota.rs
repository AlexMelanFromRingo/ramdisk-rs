//! Учёт занятого места.

use std::sync::atomic::{AtomicU64, Ordering};

use crate::error::{FsError, Result};

/// Общий счётчик места на диске.
///
/// Место резервируется при увеличении файла, а не при записи данных, поэтому
/// ошибка «нет места» приходит сразу, а не при отложенной записи страниц.
pub struct Quota {
    limit: u64,
    used: AtomicU64,
}

impl Quota {
    pub fn new(limit: u64) -> Self {
        Self {
            limit,
            used: AtomicU64::new(0),
        }
    }

    pub fn limit(&self) -> u64 {
        self.limit
    }

    pub fn used(&self) -> u64 {
        self.used.load(Ordering::Relaxed)
    }

    pub fn reserve(&self, bytes: u64) -> Result<()> {
        let mut used = self.used();
        loop {
            let total = used
                .checked_add(bytes)
                .filter(|&total| total <= self.limit)
                .ok_or(FsError::DiskFull)?;
            match self
                .used
                .compare_exchange_weak(used, total, Ordering::Relaxed, Ordering::Relaxed)
            {
                Ok(_) => return Ok(()),
                Err(current) => used = current,
            }
        }
    }

    pub fn release(&self, bytes: u64) {
        let before = self.used.fetch_sub(bytes, Ordering::Relaxed);
        debug_assert!(before >= bytes, "освобождено больше, чем занято");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn respects_limit() {
        let quota = Quota::new(100);
        assert_eq!(quota.reserve(60), Ok(()));
        assert_eq!(quota.reserve(41), Err(FsError::DiskFull));
        assert_eq!(quota.reserve(40), Ok(()));
        quota.release(100);
        assert_eq!(quota.used(), 0);
    }

    #[test]
    fn overflow_is_disk_full() {
        let quota = Quota::new(u64::MAX);
        assert_eq!(quota.reserve(10), Ok(()));
        assert_eq!(quota.reserve(u64::MAX), Err(FsError::DiskFull));
    }
}
