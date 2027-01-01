<p align="center">
  <img src="assets/banner.svg" alt="ramdisk: an open RAM disk for Windows" width="100%">
</p>

<p align="center">
  <a href="https://github.com/AlexMelanFromRingo/ramdisk-rs/actions/workflows/ci.yml"><img src="https://github.com/AlexMelanFromRingo/ramdisk-rs/actions/workflows/ci.yml/badge.svg" alt="CI"></a>
  <img src="https://img.shields.io/badge/Windows-10%20%7C%2011-0078D4" alt="Windows 10 and 11">
  <img src="https://img.shields.io/badge/Rust-1.88%2B-CE422B" alt="Rust 1.88+">
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-MIT-3DA639" alt="MIT"></a>
</p>

<p align="center"><a href="README.md">Русский</a> · <b>English</b></p>

A RAM disk for Windows with no paid tier and no artificial limits. The code is open, and the size is limited only by your memory. Command output is currently in Russian.

```powershell
ramdisk mount --size 4G --drive R:
```

## Features

- **Two ways to mount.** Through the WinFsp driver, or through the iSCSI client built into Windows, with real NTFS.
- **Memory is used only for real data.** A 16 GiB disk holding one 10 MiB file takes about 10 MiB. Deleting the file returns the memory.
- **Contents can persist.** The disk is saved to a compressed image on unmount and, optionally, on a schedule.
- **Images survive failures.** A new image replaces the old one only after it is fully written, and a checksum detects damage.
- **Permissions.** Access control lists are stored, enforced by Windows, and kept in the image.
- **Running out of memory is not fatal.** The program gets a normal write error, and other files are unaffected.

## Which backend to choose

| | `winfsp` (default) | `iscsi` |
|---|---|---|
| Faster at | Large files, random access | Many small files |
| Needs installing | [WinFsp](https://winfsp.dev/rel/) | Nothing |
| Administrator rights | Not required | Required |
| File system | Its own, works with ordinary programs | Real NTFS: links, streams, compression |
| Minimum size | None | 32 MiB |

Start with `winfsp`: it needs no administrator rights. Use `iscsi` if you work with thousands of small files (builds, `node_modules`), cannot install drivers, or a program needs real NTFS.

## Speed

Measured on a single GitHub Actions virtual machine with a cloud disk. Your numbers will differ, especially with a fast NVMe drive.

| | System disk | `winfsp` | `iscsi` |
|---|--:|--:|--:|
| 1 MiB reads, MiB/s | 271 | **2394** | 2346 |
| 1 MiB writes, MiB/s | 143 | **8052** | 1535 |
| Random 4 KiB reads, MiB/s | 47 | **159** | 79 |
| Random 4 KiB writes, MiB/s | 59 | **147** | 75 |
| Creating small files, per second | 8560 | 2810 | **9680** |
| Reading small files, per second | 29,556 | 7118 | **40,009** |

The first four rows bypass the Windows cache and use one thread. Files already in that cache are read equally fast from any disk, and a RAM disk does not speed them up.

With `winfsp`, every file open travels to our program and back. With `iscsi`, NTFS handles files inside the kernel, and only the data goes through TCP.

Measure your own system: `./scripts/benchmark.ps1 R:\, C:\Temp`

## Installation

1. For the `winfsp` backend, install [WinFsp](https://winfsp.dev/rel/), an open-source file system driver: `winget install WinFsp.WinFsp`
2. Download `ramdisk.exe` from [Releases](https://github.com/AlexMelanFromRingo/ramdisk-rs/releases) or build it yourself.

WinFsp is needed because Windows exposes drives only through kernel code, and a custom driver must be signed through Microsoft. WinFsp only forwards requests. Storage, quotas, permissions and images are handled by the code in this repository.

## Usage

```powershell
# Temporary disk, gone after unmount
ramdisk mount --size 2G

# Persistent disk, saved every 10 minutes
ramdisk mount --size 8G --drive R: --image D:\disks\work.img --save-every 10m

# Real NTFS without third-party drivers (run as administrator)
ramdisk mount --size 4G --backend iscsi

# Unmount and wait for the image to be saved
ramdisk unmount R:

# Verify an image without mounting it
ramdisk inspect D:\disks\work.img
```

With `winfsp`, `--no-cache` keeps file contents out of the Windows cache: small requests get slower, but data is not held in memory twice.

## Limitations

- Anything not yet saved to an image is lost on power failure. Do not keep your only copy on a RAM disk.
- Closing the window or shutting Windows down gives the program only a few seconds, so a large image may not be saved. The previous image stays intact. Run `ramdisk unmount` beforehand.
- Windows may page memory out, so data can still reach a physical disk.
- `winfsp`: a disk mounted by a regular user is not visible to elevated programs, and vice versa. Symbolic links, hard links, alternate data streams and extended attributes are not supported yet.
- `iscsi`: NTFS also keeps data in the Windows cache, so some memory is used twice. Under severe memory pressure the disk may stall. After a crash of the process, Windows holds the dead disk for about a minute; the next start waits and removes it. The `MSiSCSI` service is started automatically and keeps running until reboot.

## Building

You need Rust 1.88+, Visual Studio Build Tools with C++, and LLVM:

```powershell
winget install LLVM.LLVM
$env:LIBCLANG_PATH = 'C:\Program Files\LLVM\bin'
cargo build --release
```

The core does not depend on Windows, so `cargo test` runs on any platform.

## License

[MIT](LICENSE). Uses [winfsp-rs](https://github.com/SnowflakePowered/winfsp-rs) (LGPL-3.0) and WinFsp:

> WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos<br>
> https://github.com/winfsp/winfsp
