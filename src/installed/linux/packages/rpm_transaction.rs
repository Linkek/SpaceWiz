use super::InstalledApp;
use super::{
    Outcome, Package, RPM, command, command_error, read_bounded, removal_command, run_interactive,
    shell_quote, status_or_error, system_executable, trusted_system_file,
};
use std::path::Path;

const DNF: &str = "/usr/bin/dnf";
const DNF5: &str = "/usr/bin/dnf5";
const YUM: &str = "/usr/bin/yum";
const ZYPPER: &str = "/usr/bin/zypper";
const SCRIPT: &str = "/usr/bin/script";
const DNF_PROMPT: &str = "Is this ok [y/N]:";

#[derive(Clone, Copy)]
pub(super) enum Route {
    Dnf(&'static str),
    Zypper,
    Standalone,
}

pub(super) fn route() -> Option<Route> {
    if ["/usr/sbin/urpme", "/usr/bin/tdnf", "/etc/urpmi/urpmi.cfg"]
        .iter()
        .any(|path| Path::new(path).exists())
    {
        return None;
    }
    let dnf = [DNF, DNF5, YUM]
        .into_iter()
        .find(|path| system_executable(path))
        .map(Route::Dnf);
    let zypp = system_executable(ZYPPER) && system_executable(SCRIPT);
    let has_zypp = [ZYPPER, "/etc/zypp/zypp.conf", "/etc/zypp/locks"]
        .iter()
        .any(|path| !matches!(Path::new(path).try_exists(), Ok(false)));
    let has_dnf = [
        DNF,
        DNF5,
        YUM,
        "/etc/dnf",
        "/etc/yum",
        "/etc/yum.conf",
        "/usr/share/dnf5/libdnf.conf.d",
    ]
    .iter()
    .any(|path| !matches!(Path::new(path).try_exists(), Ok(false)));
    match (has_dnf, has_zypp) {
        (false, false) => Some(Route::Standalone),
        (true, false) => dnf,
        (false, true) => zypp.then_some(Route::Zypper),
        (true, true) => {
            // Both tools can be installed together. Use the distribution's native
            // frontend so its locks and protections survive the authorization wait.
            let os_release = Path::new("/etc/os-release");
            if !trusted_system_file(os_release) {
                return None;
            }
            let release = read_bounded(os_release, 64 * 1024)?;
            let release = std::str::from_utf8(&release).ok()?;
            let mut ids = release
                .lines()
                .filter_map(|line| {
                    line.strip_prefix("ID=")
                        .or_else(|| line.strip_prefix("ID_LIKE="))
                })
                .flat_map(|ids| ids.trim_matches(['"', '\'']).split_ascii_whitespace());
            if ids
                .clone()
                .any(|id| id == "suse" || id == "sles" || id.starts_with("opensuse"))
            {
                zypp.then_some(Route::Zypper)
            } else if ids.any(|id| matches!(id, "fedora" | "rhel" | "centos")) {
                dnf
            } else {
                None
            }
        }
    }
}

pub(super) fn uninstall(app: &InstalledApp, package: &Package) -> Result<Outcome, String> {
    let route = route().ok_or("The RPM frontend's removal policy is unavailable.")?;
    let program = match route {
        Route::Dnf(program) => program,
        Route::Zypper => ZYPPER,
        Route::Standalone => RPM,
    };
    let (mut child, via_polkit) = removal_command(program)?;
    let status = match route {
        Route::Dnf(_) => {
            // Supplying the install root as its own argument also keeps 'remove'
            // out of DNF4's first-non-option command alias expansion.
            child
                .args([
                    "--installroot",
                    "/",
                    "--disablerepo=*",
                    "--color=never",
                    "--setopt=assumeyes=False",
                    "--setopt=defaultyes=False",
                    "--setopt=clean_requirements_on_remove=False",
                    "remove",
                ])
                .arg(&package.target);
            let (status, transcript, confirmed) = run_interactive(&mut child, None, |text| {
                text.contains(DNF_PROMPT)
                    .then(|| dnf_plan_matches(text, package))
            })?;
            if status.success() && !confirmed {
                return Err(
                    "The native package manager did not confirm the exact reviewed removal.".into(),
                );
            }
            status_or_error(
                status,
                via_polkit,
                "The native package manager refused removal",
                &transcript,
            )?
        }
        Route::Zypper => {
            let (name, arch) = name_arch(package)?;
            child
                .args([
                    "--xmlout",
                    "--no-refresh",
                    "--disable-repositories",
                    "remove",
                    "--no-clean-deps",
                    "--no-force-resolution",
                ])
                .arg(format!("{name}.{arch}={}", package.version));
            // Zypper reads /dev/tty directly. Allocate a private terminal on the
            // user's side of pkexec. The elevated executable remains Zypper.
            let words = std::iter::once(child.get_program())
                .chain(child.get_args())
                .map(|arg| arg.to_str().map(shell_quote))
                .collect::<Option<Vec<_>>>()
                .ok_or("Invalid Zypper argument.")?;
            let mut terminal = command(SCRIPT);
            terminal.args([
                "--quiet",
                "--return",
                "--flush",
                "--command",
                &format!("exec {}", words.join(" ")),
                "/dev/null",
            ]);
            let (status, transcript, confirmed) =
                run_interactive(&mut terminal, Some(b"<prompt "), |text| {
                    text.contains("</prompt>")
                        .then(|| zypper_plan_matches(text, name, arch, &package.version))
                })?;
            if !confirmed && !(via_polkit && status.code() == Some(126)) {
                return Err("Zypper did not propose a single removal of the reviewed package. Check package locks and dependencies.".into());
            }
            status_or_error(
                status,
                via_polkit,
                "Zypper could not remove this package",
                &transcript,
            )?
        }
        Route::Standalone => {
            let output = child
                .args(["--root", "/", "--erase", "--"])
                .arg(&package.target)
                .output()
                .map_err(|error| format!("Could not start RPM: {error}"))?;
            if !output.status.success() && !(via_polkit && output.status.code() == Some(126)) {
                return Err(command_error("RPM could not remove this package", &output));
            }
            output.status
        }
    };
    if via_polkit && status.code() == Some(126) {
        return Ok(Outcome::Cancelled(
            "Package removal authentication was cancelled.".into(),
        ));
    }
    let output = command(RPM)
        .args([
            "--root",
            "/",
            "--query",
            "--all",
            "--queryformat",
            "%{NAME}\t%{ARCH}\\n",
        ])
        .output()
        .map_err(|error| format!("Could not verify the RPM transaction: {error}"))?;
    if !output.status.success() {
        return Err(command_error(
            "Could not verify the RPM transaction",
            &output,
        ));
    }
    if !rpm_installation_absent(package, &String::from_utf8_lossy(&output.stdout))? {
        return Err("A version of the reviewed RPM package is still installed.".into());
    }
    Ok(Outcome::Removed(format!(
        "The package manager uninstalled {}.",
        app.name
    )))
}

fn name_arch(package: &Package) -> Result<(&str, &str), String> {
    let (nvr, arch) = package
        .target
        .rsplit_once('.')
        .ok_or("Invalid RPM architecture.")?;
    let epoch = if package.version.contains(':') {
        ""
    } else {
        "0:"
    };
    let name = nvr
        .strip_suffix(&format!("-{epoch}{}", package.version))
        .ok_or("Invalid RPM version.")?;
    Ok((name, arch))
}

fn rpm_installation_absent(package: &Package, records: &str) -> Result<bool, String> {
    let (name, arch) = name_arch(package)?;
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

fn zypper_plan_matches(transcript: &str, name: &str, arch: &str, version: &str) -> bool {
    // At the prompt Zypper has not closed the outer XML stream yet.
    let xml = format!("{}</stream>", transcript.trim_end());
    let Ok(doc) = roxmltree::Document::parse(&xml) else {
        return false;
    };
    let stream = doc.root_element();
    let Some(prompt) = stream.last_element_child() else {
        return false;
    };
    if !stream.has_tag_name("stream")
        || !prompt.has_tag_name("prompt")
        || prompt.attribute("id") != Some("0")
        || !prompt
            .children()
            .any(|option| option.has_tag_name("option") && option.attribute("value") == Some("y"))
    {
        return false;
    }
    let Some(summary) = prompt.prev_sibling_element() else {
        return false;
    };
    if !summary.has_tag_name("install-summary")
        || summary.attribute("packages-to-change") != Some("1")
    {
        return false;
    }
    let Some(remove) = summary.first_element_child() else {
        return false;
    };
    let Some(item) = remove.first_element_child() else {
        return false;
    };
    remove.has_tag_name("to-remove")
        && remove.next_sibling_element().is_none()
        && item.has_tag_name("solvable")
        && item.next_sibling_element().is_none()
        && item.attribute("type") == Some("package")
        && item.attribute("name") == Some(name)
        && item.attribute("arch") == Some(arch)
        && item.attribute("edition") == Some(version)
        && item.attribute("repository") == Some("@System")
}

fn dnf_plan_matches(transcript: &str, package: &Package) -> bool {
    let Some((before, after)) = transcript.split_once(DNF_PROMPT) else {
        return false;
    };
    if !after.trim().is_empty() {
        return false;
    }
    let mut lines = before
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty());
    if !lines.any(|line| line == "Removing:") {
        return false;
    }
    let rows = lines
        .by_ref()
        .take_while(|line| !matches!(*line, "Transaction Summary" | "Transaction Summary:"));
    // DNF4 can wrap a long package name onto a separate line.
    let row: Vec<_> = rows.flat_map(str::split_ascii_whitespace).collect();
    let [name, arch, version, _repo, _size, ..] = row.as_slice() else {
        return false;
    };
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
    let Some(count) = rest.next() else {
        return false;
    };
    let single = count.split_ascii_whitespace().collect::<Vec<_>>();
    matches!(
        single.as_slice(),
        ["Remove", "1", "Package"] | ["Removing:", "1", "package"]
    ) && rest
        .all(|line| line.starts_with("Freed space:") || line.starts_with("After this operation,"))
}

#[cfg(test)]
mod tests {
    use super::super::rpm_package;
    use super::*;

    #[test]
    fn dnf_accepts_only_the_reviewed_evr_arch_and_one_removal() {
        let package = rpm_package("viewer\t0\t1.2\t3\tnoarch\t53\t74").unwrap();
        let dnf4 = "Removing:\n viewer noarch 1.2-3 @System 74\n\nTransaction Summary\n=====\nRemove  1 Package\n\nFreed space: 74\nIs this ok [y/N]: ";
        let dnf5 = "Removing:\n viewer noarch 1.2-3 @System 74 B\n\nTransaction Summary:\n Removing: 1 package\n\nAfter this operation, 74 B will be freed (install 0 B, remove 74 B).\nIs this ok [y/N]: ";
        for sample in [dnf4, dnf5] {
            assert!(dnf_plan_matches(sample, &package));
            for bad in [
                sample.replace("1.2-3", "2:1.2-3"),
                sample.replace("noarch", "x86_64"),
                sample.replace("1.2-3", "1.2-4"),
                sample.replace("1 Package", "2 Packages").replace("1 package", "2 packages"),
                sample.replace("Transaction Summary", "Removing dependent packages:\n other noarch 1-1 @System 1\nTransaction Summary"),
                sample.replace("Is this ok", "Install 1 Package\nIs this ok"),
            ] {
                assert!(!dnf_plan_matches(&bad, &package), "{bad}");
            }
        }
        assert_eq!(
            rpm_installation_absent(&package, "viewer\tx86_64\n"),
            Ok(true)
        );
        assert_eq!(
            rpm_installation_absent(&package, "viewer\tnoarch\n"),
            Ok(false)
        );
        assert!(rpm_installation_absent(&package, "broken record\n").is_err());
    }

    #[test]
    fn zypper_requires_the_exact_xml_plan_and_transaction_prompt() {
        let plan = r#"<stream><install-summary packages-to-change="1"><to-remove><solvable type="package" name="viewer" edition="2:1.2-3" arch="noarch" repository="@System" /></to-remove></install-summary><prompt id="0"><option value="y"/></prompt>"#;
        let check = |xml: &str| zypper_plan_matches(xml, "viewer", "noarch", "2:1.2-3");
        assert!(check(plan));
        for bad in [
            plan.replace("2:1.2-3", "1.2-3"),
            plan.replace("noarch", "x86_64"),
            plan.replace("to-remove", "to-install"),
            plan.replace("id=\"0\"", "id=\"1\""),
            plan.replace("</to-remove>", "<solvable name=\"other\"/></to-remove>"),
            plan.replace("</install-summary>", "<to-install/></install-summary>"),
        ] {
            assert!(!check(&bad), "{bad}");
        }
    }

    #[test]
    fn private_terminal_aborts_a_second_question_after_confirming_the_reviewed_plan() {
        if !Path::new(SCRIPT).exists() || !Path::new("/usr/bin/timeout").exists() {
            return;
        }
        let fixture = r#"trap 'exit 23' INT
printf '<prompt id="0">reviewed</prompt>\n'
IFS= read -r answer </dev/tty && test "$answer" = y || exit 29
printf '<pro'
sleep 0.1
printf 'mpt id="9">unexpected</prompt>\n'
IFS= read -r second </dev/tty && exit 30
exit 31"#;
        let mut child = command("/usr/bin/timeout");
        child.args([
            "8",
            SCRIPT,
            "--quiet",
            "--return",
            "--flush",
            "--command",
            fixture,
            "/dev/null",
        ]);
        let (status, transcript, confirmed) =
            run_interactive(&mut child, Some(b"<prompt "), |text| {
                text.contains("reviewed</prompt>").then_some(true)
            })
            .unwrap();
        assert!(confirmed, "{transcript}");
        assert!(
            matches!(status.code(), Some(23 | 130)),
            "{status} {transcript}"
        );
    }
}
