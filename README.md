# SpaceWiz ✨

**Find the folders that ate your free space.** SpaceWiz is a native Rust disk explorer for Windows, Linux, and macOS. Scan a drive, follow the biggest block into its folder, and jump straight to the file in your desktop file manager. The Cleaner tab lets you review old temporary files for removal.

[Download SpaceWiz](https://github.com/Linkek/SpaceWiz/releases/latest) · [Explore your disk](#get-started) · [Clean temporary files](#clean-temporary-files) · [Terminal scanner](#terminal-scanner)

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

The Linux archive is built on Ubuntu 24.04. It needs a working OpenGL/EGL setup under Wayland or X11. You can enter a path under **New scan** on desktops without a file picker portal. On older distributions, you can build from source. The macOS bundles are unsigned and unnotarized. See [Apple’s guidance for opening downloaded apps](https://support.apple.com/en-us/102445) if macOS shows a prompt.

On Linux, you can also add SpaceWiz to the desktop app menu. Run these commands from the extracted archive with `~/.local/bin` on your desktop session’s `PATH`.

```sh
install -Dm755 spacewiz ~/.local/bin/spacewiz
install -Dm644 share/applications/org.spacewiz.SpaceWiz.desktop ~/.local/share/applications/org.spacewiz.SpaceWiz.desktop
install -Dm644 share/icons/hicolor/scalable/apps/org.spacewiz.SpaceWiz.svg ~/.local/share/icons/hicolor/scalable/apps/org.spacewiz.SpaceWiz.svg
```

## Get started

1. **Pick a starting point.** Drive cards show available space when the system reports it. Click a drive to scan the entire volume. **New scan** also accepts a folder, a single file, or a network path. You can explore results as they arrive. **Stop scan** keeps what SpaceWiz has found.
2. **Follow the space.** The area of each block shows its share of the folder’s bytes. Large blocks preview their contents. Click anywhere inside a folder to expand it one level. Click a file to see its size and location. **List** also shows empty files, links, and skipped mounts.
3. **Move around.** Follow the breadcrumbs to an ancestor or use the Back and Forward arrows to retrace your route. Right-click a map block or list row for **Show in file manager** and **Copy path**. The arrow beside **More** opens the current folder in your file manager. **More** includes **Copy current folder path**. Linux desktops without item selection support open the containing directory.
4. **Jump by name.** **Find** searches files and folders across the entire scan. Pick a result to open its folder or locate the file in the list. Use **Filter this folder** to narrow just the current view.

| Shortcut | Action |
| --- | --- |
| `Ctrl+O` / `Cmd+O` | Choose a drive, folder, or path |
| `Ctrl+K` / `Cmd+K` | Find a file or folder anywhere in the scan |
| `Ctrl+F` / `Cmd+F` | Filter the current folder |
| `Alt+Left` / `Alt+Right` | Go back or forward |
| `F5` | Rescan the starting drive or folder |
| `Backspace` | Go up a folder when typing focus is clear |
| `Esc` | Dismiss search or item details |

## Clean temporary files

Open **Cleaner → Preview files**. The preview looks at the top level of the listed temporary folders. It includes nonempty `.tmp`, `.temp`, and `.dmp` files owned by your account and last modified at least seven days ago. Directories, symbolic links, junctions and files with multiple hard links are excluded. Your Explorer scan and Cleaner locations are independent.

Every file starts unchecked. Close apps that may still use the files, select the ones you recognize, and choose **Review deletion…** to review their paths and total. **Deletion is permanent and bypasses the Recycle Bin or Trash.** SpaceWiz rechecks each selected file before removal and reports the result. On Linux and macOS, if a file changes during removal and cannot be returned to its original name, cleanup stops and shows its recovery path. The byte total measures logical file sizes.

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
