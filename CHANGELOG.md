# Changelog

All notable changes to **`rakku`** are documented here.

## [Unreleased]

### Added
- `rakku adopt` tracks GitHub Actions, GitLab Runner and Gitea runners that were installed without `rakku`, without re-registering or restarting them. Adopted runners are skipped by `upgrade` and `clean`, and `remove` only stops tracking them.
- `rakku list` and `rakku status` say when a newer `rakku` release exists, checking at most once a day. Turn it off with `RAKKU_NO_UPDATE_CHECK=1` or by creating `/var/lib/rakku/no-update-check`.

### Fixed
- `rakku list` columns line up again: the provider name now honors its column width.

## [0.3.1] - 2026-11-30

### Fixed
- Replace external `which` dependency in `command_exists` with native Rust `PATH` + standard Linux sbin/bin lookup (fixes minimal Rocky/Alma/RHEL 9 and Debian/Ubuntu VPSs without `which`).
- Cache runner disk usage in `rakku monitor` (30s interval, or instant on `Space`) and skip disk walks during `upgrade`/`clean` busy checks.
- Stage GitLab and Gitea runner binaries in a temp directory *before* stopping services during `rakku upgrade` so network drops never truncate runner binaries.
- Clean up `.rakku.new` on permission/rename failures during `rakku update` with a clearer `sudo` hint.
- Update stale `remove` and `doctor` CLI help strings for multi-provider and Podman support.

## [0.3.0] - 2026-11-27

### Added
- `rakku clean <name|--all>` to reclaim disk space from `_diag/` logs and (with `--work`) idle `_work/` / `builds/` / `cache/` workspaces.
- Live per-runner **`DISK`** usage column in `rakku list`, `rakku status`, and `rakku monitor`.
- Per-runner `systemd` resource limits: `--memory-limit` (`MemoryMax=`) and `--cpu-quota` (`CPUQuota=`).
- Custom environment variables via repeatable `--env KEY=VAL` and `--env-file <path>`.
- Inline download progress (MiB / %) across GitHub, GitLab, and Gitea runner downloads.
- Open-source community docs: `CONTRIBUTING.md`, `SECURITY.md`, `CHANGELOG.md`, and GitHub issue/PR templates.

## [0.2.0] - 2026-11-27

### Added
- Horizontal multi-provider architecture (`src/providers/`) supporting **GitHub Actions**, **GitLab Runner**, and **Gitea Actions** (`gitea-runner` / `act_runner`).
- Unified **`PROVIDER`** column in `rakku monitor` and `rakku list`.
- Backwards-compatible `state.json` migration for existing `v0.1.x` GitHub runners.

## [0.1.0] - 2026-11-26

### Added
- Initial Rust CLI (`ureq` + `rustls`, zero runtime dependencies) for automated Linux runner setup, `systemd` service management, `doctor` diagnostics, `update`, `upgrade`, `remove`, and the live `rakku monitor` TUI dashboard.
- Container runtime selector (`none`, `docker`, `podman`) with rootless Podman linger and RHEL/Rocky/Alma support.
- One-line Linux installer (`install.sh`) and static `amd64`/`arm64` musl release builds.
