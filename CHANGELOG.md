# Changelog

All notable changes to Switchyard, newest first. Dates are tag dates.

## [0.4.0] - 2026-12-25

### Added
- Native Tinycast extension (`switchyard.tcext`): a pure-Rust rewrite of the old Raycast/TypeScript extension, shipping as a native bundle with the same commands, preferences, and proxy calls. The README gains a parity section against the Raycast-era extension.
- The extension exposes 14 commands and 5 preferences, each independently toggleable in Tinycast settings.
- Basalt stats monitor (`basalt-stats`): live single-stream and parallel/batched inference stats (decode tok/s, first-token time, in-flight vs capacity, per-slot throughput) inside the launcher.

### Changed
- Version bump 0.3.2 → 0.4.0. The old Raycast/JS extension format no longer loads on Tinycast ≥ 0.23; the release zip now carries the `.tcext` bundle.

### Fixed
- Pre-release bug audit landed: ~7 fixes plus 4 new tests.
- Release packaging: the pack smoke step now uses bare semver so the CI extension job passes, and CI installs the `aarch64-apple-darwin` target.

## [0.3.2] - 2026-12-24

### Fixed
- Basalt's stop pattern no longer matches Strata's server process, so stopping Basalt cannot take Strata down when both share a port.

## [0.3.1] - 2026-12-24

### Added
- Wake progress is now shown on Responses-API streams.
- Strata and Basalt are told apart when served on one port.

### Changed
- Basalt is started and stopped over plain SSH instead of through a transient systemd unit.

## [0.3.0] - 2026-12-20

### Added
- Basalt joins Ollama and Strata as a third exclusive backend. Models are discovered automatically from `basalt_config.json` (plus its API key file) and served on :8091 with the same wake/start/eject/idle semantics; model switching goes through Basalt's own router (`/v1/load`, `/v1/unload`).

## [0.2.0] - 2026-12-09

### Changed
- Extension: long-running control actions (purge, eject) get a 2-minute timeout instead of failing early.
- Extension: refreshes once after a preheat-and-wait completes.
- CI: cargo cache path moved; extension releases can optionally be mirrored to GitHub.

### Fixed
- A failed Strata discovery no longer marks controller state as checked.
- Deploy rollback tolerates a pruned previous image.

## [0.1.0] - 2026-12-08

First tagged release: the Switchyard control proxy (Docker image), the Tinycast/Raycast extension for waking the AI PC and starting/ejecting models, the keep-awake helper that cancels the PC sleep countdown, and CI that builds, tests, and deploys.