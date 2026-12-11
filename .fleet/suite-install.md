# Suite installation and README parity

Give both projects consistent README navigation and real, downloadable installation choices. Preserve existing working download options.

- [x] F1 SpaceWiz packages, scripts and CI. Workers winpack and unixpack (Sol medium).
- [x] F2 Matching READMEs and release installation menus. Worker suitedocs (Sol medium).
- [x] F3 Integrate release workflow, publish, and verify public downloads. Planner verification.

Both README and release menus match each workflow’s 13 filenames. Sites list the same downloads and passed desktop and mobile layout checks. Shell and native installer tests run in disposable CI.

The [SpaceWiz build](https://github.com/Linkek/SpaceWiz/actions/runs/48773198562) and [FindWiz build](https://github.com/Linkek/FindWiz/actions/runs/48773151717) passed. Anonymous downloads verified all 26 assets against the GitHub digests and both SHA-256 manifests. Both public Linux shell installers ran in temporary homes and returned the tagged CLI versions. RPM and universal DMG work was verified by rpms and universal. Sites were checked by sites.
