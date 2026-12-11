# SpaceWiz 0.3.3 release audit

The audit covered the scanner and disk map, drive discovery, cache preview and deletion, installed-app inventory and uninstall, native packaging, and the download site. Three independent reviews examined security, performance, and code structure. A separate review checked the fixes across subsystem boundaries.

## What changed

| Area | Finding and fix |
| --- | --- |
| Disk map and list | Opening or filtering a very wide folder could stall the window. SpaceWiz now prepares large views in the background, drops stale results when you navigate, and limits the entries used for tile previews while preserving their area. Enter opens only a folder visible in the filtered list. |
| Drives and scanner | Workers enumerate directories through handles anchored at the selected root. Skipped directory mounts count only as skipped. Drive discovery sends one capacity update per queried drive, so hundreds of mounts no longer cause hundreds of full inventory copies. |
| Cleaner | Linux checks mount identity for individual files and directories, including same-device bind mounts. Cleanup reports files retained during interrupted operations. On Windows, preview can reject a fresh or empty entry before running the more expensive eligibility checks. Candidates still receive full validation. |
| Apps | A refresh preserves large selections using an index. Windows validates local uninstaller paths and holds the executable open against replacement during launch. Pending operations keep their place through temporary status errors or a request to stop the queue. Snap retains the original change ID. macOS confirms that a trashed app left its reviewed location. |
| Linux package removal | Native package transactions must identify the reviewed version and architecture as the sole removal. SpaceWiz checks for sibling app launchers even when a desktop search-path override hides one. An unexpected second Zypper prompt interrupts the operation. |
| Distribution | Release workflows use pinned action revisions. Each archive contains application, dependency and Rust standard-library notices. Linux and macOS CI open the extracted app and check for a visible window belonging to that process. |

## Measured on Windows

These are synthetic release-profile measurements on one Windows machine against the tagged 0.3.2 source. Both benchmark builds used the Windows GNU toolchain. The downloadable Windows application uses MSVC. Explorer and Apps timings measure application code and exclude input delivery, drawing and GPU time. Background completion is shown separately where it affects the experience.

| Workload | 0.3.2 | 0.3.3 |
| --- | ---: | ---: |
| Open a folder with 1 million entries, time on the UI thread | 259 ms | 0.076 ms |
| Same folder, time until entries are ready | 259 ms | 249 ms |
| Filter 1 million matching entries, time on the UI thread | 158 ms | 0.46 ms |
| Same filter, time until matches are ready | 158 ms | 191 ms |
| Lay out the disk map for a million-entry folder | 21.4 ms | 0.045 ms |
| Refresh 20,000 selected app rows, selection reconciliation | 950 ms | 17 ms |
| Preview 50,000 fresh cache files, zero eligible | 17.1–19.7 s | 0.128–0.130 s |
| Preview 10,000 old cache files, all eligible | 3.25 s | 2.20 s |
| Scan 50,000 files in one directory, eight threads, warm filesystem | 39.2 ms | 38.3 ms |
| Scan 50,000 files in 100 directories, eight threads, warm filesystem | 14.8 ms | 11.3 ms |

Both scanner versions returned the same file and byte counts with zero errors. The timings cover local storage. Network latency, antivirus software, and cold filesystem caches can change the results.

## Verification

- The Windows uninstall integration test registers a disposable desktop app and launches its real fixture executable. It checks quoted Unicode arguments, successful removal, cancellation, and refusal to start a changed registration. The test removes its own registry entries afterward.
- A Windows scanner check uses a real loopback SMB share containing a disposable directory. A separate Linux scanner check compares the default scan with `--cross-filesystems` in a private mount namespace. The default counts one file and two skipped mounts. Crossing the mounts counts all three files.
- The [cross-platform scanner fixture](../scripts/check-scanner.py) compares the release executable with an independent filesystem walk. It runs 45 scans per platform across three worker settings, then checks missing-root behavior and invalid arguments. It covers Unicode, hard links, empty files, and directory loops.
- A private Linux mount namespace tests both a directory bind mount and an individual file bind mount under a cache root. Only the ordinary eligible file enters the preview. Disposable package databases exercise native removal behavior without modifying installed applications on the test computer.
- Native DNF4, DNF5 and Zypper fixtures tested single-package removal, dependency refusal, and protected or locked packages. DNF4 and DNF5 also refused a removal when protection was added after the initial review. A Debian fixture exercised a hold applied after review and a subsequent retry.
- The site suite checks desktop and mobile layouts, keyboard and touch navigation, download destinations, accessibility, and operation with JavaScript disabled.
- For native formatting, lint, test, build and packaging logs, see the [native build history](https://github.com/Linkek/SpaceWiz/actions/workflows/native.yml). To verify a download, compare its SHA-256 digest with the manifest on the [0.3.3 release](https://github.com/Linkek/SpaceWiz/releases/tag/v0.3.3).

## Remaining limits

RustSec and OSV reported zero known vulnerability advisories for the 396 registry dependencies at the time of review. Both reported maintenance notices for three crates used by the Linux accessibility backend. SpaceWiz keeps that backend enabled. [zvariant](https://rustsec.org/advisories/RUSTSEC-2026-0370.html), [zbus_names](https://rustsec.org/advisories/RUSTSEC-2026-0371.html), [zvariant_derive](https://rustsec.org/advisories/RUSTSEC-2026-0372.html).

The scanner reads a live filesystem. Files can change before a scan completes. Some native uninstallers and authentication agents require user interaction. On macOS, the final Trash and vendor-launch calls accept paths, which can still change after validation. The platform guides describe which removals SpaceWiz can verify. [Windows](apps-windows-sources.md) · [Linux and macOS](apps-unix-sources.md).
