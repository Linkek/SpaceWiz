use super::{
    Outcome, Package, RPM, command, command_error, removal_command,
    run_interactive, status_or_error, system_executable,
};
use super::InstalledApp;
use std::path::Path;

const DNF: &str = "/usr/bin/dnf";
const DNF5: &str = "/usr/bin/dnf5";
const YUM: &str = "/usr/bin/yum";
const DNF_PROMPT: &str = "Is this ok [y/N]:";

#[derive(Clone, Copy)]
pub(super) enum Route {
    Dnf(&'static str),
    Standalone,
}

pub(super) fn route() -> Option<Route> {
    // These frontends have their own holds or dependency policy. Erasing through
    // RPM directly would bypass it even when the package database is mutable.
    if ["/usr/bin/zypper", "/etc/zypp/zypp.conf", "/usr/sbin/urpme", "/usr/bin/tdnf"]
        .iter().any(|path| Path::new(path).exists()) {
        return None;
    }
    if let Some(program) = [DNF, DNF5, YUM].into_iter().find(|path| system_executable(path)) {
        return Some(Route::Dnf(program));
    }
    let configured = [DNF, DNF5, YUM, "/etc/dnf", "/etc/yum", "/etc/yum.conf",
        "/usr/share/dnf5/libdnf.conf.d", "/etc/zypp/locks", "/etc/urpmi/urpmi.cfg"];
    configured.iter().all(|path| matches!(Path::new(path).try_exists(), Ok(false))).then_some(Route::Standalone)
}

pub(super) fn uninstall(app: &InstalledApp, package: &Package) -> Result<Outcome, String> {
    let route = route().ok_or("The RPM frontend's removal policy is unavailable.")?;
    let program = match route {
        Route::Dnf(program) => program,
        Route::Standalone => RPM,
    };
    let (mut child, via_polkit) = removal_command(program)?;
    let status = match route {
        Route::Dnf(_) => {
            // Supplying the install root as its own argument also keeps 'remove'
            // out of DNF4's first-non-option command alias expansion.
            child.args(["--installroot", "/", "--disablerepo=*", "--color=never",
                "--setopt=assumeyes=False", "--setopt=defaultyes=False",
                "--setopt=clean_requirements_on_remove=False", "remove"])
                .arg(&package.target);
            let (status, transcript, confirmed) = run_interactive(&mut child, |text| {
                text.contains(DNF_PROMPT).then(|| dnf_plan_matches(text, package))
            })?;
            if status.success() && !confirmed {
                return Err("The native package manager did not confirm the exact reviewed removal.".into());
            }
            status_or_error(status, via_polkit, "The native package manager refused removal", &transcript)?
        }
        Route::Standalone => {
            let output = child.args(["--root", "/", "--erase", "--"]).arg(&package.target)
                .output().map_err(|error| format!("Could not start RPM: {error}"))?;
            if !output.status.success() && !(via_polkit && output.status.code() == Some(126)) {
                return Err(command_error("RPM could not remove this package", &output));
            }
            output.status
        }
    };
    if via_polkit && status.code() == Some(126) {
        return Ok(Outcome::Cancelled("Package removal authentication was cancelled.".into()));
    }
    let output = command(RPM).args(["--root", "/", "--query", "--all", "--queryformat", "%{NAME}\t%{ARCH}\\n"])
        .output().map_err(|error| format!("Could not verify the RPM transaction: {error}"))?;
    if !output.status.success() {
        return Err(command_error("Could not verify the RPM transaction", &output));
    }
    if !rpm_installation_absent(package, &String::from_utf8_lossy(&output.stdout))? {
        return Err("A version of the reviewed RPM package is still installed.".into());
    }
    Ok(Outcome::Removed(format!("The package manager uninstalled {}.", app.name)))
}

fn rpm_installation_absent(package: &Package, records: &str) -> Result<bool, String> {
    let (nvr, arch) = package.target.rsplit_once('.').ok_or("Invalid RPM architecture.")?;
    let epoch = if package.version.contains(':') { "" } else { "0:" };
    let name = nvr.strip_suffix(&format!("-{epoch}{}", package.version)).ok_or("Invalid RPM version.")?;
    for line in records.lines() {
        let Some((listed_name, listed_arch)) = line.split_once('\t') else {
            return Err("RPM returned an incomplete package record.".into());
        };
        if listed_arch.is_empty() || listed_name.is_empty() || listed_arch.contains('\t') {
            return Err("RPM returned an incomplete package record.".into());
        }
        if listed_name == name && listed_arch == arch {
            return Ok(false);
        }
    }
    Ok(true)
}

fn dnf_plan_matches(transcript: &str, package: &Package) -> bool {
    let Some((before, after)) = transcript.split_once(DNF_PROMPT) else { return false };
    if !after.trim().is_empty() {
        return false;
    }
    let mut lines = before.lines().map(str::trim).filter(|line| !line.is_empty());
    if !lines.any(|line| line == "Removing:") {
        return false;
    }
    let rows = lines.by_ref().take_while(|line| !matches!(*line, "Transaction Summary" | "Transaction Summary:"));
    // DNF4 can wrap a long package name onto a separate line.
    let row: Vec<_> = rows.flat_map(str::split_ascii_whitespace).collect();
    let [name, arch, version, _repo, _size, ..] = row.as_slice() else { return false };
    if row.len() > 6 {
        return false;
    }
    let epoch_prefix = if version.contains(':') { "" } else { "0:" };
    if format!("{name}-{epoch_prefix}{version}.{arch}") != package.target {
        return false;
    }
    // Both DNF tables list the transaction rows before the summary. Accept only
    // one row, one removal count, and the optional disk space line.
    let mut rest = lines.filter(|line| !line.bytes().all(|b| b == b'='));
    let Some(count) = rest.next() else { return false };
    let single = count.split_ascii_whitespace().collect::<Vec<_>>();
    matches!(single.as_slice(), ["Remove", "1", "Package"] | ["Removing:", "1", "package"])
        && rest.all(|line| line.starts_with("Freed space:") || line.starts_with("After this operation,"))
}
