use super::{DirectoryTask, NodeKind, ScanRoot};
use std::ffi::{OsStr, OsString};
use std::fs::{File, OpenOptions};
use std::io;
use std::mem::{offset_of, size_of};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::path::{Component, Path};
use std::ptr::{null, null_mut};
use windows_sys::Wdk::Foundation::OBJECT_ATTRIBUTES;
use windows_sys::Wdk::Storage::FileSystem::{
    FILE_DIRECTORY_FILE, FILE_FULL_DIR_INFORMATION, FILE_OPEN, FILE_OPEN_REPARSE_POINT,
    FILE_SYNCHRONOUS_IO_NONALERT, FileFullDirectoryInformation, NtCreateFile, NtQueryDirectoryFile,
};
use windows_sys::Win32::Foundation::{
    OBJ_DONT_REPARSE, RtlNtStatusToDosError, STATUS_NO_MORE_FILES, STATUS_NO_SUCH_FILE,
    UNICODE_STRING,
};
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_REPARSE_POINT, FILE_LIST_DIRECTORY, FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, SYNCHRONIZE,
};
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;

const ACCESS: u32 = FILE_LIST_DIRECTORY | FILE_READ_ATTRIBUTES | SYNCHRONIZE;
const SHARE: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

pub(super) fn open_root(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .access_mode(ACCESS)
        .share_mode(SHARE)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)
}

pub(super) fn open_task(root: &ScanRoot, task: &DirectoryTask) -> io::Result<File> {
    let path = task
        .path
        .strip_prefix(&root.path)
        .expect("queued descendant");
    if path.as_os_str().is_empty() {
        return root.directory.try_clone();
    }
    let mut name: Vec<u16> = path.as_os_str().encode_wide().collect();
    let length = u16::try_from(name.len() * 2)
        .map_err(|_| io::Error::other("Directory name exceeds the NT path limit"))?;
    let name = UNICODE_STRING {
        Length: length,
        MaximumLength: length,
        Buffer: name.as_mut_ptr(),
    };
    let attributes = OBJECT_ATTRIBUTES {
        Length: size_of::<OBJECT_ATTRIBUTES>() as u32,
        RootDirectory: root.directory.as_raw_handle(),
        ObjectName: &name,
        Attributes: OBJ_DONT_REPARSE,
        ..Default::default()
    };
    let mut handle = null_mut();
    let mut result = IO_STATUS_BLOCK::default();
    // The UTF-16 backing allocation and root handle outlive this synchronous
    // open. Never redirect a queued relative name through a reparse point.
    let status = unsafe {
        NtCreateFile(
            &mut handle,
            ACCESS,
            &attributes,
            &mut result,
            null(),
            0,
            SHARE,
            FILE_OPEN,
            FILE_DIRECTORY_FILE | FILE_OPEN_REPARSE_POINT | FILE_SYNCHRONOUS_IO_NONALERT,
            null(),
            0,
        )
    };
    if status < 0 {
        return Err(nt_error(status));
    }
    // NtCreateFile returned one owned handle.
    Ok(unsafe { File::from_raw_handle(handle) })
}

fn nt_error(status: i32) -> io::Error {
    io::Error::from_raw_os_error(unsafe { RtlNtStatusToDosError(status) } as i32)
}

pub(super) fn visit(
    file: &File,
    mut entry: impl FnMut(&OsStr, io::Result<(NodeKind, u64)>) -> bool,
) -> io::Result<()> {
    // FILE_FULL_DIR_INFORMATION requires 8-byte alignment. This information
    // class includes sizes and reparse tags and is also supported by SMB.
    let mut buffer = vec![0u64; 2048];
    let mut restart = true;
    loop {
        let mut result = IO_STATUS_BLOCK::default();
        let capacity = std::mem::size_of_val(buffer.as_slice());
        // Both root and child handles use synchronous I/O.
        let status = unsafe {
            NtQueryDirectoryFile(
                file.as_raw_handle(),
                null_mut(),
                None,
                null(),
                &mut result,
                buffer.as_mut_ptr().cast(),
                capacity as u32,
                FileFullDirectoryInformation,
                false,
                null(),
                restart,
            )
        };
        if status == STATUS_NO_MORE_FILES || (restart && status == STATUS_NO_SUCH_FILE) {
            return Ok(());
        }
        restart = false;
        if status < 0 {
            return Err(nt_error(status));
        }
        if result.Information == 0 || result.Information > capacity {
            return Err(invalid_record());
        }
        // The initialized allocation contains at least Information bytes.
        let mut bytes =
            unsafe { std::slice::from_raw_parts(buffer.as_ptr().cast::<u8>(), result.Information) };
        loop {
            let (following, name, kind, size) = parse_record(bytes)?;
            if name != "." && name != ".." {
                if Path::new(&name).components().next() != Some(Component::Normal(&name)) {
                    return Err(invalid_record());
                }
                if !entry(&name, Ok((kind, size))) {
                    return Ok(());
                }
            }
            if following == 0 {
                break;
            }
            bytes = &bytes[following..];
        }
    }
}

fn invalid_record() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        "Invalid directory entry returned by the filesystem",
    )
}

fn parse_record(bytes: &[u8]) -> io::Result<(usize, OsString, NodeKind, u64)> {
    type Record = FILE_FULL_DIR_INFORMATION;
    const NAME: usize = offset_of!(Record, FileName);
    if bytes.len() < NAME {
        return Err(invalid_record());
    }
    let field = |at| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
    let next = field(offset_of!(Record, NextEntryOffset)) as usize;
    let length = field(offset_of!(Record, FileNameLength)) as usize;
    let end = NAME.checked_add(length).ok_or_else(invalid_record)?;
    if length == 0
        || !length.is_multiple_of(2)
        || end > bytes.len()
        || (next != 0 && (next < end || next >= bytes.len() || !next.is_multiple_of(8)))
    {
        return Err(invalid_record());
    }
    // Every bit pattern is a valid u16. Verify the filename is aligned before
    // handing its UTF-16 units (including unpaired surrogates) to OsString.
    let (leading, units, trailing) = unsafe { bytes[NAME..end].align_to::<u16>() };
    if !leading.is_empty() || !trailing.is_empty() {
        return Err(invalid_record());
    }
    let name = OsString::from_wide(units);
    let attributes = field(offset_of!(Record, FileAttributes));
    let directory = attributes & FILE_ATTRIBUTE_DIRECTORY != 0;
    // MS-FSCC FileFullDirectoryInformation stores the reparse tag in EaSize.
    let surrogate = field(offset_of!(Record, EaSize)) & 0x2000_0000 != 0;
    if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0 && (directory || surrogate) {
        return Ok((next, name, NodeKind::Symlink, 0));
    }
    if directory {
        return Ok((next, name, NodeKind::Directory, 0));
    }
    let at = offset_of!(Record, EndOfFile);
    let size = i64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
    Ok((next, name, NodeKind::File, size.max(0) as u64))
}
