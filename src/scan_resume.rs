//! Per-user resume preferences, written in selection order on a worker.
//! The file encodes paths as Unix bytes or Windows UTF-16 to preserve native names.

use std::fs::{self, TryLockError};
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};

use crate::settings::{config_directory, local_file_options, replace_file, require_regular_file};

const STATE_NAME: &str = "last-scan-v1.state";
const LOCK_NAME: &str = "last-scan.lock";
const HEADER: &[u8] = b"SpaceWiz scan resume v1\n";
const MAX_STATE_BYTES: usize = 128 * 1024;

enum State {
    Enabled(Option<PathBuf>),
    Disabled,
}

impl Default for State {
    fn default() -> Self {
        Self::Enabled(None)
    }
}

#[derive(Default)]
pub(crate) struct ScanResume {
    worker: Option<(Sender<Request>, Receiver<Update>)>,
    enabled: bool,
    available: bool,
    notice: Option<String>,
    startup_path: Option<PathBuf>,
    requested: u64,
    saved: u64,
}

enum Request {
    Remember(PathBuf),
    SetEnabled(bool),
}

struct Update {
    revision: u64,
    enabled: bool,
    available: bool,
    notice: Option<String>,
    startup_path: Option<PathBuf>,
}

impl ScanResume {
    pub(crate) fn start(restore: bool, repaint: impl Fn() + Send + 'static) -> Self {
        Self::start_with(
            restore,
            || ResumeStore::load_from(config_directory()),
            repaint,
        )
    }

    fn start_with(
        restore: bool,
        load: impl FnOnce() -> ResumeStore + Send + 'static,
        repaint: impl Fn() + Send + 'static,
    ) -> Self {
        let (request, requests) = mpsc::channel();
        let (update, updates) = mpsc::channel();
        let thread = std::thread::Builder::new()
            .name("spacewiz-scan-settings".into())
            .spawn(move || {
                let mut store = load();
                let startup_path = if restore { store.startup_path() } else { None };
                if update.send(store.report(0, startup_path)).is_err() {
                    return;
                }
                repaint();
                for (index, request) in requests.into_iter().enumerate() {
                    match request {
                        Request::Remember(root) => store.remember(&root),
                        Request::SetEnabled(enabled) => store.set_enabled(enabled),
                    }
                    if update.send(store.report(index as u64 + 1, None)).is_err() {
                        break;
                    }
                    repaint();
                }
            });
        match thread {
            Ok(_) => Self {
                worker: Some((request, updates)),
                enabled: true,
                available: true,
                ..Self::default()
            },
            Err(error) => Self {
                notice: Some(format!("Could not start the scan settings worker: {error}")),
                ..Self::default()
            },
        }
    }

    pub(crate) fn poll(&mut self) -> bool {
        let Some((_, updates)) = &self.worker else {
            return false;
        };
        let mut saved = false;
        loop {
            match updates.try_recv() {
                Ok(update) => {
                    self.saved = update.revision;
                    self.available = update.available;
                    if update.revision == self.requested {
                        saved = self.requested != 0;
                        self.enabled = update.enabled;
                        self.notice = update.notice;
                        self.startup_path = update.startup_path;
                    }
                }
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => {
                    self.worker = None;
                    self.available = false;
                    self.notice = Some("The scan settings worker stopped.".into());
                    saved = self.requested != 0;
                    break;
                }
            }
        }
        saved
    }

    pub(crate) fn take_startup_path(&mut self) -> Option<PathBuf> {
        self.startup_path.take()
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled
    }

    pub(crate) fn available(&self) -> bool {
        self.available
    }

    pub(crate) fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    pub(crate) fn pending(&self) -> bool {
        self.worker.is_some() && self.requested != self.saved
    }

    pub(crate) fn set_enabled(&mut self, enabled: bool) {
        if self.send(Request::SetEnabled(enabled)) {
            self.enabled = enabled;
        }
    }

    pub(crate) fn remember(&mut self, root: PathBuf) {
        self.send(Request::Remember(root));
    }

    fn send(&mut self, request: Request) -> bool {
        self.startup_path = None;
        let Some((worker, _)) = &self.worker else {
            return false;
        };
        if worker.send(request).is_err() {
            return false;
        }
        self.requested += 1;
        true
    }
}

struct ResumeStore {
    directory: Option<PathBuf>,
    state: State,
    notice: Option<String>,
}

impl ResumeStore {
    fn load_from(directory: Option<PathBuf>) -> Self {
        let result = match &directory {
            Some(path) => read_state(&path.join(STATE_NAME))
                .map_err(|error| format!("Could not load the last scan: {error}")),
            None => Err("SpaceWiz could not find the user settings folder.".into()),
        };
        let (state, notice) = match result {
            Ok(state) => (state, None),
            Err(error) => (State::default(), Some(error)),
        };
        Self {
            directory,
            state,
            notice,
        }
    }

    fn startup_path(&self) -> Option<PathBuf> {
        match &self.state {
            State::Enabled(path) => path.clone(),
            State::Disabled => None,
        }
    }

    fn enabled(&self) -> bool {
        matches!(self.state, State::Enabled(_))
    }

    #[cfg(test)]
    fn notice(&self) -> Option<&str> {
        self.notice.as_deref()
    }

    fn report(&self, revision: u64, startup_path: Option<PathBuf>) -> Update {
        Update {
            revision,
            enabled: self.directory.is_some() && self.enabled(),
            available: self.directory.is_some(),
            notice: self.notice.clone(),
            startup_path,
        }
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.update(|current| {
            Ok(match (current, enabled) {
                (State::Enabled(_), false) => Some(State::Disabled),
                (State::Disabled, true) => Some(State::Enabled(None)),
                _ => None,
            })
        });
    }

    fn remember(&mut self, root: &Path) {
        self.update(|current| match current {
            State::Disabled => Ok(None),
            State::Enabled(path) => {
                let root = if root.is_absolute() {
                    root.to_path_buf()
                } else {
                    std::env::current_dir()?.join(root)
                };
                validate_path(&root)?;
                let changed = path
                    .as_ref()
                    .is_none_or(|previous| previous.as_os_str() != root.as_os_str());
                Ok(changed.then_some(State::Enabled(Some(root))))
            }
        });
    }

    fn update(&mut self, edit: impl FnOnce(&State) -> io::Result<Option<State>>) {
        let Some(directory) = &self.directory else {
            return;
        };
        match update_state(directory, edit) {
            Ok(state) => {
                self.state = state;
                self.notice = None;
            }
            Err(error) => {
                self.notice = Some(format!("Could not save scan resume settings: {error}"))
            }
        }
    }
}

fn update_state(
    directory: &Path,
    edit: impl FnOnce(&State) -> io::Result<Option<State>>,
) -> io::Result<State> {
    fs::create_dir_all(directory)?;
    let lock = local_file_options()
        .write(true)
        .create(true)
        .truncate(false)
        .open(directory.join(LOCK_NAME))?;
    require_regular_file(&lock)?;
    lock.try_lock().map_err(|error| match error {
        TryLockError::WouldBlock => io::Error::other("another SpaceWiz window is saving settings"),
        TryLockError::Error(error) => error,
    })?;

    let path = directory.join(STATE_NAME);
    let current = match read_state(&path) {
        Ok(state) => state,
        Err(error) if error.kind() == io::ErrorKind::InvalidData => State::default(),
        Err(error) => return Err(error),
    };
    if let Some(state) = edit(&current)? {
        write_state(&path, &state)?;
        Ok(state)
    } else {
        Ok(current)
    }
}

fn invalid_state() -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, "invalid scan resume data")
}

fn read_state(path: &Path) -> io::Result<State> {
    let file = match local_file_options().open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(State::default()),
        Err(error) => return Err(error),
    };
    require_regular_file(&file)?;
    let mut bytes = Vec::new();
    file.take((MAX_STATE_BYTES + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > MAX_STATE_BYTES {
        return Err(invalid_state());
    }
    match bytes.strip_prefix(HEADER) {
        Some([0]) => Ok(State::Disabled),
        Some([1]) => Ok(State::Enabled(None)),
        Some([1, encoded @ ..]) => decode_path(encoded).map(|path| State::Enabled(Some(path))),
        _ => Err(invalid_state()),
    }
}

fn write_state(path: &Path, state: &State) -> io::Result<()> {
    let mut bytes = Vec::from(HEADER);
    match state {
        State::Disabled => bytes.push(0),
        State::Enabled(root) => {
            bytes.push(1);
            if let Some(root) = root {
                encode_path(root, &mut bytes);
            }
        }
    }
    if bytes.len() > MAX_STATE_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "path is too long",
        ));
    }
    replace_file(path, |file| file.write_all(&bytes))
}

fn validate_path(path: &Path) -> io::Result<()> {
    if !path.is_absolute() || path.as_os_str().as_encoded_bytes().contains(&0) {
        return Err(invalid_state());
    }
    #[cfg(windows)]
    if let Some(std::path::Component::Prefix(prefix)) = path.components().next()
        && matches!(
            prefix.kind(),
            std::path::Prefix::DeviceNS(_) | std::path::Prefix::Verbatim(_)
        )
    {
        return Err(invalid_state());
    }
    Ok(())
}

#[cfg(unix)]
fn encode_path(path: &Path, bytes: &mut Vec<u8>) {
    use std::os::unix::ffi::OsStrExt;
    bytes.extend_from_slice(path.as_os_str().as_bytes());
}

fn decode_path(bytes: &[u8]) -> io::Result<PathBuf> {
    #[cfg(unix)]
    let path = {
        use std::os::unix::ffi::OsStrExt;
        PathBuf::from(std::ffi::OsStr::from_bytes(bytes))
    };
    #[cfg(windows)]
    let path = {
        use std::os::windows::ffi::OsStringExt;
        let (pairs, remainder) = bytes.as_chunks::<2>();
        if !remainder.is_empty() {
            return Err(invalid_state());
        }
        let wide: Vec<_> = pairs.iter().copied().map(u16::from_le_bytes).collect();
        PathBuf::from(std::ffi::OsString::from_wide(&wide))
    };
    validate_path(&path)?;
    Ok(path)
}

#[cfg(windows)]
fn encode_path(path: &Path, bytes: &mut Vec<u8>) {
    use std::os::windows::ffi::OsStrExt;
    bytes.extend(path.as_os_str().encode_wide().flat_map(u16::to_le_bytes));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::sync::atomic::{AtomicU64, Ordering};

    struct Fixture(PathBuf);

    impl Fixture {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            loop {
                let counter = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir()
                    .join(format!("spacewiz-resume-{}-{counter}", std::process::id()));
                match fs::create_dir(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
                    Err(error) => panic!("could not create fixture directory: {error}"),
                }
            }
        }

        fn load(&self) -> ResumeStore {
            ResumeStore::load_from(Some(self.0.clone()))
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn native_name() -> OsString {
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            OsString::from_vec(b"archive\n\xff".to_vec())
        }
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStringExt;
            OsString::from_wide(&[b'a'.into(), 0xd800])
        }
    }

    #[test]
    fn missing_preference_has_no_startup_scan_and_native_path_round_trips() {
        let fixture = Fixture::new();
        let mut resume = fixture.load();
        assert!(resume.enabled());
        assert!(resume.startup_path().is_none());
        assert!(resume.notice().is_none());

        let root = fixture.0.join(native_name());
        resume.remember(&root);
        let saved = fixture.load().startup_path().unwrap();
        assert_eq!(saved.as_os_str(), root.as_os_str());
    }

    #[test]
    fn explicit_startup_path_takes_precedence_without_changing_the_preference() {
        let fixture = Fixture::new();
        #[cfg(windows)]
        let root = PathBuf::from(r"\\spacewiz-offline.invalid\Photos\Été");
        #[cfg(unix)]
        let root = PathBuf::from("/mnt/spacewiz-offline/Photos/Été");
        fixture.load().remember(&root);

        let (ready, updates) = mpsc::channel();
        let directory = fixture.0.clone();
        let mut resume = ScanResume::start_with(
            false,
            move || ResumeStore::load_from(Some(directory)),
            move || {
                let _ = ready.send(());
            },
        );
        updates
            .recv_timeout(std::time::Duration::from_secs(2))
            .unwrap();
        resume.poll();
        assert!(resume.take_startup_path().is_none());
        assert_eq!(fixture.load().startup_path(), Some(root));
    }

    #[test]
    fn opting_out_forgets_the_path_and_stale_instances_respect_it() {
        let fixture = Fixture::new();
        let mut stale = fixture.load();
        stale.remember(&fixture.0.join("first"));
        fixture.load().set_enabled(false);
        stale.remember(&fixture.0.join("second"));

        let mut fresh = fixture.load();
        assert!(!fresh.enabled());
        assert!(fresh.startup_path().is_none());
        fresh.set_enabled(true);
        assert!(fixture.load().enabled());
        assert!(fixture.load().startup_path().is_none());
        let third = fixture.0.join("third");
        fresh.remember(&third);
        assert_eq!(fixture.load().startup_path(), Some(third));
    }

    #[test]
    fn invalid_or_truncated_state_is_ignored_and_a_new_selection_repairs_it() {
        let fixture = Fixture::new();
        let mut corrupt = Vec::from(HEADER);
        corrupt.push(1);
        encode_path(Path::new("relative-path"), &mut corrupt);
        fs::write(fixture.0.join(STATE_NAME), &corrupt).unwrap();
        let mut resume = fixture.load();
        assert!(resume.startup_path().is_none());
        assert!(resume.notice().is_some());

        let valid = fixture.0.join("valid");
        resume.remember(&valid);
        assert_eq!(fixture.load().startup_path(), Some(valid));
        assert!(resume.notice().is_none());

        fs::write(fixture.0.join(STATE_NAME), &HEADER[..4]).unwrap();
        assert!(fixture.load().startup_path().is_none());
        assert!(fixture.load().notice().is_some());
    }

    #[test]
    fn selections_and_opt_out_queue_in_order_while_startup_is_loading() {
        let fixture = Fixture::new();
        let directory = fixture.0.clone();
        let original = directory.join("original");
        fixture.load().remember(&original);
        let (release, wait) = mpsc::channel();
        let (ready, updates) = mpsc::channel();
        let mut resume = ScanResume::start_with(
            true,
            move || {
                wait.recv().unwrap();
                ResumeStore::load_from(Some(directory))
            },
            move || {
                let _ = ready.send(());
            },
        );
        resume.remember(fixture.0.join("first"));
        resume.set_enabled(false);
        resume.remember(fixture.0.join("second"));
        assert!(resume.pending());
        release.send(()).unwrap();
        for _ in 0..4 {
            updates
                .recv_timeout(std::time::Duration::from_secs(2))
                .unwrap();
            resume.poll();
            assert!(resume.take_startup_path().is_none());
        }
        assert!(!resume.pending());
        assert!(!resume.enabled());
        assert!(fixture.load().startup_path().is_none());
    }
}
