// SPDX-License-Identifier: AGPL-3.0-only

//! Opens and lists through the handle of the open folder, as `openat` does on Unix, so no path is looked up twice.

use std::ffi::OsString;
use std::fs::{self, File, Metadata};
use std::io;
use std::mem::offset_of;
use std::os::windows::ffi::OsStringExt;
use std::os::windows::fs::{MetadataExt, OpenOptionsExt};
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};

use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_NON_DIRECTORY_FILE, FILE_OPEN, FILE_OPEN_REPARSE_POINT, FILE_SYNCHRONOUS_IO_NONALERT,
    NTCREATEFILE_CREATE_OPTIONS, NtCreateFile,
};
use windows_sys::Win32::Foundation::{
    ERROR_NO_MORE_FILES, HANDLE, OBJ_CASE_INSENSITIVE, RtlNtStatusToDosError, UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ACCESS_RIGHTS, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FULL_DIR_INFO, FILE_GENERIC_READ, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, FILE_TRAVERSE, FileFullDirectoryInfo,
    FileFullDirectoryRestartInfo, GetFileInformationByHandleEx, GetFinalPathNameByHandleW,
    SYNCHRONIZE, VOLUME_NAME_DOS,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

use super::{FileId, Kind, Meta, Stamp, check_name, listing, refused};
use crate::time;

/// Other programs may go on writing, renaming and deleting what is open here.
const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
const FOLDER: FILE_ACCESS_RIGHTS = FILE_GENERIC_READ | FILE_TRAVERSE;

// The parser reads the buffer without this type, so the places must be the same.
const _: () = assert!(
    offset_of!(FILE_FULL_DIR_INFO, NextEntryOffset) == listing::NEXT
        && offset_of!(FILE_FULL_DIR_INFO, FileNameLength) == listing::NAME_LEN
        && offset_of!(FILE_FULL_DIR_INFO, FileName) == listing::NAME
);

/// Windows writes entries only to an address that is a multiple of eight.
#[repr(C, align(8))]
struct Buffer([u8; 16 * 1024]);

/// An open folder, closed when it is dropped.
pub(super) struct Handle(File);

impl Handle {
    /// Opens the root and follows links; what is below it is opened by [`Handle::child`] and [`Handle::file`].
    pub(super) fn open(root: &Path) -> io::Result<Self> {
        let folder = fs::OpenOptions::new()
            .access_mode(FOLDER)
            .share_mode(SHARE_ALL)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
            .open(root)?;
        if !folder.metadata()?.is_dir() {
            return Err(io::ErrorKind::NotADirectory.into());
        }
        Ok(Self(folder))
    }

    /// Fails for a folder that was removed, as it has no name any more.
    #[allow(unsafe_code)]
    pub(super) fn real_path(&self) -> io::Result<PathBuf> {
        // As long as a path can be in Windows.
        let mut path = vec![0; 32 * 1024];
        // SAFETY: the handle is open, and the pointer and the length describe one buffer that lives through the call.
        let len = unsafe {
            GetFinalPathNameByHandleW(
                self.0.as_raw_handle(),
                path.as_mut_ptr(),
                path.len() as u32,
                VOLUME_NAME_DOS,
            )
        };
        // Zero is an error, and a path that fits leaves room for the zero at its end.
        if len == 0 || len as usize >= path.len() {
            return Err(refused("a path that cannot be read"));
        }
        if winapi_util::file::information(&self.0)?.number_of_links() == 0 {
            return Err(refused("a folder that was removed"));
        }
        Ok(OsString::from_wide(&path[..len as usize]).into())
    }

    /// At most `limit` names, `None` for one that is no UTF-16.
    #[allow(unsafe_code)]
    pub(super) fn names(&self, limit: usize) -> io::Result<Vec<Option<String>>> {
        let mut buffer = Box::new(Buffer([0; 16 * 1024]));
        let mut names = Vec::new();
        let mut class = FileFullDirectoryRestartInfo;
        while names.len() < limit {
            let bytes = &mut buffer.0;
            // SAFETY: the handle is open, and the pointer and the length describe one aligned buffer that lives through the call.
            let is_ok = unsafe {
                GetFileInformationByHandleEx(
                    self.0.as_raw_handle(),
                    class,
                    bytes.as_mut_ptr().cast(),
                    bytes.len() as u32,
                )
            };
            if is_ok == 0 {
                let error = io::Error::last_os_error();
                if error.raw_os_error() == Some(ERROR_NO_MORE_FILES as i32) {
                    break;
                }
                return Err(error);
            }
            names.extend(listing::names(&buffer.0)?);
            class = FileFullDirectoryInfo;
        }
        names.truncate(limit);
        Ok(names)
    }

    pub(super) fn meta(&self, name: &str) -> io::Result<Meta> {
        let entry = self.open_at(name, FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0)?;
        Ok(meta_of(&entry.metadata()?))
    }

    /// Needs a short handle, which shares everything, so nobody is kept from the file.
    pub(super) fn stamp(&self, name: &str) -> io::Result<Stamp> {
        let entry = self.open_at(name, FILE_READ_ATTRIBUTES | SYNCHRONIZE, 0)?;
        let metadata = entry.metadata()?;
        if meta_of(&metadata).kind != Kind::File {
            return Err(refused("not a regular file"));
        }
        Ok(Stamp {
            folder: id_of(&self.0)?,
            file: id_of(&entry)?,
            size: metadata.len(),
            modified: metadata.last_write_time().into(),
        })
    }

    pub(super) fn child(&self, name: &str) -> io::Result<Self> {
        let folder = self.open_at(name, FOLDER, 0)?;
        match meta_of(&folder.metadata()?).kind {
            Kind::Dir => Ok(Self(folder)),
            Kind::Link => Err(refused("a link, not a folder")),
            _ => Err(io::ErrorKind::NotADirectory.into()),
        }
    }

    pub(super) fn file(&self, name: &str) -> io::Result<File> {
        let file = self.open_at(name, FILE_GENERIC_READ, FILE_NON_DIRECTORY_FILE)?;
        match meta_of(&file.metadata()?).kind {
            Kind::File => Ok(file),
            _ => Err(refused("not a regular file")),
        }
    }

    /// Opens what this folder holds under `name`. A link is opened as itself, so the caller must look at the kind.
    #[allow(unsafe_code)]
    fn open_at(
        &self,
        name: &str,
        access: FILE_ACCESS_RIGHTS,
        options: NTCREATEFILE_CREATE_OPTIONS,
    ) -> io::Result<File> {
        check_name(name)?;
        let mut wide: Vec<u16> = name.encode_utf16().collect();
        let len = u16::try_from(wide.len() * 2).map_err(|_| refused("a name that is too long"))?;
        let name = UNICODE_STRING {
            Length: len,
            MaximumLength: len,
            Buffer: wide.as_mut_ptr(),
        };
        let object = OBJECT_ATTRIBUTES {
            Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
            RootDirectory: self.0.as_raw_handle(),
            ObjectName: &name,
            Attributes: OBJ_CASE_INSENSITIVE,
            ..Default::default()
        };
        let mut handle: HANDLE = null_mut();
        let mut state = IO_STATUS_BLOCK::default();
        // SAFETY: every pointer is to a local that lives through the call or is null where that is allowed, and the folder is open.
        let status = unsafe {
            NtCreateFile(
                &mut handle,
                access,
                &object,
                &mut state,
                null(),
                0,
                SHARE_ALL,
                FILE_OPEN,
                options | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
                null(),
                0,
            )
        };
        if status < 0 {
            // SAFETY: it takes a plain number and returns one.
            let code = unsafe { RtlNtStatusToDosError(status) };
            return Err(io::Error::from_raw_os_error(code as i32));
        }
        // SAFETY: the call succeeded, so the handle is open and nothing else owns it.
        Ok(unsafe { File::from_raw_handle(handle) })
    }
}

fn id_of(file: &File) -> io::Result<FileId> {
    let info = winapi_util::file::information(file)?;
    Ok([info.volume_serial_number().into(), info.file_index().into()])
}

/// From the open handle, not from a path.
fn meta_of(metadata: &Metadata) -> Meta {
    let kind = if metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT != 0 {
        Kind::Link
    } else if metadata.is_dir() {
        Kind::Dir
    } else {
        Kind::File
    };
    Meta {
        kind,
        size: metadata.len(),
        modified: metadata.modified().ok().and_then(time::of_file),
    }
}
