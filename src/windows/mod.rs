//! Связь с Windows: два способа подключить диск, события остановки, права.

mod block_disk;
mod file_disk;
mod filesystem;
mod initiator;
mod system;

pub use block_disk::{BlockDisk, MIN_SIZE as MIN_BLOCK_DISK, prepare_initiator};
pub use file_disk::{FileDisk, FileDiskOptions};
pub use system::{
    Event, free_drive, is_drive_free, is_elevated, load_winfsp, security_descriptor,
    stop_on_console_events, total_memory,
};

/// Полный доступ для системы, администраторов и вошедших пользователей,
/// с наследованием на все вложенные файлы.
pub const ROOT_ACCESS: &str = "O:BAG:BAD:P(A;OICI;FA;;;SY)(A;OICI;FA;;;BA)(A;OICI;FA;;;AU)";

/// Имя события, по которому процесс с диском завершает работу.
pub fn stop_event_name(drive: char) -> String {
    format!(r"Global\ramdisk-rs-stop-{drive}")
}

/// Имя события, которое сообщает, что отключить диск не удалось.
pub fn failure_event_name(drive: char) -> String {
    format!(r"Global\ramdisk-rs-failed-{drive}")
}
