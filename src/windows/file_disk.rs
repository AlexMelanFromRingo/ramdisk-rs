//! Диск через WinFsp: файлы и папки хранит сама программа.

use std::{error::Error, io, sync::Arc};

use winfsp::host::{DebugMode, FileSystemHost, FileSystemParams, VolumeParams};

use super::{filesystem::RamFs, system::flush_volume};
use crate::volume::{Volume, filetime_now};

/// Сколько миллисекунд ядро помнит атрибуты, если кэш данных выключен.
const ATTRIBUTES_ONLY: u32 = 1000;
/// Атрибуты без срока годности. WinFsp понимает это как разрешение
/// кэшировать и содержимое файлов.
const ATTRIBUTES_AND_DATA: u32 = u32::MAX;

#[derive(Clone)]
pub struct FileDiskOptions {
    pub drive: char,
    /// Имя файловой системы, которое видят программы.
    pub filesystem_name: String,
    /// Число потоков обработки; 0 означает выбор WinFsp.
    pub threads: u32,
    /// Держать содержимое файлов в кэше ядра. Быстрее, но занимает память
    /// второй раз; Windows освобождает её, когда она нужна программам.
    pub cache: bool,
}

pub struct FileDisk {
    host: FileSystemHost<RamFs>,
    drive: char,
}

impl FileDisk {
    /// Перед вызовом нужна успешная загрузка WinFsp через load_winfsp.
    pub fn attach(volume: Arc<Volume>, options: &FileDiskOptions) -> Result<Self, Box<dyn Error>> {
        let now = filetime_now();
        let mut params = VolumeParams::new();
        params
            .sector_size(512)
            .sectors_per_allocation_unit(8)
            .max_component_length(255)
            .volume_creation_time(now)
            .volume_serial_number((now ^ (now >> 32)) as u32)
            .file_info_timeout(if options.cache {
                ATTRIBUTES_AND_DATA
            } else {
                ATTRIBUTES_ONLY
            })
            // Иначе свободное место кэшировалось бы так же бессрочно.
            .volume_info_timeout(ATTRIBUTES_ONLY)
            .case_sensitive_search(false)
            .case_preserved_names(true)
            .unicode_on_disk(true)
            .persistent_acls(true)
            .post_cleanup_when_modified_only(true)
            // Запрет на удаление есть только у каталогов, о них ядро спросит.
            .post_disposition_only_when_necessary(true)
            .pass_query_directory_filename(true)
            .filesystem_name(&options.filesystem_name);

        let mut host: FileSystemHost<RamFs> = FileSystemHost::new_with_options(
            FileSystemParams {
                use_dir_info_by_name: true,
                volume_params: params,
                debug_mode: DebugMode::none(),
            },
            RamFs::new(volume),
        )?;
        host.mount(format!("{}:", options.drive))?;
        host.start_with_threads(options.threads)?;
        Ok(Self {
            host,
            drive: options.drive,
        })
    }

    /// Просит Windows передать программе всё, что лежит в кэше.
    pub fn flush(&self) -> io::Result<()> {
        flush_volume(self.drive)
    }

    /// Отключает диск. При ошибке он остаётся подключённым.
    pub fn detach(&mut self) -> io::Result<()> {
        self.flush()?;
        self.host.stop();
        self.host.unmount();
        Ok(())
    }
}
