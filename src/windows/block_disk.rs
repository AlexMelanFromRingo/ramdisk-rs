//! Диск через iSCSI: данные хранит программа, а файловую систему NTFS ведёт
//! сама Windows. Сторонние драйверы не нужны.

use std::{
    fs::File, io, os::windows::process::CommandExt, process::Command, sync::Arc, thread,
    time::Duration,
};

use windows_sys::Win32::System::{
    Ioctl::{
        DISK_ATTRIBUTE_OFFLINE, FSCTL_DISMOUNT_VOLUME, FSCTL_LOCK_VOLUME,
        IOCTL_DISK_SET_DISK_ATTRIBUTES, IOCTL_STORAGE_GET_DEVICE_NUMBER, SET_DISK_ATTRIBUTES,
        STORAGE_DEVICE_NUMBER,
    },
    Threading::CREATE_NO_WINDOW,
};

use super::{
    initiator::Session,
    stop_event_name,
    system::{Event, control, open_device, system_directory},
};
use crate::{
    block::BlockStore,
    iscsi::{Access, Server},
    scsi::Device,
};

/// Меньше этого размера NTFS не создать.
pub const MIN_SIZE: u64 = 32 * 1024 * 1024;

const LOCK_ATTEMPTS: u32 = 10;
const LOCK_PAUSE: Duration = Duration::from_millis(100);

/// Готовит диск к работе. Сначала убеждается, что это именно наш диск:
/// форматирование чужого было бы катастрофой.
const PREPARE: &str = r"
$number = [uint32]$env:RAMDISK_NUMBER
$disk = Get-Disk -Number $number
if ($disk.BusType -ne 'iSCSI' -or $disk.Size -ne [uint64]$env:RAMDISK_SIZE -or
    ([string]$disk.SerialNumber).Trim() -ne $env:RAMDISK_SERIAL) {
    throw 'номер диска принадлежит другому устройству, подготовка остановлена'
}
if ($disk.IsOffline) { Set-Disk -Number $number -IsOffline $false }
if ($disk.IsReadOnly) { Set-Disk -Number $number -IsReadOnly $false }
if ($env:RAMDISK_FORMAT -eq '1') {
    $style = if ($disk.Size -gt 2TB) { 'GPT' } else { 'MBR' }
    Initialize-Disk -Number $number -PartitionStyle $style
    # Буква назначается после форматирования, иначе Проводник покажет окно
    # «Диск нужно отформатировать».
    New-Partition -DiskNumber $number -UseMaximumSize |
        Format-Volume -FileSystem NTFS -NewFileSystemLabel $env:RAMDISK_LABEL -Confirm:$false | Out-Null
}
$partition = Get-Partition -DiskNumber $number | Sort-Object Size -Descending | Select-Object -First 1
if (-not $partition) { throw 'в образе нет раздела' }
if ([string]$partition.DriveLetter -ne $env:RAMDISK_DRIVE) {
    $partition | Set-Partition -NewDriveLetter $env:RAMDISK_DRIVE
}
if ($env:RAMDISK_FORMAT -ne '1' -and $env:RAMDISK_LABEL) {
    Set-Volume -DriveLetter $env:RAMDISK_DRIVE -NewFileSystemLabel $env:RAMDISK_LABEL
}
";

/// Запускает клиент iSCSI и убирает диски, процессы которых завершились
/// аварийно. Без этого их буквы оставались бы заняты до перезагрузки.
pub fn prepare_initiator() -> io::Result<()> {
    powershell("Start-Service MSiSCSI", &[])?;
    // Другие ошибки означают, что процесс жив, но запущен с иными правами.
    let abandoned = |drive: &char| {
        Event::open(&stop_event_name(*drive))
            .is_err_and(|error| error.kind() == io::ErrorKind::NotFound)
    };
    for drive in ('A'..='Z').filter(abandoned) {
        for mut session in Session::find(&target_name(drive))? {
            if let Some(number) = session.disk_number() {
                let _ = set_offline(number, true);
            }
            session.logout()?;
        }
    }
    Ok(())
}

fn target_name(drive: char) -> String {
    format!("iqn.2027-01.local.ramdisk:{}", drive.to_ascii_lowercase())
}

pub struct BlockDisk {
    // Порядок важен: сеанс должен закрыться раньше сервера.
    session: Session,
    _server: Server,
    drive: char,
}

impl BlockDisk {
    /// Подключает диск. Новый диск форматируется в NTFS, загруженный из
    /// образа только получает букву и, если она задана, новую метку.
    pub fn attach(
        store: Arc<BlockStore>,
        drive: char,
        format: bool,
        label: Option<&str>,
    ) -> io::Result<Self> {
        let size = store.size();
        let serial = format!("RAMDISK-{drive}");
        let access = Access::new(target_name(drive))?;
        let server = Server::start(Device::new(store, serial.clone()), access)?;
        let session = Session::login(server.port(), server.access())?;
        let mut disk = Self {
            session,
            _server: server,
            drive,
        };

        let prepared = disk.session.wait_for_disk().and_then(|number| {
            powershell(
                PREPARE,
                &[
                    ("RAMDISK_NUMBER", &number.to_string()),
                    ("RAMDISK_SIZE", &size.to_string()),
                    ("RAMDISK_SERIAL", &serial),
                    ("RAMDISK_DRIVE", &drive.to_string()),
                    ("RAMDISK_FORMAT", if format { "1" } else { "0" }),
                    ("RAMDISK_LABEL", label.unwrap_or_default()),
                ],
            )
        });
        if let Err(error) = prepared {
            let _ = disk.detach();
            return Err(error);
        }
        Ok(disk)
    }

    /// Просит Windows дописать на диск всё, что лежит в кэше.
    pub fn flush(&self) -> io::Result<()> {
        match self.volume(self.session.wait_for_disk()?)? {
            Some(volume) => volume.sync_all(),
            None => Ok(()),
        }
    }

    /// Отключает диск. При ошибке он остаётся подключённым.
    pub fn detach(&mut self) -> io::Result<()> {
        if !self.session.is_open()? {
            return Ok(());
        }
        let number = self.session.wait_for_disk()?;
        if let Some(volume) = self.volume(number)? {
            volume.sync_all()?;
            // Если файлы ещё открыты, том отключается принудительно: данные
            // уже записаны строкой выше.
            for _ in 0..LOCK_ATTEMPTS {
                // SAFETY: команда не принимает и не возвращает данных.
                if unsafe { control::<(), ()>(&volume, FSCTL_LOCK_VOLUME, &()) }.is_ok() {
                    break;
                }
                thread::sleep(LOCK_PAUSE);
            }
            // SAFETY: команда не принимает и не возвращает данных.
            unsafe { control::<(), ()>(&volume, FSCTL_DISMOUNT_VOLUME, &()) }?;
        }
        set_offline(number, true)?;
        self.session.logout().inspect_err(|_| {
            let _ = set_offline(number, false);
        })
    }

    /// Открывает том. Возвращает None, если буквы нет или она уже
    /// принадлежит другому диску.
    fn volume(&self, number: u32) -> io::Result<Option<File>> {
        let volume = match open_device(&format!(r"\\.\{}:", self.drive)) {
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            result => result?,
        };
        // SAFETY: ответ на эту команду имеет тип STORAGE_DEVICE_NUMBER.
        let device: STORAGE_DEVICE_NUMBER =
            unsafe { control(&volume, IOCTL_STORAGE_GET_DEVICE_NUMBER, &()) }?;
        Ok((device.DeviceNumber == number).then_some(volume))
    }
}

/// Временно выключает диск, чтобы его никто не держал во время отключения.
fn set_offline(number: u32, offline: bool) -> io::Result<()> {
    let disk = open_device(&format!(r"\\.\PhysicalDrive{number}"))?;
    let request = SET_DISK_ATTRIBUTES {
        Version: size_of::<SET_DISK_ATTRIBUTES>() as u32,
        Persist: 0,
        Reserved1: [0; 3],
        Attributes: if offline { DISK_ATTRIBUTE_OFFLINE } else { 0 },
        AttributesMask: DISK_ATTRIBUTE_OFFLINE,
        Reserved2: [0; 4],
    };
    // SAFETY: команда принимает SET_DISK_ATTRIBUTES и ничего не возвращает.
    unsafe { control::<_, ()>(&disk, IOCTL_DISK_SET_DISK_ATTRIBUTES, &request) }
}

/// Выполняет сценарий. Значения передаются через переменные окружения,
/// поэтому метка с кавычками не превратится в код.
fn powershell(script: &str, variables: &[(&str, &str)]) -> io::Result<()> {
    let script = format!(
        "$ErrorActionPreference = 'Stop'; $ProgressPreference = 'SilentlyContinue'\n\
         [Console]::OutputEncoding = [Text.UTF8Encoding]::new($false)\n\
         try {{ {script} }} catch {{ [Console]::Error.WriteLine($_.Exception.Message); exit 1 }}"
    );
    let output = Command::new(system_directory()?.join(r"WindowsPowerShell\v1.0\powershell.exe"))
        .args(["-NoProfile", "-NonInteractive", "-Command", &script])
        .envs(variables.iter().copied())
        // Иначе из PowerShell 7 унаследуются несовместимые модули.
        .env_remove("PSModulePath")
        .creation_flags(CREATE_NO_WINDOW)
        .output()?;
    if output.status.success() {
        return Ok(());
    }
    let reason = String::from_utf8_lossy(&output.stderr);
    Err(io::Error::other(reason.trim().to_string()))
}
