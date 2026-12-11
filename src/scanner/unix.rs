use super::{DirectoryTask, NodeKind, ScanRoot};
use rustix::fs::{self, AtFlags, Dir, FileType, Mode, OFlags};
use std::ffi::{CStr, OsStr};
use std::fs::File;
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const DIRECTORY: OFlags = OFlags::RDONLY
    .union(OFlags::DIRECTORY)
    .union(OFlags::NOFOLLOW)
    .union(OFlags::CLOEXEC);

pub(super) fn open_root(path: &Path) -> io::Result<File> {
    Ok(fs::open(path, DIRECTORY, Mode::empty())?.into())
}

pub(super) struct Boundary {
    pub(super) device: fs::Dev,
    #[cfg(target_os = "linux")]
    mount: MountId,
}

impl Boundary {
    pub(super) fn new(file: &File) -> io::Result<Self> {
        Ok(Self {
            device: fs::fstat(file)?.st_dev,
            #[cfg(target_os = "linux")]
            mount: MountId::root(file)?,
        })
    }

    pub(super) fn excludes(&self, file: &File) -> io::Result<bool> {
        let foreign_device = fs::fstat(file)?.st_dev != self.device;
        #[cfg(target_os = "linux")]
        return Ok(foreign_device || self.mount.excludes(file)?);
        #[cfg(not(target_os = "linux"))]
        Ok(foreign_device)
    }
}

#[cfg(target_os = "linux")]
enum MountId {
    Statx(u64),
    Proc(u64),
}

#[cfg(target_os = "linux")]
impl MountId {
    fn root(file: &File) -> io::Result<Self> {
        use fs::StatxFlags;
        if let Ok(stat) = fs::statx(file, "", AtFlags::EMPTY_PATH, StatxFlags::MNT_ID)
            && stat.stx_mask & StatxFlags::MNT_ID.bits() != 0
        {
            return Ok(Self::Statx(stat.stx_mnt_id));
        }
        Ok(Self::Proc(Self::from_proc(file)?))
    }

    fn from_proc(file: &File) -> io::Result<u64> {
        use std::os::fd::AsRawFd;
        let info = std::fs::read_to_string(format!("/proc/self/fdinfo/{}", file.as_raw_fd()))?;
        info.lines()
            .find_map(|line| line.strip_prefix("mnt_id:")?.trim().parse().ok())
            .ok_or_else(|| io::Error::other("Kernel did not report the directory's mount ID"))
    }

    fn excludes(&self, file: &File) -> io::Result<bool> {
        match *self {
            Self::Statx(id) => {
                let stat = fs::statx(file, "", AtFlags::EMPTY_PATH, fs::StatxFlags::MNT_ID)?;
                Ok(stat.stx_mask & fs::StatxFlags::MNT_ID.bits() == 0 || stat.stx_mnt_id != id)
            }
            Self::Proc(id) => Ok(Self::from_proc(file)? != id),
        }
    }
}

pub(super) fn open_task(root: &ScanRoot, task: &DirectoryTask) -> io::Result<File> {
    let path = task
        .path
        .strip_prefix(&root.path)
        .expect("queued descendant");
    if path.as_os_str().is_empty() {
        return root.directory.try_clone();
    }
    #[cfg(target_os = "linux")]
    {
        use fs::ResolveFlags;
        let mut resolve = ResolveFlags::BENEATH | ResolveFlags::NO_SYMLINKS;
        if root.boundary.is_some() {
            resolve |= ResolveFlags::NO_XDEV;
        }
        match fs::openat2(&root.directory, path, DIRECTORY, Mode::empty(), resolve) {
            Ok(fd) => return Ok(fd.into()),
            // Older kernels and syscall filters can lack openat2.
            Err(rustix::io::Errno::NOSYS | rustix::io::Errno::PERM) => {}
            Err(error) => return Err(error.into()),
        }
    }
    let mut directory = root.directory.try_clone()?;
    for name in path {
        directory = fs::openat(&directory, name, DIRECTORY, Mode::empty())?.into();
        if let Some(boundary) = &root.boundary
            && boundary.excludes(&directory)?
        {
            return Err(rustix::io::Errno::XDEV.into());
        }
    }
    Ok(directory)
}

pub(super) fn visit(
    file: &File,
    boundary: Option<&Boundary>,
    mut entry: impl FnMut(&OsStr, io::Result<(NodeKind, u64)>) -> bool,
) -> io::Result<()> {
    for next in Dir::read_from(file)? {
        let next = next?;
        let name = next.file_name();
        if matches!(name.to_bytes(), b"." | b"..") {
            continue;
        }
        let details = match next.file_type() {
            FileType::Directory => Ok((NodeKind::Directory, 0)),
            FileType::Symlink => Ok((NodeKind::Symlink, 0)),
            FileType::RegularFile | FileType::Unknown => file_details(file, name, boundary),
            _ => Ok((NodeKind::Other, 0)),
        };
        if !entry(OsStr::from_bytes(name.to_bytes()), details) {
            break;
        }
    }
    Ok(())
}

fn file_details(
    directory: &File,
    name: &CStr,
    boundary: Option<&Boundary>,
) -> io::Result<(NodeKind, u64)> {
    let flags = AtFlags::SYMLINK_NOFOLLOW;
    #[cfg(target_os = "linux")]
    if let Some(boundary) = boundary {
        let (kind, size, foreign) = match boundary.mount {
            MountId::Statx(id) => {
                use fs::StatxFlags;
                let stat = fs::statx(
                    directory,
                    name,
                    flags,
                    StatxFlags::TYPE | StatxFlags::SIZE | StatxFlags::MNT_ID,
                )?;
                let foreign = stat.stx_mask & StatxFlags::MNT_ID.bits() == 0
                    || stat.stx_mnt_id != id
                    || fs::makedev(stat.stx_dev_major, stat.stx_dev_minor) != boundary.device;
                (
                    FileType::from_raw_mode(stat.stx_mode.into()),
                    stat.stx_size,
                    foreign,
                )
            }
            MountId::Proc(id) => {
                let file: File = fs::openat(
                    directory,
                    name,
                    OFlags::PATH | OFlags::NOFOLLOW | OFlags::CLOEXEC,
                    Mode::empty(),
                )?
                .into();
                let stat = fs::fstat(&file)?;
                (
                    FileType::from_raw_mode(stat.st_mode),
                    stat.st_size.max(0) as u64,
                    stat.st_dev != boundary.device || MountId::from_proc(&file)? != id,
                )
            }
        };
        return Ok(details(kind, size, foreign));
    }
    let stat = fs::statat(directory, name, flags)?;
    Ok(details(
        FileType::from_raw_mode(stat.st_mode),
        stat.st_size.max(0) as u64,
        boundary.is_some_and(|boundary| stat.st_dev != boundary.device),
    ))
}

fn details(kind: FileType, size: u64, foreign: bool) -> (NodeKind, u64) {
    match kind {
        FileType::RegularFile | FileType::Directory if foreign => (NodeKind::MountPoint, 0),
        FileType::RegularFile => (NodeKind::File, size),
        FileType::Directory => (NodeKind::Directory, 0),
        FileType::Symlink => (NodeKind::Symlink, 0),
        _ => (NodeKind::Other, 0),
    }
}

#[cfg(feature = "desktop")]
pub(super) fn live_directory_kind(
    directory: &File,
    name: &OsStr,
    boundary: Option<&Boundary>,
) -> NodeKind {
    let Ok(name) = std::ffi::CString::new(name.as_bytes()) else {
        return NodeKind::Unreadable;
    };
    file_details(directory, &name, boundary).map_or(NodeKind::Unreadable, |(kind, _)| kind)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;

    #[test]
    fn distinct_mount_of_the_same_device_excludes_directories_and_files() {
        let fixture = super::super::tests::Fixture::new();
        let directory = open_root(&fixture.0).unwrap();
        std::fs::write(fixture.0.join("file"), b"sample").unwrap();
        let mut boundary = Boundary::new(&directory).unwrap();
        match &mut boundary.mount {
            MountId::Statx(id) | MountId::Proc(id) => *id ^= 1,
        }
        assert!(boundary.excludes(&directory).unwrap());
        let mut count = 0;
        visit(&directory, Some(&boundary), |_, details| {
            assert_eq!(details.unwrap(), (NodeKind::MountPoint, 0));
            count += 1;
            true
        })
        .unwrap();
        assert_eq!(count, 1);
    }
}
