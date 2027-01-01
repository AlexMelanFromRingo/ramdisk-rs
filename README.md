<p align="center">
  <img src="assets/banner.svg" alt="ramdisk: открытый RAM-диск для Windows" width="100%">
</p>

<p align="center">
  <a href="https://github.com/AlexMelanFromRingo/ramdisk-rs/actions/workflows/ci.yml"><img src="https://github.com/AlexMelanFromRingo/ramdisk-rs/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4" alt="Windows 10 и 11">
  <img src="https://img.shields.io/badge/Rust-1.88%2B-CE422B" alt="Rust 1.88+">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-3DA639" alt="MIT"></a>
</p>

<p align="center"><b>Русский</b> · <a href="README.en.md">English</a></p>

Диск в оперативной памяти для Windows. Без платных версий и искусственных лимитов: весь код открыт, а размер ограничен только вашей памятью.

```powershell
ramdisk mount --size 4G --drive R:
```

## Возможности

- **Память расходуется по факту.** Диск на 16 ГиБ с одним файлом на 10 МиБ занимает около 10 МиБ. Удалили файл, и память вернулась системе.
- **Содержимое можно сохранить.** Диск записывается в сжатый образ при отключении и, если нужно, по расписанию.
- **Образ защищён от сбоев.** Новый файл заменяет старый только после полной записи, а повреждения находит контрольная сумма.
- **Права доступа как в NTFS.** Списки доступа хранятся и проверяются Windows, в том числе после перезапуска.
- **Параллельная работа.** У каждого файла своя блокировка, поэтому разные файлы читаются и пишутся одновременно.
- **Нехватка памяти не роняет диск.** Программа получает обычную ошибку записи, остальные файлы не страдают.

## Установка

1. Установите [WinFsp](https://winfsp.dev/rel/), открытый драйвер для файловых систем:
   ```powershell
   winget install WinFsp.WinFsp
   ```
2. Скачайте `ramdisk.exe` со страницы [Releases](https://github.com/AlexMelanFromRingo/ramdisk-rs/releases) или [соберите сами](#сборка).

<details>
<summary><b>Зачем нужен WinFsp</b></summary>
<br>

Windows показывает диски только через код в ядре. Собственный драйвер должен быть подписан через Microsoft, иначе пришлось бы отключать Secure Boot. WinFsp уже подписан, его исходники открыты, и он лишь передаёт запросы нашей программе. Данные, квоты, права и образы обрабатывает код из этого репозитория.
</details>

## Использование

```powershell
# Временный диск: исчезнет после отключения
ramdisk mount --size 2G

# Диск, который помнит содержимое и сохраняется каждые 10 минут
ramdisk mount --size 8G --drive R: --image D:\disks\work.img --save-every 10m

# Отключить и дождаться сохранения образа (или Ctrl+C в окне диска)
ramdisk unmount R:

# Проверить образ, не подключая его
ramdisk inspect D:\disks\work.img
```

| Параметр `mount` | Что делает |
|---|---|
| `-s`, `--size` | Размер диска: `512M`, `4G`, `1T`. Обязательный |
| `-d`, `--drive` | Буква диска. По умолчанию первая свободная, начиная с `Z:` |
| `-l`, `--label` | Метка тома, до 32 символов |
| `-i`, `--image` | Файл образа: загружается при старте, сохраняется при отключении |
| `--save-every` | Сохранять образ с интервалом: `30s`, `5m`, `1h` |
| `--fs-name` | Имя файловой системы. `NTFS` помогает программам, которые его требуют |
| `--threads` | Число потоков обработки. `0` означает автоматический выбор |

## Как это устроено

```mermaid
flowchart LR
    A[Программы] --> B[Ядро Windows]
    B --> C[Драйвер WinFsp]
    C --> D[Слой Windows]
    subgraph ramdisk
        D --> E[Дерево файлов]
        E --> F[Блоки данных]
        F --> G[Квота]
        E --> H[Образ: LZ4 и CRC32]
    end
```

Подробности: [архитектура](docs/ARCHITECTURE.md) и [формат образа](docs/IMAGE_FORMAT.md).

## Ограничения

- **Питание.** Всё, что не попало в образ, пропадёт при сбое или выключении. Не храните на RAM-диске единственную копию.
- **Закрытие окна.** Windows даёт программе на завершение всего несколько секунд, и большой образ может не успеть записаться. Прежний образ при этом уцелеет. Отключайте диск командой `unmount`.
- **Секреты.** Windows может вытеснить память в файл подкачки, поэтому RAM-диск не гарантирует, что данные не попадут на физический диск.
- **Видимость.** Диск, подключённый обычным пользователем, не виден программам, запущенным от администратора, и наоборот.
- **Пока не поддерживаются** символические и жёсткие ссылки, альтернативные потоки данных и расширенные атрибуты.

## Сборка

Нужны [Rust](https://rustup.rs) 1.88+, Visual Studio Build Tools с компонентом C++ и LLVM:

```powershell
winget install LLVM.LLVM
$env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
cargo build --release
```

Ядро не зависит от Windows, поэтому его тесты запускаются на любой системе:

```sh
cargo test
```

Проверка на настоящем диске (нужен установленный WinFsp):

```powershell
./scripts/smoke-test.ps1 -Exe target/release/ramdisk.exe
```

## Лицензия

Код распространяется по лицензии [MIT](LICENSE).

Используются [winfsp-rs](https://github.com/SnowflakePowered/winfsp-rs) (LGPL-3.0) и WinFsp:

> WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos<br>
> https://github.com/winfsp/winfsp
