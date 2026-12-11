# SpaceWiz ✨

**Find the folders that ate your free space.** SpaceWiz is a native Rust disk explorer for Windows, Linux, and macOS. Scan a drive, follow the biggest block into its folder, and jump straight to the file in your desktop file manager. Use **Cleaner** to review old caches by app and **Installed apps** to see what’s installed and choose what to uninstall.

[Download SpaceWiz](https://github.com/Linkek/SpaceWiz/releases/latest) · [Explore your disk](#get-started) · [Review caches](#review-caches) · [Manage installed apps](#manage-installed-apps) · [Terminal scanner](#terminal-scanner)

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

## Review caches

1. Open **Cleaner** and choose the locations you want to inspect. Temporary folders are selected initially. Check individual locations or choose **Include all caches**. SpaceWiz discovers recognized locations for your account independently of any disk scan.
2. Choose **Preview** to open the file list. On a wide window, click a source in the sidebar to inspect its files. In a narrower window, use the source menu above the list. Search by filename, path or source. **Select visible** selects all files that match the current filters, including rows below the fold. Each deletion checkbox starts empty. The footer tracks your selection across filters.
3. Close the affected apps, check the files or sources you want to clear, and choose **Review deletion…**. The confirmation shows paths, total size and what may need rebuilding. **Confirmed cleanup permanently deletes the selected files and bypasses the Recycle Bin or Trash.**

Open **Preview details** to inspect files that could not be checked. **Partial preview** means the scan was interrupted or reached a limit. You can preview fewer sources to narrow the search.

SpaceWiz checks for nonempty regular files owned by your account and last modified at least seven days ago. It skips symlinks, junctions and files with multiple hard links, keeps the directories, and rechecks file identity before removal. On Linux and macOS, if a changed file needs recovery, cleanup stops and shows its preserved path. Logical bytes can differ from the disk space you regain.

| What you can preview | Examples |
| --- | --- |
| Temporary files | Old `.tmp`, `.temp` and `.dmp` files directly inside recognized temporary folders |
| Browser and desktop app caches | Chrome, Edge, Brave, Firefox, Codex Desktop, Claude Desktop, Discord and VS Code web or graphics caches, where recognized. Browser profiles appear separately. [Locations and sources](docs/cache-browser-sources.md) |
| Graphics and thumbnails | Windows DirectX, NVIDIA, AMD and Intel shader caches, Windows Explorer thumbnails, and Linux Mesa and NVIDIA caches. Games can stutter while shaders recompile. [Locations and sources](docs/cache-graphics-sources.md) |
| Developer tools | Claude Code installer downloads and staging, pip HTTP responses and NuGet HTTP caches. Clearing responses can require a network connection on the next build. [Locations and tool-managed alternatives](docs/cache-developer-sources.md) |
| Media and launchers | Adobe-generated peak, conformed audio and media index files, Epic Games Launcher web caches, and supported Blender and GIMP thumbnail locations. [Locations and sources](docs/cache-other-sources.md) |

Rules vary by OS and installation layout. Each rule names a specific cache location or filename pattern. Chat histories, credentials, offline web app storage, games, saves and source projects stay outside these rules. On Windows, **Windows storage settings** opens the system’s own cleanup recommendations for operating-system files. [Microsoft’s guide to freeing drive space](https://support.microsoft.com/en-us/windows/experience/storage-filemanagement/free-up-drive-space-in-windows)

## Manage installed apps

Open **Installed apps** to search by name or publisher and compare reported sizes. SpaceWiz loads app icons as you scroll. An app with no usable icon shows its initial. Check the apps you want to review, then choose **Review selected…**. Each app has its own action and confirmation in the review. An **Uninstall** button can start removal immediately. **Open system manager** hands control to the platform. Refresh the inventory when you return from an external uninstaller.

| System | Where apps come from | What happens when you act |
| --- | --- | --- |
| Windows | Registered desktop applications and current-user Microsoft Store/MSIX apps | Eligible MSI and vendor entries use their registered uninstallers. Eligible Store packages use Windows’ current-user removal API and may lose app-local data. Other entries open Installed apps in Settings. [Windows details](docs/apps-windows-sources.md) |
| Linux | Flatpak applications, desktop Snaps and visible desktop launchers | Flatpak and Snap use their own removal mechanisms. Snap removal can remove app data. Other desktop entries use the installed software center where available. [Linux details](docs/apps-unix-sources.md#linux) |
| macOS | App bundles in the system and user Applications folders | Eligible standalone bundles move to Trash. Grouped apps and apps with recognizable vendor uninstallers open in Finder for review. [macOS details](docs/apps-unix-sources.md#macos) |

Some apps have no registered size, and portable executables can be absent from the installed list. Use **Explorer** to find them by their actual disk footprint.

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
