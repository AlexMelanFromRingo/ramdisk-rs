//! RAM-диск для Windows.
//!
//! Ядро (все модули, кроме windows) не зависит от платформы и тестируется на
//! любой ОС. Диск подключается одним из двух способов:
//!
//! - WinFsp: программа сама хранит дерево файлов (volume, data, snapshot);
//! - iSCSI: программа отдаёт блочный диск, а файловую систему ведёт Windows
//!   (block, scsi, iscsi, block_image).

pub mod block;
pub mod block_image;
pub mod data;
pub mod error;
pub mod image;
pub mod iscsi;
pub mod names;
pub mod quota;
pub mod scsi;
pub mod snapshot;
pub mod units;
pub mod volume;

#[cfg(windows)]
pub mod windows;
