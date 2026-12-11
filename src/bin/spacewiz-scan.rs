use std::ffi::OsStr;
use std::path::PathBuf;
use std::process::ExitCode;

use spacewiz::scanner::{ScanHandle, ScanOptions};

const USAGE: &str = "Usage: spacewiz-scan [--threads N] [--cross-filesystems] [--] PATH\n\
Reports apparent size, item counts, and elapsed time.\n\
Use --cross-filesystems to include mounted filesystems within the path on Unix.";

fn terminal_text(value: &str) -> String {
    let mut text = String::new();
    for ch in value.chars() {
        if ch.is_control()
            || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}' | '\u{2029}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        {
            text.extend(ch.escape_default());
        } else {
            text.push(ch);
        }
    }
    text
}

fn main() -> ExitCode {
    match run() {
        Ok(code) => code,
        Err(message) => {
            eprintln!("{}\n\n{USAGE}", terminal_text(&message));
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<ExitCode, String> {
    let mut args = std::env::args_os().skip(1);
    let mut options = ScanOptions {
        stay_on_filesystem: true,
        ..Default::default()
    };
    let mut path = None;
    let mut literal = false;
    while let Some(arg) = args.next() {
        if !literal {
            match arg.to_str() {
                Some("--help" | "-h") => {
                    println!("{USAGE}");
                    return Ok(ExitCode::SUCCESS);
                }
                Some("--version" | "-V") => {
                    println!("spacewiz-scan {}", env!("CARGO_PKG_VERSION"));
                    return Ok(ExitCode::SUCCESS);
                }
                Some("--threads") => {
                    options.threads = args
                        .next()
                        .as_deref()
                        .and_then(OsStr::to_str)
                        .and_then(|value| value.parse::<usize>().ok())
                        .filter(|value| (1..=64).contains(value))
                        .ok_or("--threads requires an integer from 1 through 64")?;
                    continue;
                }
                Some("--cross-filesystems") => {
                    options.stay_on_filesystem = false;
                    continue;
                }
                Some("--") => {
                    literal = true;
                    continue;
                }
                Some(flag) if flag.starts_with('-') => {
                    return Err(format!("Unknown option {flag}"));
                }
                _ => {}
            }
        }
        if path.replace(PathBuf::from(arg)).is_some() {
            return Err("Supply one path per scan".into());
        }
    }

    let path = path.ok_or("A path is required")?;
    let scan = ScanHandle::start(path.clone(), options);
    scan.wait();
    let progress = scan.progress();
    println!("path={}", terminal_text(&path.to_string_lossy()));
    println!("apparent_bytes={}", progress.bytes);
    println!("files={}", progress.files);
    println!("directories={}", progress.directories);
    println!("links_skipped={}", progress.links);
    println!("mounts_skipped={}", progress.mounts);
    println!("errors={}", progress.errors);
    if let Some(first) = progress.first_results {
        println!("first_results_ms={:.3}", first.as_secs_f64() * 1000.0);
    }
    println!("elapsed_ms={:.3}", progress.elapsed.as_secs_f64() * 1000.0);
    if progress.errors > 0 {
        let tree = scan.tree.read().unwrap_or_else(|error| error.into_inner());
        for error in &tree.errors {
            eprintln!(
                "{} – {}",
                terminal_text(&error.path.to_string_lossy()),
                terminal_text(&error.message)
            );
        }
    }
    Ok(if progress.cancelled || progress.errors > 0 {
        ExitCode::from(2)
    } else {
        ExitCode::SUCCESS
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn native_paths_stay_readable_and_diagnostics_stay_on_one_line() {
        assert_eq!(terminal_text(r"C:\Data\café"), r"C:\Data\café");
        assert_eq!(
            terminal_text("fixture\nline\r\t\u{1b}"),
            r"fixture\nline\r\t\u{1b}"
        );
    }
}
