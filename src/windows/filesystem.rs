//! Ответы на запросы WinFsp.

use std::{
    ffi::{OsString, c_void},
    os::windows::ffi::OsStringExt,
    ptr,
    sync::Arc,
};

use winfsp::{
    FspError, Result, U16CStr,
    constants::FspCleanupFlags,
    filesystem::{
        DirInfo, DirMarker, FileInfo, FileSecurity, FileSystemContext, ModificationDescriptor,
        OpenFileInfo, VolumeInfo, WideNameInfo,
    },
};
use winfsp_sys::{FspDeleteSecurityDescriptor, FspSetSecurityDescriptor, PSECURITY_DESCRIPTOR};

use super::system::descriptor_bytes;
use crate::{
    error::FsError,
    volume::{ATTR_ARCHIVE, Meta, Node, NodeInfo, Volume, WriteMode, filetime_now},
};

const FILE_DIRECTORY_FILE: u32 = 0x1;
const INVALID_FILE_ATTRIBUTES: u32 = u32::MAX;
const STATUS_BUFFER_OVERFLOW: u32 = 0x8000_0005;
const DOT: u16 = b'.' as u16;

impl From<FsError> for FspError {
    fn from(error: FsError) -> Self {
        let status: u32 = match error {
            FsError::NotFound => 0xC000_0034,
            FsError::PathNotFound => 0xC000_003A,
            FsError::NotADirectory => 0xC000_0103,
            FsError::IsADirectory => 0xC000_00BA,
            FsError::AlreadyExists => 0xC000_0035,
            FsError::NotEmpty => 0xC000_0101,
            FsError::DiskFull => 0xC000_007F,
            FsError::OutOfMemory => 0xC000_009A,
            FsError::InvalidName => 0xC000_0033,
            FsError::InvalidParameter => 0xC000_000D,
            FsError::AccessDenied => 0xC000_0022,
            FsError::EndOfFile => 0xC000_0011,
        };
        FspError::NTSTATUS(status as i32)
    }
}

pub struct RamFs {
    volume: Arc<Volume>,
}

impl RamFs {
    pub fn new(volume: Arc<Volume>) -> Self {
        Self { volume }
    }

    /// Заполняет сведения об открытом файле и его имя в исходном регистре.
    fn describe(&self, node: &Node, out: &mut OpenFileInfo) {
        fill(out.as_mut(), &node.info());
        if let Ok(path) = self.volume.path_of(node)
            && size_of_val(path.as_slice()) <= usize::from(out.normalized_name_size())
        {
            out.set_normalized_name(&path, None);
        }
    }
}

fn fill(out: &mut FileInfo, info: &NodeInfo) {
    out.file_attributes = info.attributes;
    out.reparse_tag = 0;
    out.allocation_size = info.allocated;
    out.file_size = info.size;
    out.creation_time = info.created;
    out.last_access_time = info.accessed;
    out.last_write_time = info.written;
    out.change_time = info.changed;
    out.index_number = info.id;
    out.hard_links = 0;
    out.ea_size = 0;
}

/// Копирует дескриптор в буфер WinFsp. Возвращает false, если он не поместился.
fn copy_security(security: &[u8], buffer: &mut [c_void]) -> bool {
    if buffer.len() < security.len() {
        return false;
    }
    // SAFETY: размер c_void равен байту, длина буфера проверена выше.
    unsafe {
        ptr::copy_nonoverlapping(
            security.as_ptr(),
            buffer.as_mut_ptr().cast::<u8>(),
            security.len(),
        );
    }
    true
}

impl FileSystemContext for RamFs {
    type FileContext = Arc<Node>;

    fn get_security_by_name(
        &self,
        file_name: &U16CStr,
        security_descriptor: Option<&mut [c_void]>,
        _reparse_point_resolver: impl FnOnce(&U16CStr) -> Option<FileSecurity>,
    ) -> Result<FileSecurity> {
        let node = self.volume.lookup(file_name.as_slice())?;
        let security = node.security();
        if let Some(buffer) = security_descriptor {
            // Если места мало, WinFsp повторит запрос, увидев нужный размер.
            copy_security(&security, buffer);
        }
        Ok(FileSecurity {
            reparse: false,
            sz_security_descriptor: security.len() as u64,
            attributes: node.info().attributes,
        })
    }

    fn open(
        &self,
        file_name: &U16CStr,
        _create_options: u32,
        _granted_access: u32,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let node = self.volume.lookup(file_name.as_slice())?;
        self.describe(&node, file_info);
        Ok(node)
    }

    fn create(
        &self,
        file_name: &U16CStr,
        create_options: u32,
        _granted_access: u32,
        file_attributes: u32,
        security_descriptor: Option<&[c_void]>,
        allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        _extra_buffer_is_reparse_point: bool,
        file_info: &mut OpenFileInfo,
    ) -> Result<Self::FileContext> {
        let is_dir = create_options & FILE_DIRECTORY_FILE != 0;
        let attributes = if is_dir {
            file_attributes
        } else {
            file_attributes | ATTR_ARCHIVE
        };
        let meta = match security_descriptor {
            // SAFETY: WinFsp передаёт корректный self-relative дескриптор.
            Some(descriptor) => Meta::new(attributes, &unsafe {
                descriptor_bytes(descriptor.as_ptr().cast_mut())
            }),
            None => Meta::new(attributes, &self.volume.root().security()),
        };
        let node = self
            .volume
            .create(file_name.as_slice(), is_dir, meta, allocation_size)?;
        self.describe(&node, file_info);
        Ok(node)
    }

    fn close(&self, context: Self::FileContext) {
        drop(context);
    }

    fn cleanup(&self, context: &Self::FileContext, _file_name: Option<&U16CStr>, flags: u32) {
        use FspCleanupFlags::*;

        if FspCleanupDelete.is_flagged(flags) {
            // Возможность удаления уже проверена в set_delete. Это последний
            // дескриптор, но ядро может ещё долго держать файл в кэше, не
            // присылая close. Место освобождается, не дожидаясь этого.
            if self.volume.remove(context).is_ok() && !context.is_dir() {
                let _ = context.set_size(0);
            }
            return;
        }
        if FspCleanupSetAllocationSize.is_flagged(flags) {
            context.trim();
        }
        let now = filetime_now();
        context.update_meta(|meta| {
            if FspCleanupSetArchiveBit.is_flagged(flags) && !context.is_dir() {
                meta.attributes |= ATTR_ARCHIVE;
            }
            if FspCleanupSetLastAccessTime.is_flagged(flags) {
                meta.accessed = now;
            }
            if FspCleanupSetLastWriteTime.is_flagged(flags) {
                meta.written = now;
            }
            if FspCleanupSetChangeTime.is_flagged(flags) {
                meta.changed = now;
            }
        });
    }

    fn flush(&self, context: Option<&Self::FileContext>, file_info: &mut FileInfo) -> Result<()> {
        if let Some(node) = context {
            fill(file_info, &node.info());
        }
        Ok(())
    }

    fn get_file_info(&self, context: &Self::FileContext, file_info: &mut FileInfo) -> Result<()> {
        fill(file_info, &context.info());
        Ok(())
    }

    fn get_security(
        &self,
        context: &Self::FileContext,
        security_descriptor: Option<&mut [c_void]>,
    ) -> Result<u64> {
        let security = context.security();
        if let Some(buffer) = security_descriptor
            && !copy_security(&security, buffer)
        {
            return Err(FspError::NTSTATUS(STATUS_BUFFER_OVERFLOW as i32));
        }
        Ok(security.len() as u64)
    }

    fn set_security(
        &self,
        context: &Self::FileContext,
        security_information: u32,
        modification_descriptor: ModificationDescriptor,
    ) -> Result<()> {
        type SetSecurity = unsafe extern "C" fn(
            PSECURITY_DESCRIPTOR,
            u32,
            PSECURITY_DESCRIPTOR,
            *mut PSECURITY_DESCRIPTOR,
        ) -> i32;

        let current = context.security();
        let mut updated: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: исходный дескриптор только читается. Новый выделяет WinFsp,
        // и освобождать его нужно, указав создавшую его функцию.
        let bytes = unsafe {
            let status = FspSetSecurityDescriptor(
                current.as_ptr().cast_mut().cast(),
                security_information,
                modification_descriptor.as_mut_ptr(),
                &mut updated,
            );
            if status != 0 {
                return Err(FspError::NTSTATUS(status));
            }
            let bytes = descriptor_bytes(updated);
            FspDeleteSecurityDescriptor(
                updated,
                Some(std::mem::transmute::<
                    SetSecurity,
                    unsafe extern "C" fn() -> i32,
                >(FspSetSecurityDescriptor)),
            );
            bytes
        };
        context.update_meta(|meta| meta.security = bytes.into());
        Ok(())
    }

    fn overwrite(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        replace_file_attributes: bool,
        allocation_size: u64,
        _extra_buffer: Option<&[u8]>,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        context.overwrite(file_attributes, replace_file_attributes, allocation_size)?;
        fill(file_info, &context.info());
        Ok(())
    }

    fn read_directory(
        &self,
        context: &Self::FileContext,
        _pattern: Option<&U16CStr>,
        marker: DirMarker<'_>,
        buffer: &mut [u8],
    ) -> Result<u32> {
        // Маркер: последнее имя, которое Windows уже получила.
        let (dot, dot_dot, after) = match marker.inner() {
            None => (true, true, None),
            Some([DOT]) => (false, true, None),
            Some([DOT, DOT]) => (false, false, None),
            Some(name) => (false, false, Some(name)),
        };
        let is_root = Arc::ptr_eq(context, self.volume.root());
        let parent = self.volume.parent(context)?;

        let mut cursor = 0;
        let mut entry = DirInfo::<255>::new();
        let mut push = |name: &[u16], info: &NodeInfo| {
            entry.reset();
            fill(entry.file_info_mut(), info);
            entry.set_name_raw(name).is_ok() && entry.append_to_buffer(buffer, &mut cursor)
        };
        let complete = (is_root || !dot || push(&[DOT], &context.info()))
            && (is_root || !dot_dot || push(&[DOT, DOT], &parent.info()))
            && self
                .volume
                .list(context, after, |name, info| push(name, &info))?;
        if complete {
            DirInfo::<255>::finalize_buffer(buffer, &mut cursor);
        }
        Ok(cursor)
    }

    /// Ядро спрашивает об одном имени при каждом создании файла. Без этого
    /// ответа ему пришлось бы перебирать весь каталог.
    fn get_dir_info_by_name(
        &self,
        context: &Self::FileContext,
        file_name: &U16CStr,
        out_dir_info: &mut DirInfo,
    ) -> Result<()> {
        let (name, info) = self.volume.child(context, file_name.as_slice())?;
        fill(out_dir_info.file_info_mut(), &info);
        out_dir_info.set_name_raw(name.as_slice())
    }

    fn rename(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        new_file_name: &U16CStr,
        replace_if_exists: bool,
    ) -> Result<()> {
        self.volume
            .rename(context, new_file_name.as_slice(), replace_if_exists)?;
        Ok(())
    }

    fn set_basic_info(
        &self,
        context: &Self::FileContext,
        file_attributes: u32,
        creation_time: u64,
        last_access_time: u64,
        last_write_time: u64,
        last_change_time: u64,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        // Ноль означает, что время менять не нужно.
        let set = |field: &mut u64, value: u64| {
            if value != 0 {
                *field = value;
            }
        };
        context.update_meta(|meta| {
            if file_attributes != INVALID_FILE_ATTRIBUTES {
                meta.attributes = file_attributes;
            }
            set(&mut meta.created, creation_time);
            set(&mut meta.accessed, last_access_time);
            set(&mut meta.written, last_write_time);
            set(&mut meta.changed, last_change_time);
        });
        fill(file_info, &context.info());
        Ok(())
    }

    fn set_delete(
        &self,
        context: &Self::FileContext,
        _file_name: &U16CStr,
        delete_file: bool,
    ) -> Result<()> {
        if delete_file {
            self.volume.can_remove(context)?;
        }
        Ok(())
    }

    fn set_file_size(
        &self,
        context: &Self::FileContext,
        new_size: u64,
        set_allocation_size: bool,
        file_info: &mut FileInfo,
    ) -> Result<()> {
        if set_allocation_size {
            context.set_allocation(new_size)?;
        } else {
            context.set_size(new_size)?;
        }
        fill(file_info, &context.info());
        Ok(())
    }

    fn read(&self, context: &Self::FileContext, buffer: &mut [u8], offset: u64) -> Result<u32> {
        Ok(context.read(offset, buffer)? as u32)
    }

    fn write(
        &self,
        context: &Self::FileContext,
        buffer: &[u8],
        offset: u64,
        write_to_eof: bool,
        constrained_io: bool,
        file_info: &mut FileInfo,
    ) -> Result<u32> {
        let mode = if constrained_io {
            WriteMode::Constrained
        } else if write_to_eof {
            WriteMode::Append
        } else {
            WriteMode::At
        };
        let written = context.write(offset, buffer, mode)?;
        fill(file_info, &context.info());
        Ok(written as u32)
    }

    fn get_volume_info(&self, out_volume_info: &mut VolumeInfo) -> Result<()> {
        let limit = self.volume.limit();
        out_volume_info.total_size = limit;
        out_volume_info.free_size = limit.saturating_sub(self.volume.used());
        out_volume_info.set_volume_label(OsString::from_wide(&self.volume.label()));
        Ok(())
    }

    fn set_volume_label(&self, volume_label: &U16CStr, volume_info: &mut VolumeInfo) -> Result<()> {
        self.volume.set_label(volume_label.as_slice());
        self.get_volume_info(volume_info)
    }
}
