use std::{
    error::Error,
    path::{Path, PathBuf},
    process::ExitCode,
};

use clap::{Parser, Subcommand};
use ramdisk::{block_image, image, snapshot, units::format_size};

#[cfg(windows)]
mod mount;

/// Указание авторства обязательно по условиям лицензии WinFsp.
const NOTICE: &str = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos\n\
                      https://github.com/winfsp/winfsp";

/// Открытый RAM-диск для Windows.
#[derive(Parser)]
#[command(version, after_help = NOTICE)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Подключить диск и держать его до Ctrl+C или команды unmount
    #[cfg(windows)]
    Mount(mount::MountArgs),
    /// Отключить диск и дождаться сохранения образа
    #[cfg(windows)]
    Unmount {
        /// Буква диска, например R:
        #[arg(value_parser = ramdisk::units::parse_drive)]
        drive: char,
    },
    /// Проверить целостность образа и показать его содержимое в цифрах
    Inspect {
        /// Путь к файлу образа
        image: PathBuf,
    },
}

fn main() -> ExitCode {
    let result = match Cli::parse().command {
        #[cfg(windows)]
        Command::Mount(args) => mount::run(&args),
        #[cfg(windows)]
        Command::Unmount { drive } => mount::unmount(drive),
        Command::Inspect { image } => inspect(&image),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("Ошибка: {error}");
            ExitCode::FAILURE
        }
    }
}

fn inspect(path: &Path) -> Result<(), Box<dyn Error>> {
    if image::kind(path)? == image::BLOCKS {
        let summary = block_image::inspect(path)?;
        println!("Образ цел, вариант iscsi");
        println!("  Размер диска:  {}", format_size(summary.size));
        println!("  Нужно памяти:  {}", format_size(summary.resident));
        return Ok(());
    }
    let volume = snapshot::load(path, u64::MAX, None)?;
    let stats = volume.stats();
    println!("Образ цел, вариант winfsp");
    println!(
        "  Метка:         {}",
        String::from_utf16_lossy(&volume.label())
    );
    println!("  Файлов:        {}", stats.files);
    println!("  Папок:         {}", stats.directories);
    println!("  Размер файлов: {}", format_size(stats.logical));
    println!("  Нужно места:   {}", format_size(volume.used()));
    println!("  Нужно памяти:  {}", format_size(stats.resident));
    Ok(())
}
