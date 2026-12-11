use super::{Outcome, is_app, review_stamp};
use serde_json::Value;
use std::collections::HashMap;
use std::fs::{self, Metadata, OpenOptions};
use std::io::Read;
use std::os::macos::fs::MetadataExt as MacMetadataExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Component, Path, PathBuf};
use std::process::Command;

const PREFIXES: [&str; 2] = ["/opt/homebrew", "/usr/local"];
const MAX_METADATA: u64 = 4 * 1024 * 1024;
const MAX_STAGE_DEPTH: usize = 8;

#[derive(Default)]
pub(super) struct CaskIndex(HashMap<PathBuf, Option<Cask>>);

#[derive(Clone)]
pub(super) struct Cask {
    name: String,
    brew: PathBuf,
    prefix: PathBuf,
    evidence: Vec<(PathBuf, String)>,
}

struct AppArtifact {
    source: PathBuf,
    destination: PathBuf,
}

pub(super) enum Match {
    None,
    Installed(Cask),
    Unverified,
}

impl CaskIndex {
    pub(super) fn discover() -> Self {
        Self::from_prefixes(PREFIXES.iter().map(Path::new))
    }

    fn from_prefixes<'a>(prefixes: impl IntoIterator<Item = &'a Path>) -> Self {
        let mut index = Self::default();
        for prefix in prefixes {
            let room = prefix.join("Caskroom");
            if !real_directory(&room) {
                continue;
            }
            let brew = brew_binary(prefix);
            for entry in children(&room) {
                if !real_directory(&entry) {
                    continue;
                }
                let Some(token) = entry.file_name().and_then(|token| token.to_str()) else {
                    continue;
                };
                let receipt = entry.join(".metadata/INSTALL_RECEIPT.json");
                let record = (|| {
                    let (file, version) = installed_caskfile(&entry, token)?;
                    let receipt_data = read_json(&receipt)?;
                    let source = receipt_data.get("source")?;
                    let tap = source.get("tap")?.as_str()?;
                    if let Some(recorded) = source.get("version").and_then(Value::as_str)
                        && recorded != version
                    {
                        return None;
                    }
                    let name = qualified_name(tap, token)?;
                    let config = entry.join(".metadata/config.json");
                    let artifact = installed_app_artifact(
                        &read_json(&file)?,
                        &receipt_data,
                        &read_json(&config)?,
                    )?;
                    let cask = brew.as_ref().and_then(|brew| {
                        let evidence = [brew.clone(), receipt, file, config]
                            .into_iter()
                            .map(|path| record_file(path, false))
                            .collect::<Option<Vec<_>>>()?;
                        Some(Cask {
                            name,
                            brew: brew.clone(),
                            prefix: prefix.to_owned(),
                            evidence,
                        })
                    });
                    Some((cask, version, artifact))
                })();
                let mut artifacts = Self::default();
                for stage in children(&entry) {
                    let Some(stage_name) = stage.file_name().and_then(|name| name.to_str()) else {
                        continue;
                    };
                    if stage_name.starts_with('.') || !real_directory(&stage) {
                        continue;
                    }
                    let matched = record
                        .as_ref()
                        .filter(|(_, version, _)| version == stage_name)
                        .and_then(|(cask, _, artifact)| {
                            Some((
                                cask.as_ref()?,
                                stage.join(&artifact.source),
                                &artifact.destination,
                            ))
                        });
                    artifacts.record_stage(&stage, matched.as_ref(), 0);
                }
                if let Some((_, _, artifact)) = record {
                    // A valid registration still claims its destination when the staged link
                    // is missing. Trash would leave that registration behind.
                    artifacts.0.entry(artifact.destination).or_insert(None);
                }
                let single_destination = artifacts.0.len() == 1;
                for (target, cask) in artifacts.0 {
                    // A generic Homebrew artifact can install another .app alongside the
                    // explicit app stanza. Its staged link also counts toward removal scope.
                    index.record(target, cask.filter(|_| single_destination));
                }
            }
        }
        index
    }

    pub(super) fn lookup(&self, app: &Path) -> Match {
        match self.0.get(app) {
            None => Match::None,
            Some(None) => Match::Unverified,
            Some(Some(cask)) => Match::Installed(cask.clone()),
        }
    }

    fn record_stage(
        &mut self,
        stage: &Path,
        matched: Option<&(&Cask, PathBuf, &PathBuf)>,
        depth: usize,
    ) {
        if depth > MAX_STAGE_DEPTH {
            return;
        }
        for path in children(stage) {
            let Ok(metadata) = fs::symlink_metadata(&path) else {
                continue;
            };
            if metadata.is_dir() && !is_app(&path) {
                self.record_stage(&path, matched, depth + 1);
            }
            if !metadata.file_type().is_symlink() || !is_app(&path) {
                continue;
            }
            let Some(target) = fs::read_link(&path)
                .ok()
                .filter(|target| target.is_absolute())
            else {
                continue;
            };
            if !is_app(&target) || target.canonicalize().ok().as_ref() != Some(&target) {
                continue;
            }
            // Homebrew links each staged app back to its installed target after moving
            // that app into place. A later replacement at that path is ambiguous.
            let cask = matched.and_then(|(cask, source, destination)| {
                if source != &path || *destination != &target {
                    return None;
                }
                let installed = fs::symlink_metadata(&target).ok()?;
                if !installed.is_dir()
                    || (installed.st_birthtime(), installed.st_birthtime_nsec())
                        > (metadata.st_birthtime(), metadata.st_birthtime_nsec())
                {
                    return None;
                }
                let mut cask = (*cask).clone();
                cask.evidence.push(record_file(path, true)?);
                Some(cask)
            });
            self.record(target, cask);
        }
    }

    fn record(&mut self, target: PathBuf, cask: Option<Cask>) {
        self.0
            .entry(target)
            .and_modify(|previous| *previous = None)
            .or_insert(cask);
    }
}

fn children(path: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
}

fn real_directory(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|metadata| metadata.is_dir())
        && path.canonicalize().is_ok_and(|canonical| canonical == path)
}

fn brew_binary(prefix: &Path) -> Option<PathBuf> {
    let wrapper = prefix.join("bin/brew");
    let executable = wrapper.canonicalize().ok()?;
    if executable != wrapper && executable != prefix.join("Homebrew/bin/brew") {
        return None;
    }
    let metadata = fs::symlink_metadata(&executable).ok()?;
    (metadata.is_file() && trusted(&metadata) && metadata.mode() & 0o111 != 0).then_some(wrapper)
}

fn installed_caskfile(cask: &Path, token: &str) -> Option<(PathBuf, String)> {
    let metadata = cask.join(".metadata");
    if !real_directory(&metadata) {
        return None;
    }
    let newest = children(&metadata)
        .filter(|version| real_directory(version))
        .flat_map(|version| children(&version))
        .max_by(|a, b| a.file_name().cmp(&b.file_name()))?;
    if !real_directory(&newest) {
        return None;
    }
    let version = newest.parent()?.file_name()?.to_str()?.to_owned();
    let caskfile = ["json", "internal.json", "rb"]
        .map(|extension| newest.join("Casks").join(format!("{token}.{extension}")))
        .into_iter()
        .find(|path| path.exists())?;
    Some((caskfile, version))
}

fn read_json(path: &Path) -> Option<Value> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    let metadata = file.metadata().ok()?;
    if !metadata.is_file() || !trusted(&metadata) || metadata.len() > MAX_METADATA {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_METADATA + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_METADATA {
        return None;
    }
    serde_json::from_slice(&bytes).ok()
}

fn installed_app_artifact(
    caskfile: &Value,
    receipt: &Value,
    config: &Value,
) -> Option<AppArtifact> {
    let caskfile = caskfile.as_object()?;
    let artifacts = match caskfile.get("artifacts") {
        Some(artifacts) => artifacts,
        None => receipt.get("uninstall_artifacts")?,
    };
    let mut apps = artifacts
        .as_array()?
        .iter()
        .filter_map(|entry| entry.get("app"));
    let args = apps.next()?.as_array()?;
    if apps.next().is_some() {
        // A single-app review would not authorize removal of a different application.
        return None;
    }
    let source = args.first().and_then(Value::as_str).map(Path::new)?;
    if !is_app(source)
        || source
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
    {
        return None;
    }
    let config = config.as_object()?;
    let appdir = ["explicit", "env", "default"]
        .iter()
        .find_map(|layer| config.get(*layer)?.get("appdir"))
        .map(Value::as_str)
        .unwrap_or(Some("/Applications"))?;
    if !Path::new(appdir).is_absolute() {
        return None;
    }
    let installed = match args.as_slice() {
        [_] => Path::new(source.file_name()?),
        [_, options] => Path::new(options.get("target")?.as_str()?),
        _ => return None,
    };
    let destination = Path::new(appdir).join(installed);
    if destination
        .components()
        .any(|part| matches!(part, Component::ParentDir))
    {
        return None;
    }
    let source = if let Some(only_path) = caskfile
        .get("url_specs")
        .and_then(|specs| specs.get("only_path"))
    {
        let only_path = Path::new(only_path.as_str()?);
        if only_path
            .components()
            .any(|part| !matches!(part, Component::Normal(_)))
        {
            return None;
        }
        only_path.join(source)
    } else {
        source.to_owned()
    };
    Some(AppArtifact {
        source,
        destination,
    })
}

fn trusted(metadata: &Metadata) -> bool {
    // SAFETY: geteuid has no arguments.
    let uid = unsafe { libc::geteuid() };
    (metadata.uid() == uid || metadata.uid() == 0)
        && (metadata.file_type().is_symlink() || metadata.mode() & 0o022 == 0)
}

fn record_file(path: PathBuf, link: bool) -> Option<(PathBuf, String)> {
    let metadata = fs::symlink_metadata(&path).ok()?;
    let parent = path.parent()?;
    if !real_directory(parent) || !trusted(&metadata) {
        return None;
    }
    let stamp = if metadata.is_file() && !link {
        review_stamp(&metadata)
    } else if metadata.file_type().is_symlink() {
        let target = fs::read_link(&path).ok()?;
        if !link {
            let real = fs::metadata(&path).ok()?;
            if !real.is_file() || !trusted(&real) || path.file_name()? != "brew" {
                return None;
            }
            format!(
                "{}|{}|{}",
                review_stamp(&metadata),
                target.display(),
                review_stamp(&real)
            )
        } else {
            format!("{}|{}", review_stamp(&metadata), target.display())
        }
    } else {
        return None;
    };
    Some((path, stamp))
}

fn qualified_name(tap: &str, token: &str) -> Option<String> {
    let component = |value: &str| {
        value
            .as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && value
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'+' | b'@' | b'.' | b'_' | b'-'))
    };
    let (owner, repo) = tap.split_once('/')?;
    (component(owner) && component(repo) && component(token)).then(|| format!("{tap}/{token}"))
}

impl Cask {
    pub(super) fn stamp(&self) -> String {
        format!("{}|{:?}", self.name, self.evidence)
    }

    pub(super) fn review(&self, app: &Path) -> String {
        format!(
            "Run Homebrew uninstall for {} at {}. Homebrew may also remove components installed by this cask.",
            self.name,
            app.display()
        )
    }

    fn command(&self, home: &Path) -> Command {
        // Apple Silicon and Intel Homebrew can both be present on one Mac.
        // Select the architecture matching the reviewed prefix to use its Homebrew runtime.
        let arch = match self.prefix.to_str() {
            Some("/opt/homebrew") => Some("-arm64"),
            Some("/usr/local") => Some("-x86_64"),
            _ => None,
        };
        let mut command = if let Some(arch) = arch {
            let mut command = Command::new("/usr/bin/arch");
            command.arg(arch).arg(&self.brew);
            command
        } else {
            Command::new(&self.brew)
        };
        command
            .args(["uninstall", "--cask", "--", &self.name])
            .env_clear()
            .env("HOME", home)
            .env(
                "PATH",
                format!(
                    "{}/bin:{}/sbin:/usr/bin:/bin:/usr/sbin:/sbin",
                    self.prefix.display(),
                    self.prefix.display()
                ),
            )
            .env("HOMEBREW_NO_AUTOREMOVE", "1")
            .env("HOMEBREW_NO_AUTO_UPDATE", "1")
            .env("HOMEBREW_NO_ANALYTICS", "1")
            .env("NONINTERACTIVE", "1")
            .current_dir(home);
        command
    }

    pub(super) fn run(
        &self,
        home: &Path,
        name: &str,
        removed: impl FnOnce() -> bool,
    ) -> Result<Outcome, String> {
        if brew_binary(&self.prefix).as_ref() != Some(&self.brew)
            || self
                .evidence
                .iter()
                .enumerate()
                .any(|(index, (path, expected))| {
                    record_file(path.clone(), index == self.evidence.len() - 1)
                        .is_none_or(|(_, stamp)| &stamp != expected)
                })
        {
            return Err(
                "The Homebrew installation changed. Refresh Apps and review it again.".into(),
            );
        }
        let output = self
            .command(home)
            .output()
            .map_err(|error| format!("Could not start Homebrew for {name}: {error}"))?;
        if !output.status.success() {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let detail = stderr
                .lines()
                .find(|line| line.starts_with("Error:"))
                .unwrap_or("");
            let detail = detail
                .chars()
                .filter(|c| !c.is_control())
                .take(280)
                .collect::<String>();
            return Err(format!(
                "Homebrew could not remove {name} ({}). {detail}",
                output.status
            )
            .trim_end()
            .to_owned());
        }
        if !removed() {
            return Err(format!(
                "Homebrew finished but SpaceWiz could not verify removal of {name} at its reviewed location."
            ));
        }
        Ok(Outcome::Removed(format!("Homebrew removed {name}.")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::installed::macos::tests::TestRoot;
    use std::ffi::OsStr;
    use std::os::unix::fs::{PermissionsExt, symlink};

    fn fixture(prefix: &Path, app: &Path, token: &str) -> PathBuf {
        fs::create_dir_all(prefix.join("bin")).unwrap();
        let brew = prefix.join("bin/brew");
        fs::write(&brew, b"#!/bin/sh\nexit 0\n").unwrap();
        fs::set_permissions(&brew, fs::Permissions::from_mode(0o755)).unwrap();
        let cask = prefix.join("Caskroom").join(token);
        let metadata = cask.join(".metadata");
        let caskfiles = metadata.join("1.2/20261210123456.123/Casks");
        fs::create_dir_all(&caskfiles).unwrap();
        fs::write(caskfiles.join(format!("{token}.json")), "{}").unwrap();
        fs::write(
            metadata.join("config.json"),
            serde_json::json!({"explicit": {"appdir": app.parent().unwrap()}}).to_string(),
        )
        .unwrap();
        fs::write(
            metadata.join("INSTALL_RECEIPT.json"),
            serde_json::json!({
                "source": {"tap": "homebrew/cask", "version": "1.2"},
                "uninstall_artifacts": [{"app": ["Original.app", {"target": app.file_name().unwrap().to_str().unwrap()}]}],
            }).to_string(),
        )
        .unwrap();
        let stage = cask.join("1.2");
        fs::create_dir(&stage).unwrap();
        let link = stage.join("Original.app");
        symlink(app, &link).unwrap();
        link
    }

    #[test]
    fn uses_exact_owner_prefix_scope_and_non_zap_command() {
        let temp = TestRoot::new();
        let prefix = temp.0.join("brew");
        let app = temp.0.join("Applications/Sample.app");
        let homonym = temp.0.join("User/Applications/Sample.app");
        fs::create_dir_all(&app).unwrap();
        fs::create_dir_all(&homonym).unwrap();
        fixture(&prefix, &app, "sample");
        let index = CaskIndex::from_prefixes([prefix.as_path()]);
        assert!(matches!(index.lookup(&homonym), Match::None));
        let Match::Installed(cask) = index.lookup(&app) else {
            panic!("expected an exact installed cask");
        };
        let command = cask.command(&temp.0);
        assert_eq!(command.get_program(), prefix.join("bin/brew").as_os_str());
        assert_eq!(
            command.get_args().collect::<Vec<_>>(),
            ["uninstall", "--cask", "--", "homebrew/cask/sample"].map(OsStr::new)
        );
        assert!(
            command
                .get_envs()
                .any(|(key, value)| key == "HOMEBREW_NO_AUTOREMOVE"
                    && value == Some(OsStr::new("1")))
        );
        assert!(matches!(
            cask.run(&temp.0, "Sample", || true),
            Ok(Outcome::Removed(_))
        ));
    }

    #[test]
    fn conflicting_or_changed_receipts_cannot_be_used() {
        let temp = TestRoot::new();
        let prefix = temp.0.join("brew");
        let other_prefix = temp.0.join("other");
        let app = temp.0.join("Sample.app");
        fs::create_dir(&app).unwrap();
        fixture(&prefix, &app, "sample");
        fixture(&other_prefix, &app, "sample");
        let index = CaskIndex::from_prefixes([prefix.as_path(), other_prefix.as_path()]);
        assert!(matches!(index.lookup(&app), Match::Unverified));

        let index = CaskIndex::from_prefixes([prefix.as_path()]);
        let Match::Installed(cask) = index.lookup(&app) else {
            panic!("expected an exact installed cask");
        };
        fs::write(
            prefix.join("Caskroom/sample/.metadata/config.json"),
            "changed",
        )
        .unwrap();
        assert!(cask.run(&temp.0, "Sample", || true).is_err());
        assert!(qualified_name("other/repo", "-bad").is_none());
        assert!(qualified_name("other/../../", "sample").is_none());
    }

    #[test]
    fn multiple_apps_and_recorded_destination_mismatches_are_unverified() {
        let temp = TestRoot::new();
        let prefix = temp.0.join("brew");
        let app = temp.0.join("Sample.app");
        fs::create_dir(&app).unwrap();
        let link = fixture(&prefix, &app, "sample");
        let metadata = prefix.join("Caskroom/sample/.metadata");
        let caskfile = metadata.join("1.2/20261210123456.123/Casks/sample.json");
        fs::write(
            &caskfile,
            r#"{"artifacts":[{"app":["Original.app",{"target":"Sample.app"}]},{"app":["Another.app"]}]}"#,
        )
        .unwrap();
        assert!(matches!(
            CaskIndex::from_prefixes([prefix.as_path()]).lookup(&app),
            Match::Unverified
        ));

        fs::write(&caskfile, "{}").unwrap();
        fs::write(metadata.join("config.json"), "{}").unwrap();
        assert!(matches!(
            CaskIndex::from_prefixes([prefix.as_path()]).lookup(&app),
            Match::Unverified
        ));

        let other = temp.0.join("Another.app");
        fs::rename(&app, &other).unwrap();
        symlink(&other, &app).unwrap();
        let index = CaskIndex::from_prefixes([prefix.as_path()]);
        assert!(matches!(index.lookup(&other), Match::None));
        assert_eq!(fs::read_link(link).unwrap(), app);
    }

    #[test]
    fn recorded_destination_with_a_missing_staged_link_is_unverified() {
        let temp = TestRoot::new();
        let prefix = temp.0.join("brew");
        let app = temp.0.join("Sample.app");
        fs::create_dir(&app).unwrap();
        let link = fixture(&prefix, &app, "sample");
        fs::remove_file(link).unwrap();
        assert!(matches!(
            CaskIndex::from_prefixes([prefix.as_path()]).lookup(&app),
            Match::Unverified
        ));
    }

    #[test]
    fn a_second_staged_app_link_expands_scope_beyond_the_reviewed_app() {
        let temp = TestRoot::new();
        let prefix = temp.0.join("brew");
        let app = temp.0.join("Sample.app");
        let other = temp.0.join("Secondary.app");
        fs::create_dir(&app).unwrap();
        fs::create_dir(&other).unwrap();
        let link = fixture(&prefix, &app, "sample");
        symlink(&other, link.with_file_name("Secondary.app")).unwrap();
        let index = CaskIndex::from_prefixes([prefix.as_path()]);
        assert!(matches!(index.lookup(&app), Match::Unverified));
        assert!(matches!(index.lookup(&other), Match::Unverified));
    }
}
