//! Fast discovery of local drive roots and mounted storage.

use std::path::PathBuf;

#[derive(Clone, Debug)]
pub struct Volume {
    pub label: String,
    pub path: PathBuf,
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
            })
        })
        .collect()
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
        });
    }
    volumes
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
    use std::os::unix::fs::MetadataExt;

    let mut volumes = vec![root_volume()];
    let data = PathBuf::from("/System/Volumes/Data");
    if data.is_dir() {
        volumes.push(Volume {
            label: "Data volume".into(),
            path: data,
        });
    }
    let mount_directory_device = std::fs::metadata("/Volumes")
        .map(|metadata| metadata.dev())
        .ok();
    if let Ok(entries) = std::fs::read_dir("/Volumes") {
        let mut mounted: Vec<_> = entries
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .filter(|entry| {
                entry
                    .metadata()
                    .is_ok_and(|metadata| Some(metadata.dev()) != mount_directory_device)
            })
            .map(|entry| Volume {
                label: entry.file_name().to_string_lossy().into_owned(),
                path: entry.path(),
            })
            .collect();
        mounted.sort_by(|left, right| left.path.cmp(&right.path));
        volumes.extend(mounted);
    }
    volumes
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
}
