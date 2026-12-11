# SpaceWiz development

Use Fleet to coordinate continuing work on SpaceWiz. Version 0.3.1 covers installed-app artwork, list and toolbar layout, a larger Cleaner file review, and scrolling performance.

## Requirements and decisions

- Give Windows priority and support Linux and macOS. Obtain artwork from local application registrations, launchers or bundles.
- Keep icon loading off the UI thread. Display a legible initial when artwork is unavailable.
- Preserve search, sort, checkbox selection and explicit uninstall review. Keep source and scope understandable across window sizes.
- Verify with native builds, isolated fixtures and a read-only Windows display check. Never include a personal app inventory in release assets.
- Check actual control bounds, input margins, the available review viewport and scrolling with a large fixture. The main chat owns the plan, acceptance and release. Continue from the existing checklist when the user steers the work.

## Tasks

- [x] F01 Windows application artwork. The read-only probe resolved 72 of 80 registrations. The native window showed both classic app and Store artwork. Store logos request up to 128 pixels to preserve detail on padded marks. Ten Windows tests and strict Clippy passed.
- [x] F02 Linux launcher and theme artwork. Six WSL fixtures and strict Linux backend Clippy passed. Both available icon sources in a read-only WSL inventory decoded successfully.
- [ ] F03 macOS bundle artwork. Implementation returned by `/root/apps_unix` (existing GPT-6.2 Sol implementation worker). Both Apple targets passed strict cross-target Clippy.
  - Accept after the pixel orientation and alpha fixture passes on native macOS.
- [x] F04 Responsive installed-app list. Native desktop inspection verified row spacing, column alignment, artwork and a filtered result. Rendered fixtures cover compact and medium layouts, full virtual row strides and selecting the correct app after scrolling.
- [x] F05 Shared icon loading and independent review. Fleet verified background decoding, main-thread uploads, the 256-texture cap, refresh isolation and uninstall identity. Four tests cover cache behavior and normalization. The desktop recheck showed transparent Store artwork filling the icon slot.
- [ ] F06 Verify and publish 0.3.1. The Windows suite passed all 86 tests and the read-only native display checks passed. Building release artifacts for all four targets.
  - Accept when native CI passes for all four release targets, the Windows interface has been inspected, and the published archives match their checksums.

- [x] F07 Consistent input padding and toolbar alignment. The 790- and 1240-point layout, keyboard focus, clicks and cache tests passed. Windows showed evenly aligned dropdowns and padded search with or without a matching query. Shared controls also cover Find, Explorer and the location chooser.
- [x] F08 Cleaner review workspace. The Windows preview displayed 18,453 eligible files across 125 locations. The file panel scrolled independently, switching sources reset it, and the footer stayed in view. Fixture checks found nine complete file rows at 1073×707 and six at 790×540 and verified both lists' strides.
- [x] F09 Scrolling performance. Installed apps eliminated two complete inventory passes and their allocations per scroll frame. Cleaner caches selection counts and bytes, and Explorer looks up the selected row on arrow navigation. Six navigation tests pass and a 20,000-item scrolling benchmark compared Windows release builds, including the cost of drawing the larger Cleaner.
- [x] F10 Windows mouse-wheel response. Native input reads the configured wheel-line count for plain vertical wheel gestures. Tests cover disabled and page modes, fractional detents and unaffected precision/modifier events. At a three-line preference a notch moved 120 logical points in the fixture, up from 40.
