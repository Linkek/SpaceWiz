//! Fast discovery of local drive roots and mounted storage.

use std::path::{Path, PathBuf};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Capacity {
    pub total: u64,
    pub free: u64,
}

impl Capacity {
    fn new(total: u64, free: u64) -> Option<Self> {
        (total > 0).then_some(Self {
            total,
            free: free.min(total),
        })
    }
}

#[derive(Clone, Debug)]
pub struct Volume {
    pub label: String,
    pub path: PathBuf,
    pub capacity: Option<Capacity>,
}

#[cfg(windows)]
pub fn list() -> Vec<Volume> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
        fn GetDriveTypeW(root: *const u16) -> u32;
    }

    // These calls inspect assigned roots and drive types without enumerating files,
    // querying free space, or requesting volume labels from removable media.
    let drives = unsafe { GetLogicalDrives() };
    (0..26)
        .filter(|index| drives & (1 << index) != 0)
        .filter_map(|index| {
            let letter = b'A' + index as u8;
            let root = [letter as u16, b':' as u16, b'\\' as u16, 0];
            // DRIVE_REMOVABLE, DRIVE_FIXED, DRIVE_CDROM, DRIVE_RAMDISK.
            let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
            matches!(drive_type, 2 | 3 | 5 | 6).then(|| Volume {
                label: format!("{}:", letter as char),
                path: PathBuf::from(format!("{}:\\", letter as char)),
                capacity: None,
            })
        })
        .collect()
}

/// Optional statistics for local storage. Call on a worker after publishing roots.
#[cfg(windows)]
pub fn capacity(path: &Path) -> Option<Capacity> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW};

    let root: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0;
    let mut total = 0;
    // SAFETY: root is NUL-terminated and the output pointers are writable.
    // DRIVE_FIXED avoids touching disconnected network or removable media.
    unsafe {
        if GetDriveTypeW(root.as_ptr()) != 3
            || GetDiskFreeSpaceExW(root.as_ptr(), &mut free, &mut total, std::ptr::null_mut()) == 0
        {
            return None;
        }
    }
    Capacity::new(total, free)
}

#[cfg(target_os = "linux")]
pub fn list() -> Vec<Volume> {
    std::fs::read("/proc/self/mountinfo")
        .map(|mounts| linux_mounts(&mounts))
        .unwrap_or_else(|_| vec![root_volume()])
}

#[cfg(target_os = "linux")]
fn linux_mounts(mounts: &[u8]) -> Vec<Volume> {
    use std::collections::HashSet;
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    let mut entries = Vec::new();
    for line in mounts.split(|byte| *byte == b'\n') {
        let fields: Vec<_> = line.split(|byte| *byte == b' ').collect();
        let Some(separator) = fields.iter().position(|field| *field == b"-") else {
            continue;
        };
        if separator < 6 || fields.len() <= separator + 2 {
            continue;
        }
        let path = PathBuf::from(OsString::from_vec(unescape_mount(fields[4])));
        let filesystem = fields[separator + 1];
        let source = fields[separator + 2];
        let root = fields[3];
        let identity = (fields[2].to_vec(), root.to_vec());
        if path == std::path::Path::new("/") {
            entries.push((path, identity));
            continue;
        }

        let pseudo = matches!(
            filesystem,
            b"proc"
                | b"sysfs"
                | b"devtmpfs"
                | b"devpts"
                | b"tmpfs"
                | b"ramfs"
                | b"cgroup"
                | b"cgroup2"
                | b"securityfs"
                | b"debugfs"
                | b"tracefs"
                | b"pstore"
                | b"configfs"
                | b"mqueue"
                | b"hugetlbfs"
                | b"autofs"
                | b"binfmt_misc"
                | b"fusectl"
                | b"fuse.portal"
                | b"fuse.gvfsd-fuse"
                | b"overlay"
                | b"squashfs"
                | b"nsfs"
                | b"efivarfs"
                | b"rpc_pipefs"
        );
        let obvious_storage = path.starts_with("/mnt")
            || path.starts_with("/media")
            || path.starts_with("/run/media");
        let storage = source.starts_with(b"/dev/")
            || filesystem == b"zfs"
            || matches!(filesystem, b"nfs" | b"nfs4" | b"cifs" | b"smb3")
            || filesystem.starts_with(b"fuse.")
            || obvious_storage;
        // A non-root filesystem subtree is generally a bind mount. Btrfs uses
        // this field for real subvolume mounts such as a separate /home.
        let subtree = root != b"/" && filesystem != b"btrfs";
        if !pseudo && storage && !subtree {
            entries.push((path, identity));
        }
    }
    entries.sort_by(|left, right| {
        left.0
            .as_os_str()
            .len()
            .cmp(&right.0.as_os_str().len())
            .then_with(|| left.0.cmp(&right.0))
    });
    let mut seen_filesystems = HashSet::new();
    let mut seen_paths = HashSet::new();
    let mut volumes = vec![root_volume()];
    seen_paths.insert(PathBuf::from("/"));
    for (path, identity) in entries {
        if !seen_filesystems.insert(identity) || !seen_paths.insert(path.clone()) {
            continue;
        }
        volumes.push(Volume {
            label: path.to_string_lossy().into_owned(),
            path,
            capacity: None,
        });
    }
    volumes
}

#[cfg(target_os = "linux")]
pub fn capacity(path: &Path) -> Option<Capacity> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    let mounts = std::fs::read("/proc/self/mountinfo").ok()?;
    if !local_linux_mount(&mounts, path) {
        return None;
    }
    let path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut statistics = std::mem::MaybeUninit::<libc::statvfs>::uninit();
    // SAFETY: path is NUL-terminated and statistics points to writable storage.
    if unsafe { libc::statvfs(path.as_ptr(), statistics.as_mut_ptr()) } != 0 {
        return None;
    }
    // SAFETY: statvfs returned success and initialized the output structure.
    let statistics = unsafe { statistics.assume_init() };
    Capacity::new(
        statistics.f_blocks.checked_mul(statistics.f_frsize)?,
        statistics.f_bavail.checked_mul(statistics.f_frsize)?,
    )
}

#[cfg(target_os = "linux")]
fn local_linux_mount(mounts: &[u8], path: &Path) -> bool {
    use std::os::unix::ffi::OsStrExt;

    mounts.split(|byte| *byte == b'\n').any(|line| {
        let fields: Vec<_> = line.split(|byte| *byte == b' ').collect();
        let Some(separator) = fields.iter().position(|field| *field == b"-") else {
            return false;
        };
        if separator < 6
            || fields.len() <= separator + 2
            || unescape_mount(fields[4]) != path.as_os_str().as_bytes()
        {
            return false;
        }
        let filesystem = fields[separator + 1];
        let source = fields[separator + 2];
        filesystem == b"zfs"
            || (source.starts_with(b"/dev/")
                && matches!(
                    filesystem,
                    b"ext2"
                        | b"ext3"
                        | b"ext4"
                        | b"xfs"
                        | b"btrfs"
                        | b"f2fs"
                        | b"vfat"
                        | b"exfat"
                        | b"ntfs"
                        | b"ntfs3"
                        | b"hfsplus"
                ))
    })
}

#[cfg(target_os = "linux")]
fn unescape_mount(value: &[u8]) -> Vec<u8> {
    let mut decoded = Vec::with_capacity(value.len());
    let mut index = 0;
    while index < value.len() {
        if value[index] == b'\\'
            && value
                .get(index + 1..index + 4)
                .is_some_and(|octal| octal.iter().all(|byte| matches!(byte, b'0'..=b'7')))
        {
            let byte = (value[index + 1] - b'0') as u16 * 64
                + (value[index + 2] - b'0') as u16 * 8
                + (value[index + 3] - b'0') as u16;
            if let Ok(byte) = u8::try_from(byte) {
                decoded.push(byte);
                index += 4;
                continue;
            }
        }
        decoded.push(value[index]);
        index += 1;
    }
    decoded
}

#[cfg(target_os = "macos")]
pub fn list() -> Vec<Volume> {
    let mut volumes = vec![root_volume()];
    for (path, capacity) in cached_macos_mounts() {
        if path == Path::new("/") {
            volumes[0].capacity = capacity;
        } else if path == Path::new("/System/Volumes/Data")
            || path.parent() == Some(Path::new("/Volumes"))
        {
            volumes.push(Volume {
                label: if path == Path::new("/System/Volumes/Data") {
                    "Data volume".into()
                } else {
                    path.file_name()
                        .unwrap_or(path.as_os_str())
                        .to_string_lossy()
                        .into_owned()
                },
                path,
                capacity,
            });
        }
    }
    volumes
}

#[cfg(target_os = "macos")]
pub fn capacity(path: &Path) -> Option<Capacity> {
    cached_macos_mounts()
        .into_iter()
        .find(|(mount, _)| mount == path)
        .and_then(|(_, capacity)| capacity)
}

#[cfg(target_os = "macos")]
fn cached_macos_mounts() -> Vec<(PathBuf, Option<Capacity>)> {
    use std::ffi::{CStr, OsString};
    use std::os::unix::ffi::OsStringExt;
    use std::sync::Mutex;

    // getmntinfo uses shared storage, so copy its records while holding the lock.
    static MOUNTS: Mutex<()> = Mutex::new(());
    let _guard = MOUNTS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let mut mounts = std::ptr::null_mut();
    // SAFETY: mounts receives the library-owned array. MNT_NOWAIT requests cached
    // statistics and does not refresh potentially slow or disconnected volumes.
    let count = unsafe { libc::getmntinfo(&mut mounts, libc::MNT_NOWAIT) };
    if count <= 0 || mounts.is_null() {
        return Vec::new();
    }
    // SAFETY: getmntinfo returned count initialized records, valid until its next call.
    unsafe { std::slice::from_raw_parts(mounts, count as usize) }
        .iter()
        .map(|mount| {
            // SAFETY: f_mntonname is a NUL-terminated mount path in each successful record.
            let path = unsafe { CStr::from_ptr(mount.f_mntonname.as_ptr()) }.to_bytes();
            let capacity = if mount.f_flags & libc::MNT_LOCAL as u32 != 0 {
                mount
                    .f_blocks
                    .checked_mul(mount.f_bsize as u64)
                    .zip(mount.f_bavail.checked_mul(mount.f_bsize as u64))
                    .and_then(|(total, free)| Capacity::new(total, free))
            } else {
                None
            };
            (PathBuf::from(OsString::from_vec(path.to_vec())), capacity)
        })
        .collect()
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn capacity(_path: &Path) -> Option<Capacity> {
    None
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
pub fn list() -> Vec<Volume> {
    vec![root_volume()]
}

#[cfg(not(windows))]
fn root_volume() -> Volume {
    Volume {
        label: "Filesystem /".into(),
        path: PathBuf::from("/"),
        capacity: None,
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStrExt;

    #[test]
    fn discovers_storage_and_filters_pseudo_bind_and_duplicate_mounts() {
        let mounts = b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
            2 1 0:1 / /proc rw - proc proc rw\n\
            3 1 8:1 / /mnt/root-copy rw - ext4 /dev/sda1 rw\n\
            4 1 8:1 /home/user /mnt/bind rw - ext4 /dev/sda1 rw\n\
            5 1 8:2 / /media/Big\\040Disk rw - exfat /dev/sdb1 rw\n\
            6 1 0:2 / /mnt/tmp rw - tmpfs tmpfs rw\n\
            7 1 0:3 /@home /home rw - btrfs /dev/nvme0n1p2 rw\n";
        let volumes = linux_mounts(mounts);
        let paths: Vec<_> = volumes.iter().map(|volume| volume.path.as_path()).collect();
        assert_eq!(
            paths,
            [
                std::path::Path::new("/"),
                std::path::Path::new("/home"),
                std::path::Path::new("/media/Big Disk")
            ]
        );
    }

    #[test]
    fn preserves_non_utf8_names_and_mount_escapes() {
        let volumes = linux_mounts(b"1 0 8:2 / /media/a\\134b\\377 rw - ext4 /dev/sdb1 rw\n");
        assert_eq!(volumes[1].path.as_os_str().as_bytes(), b"/media/a\\b\xff");
        assert_eq!(unescape_mount(b"bad\\999\\777"), b"bad\\999\\777");
    }

    #[test]
    fn unreadable_or_malformed_mounts_still_offer_root() {
        assert_eq!(
            linux_mounts(b"invalid\n1 2 - ext4\n")[0].path,
            PathBuf::from("/")
        );
    }

    #[test]
    fn capacity_queries_exclude_remote_and_virtual_mounts() {
        let mounts = b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
            2 1 0:2 / /mnt/network rw - nfs server:/share rw\n\
            3 1 0:3 / /mnt/ssh rw - fuse.sshfs user@host:/ rw\n\
            4 1 0:4 / /mnt/tmp rw - tmpfs tmpfs rw\n\
            5 1 8:2 / /media/Big\\040Disk rw - exfat /dev/sdb1 rw\n";
        assert!(local_linux_mount(mounts, Path::new("/")));
        assert!(local_linux_mount(mounts, Path::new("/media/Big Disk")));
        for path in ["/mnt/network", "/mnt/ssh", "/mnt/tmp", "/missing"] {
            assert!(!local_linux_mount(mounts, Path::new(path)));
        }
    }
}

#[cfg(test)]
mod capacity_tests {
    use super::*;

    #[test]
    fn rejects_empty_capacity_and_clamps_available_bytes() {
        assert_eq!(Capacity::new(0, 0), None);
        assert_eq!(
            Capacity::new(100, 140),
            Some(Capacity {
                total: 100,
                free: 100
            })
        );
        assert_eq!(
            Capacity::new(100, 30),
            Some(Capacity {
                total: 100,
                free: 30
            })
        );
    }
}
