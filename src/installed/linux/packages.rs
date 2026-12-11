use super::{ActionKind, InstalledApp, Outcome, command_error, read_bounded};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::os::fd::OwnedFd;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::process::{ChildStdin, Command, ExitStatus, Stdio};
use std::time::Duration;

mod rpm_policy;
mod rpm_transaction;

pub(super) const APPLICATIONS: &str = "/usr/share/applications";
const PKEXEC: &str = "/usr/bin/pkexec";
const DPKG_QUERY: &str = "/usr/bin/dpkg-query";
const DPKG: &str = "/usr/bin/dpkg";
const RPM: &str = "/usr/bin/rpm";
const PACMAN: &str = "/usr/bin/pacman";
const DPKG_DB: &str = "--admindir=/var/lib/dpkg";
const DPKG_REFUSE: &str =
    "--refuse-depends,depends-version,remove-essential,remove-protected,hold,remove-reinstreq";
const DPKG_TARGET_STATUS: &str = r"${Package}:${Architecture}\t${Version}\t${Status}\n";
const DPKG_FORMAT: &str = r"${binary:Package}\t${Package}\t${Architecture}\t${Version}\t${Status}\t${Essential}\t${Protected}\t${Installed-Size}\n";
const RPM_HEADER: &str =
    "%{NAME}\t%{EPOCHNUM}\t%{VERSION}\t%{RELEASE}\t%{ARCH}\t%{INSTALLTIME}\t%{SIZE}\\n";

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Manager {
    Debian,
    Rpm,
    Arch,
}

impl Manager {
    fn source(self) -> &'static str {
        match self {
            Self::Debian => "Debian package",
            Self::Rpm => "RPM package",
            Self::Arch => "Pacman package",
        }
    }

    pub(super) fn from_source(source: &str) -> Option<Self> {
        [Self::Debian, Self::Rpm, Self::Arch]
            .into_iter()
            .find(|manager| manager.source() == source)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub(super) struct Package {
    manager: Manager,
    target: String,
    version: String,
    install_time: Option<u64>,
    size_bytes: Option<u64>,
    protection: Protection,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
enum Protection {
    Allowed,
    Protected,
    Unknown,
    UnsupportedFrontend,
}

impl Package {
    pub(super) fn describe(
        &self,
        app: &mut InstalledApp,
        launcher_count: usize,
        authorized: bool,
        safe_launcher: bool,
    ) {
        app.id = format!(
            "{}:{}:{}:{}",
            app.id,
            self.target,
            self.version,
            self.install_time.unwrap_or_default()
        );
        app.source = self.manager.source().into();
        app.version.clone_from(&self.version);
        let target = &self.target;
        if !safe_launcher {
            app.review = "This launcher does not safely identify an installed app package.".into();
        } else if self.protection == Protection::Unknown {
            app.review = "The system package protection rules could not be verified.".into();
        } else if self.protection == Protection::UnsupportedFrontend {
            app.review = "SpaceWiz cannot verify a single-package transaction through this system's configured RPM frontend.".into();
        } else if self.protection == Protection::Protected {
            app.review = format!("The system package manager protects {target} from removal.");
        } else if launcher_count != 1 {
            app.review = format!(
                "{target} provides multiple visible apps and cannot be removed individually here."
            );
        } else if !authorized {
            app.review = format!("Removing {target} requires Polkit authentication.");
        } else {
            app.action = ActionKind::Uninstall;
            app.size_bytes = self.size_bytes;
            app.review = format!(
                "The system package manager will remove {target}. If another package requires it, removal can be refused."
            );
        }
    }
}

pub(super) fn is_system_launcher(path: &Path) -> bool {
    path.starts_with(APPLICATIONS)
        && path.extension().is_some_and(|ext| ext == "desktop")
        && path.to_str().is_some_and(|path| {
            path.bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"/ _-.+@".contains(&byte))
        })
}

pub(super) fn is_safe_launcher(path: &Path) -> bool {
    is_system_launcher(path)
        && fs::canonicalize(path).is_ok_and(|canonical| canonical == path)
        && fs::metadata(path)
            .is_ok_and(|meta| meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0)
        && trusted_parents(path)
}

fn system_executable(path: &str) -> bool {
    let path = Path::new(path);
    trusted_system_file(path) && fs::metadata(path).is_ok_and(|meta| meta.mode() & 0o111 != 0)
}

fn trusted_system_file(path: &Path) -> bool {
    fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.uid() == 0 && meta.mode() & 0o022 == 0)
        && trusted_parents(path)
        && fs::canonicalize(path).is_ok_and(|canonical| trusted_parents(&canonical))
}

fn trusted_parents(path: &Path) -> bool {
    path.ancestors().skip(1).all(|parent| {
        fs::metadata(parent)
            .is_ok_and(|meta| meta.is_dir() && meta.uid() == 0 && meta.mode() & 0o022 == 0)
    })
}

pub(super) fn authorization_available() -> bool {
    is_root() || system_executable(PKEXEC)
}

fn is_root() -> bool {
    // SAFETY: geteuid has no arguments or memory access.
    unsafe { libc::geteuid() == 0 }
}

fn command(program: &str) -> Command {
    let mut command = Command::new(program);
    command
        .env_clear()
        .env("LC_ALL", "C")
        .env("PATH", "/usr/sbin:/usr/bin:/sbin:/bin")
        .env("HOME", "/")
        .current_dir("/")
        .stdin(Stdio::null());
    command
}

fn package_name(name: &str) -> bool {
    token(name, b"-_+.@")
}

fn package_version(version: &str) -> bool {
    token(version, b"-_+.:~^")
}

fn token(value: &str, extra: &[u8]) -> bool {
    !value.is_empty()
        && value.len() <= 512
        && value.as_bytes()[0].is_ascii_alphanumeric()
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || extra.contains(&byte))
}

type Candidates<'a> = HashSet<&'a Path>;
type Owners = HashMap<PathBuf, Ownership>;
type LauncherPackages = HashMap<PathBuf, Package>;
type LauncherCounts = HashMap<Package, usize>;

#[derive(Default)]
struct Ownership {
    packages: HashSet<Package>,
    uncertain: bool,
}

pub(super) fn owners<'a>(
    paths: impl Iterator<Item = &'a Path>,
) -> (LauncherPackages, LauncherCounts) {
    let paths: Candidates<'_> = paths.collect();
    let mut owners = Owners::new();
    if paths.is_empty() {
        return (HashMap::new(), HashMap::new());
    }
    if system_executable(DPKG_QUERY)
        && system_executable(DPKG)
        && Path::new("/var/lib/dpkg/status").is_file()
    {
        debian_owners(&paths, &mut owners);
    }
    // OSTree deployments manage RPM packages via the deployment, not via rpm --erase.
    if system_executable(RPM) && !Path::new("/run/ostree-booted").exists() {
        rpm_owners(&paths, &mut owners);
    }
    if system_executable(PACMAN) {
        arch_owners(&paths, &mut owners);
    }
    summarize_owners(owners)
}

fn summarize_owners(owners: Owners) -> (LauncherPackages, LauncherCounts) {
    let mut counts = HashMap::new();
    let unique = owners
        .into_iter()
        .filter_map(|(path, candidates)| {
            for package in &candidates.packages {
                *counts.entry(package.clone()).or_insert(0) += 1;
            }
            if !candidates.uncertain && candidates.packages.len() == 1 {
                Some((path, candidates.packages.into_iter().next()?))
            } else {
                None
            }
        })
        .collect();
    (unique, counts)
}

fn associate(owners: &mut Owners, path: &Path, package: Option<&Package>) {
    let owner = owners.entry(path.to_path_buf()).or_default();
    if let Some(package) = package {
        owner.packages.insert(package.clone());
    } else {
        owner.uncertain = true;
    }
}

fn merge_owners(owners: &mut Owners, matches: Owners) {
    for (path, candidates) in matches {
        let owner = owners.entry(path).or_default();
        owner.uncertain |= candidates.uncertain;
        owner.packages.extend(candidates.packages);
    }
}

fn debian_owners(paths: &Candidates<'_>, owners: &mut Owners) {
    let Ok(search) = command(DPKG_QUERY)
        .args([DPKG_DB, "--search", "--", "/usr/share/applications/*"])
        .output()
    else {
        return;
    };
    if !search.status.success() {
        return;
    }
    let Ok(installed) = command(DPKG_QUERY)
        .args([DPKG_DB, "--show", "--showformat", DPKG_FORMAT])
        .output()
    else {
        return;
    };
    if installed.status.success() {
        read_debian_owners(
            &String::from_utf8_lossy(&search.stdout),
            &String::from_utf8_lossy(&installed.stdout),
            paths,
            owners,
        );
    }
}

fn read_debian_owners(search: &str, installed: &str, paths: &Candidates<'_>, owners: &mut Owners) {
    let packages: HashMap<_, _> = installed.lines().filter_map(debian_package).collect();
    for (binary, path) in search.lines().filter_map(|line| line.split_once(": ")) {
        let path = Path::new(path);
        if paths.contains(path) {
            // Diversions and ownership by multiple packages are both ambiguous. dpkg-query
            // prints them as extra lines or as a comma-separated owner list.
            for binary in binary.split(", ") {
                associate(owners, path, packages.get(binary));
            }
        }
    }
}

fn debian_package(line: &str) -> Option<(&str, Package)> {
    let [
        binary,
        name,
        arch,
        version,
        status,
        essential,
        protected,
        size,
    ] = line.split('\t').collect::<Vec<_>>().try_into().ok()?;
    let target = format!("{name}:{arch}");
    let (selection, state) = status.split_once(' ')?;
    if !(binary == name || binary == target)
        || !package_name(name)
        || !token(arch, b"-")
        || !package_version(version)
    {
        return None;
    }
    Some((
        binary,
        Package {
            manager: Manager::Debian,
            target,
            version: version.into(),
            install_time: None,
            size_bytes: size
                .parse::<u64>()
                .ok()
                .and_then(|kib| kib.checked_mul(1024)),
            protection: if !matches!(selection, "install" | "deinstall" | "purge")
                || state != "ok installed"
                || essential == "yes"
                || protected == "yes"
            {
                Protection::Protected
            } else {
                Protection::Allowed
            },
        },
    ))
}

fn rpm_owners(paths: &Candidates<'_>, owners: &mut Owners) {
    let mut package = None;
    let mut matches = Owners::new();
    let route = rpm_transaction::route();
    let protected = rpm_policy::protected_packages();
    let release = fs::read_to_string("/proc/sys/kernel/osrelease").ok();
    let kernel_paths = release
        .as_deref()
        .map(str::trim)
        .filter(|s| package_version(s))
        .map(|release| {
            [
                format!("/boot/vmlinuz-{release}"),
                format!("/lib/modules/{release}"),
                format!("/usr/lib/modules/{release}"),
            ]
        });
    let mut kernel_owners = HashSet::new();
    let format = format!("package\t{RPM_HEADER}[%{{FILENAMES}}\\n]");
    let success = read_lines(
        command(RPM).args(["--root", "/", "--query", "--all", "--queryformat", &format]),
        |line| {
            if let Some(fields) = line.strip_prefix("package\t") {
                package = rpm_package(fields).map(|mut package| {
                    let name = fields.split('\t').next().unwrap_or_default();
                    package.protection = match &protected {
                        _ if route.is_none() => Protection::UnsupportedFrontend,
                        _ if kernel_paths.is_none() => Protection::Unknown,
                        Ok(protected) if protected.contains(name) => Protection::Protected,
                        Ok(_) => Protection::Allowed,
                        Err(()) => Protection::Unknown,
                    };
                    package
                });
            } else {
                let path = Path::new(line);
                if let Some(pkg) = &package
                    && kernel_paths
                        .as_ref()
                        .is_some_and(|paths| paths.iter().any(|kernel| path.starts_with(kernel)))
                {
                    kernel_owners.insert(pkg.target.clone());
                }
                if paths.contains(path) {
                    associate(&mut matches, path, package.as_ref());
                }
            }
        },
    );
    if success {
        for owner in matches.values_mut() {
            owner.packages = owner
                .packages
                .drain()
                .map(|mut package| {
                    if kernel_owners.contains(&package.target) {
                        package.protection = Protection::Protected;
                    }
                    package
                })
                .collect();
        }
        merge_owners(owners, matches);
    }
}

fn rpm_package(line: &str) -> Option<Package> {
    let [name, epoch, version, release, arch, installed, size] =
        line.split('\t').collect::<Vec<_>>().try_into().ok()?;
    if !package_name(name)
        || !package_version(version)
        || !package_version(release)
        || !token(arch, b"_")
    {
        return None;
    }
    let epoch = epoch.parse::<u64>().ok()?;
    let target = format!("{name}-{epoch}:{version}-{release}.{arch}");
    Some(Package {
        manager: Manager::Rpm,
        target,
        version: if epoch == 0 {
            format!("{version}-{release}")
        } else {
            format!("{epoch}:{version}-{release}")
        },
        install_time: Some(installed.parse().ok()?),
        size_bytes: size.parse().ok(),
        protection: Protection::Allowed,
    })
}

fn arch_owners(paths: &Candidates<'_>, owners: &mut Owners) {
    let Ok(installed) = command(PACMAN).args(["--root", "/", "--query"]).output() else {
        return;
    };
    if !installed.status.success() {
        return;
    }
    let installed = String::from_utf8_lossy(&installed.stdout);
    let versions: HashMap<_, _> = installed
        .lines()
        .filter_map(|line| line.split_once(' '))
        .collect();
    let mut matches = Owners::new();
    let success = read_lines(
        command(PACMAN).args(["--root", "/", "--query", "--list"]),
        |line| {
            if let Some((name, path)) = line.split_once(' ') {
                let path = Path::new(path);
                if paths.contains(path) {
                    let package = versions
                        .get(name)
                        .and_then(|version| arch_package(name, version));
                    associate(&mut matches, path, package.as_ref());
                }
            }
        },
    );
    if success {
        merge_owners(owners, matches);
    }
}

fn arch_package(name: &str, version: &str) -> Option<Package> {
    let (version_number, release) = version.rsplit_once('-')?;
    (package_name(name)
        && package_version(version_number)
        && !version_number.contains('-')
        && token(release, b"."))
    .then(|| Package {
        manager: Manager::Arch,
        target: name.into(),
        version: version.into(),
        install_time: None,
        size_bytes: None,
        protection: Protection::Allowed,
    })
}

fn read_lines(command: &mut Command, mut line: impl FnMut(&str)) -> bool {
    let Ok(mut child) = command.stdout(Stdio::piped()).stderr(Stdio::null()).spawn() else {
        return false;
    };
    let Some(stdout) = child.stdout.take() else {
        let _ = child.wait();
        return false;
    };
    let read = BufReader::new(stdout).split(b'\n').try_for_each(|bytes| {
        line(&String::from_utf8_lossy(&bytes?));
        Ok::<_, std::io::Error>(())
    });
    let status = child.wait();
    read.is_ok() && status.is_ok_and(|status| status.success())
}

fn removal_command(program: &str) -> Result<(Command, bool), String> {
    if !system_executable(program) {
        return Err("The system package manager is unavailable.".into());
    }
    if is_root() {
        return Ok((command(program), false));
    }
    if !system_executable(PKEXEC) {
        return Err("Polkit authentication is unavailable.".into());
    }
    let mut command = command(PKEXEC);
    command.args(["--disable-internal-agent", program]);
    Ok((command, true))
}

pub(super) fn uninstall(
    app: &InstalledApp,
    package: &Package,
    launcher: &Path,
) -> Result<Outcome, String> {
    let manager = package.manager;
    if manager == Manager::Rpm && !rpm_target_matches(package) {
        return Err("RPM no longer resolves the reviewed package uniquely. Refresh Apps and review it again.".into());
    }
    let program = match manager {
        Manager::Rpm => return rpm_transaction::uninstall(app, package),
        Manager::Debian => DPKG,
        Manager::Arch => PACMAN,
    };
    let (mut command, via_polkit) = removal_command(program)?;
    if manager == Manager::Debian {
        command.arg(debian_removal_guard(package, launcher)?).args([
            "--root=/",
            DPKG_REFUSE,
            "--remove",
            "--",
        ]);
    } else {
        command.args(["--root", "/", "--color", "never", "--remove", "--"]);
    }
    command.arg(&package.target);
    let status = if manager == Manager::Arch {
        let (status, transcript, confirmed) = run_pacman(&mut command, package)?;
        if status.success() && !confirmed {
            return Err("Pacman did not confirm removal of the reviewed package.".into());
        }
        status_or_error(
            status,
            via_polkit,
            "Pacman could not remove the reviewed package",
            &transcript,
        )?
    } else {
        let output = command
            .output()
            .map_err(|error| format!("Could not start the system package manager: {error}"))?;
        if !output.status.success() && !(via_polkit && output.status.code() == Some(126)) {
            return Err(command_error(
                "The package manager could not remove this package",
                &output,
            ));
        }
        output.status
    };
    if via_polkit && status.code() == Some(126) {
        return Ok(Outcome::Cancelled(
            "Package removal authentication was cancelled.".into(),
        ));
    }
    if manager == Manager::Debian && !debian_removed(package)? {
        return Err("The reviewed Debian package is still installed. Refresh Apps to check its current version.".into());
    }
    Ok(Outcome::Removed(format!(
        "The package manager uninstalled {}.",
        app.name
    )))
}

fn debian_removal_guard(package: &Package, launcher: &Path) -> Result<String, String> {
    if !is_safe_launcher(launcher) || !system_executable(DPKG_QUERY) {
        return Err(
            "The Debian application launcher changed. Refresh Apps and review it again.".into(),
        );
    }
    let path = launcher
        .to_str()
        .ok_or("Invalid Debian application launcher path.")?;
    let (binary, _) = package
        .target
        .split_once(':')
        .ok_or("Invalid Debian package.")?;
    let target = shell_quote(&package.target);
    let expected = shell_quote(&format!("{}\t{}\t", package.target, package.version));
    let qualified_owner = shell_quote(&format!("{}: {path}", package.target));
    let plain_owner = shell_quote(&format!("{binary}: {path}"));
    let path = shell_quote(path);
    // dpkg runs the hook after Polkit authorization, immediately before its native action.
    // The shell runs only this fixed query and comparisons. Every variable operand is quoted.
    Ok(format!(
        "--pre-invoke=current=$({DPKG_QUERY} {DPKG_DB} --show --showformat='{DPKG_TARGET_STATUS}' -- {target}) && \
        case \"$current\" in {expected}'install ok installed'|{expected}'deinstall ok installed'|{expected}'purge ok installed') true ;; *) false ;; esac && \
        owner=$({DPKG_QUERY} {DPKG_DB} --search -- {path}) && \
        {{ [ \"$owner\" = {qualified_owner} ] || [ \"$owner\" = {plain_owner} ]; }} || \
        {{ printf '%s\\n' 'The Debian package changed. Refresh Apps and review it again.' >&2; exit 1; }}"
    ))
}

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn debian_removed(package: &Package) -> Result<bool, String> {
    let output = command(DPKG_QUERY)
        .args([DPKG_DB, "--show", "--showformat", DPKG_TARGET_STATUS])
        .output()
        .map_err(|error| format!("Could not check Debian package status: {error}"))?;
    if !output.status.success() {
        return Err(command_error(
            "Could not verify Debian package removal",
            &output,
        ));
    }
    Ok(debian_target_absent(
        &package.target,
        &String::from_utf8_lossy(&output.stdout),
    ))
}

fn debian_target_absent(target: &str, records: &str) -> bool {
    !records.lines().any(|line| {
        let Some((name, version_status)) = line.split_once('\t') else {
            return false;
        };
        name == target
            && !version_status
                .split_ascii_whitespace()
                .next_back()
                .is_some_and(|status| matches!(status, "not-installed" | "config-files"))
    })
}

fn rpm_target_matches(package: &Package) -> bool {
    let Ok(output) = command(RPM)
        .args(["--root", "/", "--query", "--queryformat", RPM_HEADER, "--"])
        .arg(&package.target)
        .output()
    else {
        return false;
    };
    output.status.success()
        && rpm_package(String::from_utf8_lossy(&output.stdout).trim_end_matches('\n')).as_ref()
            == Some(package)
}

fn status_or_error(
    status: ExitStatus,
    via_polkit: bool,
    context: &str,
    transcript: &str,
) -> Result<ExitStatus, String> {
    if status.success() || (via_polkit && status.code() == Some(126)) {
        Ok(status)
    } else if transcript.trim().is_empty() {
        Err(format!("{context} ({status})."))
    } else {
        Err(format!("{context}: {}", transcript.trim()))
    }
}

const PACMAN_REMOVE_PROMPT: &str = "Do you want to remove these packages? [Y/n] ";

fn run_pacman(
    command: &mut Command,
    package: &Package,
) -> Result<(ExitStatus, String, bool), String> {
    run_interactive(command, None, |output| {
        if output.contains("[y/N] ") {
            // In particular, never accept the separate HoldPkg prompt.
            Some(false)
        } else {
            output
                .contains(PACMAN_REMOVE_PROMPT)
                .then(|| pacman_plan_matches(output, package))
        }
    })
}

fn run_interactive(
    command: &mut Command,
    tty_prompt: Option<&[u8]>,
    confirm: impl Fn(&str) -> Option<bool>,
) -> Result<(ExitStatus, String, bool), String> {
    let (mut reader, writer) = UnixStream::pair().map_err(|error| error.to_string())?;
    let stderr = writer.try_clone().map_err(|error| error.to_string())?;
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::from(OwnedFd::from(writer)))
        .stderr(Stdio::from(OwnedFd::from(stderr)))
        .spawn()
        .map_err(|error| format!("Could not start the package manager: {error}"))?;
    // Drop the Command's copies of the output pipes so EOF follows the child's exit.
    command.stdout(Stdio::null()).stderr(Stdio::null());
    let mut input = child.stdin.take();
    let mut transcript = Vec::new();
    let mut buffer = [0; 4096];
    let mut confirmed = false;
    let mut prompt_tail = Vec::new();
    let decline = if tty_prompt.is_some() {
        b"\x03".as_slice()
    } else {
        b"n\n"
    };
    loop {
        let count = match reader.read(&mut buffer) {
            Ok(0) => break,
            Ok(count) => count,
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                reject_plan(&mut input, decline);
                let _ = reader.set_read_timeout(None);
                continue;
            }
            Err(_) => {
                reject_plan(&mut input, decline);
                break;
            }
        };
        let retained = count.min(64 * 1024 - transcript.len());
        transcript.extend_from_slice(&buffer[..retained]);
        if confirmed {
            // A private terminal stays open while the authorized transaction runs.
            // Abort any further question, including a prompt split across reads.
            if let Some(marker) = tty_prompt
                && input.is_some()
            {
                prompt_tail.extend_from_slice(&buffer[..count]);
                if prompt_tail.windows(marker.len()).any(|part| part == marker) {
                    reject_plan(&mut input, decline);
                }
                let keep = prompt_tail.len().saturating_sub(marker.len() - 1);
                prompt_tail.drain(..keep);
            }
            continue;
        }
        if retained != count {
            reject_plan(&mut input, decline);
        }
        if input.is_some()
            && let Some(accept) = confirm(&String::from_utf8_lossy(&transcript))
            && let Some(mut reply) = input.take()
        {
            if accept {
                confirmed = reply.write_all(b"y\n").is_ok();
                if confirmed && tty_prompt.is_some() {
                    input = Some(reply);
                }
            } else {
                let _ = reply.write_all(decline);
            }
        }
        let timeout = (input.is_some() && !confirmed).then_some(Duration::from_secs(30));
        let _ = reader.set_read_timeout(timeout);
    }
    drop(input);
    drop(reader);
    let status = child
        .wait()
        .map_err(|error| format!("Could not wait for the package manager: {error}"))?;
    Ok((
        status,
        String::from_utf8_lossy(&transcript).into_owned(),
        confirmed,
    ))
}

fn reject_plan(input: &mut Option<ChildStdin>, decline: &[u8]) {
    if let Some(mut input) = input.take() {
        let _ = input.write_all(decline);
    }
}

fn pacman_plan_matches(transcript: &str, package: &Package) -> bool {
    // Pacman holds its transaction lock while presenting this plan. A stale package
    // name may expand to a group, so only confirm the precise installed name/version.
    let Some((plan, _)) = transcript.split_once(PACMAN_REMOVE_PROMPT) else {
        return false;
    };
    let plain = format!("{}-{}", package.target, package.version);
    let plans: Vec<_> = plan
        .lines()
        .filter(|line| {
            line.trim_start().starts_with("Packages (")
                || line.trim_start().starts_with("Package (")
        })
        .collect();
    match plans.as_slice() {
        [line] if line.trim() == format!("Packages (1) {plain}") => true,
        [line]
            if line
                .split_whitespace()
                .eq(["Package", "(1)", "Old", "Version", "Net", "Change"]) =>
        {
            let mut rows = plan
                .lines()
                .skip_while(|candidate| candidate != line)
                .skip(1);
            let row = rows.find(|line| !line.trim().is_empty() && !line.trim().starts_with('-'));
            row.is_some_and(|row| {
                let mut fields = row.split_whitespace();
                fields.next() == Some(package.target.as_str())
                    && fields.next() == Some(package.version.as_str())
                    && fields
                        .next()
                        .is_some_and(|size| size.parse::<f64>().is_ok_and(|size| size <= 0.0))
            })
        }
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dpkg_resolves_a_single_installed_owner_and_blocks_diversions_and_shared_packages() {
        let photo = Path::new("/usr/share/applications/photo.desktop");
        let import = Path::new("/usr/share/applications/photo-import.desktop");
        let editor = Path::new("/usr/share/applications/editor.desktop");
        let viewer = Path::new("/usr/share/applications/viewer.desktop");
        let paths = HashSet::from([photo, import, editor, viewer]);
        let installed = concat!(
            "photo:amd64\tphoto\tamd64\t2:1.0-1\tinstall ok installed\t\t\t147\n",
            "editor\teditor\tall\t1.2\tinstall ok installed\tyes\t\t42\n",
            "viewer\tviewer\tall\t2.1\tinstall ok installed\t\t\t15\n",
        );
        let search = concat!(
            "photo:amd64: /usr/share/applications/photo.desktop\n",
            "photo:amd64, viewer: /usr/share/applications/photo-import.desktop\n",
            "editor: /usr/share/applications/editor.desktop\n",
            "local diversion from: /usr/share/applications/viewer.desktop\n",
            "viewer: /usr/share/applications/viewer.desktop\n",
        );
        let mut owners = Owners::new();
        read_debian_owners(search, installed, &paths, &mut owners);
        let (unique, counts) = summarize_owners(owners);
        let photo = &unique[photo];
        assert_eq!(photo.target, "photo:amd64");
        assert_eq!(photo.version, "2:1.0-1");
        assert_eq!(photo.size_bytes, Some(147 * 1024));
        assert_eq!(counts[photo], 2);
        assert_eq!(unique[editor].protection, Protection::Protected);
        assert!(!unique.contains_key(import));
        assert!(!unique.contains_key(viewer));

        let mut row = InstalledApp {
            id: "desktop:photo.desktop".into(),
            name: "Photos".into(),
            version: String::new(),
            publisher: String::new(),
            source: "Desktop entry".into(),
            scope: "System".into(),
            size_bytes: None,
            action: ActionKind::Unavailable,
            review: String::new(),
        };
        photo.describe(&mut row, counts[photo], true, true);
        assert_eq!(row.action, ActionKind::Unavailable);
        assert!(row.review.contains("multiple visible apps"));
        let (_, retry) =
            debian_package("photo:amd64\tphoto\tamd64\t2:1.0-1\tdeinstall ok installed\t\t\t147")
                .unwrap();
        assert_eq!(retry.protection, Protection::Allowed);
    }

    #[test]
    fn rpm_erase_target_is_arch_qualified_and_rejects_argument_or_selector_syntax() {
        let package =
            rpm_package("photo-viewer\t2\t1.4\t2.fc41\tx86_64\t1708014632\t1234").unwrap();
        assert_eq!(package.target, "photo-viewer-2:1.4-2.fc41.x86_64");
        assert_eq!(package.version, "2:1.4-2.fc41");
        assert_eq!(package.install_time, Some(1_708_014_632));
        for name in [
            "--nodeps",
            "photo*",
            "photo[123]",
            "photo;erase",
            "photo/all",
        ] {
            assert!(
                rpm_package(&format!("{name}\t0\t1.4\t2.fc41\tx86_64\t1708014632\t1234")).is_none()
            );
            assert!(arch_package(name, "1.0-1").is_none());
        }
    }

    #[test]
    fn dpkg_verification_requires_package_absence_even_if_a_new_revision_is_present() {
        assert!(debian_target_absent("photo:amd64", ""));
        assert!(debian_target_absent(
            "photo:amd64",
            "photo:amd64\t1.0\tdeinstall ok config-files\nphoto:arm64\t1.0\tinstall ok installed\n"
        ));
        assert!(!debian_target_absent(
            "photo:amd64",
            "photo:amd64\t2.0\tinstall ok installed\n"
        ));
        assert!(!debian_target_absent(
            "photo:amd64",
            "photo:amd64\t2.0\tdeinstall ok half-installed\n"
        ));
        assert_eq!(shell_quote("literal'quote"), r"'literal'\''quote'");
    }

    #[test]
    fn pacman_receives_yes_only_for_the_exact_single_reviewed_target() {
        let package = arch_package("photo-editor", "2:1.0-1").unwrap();
        let fixtures = [
            ("Packages (1) photo-editor-2:1.0-1", true),
            ("Packages (1) photo-editor-2:1.0-2", false),
            ("Packages (2) photo-editor-2:1.0-1  other-2.0-1", false),
            ("Packages (1) other-2.0-1", false),
            (
                "Package (1)  Old Version  Net Change\n\nphoto-editor  2:1.0-1  -1.23 MiB",
                true,
            ),
        ];
        for (plan, expected_yes) in fixtures {
            let transcript =
                format!("checking dependencies...\n\n{plan}\n\n:: {PACMAN_REMOVE_PROMPT}");
            let mut fake = command("/bin/sh");
            fake.args([
                "-c",
                "printf '%s' \"$1\"; IFS= read -r response && test \"$response\" = y",
                "pacman-fixture",
                &transcript,
            ]);
            let (status, _, confirmed) = run_pacman(&mut fake, &package).unwrap();
            assert_eq!(status.success(), expected_yes, "{plan}");
            assert_eq!(confirmed, expected_yes, "{plan}");
        }
    }
}
