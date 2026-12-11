use super::{Outcome, app_executable, bundle_metadata, read_info, review_stamp};
use std::collections::BTreeSet;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

pub(super) struct Uninstaller {
    path: PathBuf,
    stamp: String,
}

pub(super) enum Match {
    None,
    Verified(Uninstaller),
    Unverified,
}

pub(super) fn find(bundle: &Path, product: &str, device: u64, in_suite: bool) -> Match {
    find_with(bundle, product, device, in_suite, signed_match)
}

fn find_with(
    bundle: &Path,
    product: &str,
    device: u64,
    in_suite: bool,
    verify: impl Fn(&Path, &Path) -> bool,
) -> Match {
    let mut candidates = BTreeSet::new();
    for folder in [
        "Contents",
        "Contents/MacOS",
        "Contents/Resources",
        "Contents/Helpers",
    ] {
        collect(&bundle.join(folder), &mut candidates, is_uninstaller);
    }
    if let Some(directory) = bundle.parent() {
        let bundle_name = bundle
            .file_stem()
            .and_then(|stem| stem.to_str())
            .unwrap_or_default();
        collect(directory, &mut candidates, |name| {
            matching_product(name, product)
                || matching_product(name, bundle_name)
                || (in_suite && is_uninstaller(name))
        });
    }
    candidates.remove(bundle);
    if candidates.is_empty() {
        return Match::None;
    }
    let mut verified = candidates.into_iter().filter_map(|path| {
        // A generic sibling in a suite can belong to a different product from the same vendor.
        // An embedded uninstaller or specifically named sibling can be matched to this app.
        if !path.starts_with(bundle) {
            let name = path.file_name()?.to_str()?;
            let bundle_name = bundle.file_stem()?.to_str()?;
            if !matching_product(name, product) && !matching_product(name, bundle_name) {
                return None;
            }
        }
        let stamp = stamp(&path, device)?;
        verify(bundle, &path).then_some(Uninstaller { path, stamp })
    });
    match (verified.next(), verified.next()) {
        (Some(uninstaller), None) => Match::Verified(uninstaller),
        _ => Match::Unverified,
    }
}

fn collect(directory: &Path, candidates: &mut BTreeSet<PathBuf>, matches: impl Fn(&str) -> bool) {
    if !directory.canonicalize().is_ok_and(|path| path == directory) {
        return;
    }
    if let Ok(entries) = fs::read_dir(directory) {
        for entry in entries.flatten() {
            if entry.file_name().to_str().is_some_and(&matches) {
                candidates.insert(entry.path());
            }
        }
    }
}

fn is_uninstaller(name: &str) -> bool {
    name.split(|character: char| !character.is_alphanumeric())
        .any(|word| {
            word.eq_ignore_ascii_case("uninstall") || word.eq_ignore_ascii_case("uninstaller")
        })
}

fn matching_product(file_name: &str, product: &str) -> bool {
    let Some(stem) = Path::new(file_name)
        .file_stem()
        .and_then(|stem| stem.to_str())
    else {
        return false;
    };
    !product.is_empty()
        && [
            format!("Uninstall {product}"),
            format!("{product} Uninstaller"),
        ]
        .iter()
        .any(|candidate| stem.eq_ignore_ascii_case(candidate))
}

fn stamp(path: &Path, device: u64) -> Option<String> {
    if !super::is_app(path) {
        return None;
    }
    let bundle = bundle_metadata(path, device).ok()?;
    let info = read_info(path)?;
    let executable = app_executable(path, &info)?;
    if executable.canonicalize().ok()? != executable {
        return None;
    }
    let executable = fs::symlink_metadata(executable).ok()?;
    if !executable.is_file() || executable.permissions().mode() & 0o111 == 0 {
        return None;
    }
    let info_file = fs::symlink_metadata(path.join("Contents/Info.plist")).ok()?;
    Some(format!(
        "{}|{}|{}",
        review_stamp(&bundle),
        review_stamp(&info_file),
        review_stamp(&executable),
    ))
}

fn signed_match(bundle: &Path, uninstaller: &Path) -> bool {
    let Some(team) = signing_team(bundle) else {
        return false;
    };
    let requirement = format!("anchor apple generic and certificate leaf[subject.OU] = \"{team}\"");
    [bundle, uninstaller].into_iter().all(|path| {
        Command::new("/usr/bin/codesign")
            .args(["--verify", "--strict", "--all-architectures", "-R"])
            .arg(&requirement)
            .arg(path)
            .output()
            .is_ok_and(|output| output.status.success())
    })
}

fn signing_team(path: &Path) -> Option<String> {
    let output = Command::new("/usr/bin/codesign")
        .args(["--display", "--verbose=4"])
        .arg(path)
        .output()
        .ok()?;
    output.status.success().then_some(())?;
    let stderr = String::from_utf8_lossy(&output.stderr);
    let team = stderr
        .lines()
        .find_map(|line| line.strip_prefix("TeamIdentifier="))?;
    (team.len() == 10
        && team
            .bytes()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit()))
    .then(|| team.to_owned())
}

impl Uninstaller {
    pub(super) fn stamp(&self) -> String {
        format!("{}|{}", self.path.display(), self.stamp)
    }

    pub(super) fn review(&self, app: &Path) -> String {
        format!(
            "Run the vendor uninstaller at {} for {}. Follow its prompts to finish.",
            self.path.display(),
            app.display()
        )
    }

    pub(super) fn run(&self, device: u64, name: &str) -> Result<Outcome, String> {
        if stamp(&self.path, device).as_deref() != Some(&self.stamp) {
            return Err("The vendor uninstaller changed. Refresh Apps and review it again.".into());
        }
        let output = Command::new("/usr/bin/open")
            .args(["-n", "-a"])
            .arg(&self.path)
            .output()
            .map_err(|error| {
                format!("Could not launch the vendor uninstaller for {name}: {error}")
            })?;
        if output.status.success() {
            Ok(Outcome::launched(format!(
                "Opened the vendor uninstaller for {name}. Finish removal in its window."
            )))
        } else {
            Err(format!(
                "macOS could not open the vendor uninstaller for {name}."
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installed::macos::tests::{TestRoot, write_app};
    use std::os::unix::fs::{MetadataExt, symlink};

    #[test]
    fn only_a_specific_verified_native_helper_is_selected() {
        let temp = TestRoot::new();
        let app = temp.0.join("Sample.app");
        write_app(&app, "org.fixture.Sample");
        let device = fs::metadata(&app).unwrap().dev();
        let almost = temp.0.join("Sample Pro Uninstaller.app");
        write_app(&almost, "org.fixture.Other");
        let helper = temp.0.join("Uninstall Sample.app");
        symlink(&almost, &helper).unwrap();
        assert!(matches!(
            find_with(&app, "Sample", device, false, |_, _| true),
            Match::Unverified
        ));

        fs::remove_file(&helper).unwrap();
        write_app(&helper, "org.fixture.SampleUninstaller");
        assert!(matches!(
            find_with(&app, "Sample", device, false, |_, _| false),
            Match::Unverified
        ));
        let Match::Verified(matched) = find_with(&app, "Sample", device, false, |_, candidate| {
            candidate == helper
        }) else {
            panic!("expected a verified sibling");
        };
        assert!(matched.review(&app).contains(&*helper.to_string_lossy()));

        let embedded = app.join("Contents/Resources/Uninstall.app");
        write_app(&embedded, "org.fixture.SampleEmbeddedUninstaller");
        assert!(matches!(
            find_with(&app, "Sample", device, false, |_, _| true),
            Match::Unverified
        ));
        fs::rename(&helper, temp.0.join("old-uninstaller.app")).unwrap();
        assert!(matches!(
            find_with(&app, "Sample", device, false, |_, _| true),
            Match::Verified(_)
        ));
    }
}
