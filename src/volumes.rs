//! Fast discovery of local and network storage from mount records.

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
    pub is_network: bool,
    /// The cached UNC target of a mapped Windows drive, when available.
    pub network_path: Option<PathBuf>,
}

#[cfg(windows)]
pub fn polling_reason(path: &Path) -> Option<&'static str> {
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::GetDriveTypeW;

    let Some(Component::Prefix(prefix)) = path.components().next() else {
        return None;
    };
    let remote = match prefix.kind() {
        Prefix::UNC(..) | Prefix::VerbatimUNC(..) => true,
        Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
            let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
            // SAFETY: root is a NUL-terminated drive root.
            unsafe { GetDriveTypeW(root.as_ptr()) == DRIVE_REMOTE }
        }
        _ => false,
    };
    remote.then_some("This location uses a network filesystem.")
}

#[cfg(target_os = "linux")]
pub fn polling_reason(path: &Path) -> Option<&'static str> {
    let Ok(mounts) = std::fs::read("/proc/self/mountinfo") else {
        return Some("Mount information is unavailable for safe recursive watching.");
    };
    if let Some(reason) = linux_polling_reason(&mounts, path) {
        return Some(reason);
    }
    // Resolve parent aliases (for example a symlink to /mnt) before comparing
    // mount boundaries. This only classifies the location. The scanner still
    // uses the original user-selected path with its no-follow traversal.
    let resolved = path
        .parent()
        .and_then(|parent| Some(std::fs::canonicalize(parent).ok()?.join(path.file_name()?)));
    linux_polling_reason(&mounts, resolved.as_deref().unwrap_or(path))
}

#[cfg(target_os = "linux")]
fn linux_polling_reason(mounts: &[u8], path: &Path) -> Option<&'static str> {
    if mountinfo_entries(mounts).any(|mount| {
        path.starts_with(&mount.path)
            && (mount.is_network() || matches!(mount.filesystem, b"9p" | b"drvfs"))
    }) {
        Some("This location uses a network or shared filesystem.")
    } else if mountinfo_entries(mounts)
        .any(|mount| mount.path != path && mount.path.starts_with(path))
    {
        // The inotify backend's recursive registration would descend into
        // mounted filesystems the scanner deliberately excludes.
        Some("This location contains other mounted filesystems.")
    } else {
        None
    }
}

#[cfg(target_os = "macos")]
pub fn polling_reason(path: &Path) -> Option<&'static str> {
    cached_macos_mounts()
        .iter()
        .any(|mount| mount.is_network && path.starts_with(&mount.path))
        .then_some("This location uses a network filesystem.")
}

#[cfg(windows)]
use windows_sys::Win32::System::WindowsProgramming::{
    DRIVE_CDROM, DRIVE_FIXED, DRIVE_RAMDISK, DRIVE_REMOTE, DRIVE_REMOVABLE,
};

#[cfg(windows)]
pub fn list() -> Vec<Volume> {
    use windows_sys::Win32::Storage::FileSystem::{GetDriveTypeW, GetLogicalDrives};

    // SAFETY: this reads the current session's assigned drive letters.
    let drives = unsafe { GetLogicalDrives() };
    windows_volumes(
        drives,
        |letter| {
            let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
            // SAFETY: root is a NUL-terminated drive root, for example C:\.
            unsafe { GetDriveTypeW(root.as_ptr()) }
        },
        cached_network_path,
    )
}

#[cfg(windows)]
fn windows_volumes(
    drives: u32,
    mut drive_type: impl FnMut(u8) -> u32,
    mut network_path: impl FnMut(u8) -> Option<PathBuf>,
) -> Vec<Volume> {
    (0..26)
        .filter(|index| drives & (1 << index) != 0)
        .filter_map(|index| {
            let letter = b'A' + index as u8;
            let is_network = match drive_type(letter) {
                DRIVE_REMOTE => true,
                DRIVE_FIXED | DRIVE_REMOVABLE | DRIVE_CDROM | DRIVE_RAMDISK => false,
                _ => return None,
            };
            let label = char::from(letter);
            Some(Volume {
                label: format!("{label}:"),
                path: PathBuf::from(format!("{label}:\\")),
                capacity: None,
                is_network,
                network_path: is_network.then(|| network_path(letter)).flatten(),
            })
        })
        .collect()
}

#[cfg(windows)]
fn cached_network_path(letter: u8) -> Option<PathBuf> {
    use std::ptr::null_mut;
    use windows_sys::Win32::Foundation::ERROR_SUCCESS;
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows_sys::core::w;

    // Persistent mappings store this value in the local per-user registry. A
    // temporary mapping can still be listed by letter without querying its provider.
    let key: Vec<_> = format!("Network\\{}", char::from(letter))
        .encode_utf16()
        .chain(Some(0))
        .collect();
    let mut buffer = [0u16; 1024];
    let mut bytes = size_of_val(&buffer) as u32;
    // SAFETY: key and value names are terminated, and buffer has room for bytes bytes.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            key.as_ptr(),
            w!("RemotePath"),
            RRF_RT_REG_SZ,
            null_mut(),
            buffer.as_mut_ptr().cast(),
            &mut bytes,
        )
    };
    if status != ERROR_SUCCESS || !bytes.is_multiple_of(2) {
        return None;
    }
    let value = buffer.get(..(bytes / 2) as usize)?.strip_suffix(&[0])?;
    unc_network_path(&String::from_utf16(value).ok()?)
}

#[cfg(windows)]
fn unc_network_path(value: &str) -> Option<PathBuf> {
    use std::path::{Component, Prefix};

    if value.contains(':') || value.chars().any(char::is_control) {
        return None;
    }
    let path = PathBuf::from(value);
    if matches!(
        path.components().next(),
        Some(Component::Prefix(prefix))
            if matches!(prefix.kind(), Prefix::UNC(server, share) if !server.is_empty() && !share.is_empty())
    ) {
        Some(path)
    } else {
        None
    }
}

/// Optional statistics for local storage. Call on a worker after publishing roots.
#[cfg(windows)]
pub fn capacity(path: &Path) -> Option<Capacity> {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Component, Prefix};
    use windows_sys::Win32::Storage::FileSystem::{GetDiskFreeSpaceExW, GetDriveTypeW};

    let mut components = path.components();
    if !matches!(
        (components.next(), components.next(), components.next()),
        (Some(Component::Prefix(prefix)), Some(Component::RootDir), None)
            if matches!(prefix.kind(), Prefix::Disk(_))
    ) {
        return None;
    }
    let root: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut free = 0;
    let mut total = 0;
    // SAFETY: root is NUL-terminated and the output pointers are writable.
    // DRIVE_FIXED avoids touching disconnected network or removable media.
    unsafe {
        if GetDriveTypeW(root.as_ptr()) != DRIVE_FIXED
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
struct LinuxMount<'a> {
    path: PathBuf,
    device: &'a [u8],
    root: &'a [u8],
    filesystem: &'a [u8],
    source: &'a [u8],
}

#[cfg(target_os = "linux")]
impl LinuxMount<'_> {
    fn is_network(&self) -> bool {
        network_filesystem(self.filesystem)
            || (matches!(self.filesystem, b"9p" | b"drvfs")
                && (self.source.starts_with(b"//") || self.source.starts_with(b"\\134\\134")))
            || (self.filesystem == b"fuse"
                && [b"sshfs#".as_slice(), b"curlftpfs#", b"davfs#"]
                    .iter()
                    .any(|prefix| self.source.starts_with(prefix)))
    }
}

#[cfg(target_os = "linux")]
fn mountinfo_entries(mounts: &[u8]) -> impl Iterator<Item = LinuxMount<'_>> {
    use std::ffi::OsString;
    use std::os::unix::ffi::OsStringExt;

    mounts.split(|byte| *byte == b'\n').filter_map(|line| {
        let fields: Vec<_> = line.split(|byte| *byte == b' ').collect();
        let separator = fields.iter().position(|field| *field == b"-")?;
        if separator < 6 || fields.len() <= separator + 2 {
            return None;
        }
        let path = PathBuf::from(OsString::from_vec(unescape_mount(fields[4])));
        if !path.is_absolute() {
            return None;
        }
        Some(LinuxMount {
            path,
            device: fields[2],
            root: fields[3],
            filesystem: fields[separator + 1],
            source: fields[separator + 2],
        })
    })
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn network_filesystem(filesystem: &[u8]) -> bool {
    matches!(
        filesystem.strip_prefix(b"fuse.").unwrap_or(filesystem),
        b"nfs"
            | b"nfs4"
            | b"cifs"
            | b"smbfs"
            | b"smb3"
            | b"smbnetfs"
            | b"afpfs"
            | b"sshfs"
            | b"davfs"
            | b"davfs2"
            | b"webdav"
            | b"curlftpfs"
            | b"rclone"
            | b"s3fs"
            | b"gcsfuse"
            | b"ceph"
            | b"glusterfs"
            | b"afs"
            | b"coda"
            | b"lustre"
            | b"orangefs"
    )
}

#[cfg(target_os = "linux")]
fn linux_mounts(mounts: &[u8]) -> Vec<Volume> {
    use std::collections::HashSet;

    let mut entries = Vec::new();
    let mut root_volume = root_volume();
    let mut seen_filesystems = HashSet::new();
    for mount in mountinfo_entries(mounts) {
        let is_network = mount.is_network();
        let LinuxMount {
            path,
            device,
            root,
            filesystem,
            source,
        } = mount;
        let identity = (device, root);
        if path == Path::new("/") {
            root_volume.is_network |= is_network;
            seen_filesystems.insert(identity);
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
            || is_network
            || filesystem.starts_with(b"fuse.")
            || obvious_storage;
        // Local subtrees are usually bind mounts. Btrfs and remote shares use
        // the root field for mountable subvolumes and exported subdirectories.
        let subtree = root != b"/" && filesystem != b"btrfs" && !is_network;
        if !pseudo && storage && !subtree {
            entries.push((path, identity, is_network));
        }
    }
    entries.sort_by(|left, right| {
        left.0
            .as_os_str()
            .len()
            .cmp(&right.0.as_os_str().len())
            .then_with(|| left.0.cmp(&right.0))
            .then_with(|| right.2.cmp(&left.2))
    });
    let mut seen_paths = HashSet::new();
    let mut volumes = vec![root_volume];
    for (path, identity, is_network) in entries {
        if !seen_paths.insert(path.clone()) || !seen_filesystems.insert(identity) {
            continue;
        }
        volumes.push(Volume {
            label: path.to_string_lossy().into_owned(),
            path,
            capacity: None,
            is_network,
            network_path: None,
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
    let mut local = false;
    for mount in mountinfo_entries(mounts).filter(|mount| path.starts_with(&mount.path)) {
        // Resolving a nested mount still requires traversing its parent mount.
        if mount.is_network() {
            return false;
        }
        if mount.path != path {
            continue;
        }
        local = mount.filesystem == b"zfs"
            || (mount.source.starts_with(b"/dev/")
                && matches!(
                    mount.filesystem,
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
                ));
        if !local {
            return false;
        }
    }
    local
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
    macos_volumes(cached_macos_mounts())
}

#[cfg(target_os = "macos")]
fn macos_volumes(mounts: Vec<Volume>) -> Vec<Volume> {
    let mut volumes = vec![root_volume()];
    for volume in mounts {
        let is_root = volume.path == Path::new("/");
        if !is_root
            && !volume.is_network
            && volume.path != Path::new("/System/Volumes/Data")
            && volume.path.parent() != Some(Path::new("/Volumes"))
        {
            continue;
        }
        if let Some(existing) = volumes
            .iter_mut()
            .find(|existing| existing.path == volume.path)
        {
            if volume.is_network || (is_root && !existing.is_network) {
                *existing = volume;
            }
        } else {
            volumes.push(volume);
        }
    }
    volumes
}

#[cfg(target_os = "macos")]
pub fn capacity(path: &Path) -> Option<Capacity> {
    macos_volumes(cached_macos_mounts())
        .into_iter()
        .find(|volume| volume.path == path)
        .and_then(|volume| volume.capacity)
}

#[cfg(target_os = "macos")]
fn macos_mount(
    path: PathBuf,
    filesystem: &[u8],
    flags: u32,
    capacity: Option<Capacity>,
) -> Option<Volume> {
    if matches!(
        filesystem,
        b"autofs" | b"devfs" | b"fdesc" | b"volfs" | b"kernfs" | b"procfs"
    ) {
        return None;
    }
    let is_network = network_filesystem(filesystem) || flags & libc::MNT_LOCAL as u32 == 0;
    let label = if path == Path::new("/") {
        "Filesystem /".into()
    } else if path == Path::new("/System/Volumes/Data") {
        "Data volume".into()
    } else if is_network && path.parent() != Some(Path::new("/Volumes")) {
        path.to_string_lossy().into_owned()
    } else {
        path.file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned()
    };
    Some(Volume {
        label,
        path,
        capacity: if is_network { None } else { capacity },
        is_network,
        network_path: None,
    })
}

#[cfg(target_os = "macos")]
fn cached_macos_mounts() -> Vec<Volume> {
    use std::ffi::{CStr, OsString};
    use std::os::unix::ffi::OsStringExt;

    // getfsstat writes into caller-owned storage. Other libraries can read the
    // mount table concurrently without invalidating the records we iterate.
    // MNT_NOWAIT requests cached statistics, including for disconnected mounts.
    let count = unsafe { libc::getfsstat(std::ptr::null_mut(), 0, libc::MNT_NOWAIT) };
    if count <= 0 {
        return Vec::new();
    }
    let capacity = count as usize + 8;
    let Ok(bytes) = i32::try_from(capacity * size_of::<libc::statfs>()) else {
        return Vec::new();
    };
    let mut mounts: Vec<libc::statfs> = Vec::with_capacity(capacity);
    // SAFETY: bytes is the allocated capacity in bytes. Only initialized
    // entries returned by this call are made visible through the vector.
    let read = unsafe { libc::getfsstat(mounts.as_mut_ptr(), bytes, libc::MNT_NOWAIT) };
    if read < 0 || read as usize > capacity {
        return Vec::new();
    }
    unsafe { mounts.set_len(read as usize) };
    mounts
        .iter()
        .filter_map(|mount| {
            // SAFETY: each cached record provides NUL-terminated mount path and type fields.
            let (path, filesystem) = unsafe {
                (
                    CStr::from_ptr(mount.f_mntonname.as_ptr()).to_bytes(),
                    CStr::from_ptr(mount.f_fstypename.as_ptr()).to_bytes(),
                )
            };
            let capacity = mount
                .f_blocks
                .checked_mul(mount.f_bsize as u64)
                .zip(mount.f_bavail.checked_mul(mount.f_bsize as u64))
                .and_then(|(total, free)| Capacity::new(total, free));
            macos_mount(
                PathBuf::from(OsString::from_vec(path.to_vec())),
                filesystem,
                mount.f_flags,
                capacity,
            )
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
        is_network: false,
        network_path: None,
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

    #[test]
    fn remote_subtrees_are_visible_without_exposing_sources_or_duplicate_aliases() {
        let mounts = b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
            2 1 0:10 /team /srv/team rw - cifs //files/company rw\n\
            3 1 0:10 /team /srv/team-duplicate rw - cifs //files/company rw\n\
            4 1 0:10 /archive /mnt/archive rw - cifs //files/company rw\n\
            5 1 0:11 / /net/nfs rw - nfs4 files:/backups rw\n\
            6 1 0:12 / /home/user/remote\\040files rw - fuse.sshfs user@private-host:/ rw\n\
            7 1 0:13 / /mnt/c rw - 9p C:\\134 rw,aname=drvfs\n\
            8 1 0:14 / /network/share rw - 9p \\134\\134host\\134share rw,aname=drvfs\n\
            9 1 0:15 / /usr/lib/wsl/drivers ro - 9p drivers ro\n";
        let volumes = linux_mounts(mounts);
        for path in [
            "/srv/team",
            "/mnt/archive",
            "/net/nfs",
            "/home/user/remote files",
            "/network/share",
        ] {
            let volume = volumes
                .iter()
                .find(|volume| volume.path == Path::new(path))
                .unwrap();
            assert!(volume.is_network);
            assert_eq!(volume.label, path);
            assert!(volume.capacity.is_none() && volume.network_path.is_none());
        }
        for path in ["/", "/mnt/c"] {
            assert!(
                volumes
                    .iter()
                    .any(|volume| volume.path == Path::new(path) && !volume.is_network)
            );
        }
        for excluded in ["/srv/team-duplicate", "/usr/lib/wsl/drivers"] {
            assert!(
                !volumes
                    .iter()
                    .any(|volume| volume.path == Path::new(excluded))
            );
        }
    }

    #[test]
    fn capacity_skips_overmounted_and_nested_remote_paths() {
        let mounts = b"1 0 8:1 / / rw - ext4 /dev/sda1 rw\n\
            2 1 8:2 / /mnt/nas rw - ext4 /dev/sda2 rw\n\
            3 2 0:2 / /mnt/nas rw - nfs files:/share rw\n\
            4 3 8:3 / /mnt/nas/nested rw - ext4 /dev/sda3 rw\n";
        assert!(local_linux_mount(mounts, Path::new("/")));
        assert!(!local_linux_mount(mounts, Path::new("/mnt/nas")));
        assert!(!local_linux_mount(mounts, Path::new("/mnt/nas/nested")));
        assert!(
            linux_mounts(mounts)
                .iter()
                .any(|volume| volume.path == Path::new("/mnt/nas") && volume.is_network)
        );
    }
}

#[cfg(all(test, windows))]
mod windows_tests {
    use super::*;

    #[test]
    fn assigned_network_drives_are_listed_without_looking_up_local_letters() {
        let mut looked_up = Vec::new();
        let drives = (1 << (b'C' - b'A')) | (1 << (b'Y' - b'A')) | (1 << (b'Z' - b'A'));
        let volumes = windows_volumes(
            drives,
            |letter| match letter {
                b'C' => DRIVE_FIXED,
                b'Y' | b'Z' => DRIVE_REMOTE,
                _ => panic!("unassigned drive {letter}"),
            },
            |letter| {
                looked_up.push(letter);
                (letter == b'Z').then(|| PathBuf::from(r"\\files\share\subdir"))
            },
        );
        assert_eq!(looked_up, [b'Y', b'Z']);
        assert_eq!(
            volumes
                .iter()
                .map(|volume| volume.label.as_str())
                .collect::<Vec<_>>(),
            ["C:", "Y:", "Z:"]
        );
        assert!(!volumes[0].is_network);
        assert!(volumes[1].is_network && volumes[1].network_path.is_none());
        assert!(volumes[2].is_network && volumes[2].capacity.is_none());
        assert_eq!(volumes[2].path, Path::new(r"Z:\"));
        assert_eq!(
            volumes[2].network_path.as_deref(),
            Some(Path::new(r"\\files\share\subdir"))
        );
    }

    #[test]
    fn cached_targets_only_accept_normal_unc_paths() {
        let target = r"\\files\Project Data\subdir";
        assert_eq!(unc_network_path(target), Some(PathBuf::from(target)));
        for invalid in [
            r"Z:\",
            r"\\files",
            r"\\?\UNC\files\share",
            r"\\.\PhysicalDrive0",
            r"smb://user:pass@files/share",
            "\\\\files\\bad\nname",
        ] {
            assert!(unc_network_path(invalid).is_none());
        }
        assert_eq!(capacity(Path::new(target)), None);
    }
}

#[cfg(all(test, target_os = "macos"))]
mod macos_tests {
    use super::*;

    #[test]
    fn cached_remote_mounts_keep_nested_paths_and_discard_capacity() {
        let local = libc::MNT_LOCAL as u32;
        let size = Capacity::new(100, 40);
        let volumes = macos_volumes(
            [
                ("/", b"apfs".as_slice(), local),
                ("/System/Volumes/Data", b"apfs", local),
                ("/Volumes/Backup", b"apfs", local),
                ("/Volumes/Files", b"smbfs", 0),
                ("/nested/NFS/Subdir", b"nfs", 0),
                ("/nested/NFS/Subdir", b"nfs", 0),
                ("/work/ssh", b"sshfs", local),
                ("/System/Volumes/Data/home", b"autofs", 0),
            ]
            .into_iter()
            .filter_map(|(path, filesystem, flags)| {
                macos_mount(path.into(), filesystem, flags, size)
            })
            .collect(),
        );
        assert_eq!(volumes.len(), 6);
        assert_eq!(volumes[1].label, "Data volume");
        assert_eq!(volumes[2].label, "Backup");
        assert!(
            volumes[..3]
                .iter()
                .all(|volume| !volume.is_network && volume.capacity == size)
        );
        assert_eq!(volumes[4].label, "/nested/NFS/Subdir");
        assert!(
            volumes[3..]
                .iter()
                .all(|volume| volume.is_network && volume.capacity.is_none())
        );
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
