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

- **Memory is used only for real data.** A 16 GiB disk holding one 10 MiB file takes about 10 MiB. Deleting the file returns the memory.
- **Contents can persist.** The disk is saved to a compressed image on unmount and, optionally, on a schedule.
- **Images survive failures.** A new image replaces the old one only after it is fully written, and a checksum detects damage.
- **NTFS-style permissions.** Access control lists are stored, enforced by Windows, and kept in the image.
- **Parallel access.** Each file has its own lock, so different files are read and written at the same time.
- **Running out of memory is not fatal.** The program gets a normal write error, and other files are unaffected.

## Installation

1. Install [WinFsp](https://winfsp.dev/rel/), an open-source file system driver: `winget install WinFsp.WinFsp`
2. Download `ramdisk.exe` from [Releases](https://github.com/AlexMelanFromRingo/ramdisk-rs/releases) or build it yourself.

WinFsp is needed because Windows exposes drives only through kernel code, and a custom driver must be signed through Microsoft. WinFsp only forwards requests. Storage, quotas, permissions and images are handled by the code in this repository.

## Usage

```powershell
# Temporary disk, gone after unmount
ramdisk mount --size 2G

# Persistent disk, saved every 10 minutes
ramdisk mount --size 8G --drive R: --image D:\disks\work.img --save-every 10m

# Unmount and wait for the image to be saved
ramdisk unmount R:

# Verify an image without mounting it
ramdisk inspect D:\disks\work.img
```

## Limitations

- Anything not yet saved to an image is lost on power failure. Do not keep your only copy on a RAM disk.
- Closing the window gives the program only a few seconds, so a large image may not be saved. The previous image stays intact. Prefer `ramdisk unmount`.
- Windows may page memory out, so data can still reach a physical disk.
- A disk mounted by a regular user is not visible to elevated programs, and vice versa.
- Symbolic links, hard links, alternate data streams and extended attributes are not supported yet.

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
