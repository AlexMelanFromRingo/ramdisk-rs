//! Команды mount и unmount.

use std::{
    error::Error,
    io::{self, ErrorKind},
    path::{Component, Path, PathBuf, Prefix, absolute},
    sync::Arc,
    time::{Duration, Instant},
};

use ramdisk::{
    block::BlockStore,
    block_image,
    names::wide,
    snapshot,
    units::{format_size, parse_drive, parse_duration, parse_size},
    volume::{MAX_LABEL, Meta, Volume},
    windows::{self, BlockDisk, Event, FileDisk, FileDiskOptions},
};

const DEFAULT_LABEL: &str = "RAMDISK";
const UNMOUNT_TIMEOUT: Duration = Duration::from_secs(600);
const POLL: Duration = Duration::from_millis(100);

type Outcome<T = ()> = Result<T, Box<dyn Error>>;

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
enum Backend {
    /// Быстрее на больших файлах; нужен драйвер WinFsp, права администратора не нужны
    Winfsp,
    /// Настоящий NTFS, быстрее на мелких файлах; драйвер не нужен, нужны права администратора
    Iscsi,
}

#[derive(clap::Args)]
pub struct MountArgs {
    /// Размер диска: 512M, 4G, 1T
    #[arg(short, long, value_parser = parse_size)]
    size: u64,

    /// Буква диска; по умолчанию первая свободная с конца алфавита
    #[arg(short, long, value_parser = parse_drive)]
    drive: Option<char>,

    /// Способ подключения
    #[arg(short, long, value_enum, default_value = "winfsp")]
    backend: Backend,

    /// Метка тома, до 32 символов
    #[arg(short, long, value_parser = parse_label)]
    label: Option<String>,

    /// Файл образа: загрузить при старте и сохранить при отключении
    #[arg(short, long)]
    image: Option<PathBuf>,

    /// Дополнительно сохранять образ с таким интервалом: 30s, 5m, 1h
    #[arg(long, value_parser = parse_duration, requires = "image")]
    save_every: Option<Duration>,

    /// Имя файловой системы (только winfsp); NTFS помогает программам, которые его требуют
    #[arg(long)]
    fs_name: Option<String>,

    /// Число потоков обработки (только winfsp); по умолчанию выбирается само
    #[arg(long)]
    threads: Option<u32>,

    /// Не держать содержимое файлов в кэше Windows (только winfsp): меньше памяти, но медленнее
    #[arg(long)]
    no_cache: bool,
}

/// Диск, который можно подключать, сохранять и отключать.
trait Disk {
    fn attach(&mut self) -> Outcome;
    fn save(&self, image: &Path) -> io::Result<()>;
    /// При ошибке диск остаётся подключённым.
    fn detach(&mut self) -> Outcome;
}

struct Files {
    volume: Arc<Volume>,
    options: FileDiskOptions,
    attached: Option<FileDisk>,
}

impl Disk for Files {
    fn attach(&mut self) -> Outcome {
        self.attached = Some(FileDisk::attach(self.volume.clone(), &self.options)?);
        Ok(())
    }

    fn save(&self, image: &Path) -> io::Result<()> {
        self.attached.as_ref().map_or(Ok(()), FileDisk::flush)?;
        snapshot::save(&self.volume, image)
    }

    fn detach(&mut self) -> Outcome {
        if let Some(disk) = &mut self.attached {
            disk.detach()?;
        }
        self.attached = None;
        Ok(())
    }
}

struct Blocks {
    store: Arc<BlockStore>,
    drive: char,
    label: Option<String>,
    /// Диск пустой, его нужно отформатировать.
    blank: bool,
    attached: Option<BlockDisk>,
}

impl Disk for Blocks {
    fn attach(&mut self) -> Outcome {
        let (store, label) = (self.store.clone(), self.label.as_deref());
        self.attached = Some(BlockDisk::attach(store, self.drive, self.blank, label)?);
        self.blank = false;
        self.label = None;
        Ok(())
    }

    fn save(&self, image: &Path) -> io::Result<()> {
        self.attached.as_ref().map_or(Ok(()), BlockDisk::flush)?;
        block_image::save(&self.store, image)
    }

    fn detach(&mut self) -> Outcome {
        if let Some(disk) = &mut self.attached {
            disk.detach()?;
        }
        self.attached = None;
        Ok(())
    }
}

pub fn run(args: &MountArgs) -> Outcome {
    check_backend(args)?;
    let drive = match args.drive {
        Some(drive) if !windows::is_drive_free(drive) => {
            return Err(format!("буква {drive}: уже занята").into());
        }
        Some(drive) => drive,
        None => windows::free_drive().ok_or("нет свободных букв дисков")?,
    };
    let image = args.image.as_deref().map(absolute).transpose()?;
    if image.as_deref().and_then(drive_of) == Some(drive) {
        return Err("образ нельзя хранить на самом RAM-диске".into());
    }
    if let Some(total) = windows::total_memory()
        && args.size > total
    {
        eprintln!(
            "Внимание: диск {} больше оперативной памяти ({}). При заполнении Windows \
             начнёт использовать файл подкачки.",
            format_size(args.size),
            format_size(total)
        );
    }

    let stop = Event::create(&windows::stop_event_name(drive))
        .and_then(windows::stop_on_console_events)
        .map_err(|error| format!("не удалось подготовить остановку диска: {error}"))?;
    let (failure, _) = Event::create_or_open(&windows::failure_event_name(drive))?;

    let mut disk = open_disk(args, drive, image.as_deref())?;
    disk.attach()
        .map_err(|error| format!("не удалось подключить диск {drive}: {error}"))?;
    println!("Диск {drive}: подключён, размер {}", format_size(args.size));
    println!("Отключить: Ctrl+C или ramdisk unmount {drive}:");

    loop {
        while !stop.wait(args.save_every) {
            if let Some(image) = &image
                && let Err(error) = disk.save(image)
            {
                eprintln!("Автосохранение не удалось: {error}");
            }
        }
        match finish(disk.as_mut(), image.as_deref()) {
            Ok(()) => {
                println!("Диск {drive}: отключён");
                return Ok(());
            }
            // Выход означал бы потерю данных, поэтому работа продолжается.
            Err(error) => {
                eprintln!("{error}\nДанные целы. Устраните причину и повторите отключение.");
                failure.set()?;
            }
        }
    }
}

/// Отключает диск и сохраняет образ. Если что-то не удалось, диск остаётся
/// подключённым или подключается снова.
fn finish(disk: &mut dyn Disk, image: Option<&Path>) -> Outcome {
    if let Err(error) = disk.detach() {
        // Процесс могут вот-вот завершить, поэтому образ сохраняется и так.
        if let Some(image) = image {
            disk.save(image)?;
        }
        return Err(format!("Диск не отключился: {error}").into());
    }
    let Some(image) = image else {
        return Ok(());
    };
    println!("Сохраняю образ {}", image.display());
    if let Err(error) = disk.save(image) {
        let attached = match disk.attach() {
            Ok(()) => String::new(),
            Err(error) => format!("\nДиск не подключился обратно: {error}"),
        };
        return Err(format!("Образ не сохранён: {error}{attached}").into());
    }
    Ok(())
}

pub fn unmount(drive: char) -> Outcome {
    let name = windows::stop_event_name(drive);
    let explain = |error: io::Error| match error.kind() {
        ErrorKind::NotFound => format!("диск {drive}: не подключён через ramdisk"),
        ErrorKind::PermissionDenied => {
            format!("диск {drive}: подключён с другими правами, запустите команду с ними же")
        }
        _ => format!("не удалось отключить диск {drive}: {error}"),
    };
    let stop = Event::open(&name).map_err(explain)?;
    let failure = Event::open(&windows::failure_event_name(drive)).map_err(explain)?;
    // Сигнал мог остаться от прошлой попытки.
    failure.wait(Some(Duration::ZERO));
    stop.set().map_err(explain)?;
    drop(stop);

    // Событие исчезает вместе с процессом, то есть после сохранения образа.
    let started = Instant::now();
    while Event::open(&name).is_ok() {
        if failure.wait(Some(POLL)) || started.elapsed() > UNMOUNT_TIMEOUT {
            return Err(
                format!("диск {drive}: не отключён, причина указана в окне ramdisk").into(),
            );
        }
    }
    println!("Диск {drive}: отключён");
    Ok(())
}

/// Проверяет, что выбранный способ доступен и параметры к нему подходят.
fn check_backend(args: &MountArgs) -> Outcome {
    match args.backend {
        Backend::Winfsp => windows::load_winfsp().map_err(|error| {
            format!(
                "не удалось загрузить WinFsp: {error}\n\
                 Установка: winget install WinFsp.WinFsp\n\
                 Без драйвера: --backend iscsi (нужны права администратора)"
            )
        })?,
        Backend::Iscsi => {
            if args.fs_name.is_some() || args.threads.is_some() || args.no_cache {
                return Err("--fs-name, --threads и --no-cache работают только с winfsp".into());
            }
            if args.size < windows::MIN_BLOCK_DISK {
                let min = format_size(windows::MIN_BLOCK_DISK);
                return Err(format!("для iscsi размер должен быть не меньше {min}").into());
            }
            if !windows::is_elevated() {
                return Err(
                    "для --backend iscsi запустите терминал от имени администратора".into(),
                );
            }
            windows::prepare_initiator()
                .map_err(|error| format!("не удалось запустить клиент iSCSI: {error}"))?;
        }
    }
    Ok(())
}

fn open_disk(args: &MountArgs, drive: char, image: Option<&Path>) -> Outcome<Box<dyn Disk>> {
    let image = match image {
        Some(image) if image.try_exists()? => {
            println!("Загружаю образ {}", image.display());
            Some(image)
        }
        _ => None,
    };
    if args.backend == Backend::Iscsi {
        let (store, label) = match image {
            Some(image) => (block_image::load(image, args.size)?, args.label.clone()),
            None => {
                let label = args.label.as_deref().unwrap_or(DEFAULT_LABEL);
                (BlockStore::new(args.size)?, Some(label.to_string()))
            }
        };
        return Ok(Box::new(Blocks {
            store: Arc::new(store),
            drive,
            label,
            blank: image.is_none(),
            attached: None,
        }));
    }

    let label = args.label.as_deref().map(wide);
    let volume = match image {
        Some(image) => snapshot::load(image, args.size, label.as_deref())?,
        None => {
            let access = windows::security_descriptor(windows::ROOT_ACCESS)?;
            let label = label.unwrap_or_else(|| wide(DEFAULT_LABEL));
            Volume::new(args.size, &label, Meta::new(0, &access))?
        }
    };
    Ok(Box::new(Files {
        volume: Arc::new(volume),
        options: FileDiskOptions {
            drive,
            filesystem_name: args.fs_name.clone().unwrap_or_else(|| "RAMDISK".into()),
            threads: args.threads.unwrap_or(0),
            cache: !args.no_cache,
        },
        attached: None,
    }))
}

fn parse_label(text: &str) -> Result<String, String> {
    if wide(text).len() > MAX_LABEL {
        return Err(format!("метка длиннее {MAX_LABEL} символов"));
    }
    Ok(text.to_string())
}

/// Буква диска, на котором лежит файл.
fn drive_of(path: &Path) -> Option<char> {
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    match prefix.kind() {
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            Some(char::from(letter.to_ascii_uppercase()))
        }
        _ => None,
    }
}
