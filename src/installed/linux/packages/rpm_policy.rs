use super::{package_name, read_bounded};
use std::collections::HashSet;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};

const STANDARD_LISTS: [&str; 2] = [
    "glob:/etc/dnf/protected.d/*.conf",
    "glob:/etc/yum/protected.d/*.conf",
];
const MAIN_CONFIG: [&str; 2] = ["/etc/dnf/dnf.conf", "/etc/yum.conf"];
const DROP_INS: [&str; 3] = [
    "/usr/share/dnf5/libdnf.conf.d",
    "/etc/dnf/libdnf5.conf.d",
    "/etc/dnf/libdnf.conf.d",
];

pub(super) fn protected_packages() -> Result<HashSet<String>, ()> {
    let mut names = HashSet::from(["dnf".into(), "dnf5".into(), "yum".into()]);
    for spec in STANDARD_LISTS {
        add_packages(spec, &mut names)?;
    }
    // Keep the union of declarations across DNF and Yum. RPM does not apply the
    // frontends' protection policies itself, so a masked declaration is also guarded.
    let mut configs: Vec<_> = MAIN_CONFIG.into_iter().map(PathBuf::from).collect();
    for dir in DROP_INS {
        configs.extend(config_files(Path::new(dir), "")?);
    }
    for path in configs {
        if let Some(config) = read_config(&path)? {
            for entry in protected_entries(&config)? {
                add_packages(entry, &mut names)?;
            }
        }
    }
    Ok(names)
}

fn protected_entries(config: &str) -> Result<Vec<&str>, ()> {
    let mut in_main = false;
    let mut continuing = false;
    let mut entries = Vec::new();
    for raw in config.lines() {
        let line = raw.trim();
        if line.is_empty() || line.starts_with(['#', ';']) {
            continue;
        }
        if line.starts_with('[') {
            in_main = line
                .strip_prefix('[')
                .and_then(|section| section.strip_suffix(']'))
                .is_some_and(|section| section.trim().eq_ignore_ascii_case("main"));
            continuing = false;
        } else if in_main {
            if let Some((key, value)) = line.split_once('=') {
                let key = key.trim();
                if key.eq_ignore_ascii_case("include") {
                    return Err(());
                }
                continuing = key.eq_ignore_ascii_case("protected_packages");
                if continuing {
                    entries.extend(package_specs(value));
                }
            } else if continuing && raw.starts_with(char::is_whitespace) {
                entries.extend(package_specs(line));
            } else {
                continuing = false;
            }
        }
    }
    Ok(entries)
}

fn package_specs(value: &str) -> impl Iterator<Item = &str> {
    value
        .split(|ch: char| ch == ',' || ch.is_whitespace())
        .filter(|item| !item.is_empty())
}

fn add_packages(spec: &str, names: &mut HashSet<String>) -> Result<(), ()> {
    if let Some(pattern) = spec.strip_prefix("glob:") {
        let path = Path::new(pattern);
        let name = path.file_name().and_then(|name| name.to_str()).ok_or(())?;
        if !path.is_absolute() {
            return Err(());
        }
        let files = if let Some(prefix) = name.strip_suffix("*.conf") {
            let directory = path.parent().ok_or(())?;
            if directory
                .to_string_lossy()
                .contains(['*', '?', '[', '$', '\\'])
                || prefix.contains(['*', '?', '[', '$', '\\'])
            {
                return Err(());
            }
            config_files(directory, prefix)?
        } else if !pattern.contains(['*', '?', '[', '$', '\\']) {
            vec![path.to_path_buf()]
        } else {
            return Err(());
        };
        for file in files {
            if let Some(data) = read_config(&file)? {
                for name in data
                    .lines()
                    .map(str::trim)
                    .filter(|line| !line.is_empty() && !line.starts_with(['#', ';']))
                {
                    add_name(name, names)?;
                }
            }
        }
        Ok(())
    } else {
        add_name(spec, names)
    }
}

fn add_name(name: &str, names: &mut HashSet<String>) -> Result<(), ()> {
    if !package_name(name) {
        return Err(());
    }
    names.insert(name.into());
    Ok(())
}

fn config_files(dir: &Path, prefix: &str) -> Result<Vec<PathBuf>, ()> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(error) if error.kind() == ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let mut paths = Vec::new();
    for entry in entries {
        let entry = entry.map_err(|_| ())?;
        if entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.starts_with(prefix) && name.ends_with(".conf"))
        {
            paths.push(entry.path());
        }
    }
    Ok(paths)
}

fn read_config(path: &Path) -> Result<Option<String>, ()> {
    match fs::metadata(path) {
        Ok(_) => String::from_utf8(read_bounded(path, 256 * 1024).ok_or(())?)
            .map(Some)
            .map_err(|_| ()),
        Err(error) if error.kind() == ErrorKind::NotFound => Ok(None),
        Err(_) => Err(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dnf_protection_covers_direct_names_and_glob_declarations() {
        assert_eq!(
            protected_entries(
                "[main]\nprotected_packages=dnf5, my-editor,\n  glob:/etc/dnf/protected.d/*.conf\n+                 keepcache=False\n[repo]\nprotected_packages=other\n"
            ),
            Ok(vec![
                "dnf5",
                "my-editor",
                "glob:/etc/dnf/protected.d/*.conf"
            ])
        );
        assert!(protected_entries("[main]\ninclude=unsupported.conf\n").is_err());
        let mut names = HashSet::new();
        assert!(add_packages("application", &mut names).is_ok());
        assert!(add_packages("glob:/etc/dnf/*/nested/*.conf", &mut names).is_err());
        assert!(add_packages("protected-by-wildcard*", &mut names).is_err());
    }
}
