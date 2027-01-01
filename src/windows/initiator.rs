//! Встроенный в Windows клиент iSCSI.
//!
//! Вход выполняется через системный API, а не через консольные команды:
//! пароль не виден в списке процессов, а цель не остаётся в реестре.

use std::{
    io, mem, ptr, thread,
    time::{Duration, Instant},
};

use windows_sys::{
    Win32::{
        Foundation::ERROR_INSUFFICIENT_BUFFER,
        Storage::IscsiDisc::{
            AddIScsiStaticTargetW, GetDevicesForIScsiSessionW, GetIScsiSessionListW,
            ISCSI_CHAP_AUTH_TYPE, ISCSI_DEVICE_ON_SESSIONW, ISCSI_LOGIN_OPTIONS,
            ISCSI_SESSION_INFOW, ISCSI_TARGET_PORTAL_GROUPW, ISCSI_TARGET_PORTALW,
            ISCSI_UNIQUE_SESSION_ID, LoginIScsiTargetW, LogoutIScsiTarget,
            RemoveIScsiStaticTargetW,
        },
    },
    core::PWSTR,
};

use super::system::{module_message, wide};
use crate::iscsi::Access;

/// Какие поля параметров входа заполнены: имя, пароль, способ проверки.
const USERNAME_PASSWORD_AUTH: u32 = 0x20 | 0x40 | 0x80;
const ANY_INITIATOR_PORT: u32 = u32::MAX;
const FILE_DEVICE_DISK: u32 = 7;

const DISK_ATTEMPTS: u32 = 150;
const LOGOUT_TIMEOUT: Duration = Duration::from_secs(10);
/// Запросы к пропавшему диску Windows держит до минуты и всё это время может
/// не отпускать сеанс.
const ABANDONED_TIMEOUT: Duration = Duration::from_secs(90);
const PAUSE: Duration = Duration::from_millis(200);

/// Открытый сеанс. При удалении завершается.
pub struct Session {
    id: ISCSI_UNIQUE_SESSION_ID,
    target: Vec<u16>,
    active: bool,
}

impl Session {
    /// Открытые сеансы с такой целью, кем бы они ни были начаты.
    pub fn find(target: &str) -> io::Result<Vec<Self>> {
        let target = wide(target);
        let sessions = sessions(&target)?;
        Ok(sessions
            .into_iter()
            .map(|id| Self {
                id,
                target: target.clone(),
                active: true,
            })
            .collect())
    }

    pub fn login(port: u16, access: &Access) -> io::Result<Self> {
        let target = wide(&access.target);
        let mut portal: ISCSI_TARGET_PORTALW = unsafe { mem::zeroed() };
        for (slot, unit) in portal.Address.iter_mut().zip("127.0.0.1".encode_utf16()) {
            *slot = unit;
        }
        portal.Socket = port;
        let mut group = ISCSI_TARGET_PORTAL_GROUPW {
            Count: 1,
            Portals: [portal],
        };
        let mut session = Self {
            id: unsafe { mem::zeroed() },
            target,
            active: false,
        };
        let name = session.target.as_ptr();
        // SAFETY: строки завершаются нулём, структуры живут до конца вызова.
        check(unsafe {
            RemoveIScsiStaticTargetW(name);
            AddIScsiStaticTargetW(
                name,
                ptr::null(),
                0,
                0,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut group,
            )
        })?;

        let mut user = access.user.clone().into_bytes();
        let mut secret = access.secret.clone().into_bytes();
        // SAFETY: нули допустимы для всех полей этой структуры.
        let mut options: ISCSI_LOGIN_OPTIONS = unsafe { mem::zeroed() };
        options.InformationSpecified = USERNAME_PASSWORD_AUTH;
        options.AuthType = ISCSI_CHAP_AUTH_TYPE;
        options.UsernameLength = user.len() as u32;
        options.Username = user.as_mut_ptr();
        options.PasswordLength = secret.len() as u32;
        options.Password = secret.as_mut_ptr();

        // SAFETY: нули допустимы, структура заполняется вызовом ниже.
        let mut connection = unsafe { mem::zeroed() };
        // SAFETY: указатели ведут на структуры, живущие до конца вызова.
        check(unsafe {
            LoginIScsiTargetW(
                name,
                0,
                ptr::null(),
                ANY_INITIATOR_PORT,
                &mut portal,
                0,
                ptr::null_mut(),
                &mut options,
                0,
                ptr::null(),
                0,
                &mut session.id,
                &mut connection,
            )
        })?;
        session.active = true;
        Ok(session)
    }

    /// Ждёт, пока Windows покажет диск этого сеанса, и возвращает его номер.
    pub fn wait_for_disk(&self) -> io::Result<u32> {
        for _ in 0..DISK_ATTEMPTS {
            if let Some(number) = self.disk_number() {
                return Ok(number);
            }
            thread::sleep(PAUSE);
        }
        Err(io::Error::new(
            io::ErrorKind::TimedOut,
            "Windows не показала подключённый диск",
        ))
    }

    /// Номер физического диска, который Windows дала этому сеансу.
    pub fn disk_number(&self) -> Option<u32> {
        let mut id = self.id;
        // SAFETY: нули допустимы для всех полей этой структуры.
        let mut devices: [ISCSI_DEVICE_ON_SESSIONW; 4] = unsafe { mem::zeroed() };
        let mut count = devices.len() as u32;
        // SAFETY: count содержит длину массива.
        let status =
            unsafe { GetDevicesForIScsiSessionW(&mut id, &mut count, devices.as_mut_ptr()) };
        devices
            .iter()
            .take(if status == 0 { count as usize } else { 0 })
            .map(|device| device.StorageDeviceNumber)
            .find(|disk| disk.DeviceType == FILE_DEVICE_DISK && disk.DeviceNumber != u32::MAX)
            .map(|disk| disk.DeviceNumber)
    }

    /// Сеанс могли закрыть вручную через «Инициатор iSCSI».
    pub fn is_open(&self) -> io::Result<bool> {
        let own = |id: &ISCSI_UNIQUE_SESSION_ID| {
            id.AdapterUnique == self.id.AdapterUnique
                && id.AdapterSpecific == self.id.AdapterSpecific
        };
        // Ошибка здесь стоила бы данных: диск отключился бы без сброса кэша.
        // Поэтому видимый диск важнее списка сеансов.
        Ok(
            self.active
                && (self.disk_number().is_some() || sessions(&self.target)?.iter().any(own)),
        )
    }

    pub fn logout(&mut self) -> io::Result<()> {
        if self.active && self.is_open()? {
            logout(self.id, LOGOUT_TIMEOUT)?;
        }
        self.active = false;
        Ok(())
    }

    /// Убирает сеанс, программа которого завершилась аварийно.
    pub fn discard(mut self) -> io::Result<()> {
        logout(self.id, ABANDONED_TIMEOUT)?;
        self.active = false;
        Ok(())
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        let _ = self.logout();
        // SAFETY: строка завершается нулём.
        unsafe { RemoveIScsiStaticTargetW(self.target.as_ptr()) };
    }
}

/// Завершает сеанс. Windows может ненадолго удерживать диск, поэтому
/// попытка повторяется.
fn logout(mut id: ISCSI_UNIQUE_SESSION_ID, timeout: Duration) -> io::Result<()> {
    let started = Instant::now();
    loop {
        // SAFETY: указатель ведёт на локальную копию номера.
        match check(unsafe { LogoutIScsiTarget(&mut id) }) {
            Err(_) if started.elapsed() < timeout => {}
            result => return result,
        }
        thread::sleep(PAUSE);
    }
}

/// Открытые сеансы с указанной целью.
fn sessions(target: &[u16]) -> io::Result<Vec<ISCSI_UNIQUE_SESSION_ID>> {
    // u64 даёт выравнивание, которое нужно структурам в начале буфера.
    let mut buffer = vec![0u64; 2048];
    let mut count = 0;
    loop {
        let mut size = (buffer.len() * 8) as u32;
        // SAFETY: size содержит размер буфера в байтах.
        let status =
            unsafe { GetIScsiSessionListW(&mut size, &mut count, buffer.as_mut_ptr().cast()) };
        if status != ERROR_INSUFFICIENT_BUFFER {
            check(status)?;
            break;
        }
        let needed = (size as usize).div_ceil(8);
        buffer.resize(needed.max(buffer.len() * 2), 0);
    }
    // SAFETY: при успехе в начале буфера лежит count структур, а строки, на
    // которые они ссылаются, находятся в том же буфере и завершаются нулём.
    let list = unsafe {
        std::slice::from_raw_parts(
            buffer.as_ptr().cast::<ISCSI_SESSION_INFOW>(),
            count as usize,
        )
    };
    Ok(list
        .iter()
        // Для целей, добавленных вручную, Windows оставляет TargetNodeName пустым.
        .filter(|session| {
            [session.TargetNodeName, session.TargetName]
                .into_iter()
                .any(|name| same_text(name, target))
        })
        .map(|session| session.SessionId)
        .collect())
}

/// Сравнивает строку Windows со строкой, которая завершается нулём.
fn same_text(text: PWSTR, expected: &[u16]) -> bool {
    !text.is_null()
        && expected
            .iter()
            .enumerate()
            // SAFETY: строка завершается нулём, а на первом отличии, то есть
            // не дальше её конца, сравнение останавливается.
            .all(|(at, unit)| unsafe { *text.add(at) } == *unit)
}

fn check(status: u32) -> io::Result<()> {
    match status {
        0 => Ok(()),
        1..=0xFFFF => Err(io::Error::from_raw_os_error(status as i32)),
        _ => {
            let reason = module_message("iscsidsc.dll", status)
                .unwrap_or_else(|| "ошибка инициатора iSCSI".into());
            Err(io::Error::other(format!("{reason} (0x{status:08X})")))
        }
    }
}
