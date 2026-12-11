# SpaceWiz development

Use Fleet to coordinate continuing work on SpaceWiz. Version 0.3.1 covers installed-app artwork, list and toolbar layout, a larger Cleaner file review, and scrolling performance. The launch also includes the revised README and a public GitHub Pages product site.

## Requirements and decisions

- Give Windows priority and support Linux and macOS. Obtain artwork from local application registrations, launchers or bundles.
- Keep icon loading off the UI thread. Display a legible initial when artwork is unavailable.
- Preserve search, sort, checkbox selection and explicit uninstall review. Keep source and scope understandable across window sizes.
- Verify with native builds, isolated fixtures and a read-only Windows display check. Never include a personal app inventory in release assets.
- Check actual control bounds, input margins, the available review viewport and scrolling with a large fixture. The main chat owns the plan, acceptance and release. Continue from the existing checklist when the user steers the work.
- Publish the source, verified downloads, README and Pages site from the public Linkek/SpaceWiz project, as requested. The site canonical URL is https://linkek.github.io/SpaceWiz/. Use product art and demonstration data in public assets.

## Tasks

- [x] F01 Windows application artwork. The read-only probe resolved 72 of 80 registrations. The native window showed both classic app and Store artwork. Store logos request up to 128 pixels to preserve detail on padded marks. Ten Windows tests and strict Clippy passed.
- [x] F02 Linux launcher and theme artwork. Six WSL fixtures and strict Linux backend Clippy passed. Both available icon sources in a read-only WSL inventory decoded successfully.
- [x] F03 macOS bundle artwork. The native Apple Silicon and Intel builds passed strict Clippy and tests, including the offscreen RGBA and vertical orientation check.
- [x] F04 Responsive installed-app list. Native desktop inspection verified row spacing, column alignment, artwork and a filtered result. Rendered fixtures cover compact and medium layouts, full virtual row strides and selecting the correct app after scrolling.
- [x] F05 Shared icon loading and independent review. Fleet verified background decoding, main-thread uploads, the 256-texture cap, refresh isolation and uninstall identity. Four tests cover cache behavior and normalization. The desktop recheck showed transparent Store artwork filling the icon slot.
- [x] F06 Verify and publish 0.3.1. [Native CI](https://github.com/Linkek/SpaceWiz/actions/runs/48750629802) passed on Windows x64, Linux x64 and both macOS architectures. All 96 integrated Windows tests and earlier desktop checks passed. The packaged Windows scanner read the UNC fixture with zero errors. GitHub's digests matched the four verified archives and checksum manifest in the [public release](https://github.com/Linkek/SpaceWiz/releases/tag/v0.3.1).

- [x] F07 Consistent input padding and toolbar alignment. The 790- and 1240-point layout, keyboard focus, clicks and cache tests passed. Windows showed evenly aligned dropdowns and padded search with or without a matching query. Shared controls also cover Find, Explorer and the location chooser.
- [x] F08 Cleaner review workspace. The Windows preview displayed 18,453 eligible files across 125 locations. The file panel scrolled independently, switching sources reset it, and the footer stayed in view. Fixture checks found nine complete file rows at 1073×707 and six at 790×540 and verified both lists' strides.
- [x] F09 Scrolling performance. Installed apps eliminated two complete inventory passes and their allocations per scroll frame. Cleaner caches selection counts and bytes, and Explorer looks up the selected row on arrow navigation. Six navigation tests pass and a 20,000-item scrolling benchmark compared Windows release builds, including the cost of drawing the larger Cleaner.
- [x] F10 Windows mouse-wheel response. Native input reads the configured wheel-line count for plain vertical wheel gestures. Tests cover disabled and page modes, fractional detents and unaffected precision/modifier events. At a three-line preference a notch moved 120 logical points in the fixture, up from 40.
- [x] F11 Redesign README. The brand artwork, platform downloads, disk map example, shortcut guide, build instructions and license summary are in place. Local links and the four public download paths were checked.
- [x] F12 Public product site. Desktop and mobile both render the interactive disk map, app workflows, download choices, and license details. The illustrative map supports keyboard and touch, drill-down, file selection and Back.
- [x] F13 Search and social discovery. Anonymous requests verified the canonical URL, sitemap, social image, structured app data, version and license at the [public site](https://linkek.github.io/SpaceWiz/). The deployed files matched the repository and the public project lists its homepage and search topics.
- [x] F14 Publish the verified archives and site. The [Pages deployment](https://github.com/Linkek/SpaceWiz/actions/runs/48751821725) passed. All four platform downloads linked from the live site were fetched while signed out and matched the public v0.3.1 checksum manifest.
- [x] F15 Pages deployment and browser checks. Actionlint passed. The isolated browser suite passed all 22 desktop and mobile checks, including keyboard, touch and JavaScript-disabled downloads. Axe reported zero violations at both tested widths.
- [x] F16 Licensing. SpaceWiz License 1.0 allows personal and business use, modification, forks and free sharing, and prohibits sales of the application and its forks. The README, site, Cargo manifest and four package definitions reference the terms.
- [x] F17 Third-party notices. Two offline generations produced identical files for each of the four targets. The inventory includes Cargo package notices, bundled fonts, graphics bindings and Rust standard-library references. F06 checks the final packaged copies.
- [x] F18 Network drive discovery. Windows resolves mapped letters and cached UNC names. Linux and macOS classify mounted network filesystems. Three Windows and seven Linux volume tests passed, including remote classification and excluding remote capacity queries. Native release CI exercises the macOS fixtures.
- [x] F19 Network drive picker. Headless checks covered grouping at 790×540, the exact scan root, saved shortcuts, merging a mapped drive with a saved path, and forgetting the shortcut. A Windows scanner read one 8-byte file via a disposable loopback UNC share with zero errors.

## Direct uninstall

- [x] F20 Windows registration resolution and execution. The registered Steam route and Electron Builder fixture resolve directly. A disposable HKCU entry exercised real process launch, quoted Unicode arguments, confirmed removal, cancellation and rejection of a changed registration. The Windows suite passed all 99 tests. UAC eligibility was checked read-only on protected installed registrations.
- [x] F21 Linux package ownership and removal. Flatpak, Snap, dpkg, RPM and Pacman use their native removal mechanisms. Isolated native package databases verified dependency refusal and exact removal for Debian, epoch selection for RPM, and single-package removal in both Pacman display modes. The final Linux lint and package fixtures also run in F24.
- [x] F22 macOS uninstall routing. Verified vendor helpers, uniquely owned single-app Homebrew casks and standalone Trash each have an explicit action. Updated the platform guide. Apple Silicon strict Clippy and Intel test compilation passed. The native run is part of F24.
- [x] F23 Installed apps review and queue. Fifteen Windows UI tests passed with a mock backend, covering batch authorization, hidden workspace progress, Stop, cancellation and targeted confirmation. The queue checks pending external removals every three seconds, including while another SpaceWiz view is open.
- [x] F24 Release [SpaceWiz 0.3.2](https://github.com/Linkek/SpaceWiz/releases/tag/v0.3.2). All four [native jobs](https://github.com/Linkek/SpaceWiz/actions/runs/48755410022) passed lint, tests and release packaging. The final Windows source passed a disposable process and registry test. The [updated site](https://linkek.github.io/SpaceWiz/) passed 22 headless browser checks. All four public downloads matched the checksum manifest when fetched signed out.

## Final release audit

- [x] F25 Security and data integrity. The independent review covered filesystem boundaries, native launch and removal, locked dependencies, workflow provenance and public assets. Findings were handed to the Astra High owners for repair and verification in F28.
- [x] F26 Performance and responsiveness. The independent reviewer compared release-profile Windows builds on the same fixtures. Opening a million-item folder took 0.076 ms on the UI thread, with data ready in 249 ms. Selection reconciliation on 20,000 apps took 17 ms. A preview of 50,000 fresh files took 0.13 s. The final handle-based scanner returned exact totals. [Measurements and method](../docs/release-audit-0.3.3.md)
- [x] F27 Structure and correctness. The independent review found queue, keyboard navigation, mount accounting and release-tag consistency issues. Synthetic scanner tests and 0.3.2 archive inspection confirmed the baseline. F28 owns fixes and F29 owns the tag/source consistency check.
- [x] F28 Independent full audit and repair. The Astra High lead signed off after cross-checking the three reviews and the fixes. Isolated native DNF4, DNF5 and Zypper transactions verified exact removal and dependency/protection refusal. Windows and Linux source tests and both macOS compile checks passed. [Release audit](../docs/release-audit-0.3.3.md)
- [x] F29 Published [SpaceWiz 0.3.3](https://github.com/Linkek/SpaceWiz/releases/tag/v0.3.3) from the exact [five-job native build](https://github.com/Linkek/SpaceWiz/actions/runs/48762051284). All four platforms passed 45 differential scans each. The packaged desktop opened on Windows, Linux and both Macs. The downloaded Windows scanner passed a loopback SMB check. The site passed 22 browser checks. After [Pages deployment](https://github.com/Linkek/SpaceWiz/actions/runs/48762954995), anonymous downloads from all four public links matched the released SHA-256 manifest.

The Astra High repair scopes cover Cleaner and file manager (astra_audit), scanner data and Explorer (astra_explorer), platform directory traversal (astra_walk), installed apps and icons (astra_apps), Linux package transactions (astra_linux), and release workflows (astra_release). All three independent reviews are complete. The locked-dependency check reported zero vulnerability advisories and three maintenance notices in the Linux accessibility stack. The Windows direct-uninstall integration passed on disposable registrations and 22 desktop/mobile site checks passed.

## Packaging research

- [x] F30 Packaging research. Three platform reviewers compared native downloads, portable distribution, terminal installers, package-manager updates and managed deployment. Inspection of the shipped Linux GUI confirmed a glibc 2.39 minimum. The proposed release menu gives Windows a direct setup EXE, Linux native DEB/RPM downloads and macOS a universal DMG, alongside shell and PowerShell entry points. Implementation and catalog submissions are pending the user's next development request.

- [x] F31 Match suite installation options, packaging and README navigation. [Verification checklist](suite-install.md)

## Live indexing and desktop search

- [x] F32 FindWiz incremental publication, progress and watcher continuity (liveindex).
- [x] F33 FindWiz first-run local/network drive picker, search during indexing and progress footer (findui).
- [x] F34 Windows notification icon, configurable global shortcut and focus-dismissed search (tray).
- [x] F35 SpaceWiz automatic live updates and responsive drive card layout (spacewatch, spacecards).
- [x] F36 Shared input styling and end-to-end verification across both apps (planner).

The 36,000-file Windows CLI fixture returned its first searchable batch during initial indexing and observed creation, rename and deletion. The drive grid passed one-, two- and four-column sizing and keyboard tests. Unix volume-boundary checks cover nested mounts and selecting a child mount explicitly. Windows desktop acceptance covered shortcut conflicts, rebinding, tray startup and shutdown, and search while indexing 18,093 entries across a local directory and an SMB share. Both applications passed native checks on Windows, Linux, Intel Mac and Apple Silicon. The Windows installations were upgraded and opened successfully.

Release verification passed for all 26 public files and their SHA-256 digests. [SpaceWiz native release](https://github.com/Linkek/SpaceWiz/actions/runs/48786889033) · [FindWiz native release](https://github.com/Linkek/FindWiz/actions/runs/48786810327)

## C drive and FindWiz storage

- [x] F37 C: went from zero available to 11.6 GiB free. Removed disposable shader caches, crash dumps, downloaded Wiz installers and compiled Rust artifacts. A clean SQLite checkpoint reclaimed the 4.34 GiB journal. The retained database contains 8,748,782 entries across five roots.
- [x] F38 Desktop onboarding and Settings, CLI and background workers share a configurable storage folder. Native Windows acceptance and Linux failure tests covered live migration, occupied and offline storage, access denied, disk full and rollback.
- [x] F39 FindWiz 0.2.1 installed on Windows. The installer matched the public release digest. Verified all 13 downloads, checksums and guide links. [Native package checks](https://github.com/Linkek/FindWiz/actions/runs/48802813699)

The live Windows index moved to D:. A content digest over all entries and roots matched before and after the move. The SQLite database fell from 6,124,720,128 to 3,797,303,296 bytes. NTFS compression used 1,507,028,992 bytes on disk immediately after migration. C: had 18,630,930,432 bytes available after the verified source copy was retired.
