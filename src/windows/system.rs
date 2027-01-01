//! Безопасные обёртки над нужными функциями Win32.

use std::{
    ffi::{OsStr, OsString, c_void},
    fs::{File, OpenOptions},
    io,
    os::windows::{
        ffi::{OsStrExt, OsStringExt},
        io::AsRawHandle,
    },
    path::PathBuf,
    ptr,
    sync::OnceLock,
    thread,
    time::Duration,
};

use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, HANDLE, LocalFree, WAIT_OBJECT_0},
    Security::{
        Authorization::{ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1},
        GetSecurityDescriptorLength,
    },
    Storage::FileSystem::{GetLogicalDrives, SYNCHRONIZE},
    System::{
        Console::{CTRL_CLOSE_EVENT, SetConsoleCtrlHandler},
        Diagnostics::Debug::{
            FORMAT_MESSAGE_FROM_HMODULE, FORMAT_MESSAGE_IGNORE_INSERTS, FormatMessageW,
        },
        IO::DeviceIoControl,
        LibraryLoader::{GetModuleHandleW, LoadLibraryW},
        Registry::{HKEY_LOCAL_MACHINE, RRF_RT_REG_SZ, RegGetValueW},
        SystemInformation::{GetSystemDirectoryW, GlobalMemoryStatusEx, MEMORYSTATUSEX},
        Threading::{
            CreateEventW, EVENT_MODIFY_STATE, INFINITE, OpenEventW, SetEvent, WaitForSingleObject,
        },
    },
    UI::Shell::IsUserAnAdmin,
};

/// Загружает библиотеку WinFsp из каталога её установки.
///
/// Полный путь нужен, потому что каталога нет в PATH, и заодно не даёт
/// подменить библиотеку файлом рядом с программой.
pub fn load_winfsp() -> io::Result<()> {
    let name = if cfg!(target_arch = "x86_64") {
        "winfsp-x64.dll"
    } else if cfg!(target_arch = "aarch64") {
        "winfsp-a64.dll"
    } else {
        "winfsp-x86.dll"
    };
    let directory = [r"SOFTWARE\WOW6432Node\WinFsp", r"SOFTWARE\WinFsp"]
        .into_iter()
        .find_map(|key| registry_string(key, "InstallDir"))
        .map(PathBuf::from)
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "WinFsp не установлен"))?;
    let path = wide(directory.join("bin").join(name));
    // SAFETY: строка завершается нулём и живёт до конца вызова.
    if unsafe { LoadLibraryW(path.as_ptr()) }.is_null() {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

fn registry_string(key: &str, value: &str) -> Option<OsString> {
    let (key, value) = (wide(key), wide(value));
    let mut buffer = [0_u16; 1024];
    let mut size = size_of_val(&buffer) as u32;
    // SAFETY: size содержит размер буфера в байтах, строки завершаются нулём.
    let status = unsafe {
        RegGetValueW(
            HKEY_LOCAL_MACHINE,
            key.as_ptr(),
            value.as_ptr(),
            RRF_RT_REG_SZ,
            ptr::null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut size,
        )
    };
    if status != 0 {
        return None;
    }
    let len = buffer.iter().position(|&unit| unit == 0)?;
    Some(OsString::from_wide(&buffer[..len]))
}

/// Переводит права из текстовой записи SDDL в двоичный дескриптор.
pub fn security_descriptor(sddl: &str) -> io::Result<Vec<u8>> {
    let text = wide(sddl);
    let mut descriptor = ptr::null_mut();
    // SAFETY: при успехе функция возвращает блок, который освобождается ниже.
    unsafe {
        let converted = ConvertStringSecurityDescriptorToSecurityDescriptorW(
            text.as_ptr(),
            SDDL_REVISION_1,
            &mut descriptor,
            ptr::null_mut(),
        );
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        let bytes = descriptor_bytes(descriptor);
        LocalFree(descriptor);
        Ok(bytes)
    }
}

/// Копирует дескриптор безопасности.
///
/// # Safety
/// Указатель должен вести на корректный self-relative дескриптор.
pub(super) unsafe fn descriptor_bytes(descriptor: *mut c_void) -> Vec<u8> {
    // SAFETY: корректность дескриптора гарантирует вызывающий код.
    unsafe {
        let len = GetSecurityDescriptorLength(descriptor) as usize;
        std::slice::from_raw_parts(descriptor.cast::<u8>(), len).to_vec()
    }
}

/// Объём установленной оперативной памяти.
pub fn total_memory() -> Option<u64> {
    // SAFETY: нули допустимы для всех полей этой структуры.
    let mut status: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    status.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: длина структуры заполнена.
    let result = unsafe { GlobalMemoryStatusEx(&mut status) };
    (result != 0).then_some(status.ullTotalPhys)
}

pub fn is_drive_free(drive: char) -> bool {
    // SAFETY: функция не принимает аргументов.
    let used = unsafe { GetLogicalDrives() };
    drive.is_ascii_uppercase() && used & (1 << (drive as u32 - 'A' as u32)) == 0
}

/// Первая свободная буква с конца алфавита. A, B и C не предлагаются.
pub fn free_drive() -> Option<char> {
    ('D'..='Z').rev().find(|&drive| is_drive_free(drive))
}

/// Именованное событие Windows. Сбрасывается само после одного ожидания.
pub struct Event(HANDLE);

// SAFETY: дескрипторы событий можно использовать из любого потока.
unsafe impl Send for Event {}
// SAFETY: см. выше.
unsafe impl Sync for Event {}

impl Event {
    /// Создаёт событие. Если оно уже есть, возвращает ошибку.
    pub fn create(name: &str) -> io::Result<Self> {
        match Self::create_or_open(name)? {
            (event, false) => Ok(event),
            (_, true) => Err(io::ErrorKind::AlreadyExists.into()),
        }
    }

    /// Создаёт событие или открывает имеющееся. Второе значение сообщает,
    /// было ли оно раньше.
    pub fn create_or_open(name: &str) -> io::Result<(Self, bool)> {
        let name = wide(name);
        // SAFETY: строка завершается нулём, остальные аргументы допустимы.
        let handle = unsafe { CreateEventW(ptr::null(), 0, 0, name.as_ptr()) };
        let error = io::Error::last_os_error();
        if handle.is_null() {
            return Err(error);
        }
        let existed = error.raw_os_error() == Some(ERROR_ALREADY_EXISTS as i32);
        Ok((Self(handle), existed))
    }

    pub fn open(name: &str) -> io::Result<Self> {
        let name = wide(name);
        // SAFETY: строка завершается нулём.
        let handle = unsafe { OpenEventW(EVENT_MODIFY_STATE | SYNCHRONIZE, 0, name.as_ptr()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(handle))
    }

    pub fn set(&self) -> io::Result<()> {
        // SAFETY: дескриптор открыт, пока существует self.
        if unsafe { SetEvent(self.0) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Ждёт события. Возвращает false, если истекло время.
    pub fn wait(&self, timeout: Option<Duration>) -> bool {
        let milliseconds = timeout.map_or(INFINITE, |timeout| {
            u32::try_from(timeout.as_millis()).map_or(INFINITE - 1, |ms| ms.min(INFINITE - 1))
        });
        // SAFETY: дескриптор открыт, пока существует self.
        unsafe { WaitForSingleObject(self.0, milliseconds) == WAIT_OBJECT_0 }
    }
}

impl Drop for Event {
    fn drop(&mut self) {
        // SAFETY: дескриптор принадлежит self и больше не используется.
        unsafe { CloseHandle(self.0) };
    }
}

static STOP: OnceLock<Event> = OnceLock::new();

/// Связывает событие с Ctrl+C, закрытием окна и выключением компьютера.
pub fn stop_on_console_events(event: Event) -> io::Result<&'static Event> {
    let event = STOP.get_or_init(|| event);
    // SAFETY: обработчик обращается только к статическим данным.
    if unsafe { SetConsoleCtrlHandler(Some(on_console_event), 1) } == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(event)
}

unsafe extern "system" fn on_console_event(kind: u32) -> i32 {
    if let Some(event) = STOP.get() {
        let _ = event.set();
    }
    if kind >= CTRL_CLOSE_EVENT {
        // После возврата Windows сразу завершит процесс. Держим обработчик,
        // чтобы основной поток успел сохранить образ.
        loop {
            thread::sleep(Duration::from_secs(1));
        }
    }
    1
}

/// Запущена ли программа с правами администратора.
pub fn is_elevated() -> bool {
    // SAFETY: функция не принимает аргументов.
    unsafe { IsUserAnAdmin() != 0 }
}

/// Просит Windows дописать на диск данные, которые ещё лежат в кэше.
pub(super) fn flush_volume(drive: char) -> io::Result<()> {
    open_device(&format!(r"\\.\{drive}:"))?.sync_all()
}

pub(super) fn open_device(path: &str) -> io::Result<File> {
    OpenOptions::new().read(true).write(true).open(path)
}

/// Отправляет устройству управляющую команду.
///
/// # Safety
/// Типы должны соответствовать команде, а ответ допускать любые байты.
pub(super) unsafe fn control<I, O: Default>(device: &File, code: u32, input: &I) -> io::Result<O> {
    let mut output = O::default();
    let mut returned = 0;
    // SAFETY: размеры буферов совпадают с размерами типов, файл открыт.
    let result = unsafe {
        DeviceIoControl(
            device.as_raw_handle(),
            code,
            ptr::from_ref(input).cast(),
            size_of::<I>() as u32,
            ptr::from_mut(&mut output).cast(),
            size_of::<O>() as u32,
            &mut returned,
            ptr::null_mut(),
        )
    };
    if result == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(output)
}

/// Каталог System32. Берётся у системы, а не из переменных окружения:
/// их мог изменить обычный пользователь.
pub(super) fn system_directory() -> io::Result<PathBuf> {
    let mut buffer = [0_u16; 260];
    // SAFETY: передаётся настоящая длина буфера.
    let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), buffer.len() as u32) } as usize;
    match buffer.get(..len) {
        Some(path) if len > 0 => Ok(OsString::from_wide(path).into()),
        _ => Err(io::Error::last_os_error()),
    }
}

/// Текст ошибки из загруженной системной библиотеки.
pub(super) fn module_message(module: &str, code: u32) -> Option<String> {
    let module = wide(module);
    let mut buffer = [0_u16; 512];
    // SAFETY: строка завершается нулём, длина буфера настоящая.
    let len = unsafe {
        FormatMessageW(
            FORMAT_MESSAGE_FROM_HMODULE | FORMAT_MESSAGE_IGNORE_INSERTS,
            GetModuleHandleW(module.as_ptr()),
            code,
            0,
            buffer.as_mut_ptr(),
            buffer.len() as u32,
            ptr::null(),
        )
    } as usize;
    let text = String::from_utf16_lossy(buffer.get(..len)?);
    Some(text.trim().to_string()).filter(|text| !text.is_empty())
}

pub(super) fn wide(text: impl AsRef<OsStr>) -> Vec<u16> {
    text.as_ref().encode_wide().chain([0]).collect()
}
