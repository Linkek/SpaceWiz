# SpaceWiz ✨

**Find the folders that ate your free space.** SpaceWiz is a native Rust disk explorer for Windows, Linux, and macOS. Scan a whole drive or a single folder, then click through a live map to see what’s taking up room.

[Download SpaceWiz](https://github.com/Linkek/SpaceWiz/releases/latest) · [Get started](#get-started) · [Use the terminal scanner](#terminal-scanner)

![SpaceWiz showing a full-window treemap with folder previews, breadcrumbs, and Map and List tabs](docs/spacewiz-map.png)

## Download

Pick your archive from the [latest release](https://github.com/Linkek/SpaceWiz/releases/latest). Each one includes the desktop app and `spacewiz-scan` for the terminal.

| System | Archive | Start here |
| --- | --- | --- |
| Windows x64 | [Download ZIP](https://github.com/Linkek/SpaceWiz/releases/latest/download/spacewiz-x86_64-pc-windows-msvc.zip) | Extract the ZIP and open `spacewiz.exe`. |
| Linux x64 | [Download TAR.GZ](https://github.com/Linkek/SpaceWiz/releases/latest/download/spacewiz-x86_64-unknown-linux-gnu.tar.gz) | Extract it and run `./spacewiz` from the extracted directory. |
| macOS Apple Silicon | [Download TAR.GZ](https://github.com/Linkek/SpaceWiz/releases/latest/download/spacewiz-aarch64-apple-darwin.tar.gz) | Extract it and open `SpaceWiz.app`. |
| macOS Intel | [Download TAR.GZ](https://github.com/Linkek/SpaceWiz/releases/latest/download/spacewiz-x86_64-apple-darwin.tar.gz) | Extract it and open `SpaceWiz.app`. |

If Windows reports a missing `VCRUNTIME140.dll`, install the [Microsoft Visual C++ v14 Redistributable for x64](https://learn.microsoft.com/en-us/cpp/windows/latest-supported-vc-redist/#latest-supported-redistributable-version).

The Linux archive is built on Ubuntu 24.04. It needs a working OpenGL/EGL setup under Wayland or X11. If your desktop has no XDG file picker portal, use **Scan path…**. On older distributions, you can build from source. The macOS bundles are unsigned and unnotarized. See [Apple’s guidance for opening downloaded apps](https://support.apple.com/en-us/102445) if macOS shows a prompt.

## Get started

1. **Pick a starting point.** Choose **Drives → C:** for a whole Windows drive, select another mounted volume, or use **Open folder…** for a smaller scan. **Scan path…** also accepts a local or network path.
2. **Click the big block.** Large folder blocks preview files and subfolders several levels deep. Any click inside a folder block makes that folder fill the map and its immediate contents become clickable. Click a file for its size, path, and file-manager actions.
3. **Go back or switch views.** Use **Up** or click a breadcrumb to return to a parent. **Map** and **List** each fill the workspace. The list includes entries with no area on the map, such as empty files, links, and skipped mount points.
4. **Keep exploring while it scans.** Results update as files arrive. Use the filter to narrow the current folder. **Cancel** keeps the results collected so far, and the issues button shows unreadable paths.

| Shortcut | Action |
| --- | --- |
| `Ctrl+O` / `Cmd+O` | Open the folder picker |
| `F5` | Rescan the starting drive or folder |
| `Backspace` | Go up a folder when typing focus is clear |
| `Esc` | Close item details |

## What the numbers mean

- **Logical size** is the length of each file at its path. Compressed or sparse files can occupy less disk space, and each name for a hard-linked file counts separately.
- **Symlinks and Windows junctions** are listed and skipped. To inspect the target, scan its path directly. On Linux and macOS, the desktop scan stays on its starting filesystem so you can scan mounted volumes separately.
- **Scans are read-only.** SpaceWiz reads directory entries and metadata without opening file contents or elevating privileges. It reports access errors and continues with entries your account can read.

### A run on a real disk

A Windows `C:\` scan found **2.44 million files in about 64 seconds**, with 5,129 links skipped and 233 read errors recorded. In a separate scan of roughly 276,000 files on the same machine, eight SpaceWiz workers took a median **3.4 seconds** versus **18.1 seconds** with one worker across three runs per mode. Your time depends on storage, cache state, and the directory tree.

## Terminal scanner

```powershell
.\spacewiz-scan.exe 'C:\'
.\spacewiz-scan.exe --threads 1 'C:\Users'
```

```sh
./spacewiz-scan "$HOME"
./spacewiz-scan --cross-filesystems /mnt
```

The output includes counts, apparent bytes, skipped entries, time to first results, and total elapsed time. The default worker count is automatic. Pass `--threads N` for 1–64 workers or `--help` for usage. On Linux and macOS, `--cross-filesystems` includes filesystems mounted below the scan path.

Exit code `0` means the scan completed with zero reported errors, `1` means a usage error, and `2` means some results may be missing. Scan totals go to standard output and individual read errors go to standard error.

## Build from source

Install [stable Rust](https://rustup.rs/) and the platform build tools. Use the MSVC Rust toolchain with the Visual Studio C++ Build Tools on Windows, or Xcode Command Line Tools on macOS. On Ubuntu, install the native build dependencies used by [the build workflow](.github/workflows/native.yml).

```sh
git clone https://github.com/Linkek/SpaceWiz.git
cd SpaceWiz
cargo run --locked --release --bin spacewiz
```

You can pass a starting path after `--`. To build the terminal-only tool without desktop dependencies, run `cargo build --locked --release --no-default-features --bin spacewiz-scan`. Cargo puts release binaries in `target/release` by default.

```sh
cargo fmt --all -- --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked --all-targets
```
