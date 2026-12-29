# hermes-update-guard

[![CI](https://github.com/MCPVOT/hermes-update-guard/actions/workflows/ci.yml/badge.svg)](https://github.com/MCPVOT/hermes-update-guard/actions/workflows/ci.yml)
[![Release](https://github.com/MCPVOT/hermes-update-guard/actions/workflows/release.yml/badge.svg)](https://github.com/MCPVOT/hermes-update-guard/actions/workflows/release.yml)
[![License: MIT](https://img.shields.io/badge/license-MIT-blue.svg)](LICENSE)
[![Rust](https://img.shields.io/badge/rust-stable-orange.svg)](https://www.rust-lang.org)

**Guardian orchestrator for safe Hermes Agent updates.** One compiled binary for
Linux, macOS and Windows that wraps `hermes update` with a hard preflight gate,
WAL-safe backups of every profile, a provider-surface tripwire that refuses
silent model/config drift, and a post-update verify that reads the updater's own
receipt instead of trusting an exit code.

```text
preflight → export → backup → hermes update --yes → verify
```

<img src="./assets/flow.svg" width="100%" alt="The five gated stages. Any stage refuses: nothing is touched, exit 1 names the blocker. After the run: restore, quarantine, bless, diff, health, self-check, mcp, status --json, watch, dashboard. Exit codes: 0 pass, 1 refused or failed, 2 usage error, 3 data finding." />

## Why

Hermes updates fail in ways that stay invisible until something breaks:

- a build step dies mid-run and leaves a stale `running` receipt and a stale
  `.hermes-update-in-progress.lock`;
- a locally patched core file is stashed by the updater and never restored;
- provider/model config drifts without anyone noticing;
- a run reports `VERIFY: PASS` while the updater's receipt says `partial`;
- a killed-update leaves a half-state where every "did it move?" check passes.

`hermes-update-guard` makes each of those conditions visible and gated before the
update, then proves the result afterwards with the updater's own receipt, the
databases, and the provider surface.

## How a run is gated

```mermaid
flowchart TD
    P["preflight<br/><small>venv holders · desktop app · stale markers<br/>unfinished receipts · profile fleet · MCP readiness</small>"]
    E["export<br/><small>provider-surface snapshot per profile</small>"]
    B["backup<br/><small>WAL-safe state.db · config · .env · content dirs</small>"]
    U["hermes update --yes"]
    V["verify<br/><small>HEAD · DB integrity · restore point · drift · gateway code_sha · receipt</small>"]

    P -->|gate passes| E
    P -.->|refuses| X["stop<br/><small>nothing is touched</small>"]
    E --> B
    B -->|completeness gate| U
    U --> V
    V -->|PASS| OK["exit 0"]
    V -->|FAIL| BAD["exit 1<br/><small>backup retained for restore</small>"]
```

| Stage | Reads | Refuses when |
|---|---|---|
| **preflight** | version, git state, venv holders, markers, receipts, desktop app, fleet, MCP, thermal, gateway | venv held · desktop app running · unsafe backup target |
| **export** | each profile's provider surface (secrets masked) | unreadable `config.yaml` |
| **backup** | every profile DB + content dirs | incomplete backup · failed `integrity_check` · volatile target |
| **update** | runs the official `hermes update --yes` | drift without `--allow-drift` |
| **verify** | HEAD, DB integrity, restore point, drift, receipt, gateway | any failed check, any non-`success` receipt |

## Install

### Linux and macOS

```bash
curl -fsSL https://raw.githubusercontent.com/MCPVOT/hermes-update-guard/master/scripts/install.sh | sh
```

Installs the latest release binary to `~/.local/bin/hermes-update-guard`
(verifies the release's `sha256sum` file). Pass a version to pin it:
`sh -c '...' -- 1.0.0`.

### Windows (PowerShell)

```powershell
irm https://raw.githubusercontent.com/MCPVOT/hermes-update-guard/master/scripts/install.ps1 | iex
```

Installs `hermes-update-guard.exe` to `%LOCALAPPDATA%\hermes\bin` and checks the
published sha256.

### Prebuilt binaries

Every release publishes the three OS builds plus `SHA256SUMS`:

| OS | Artifact |
|---|---|
| Linux (x86_64) | `hermes-update-guard-<version>-x86_64-unknown-linux-gnu` |
| macOS (x86_64) | `hermes-update-guard-<version>-x86_64-apple-darwin` |
| Windows (x86_64) | `hermes-update-guard-<version>-x86_64-pc-windows-msvc.exe` |

### From source

```bash
git clone https://github.com/MCPVOT/hermes-update-guard.git
cd hermes-update-guard
cargo build --release        # target/release/hermes-update-guard
# or: cargo install --path .
```

Needs a stable Rust toolchain. The crate builds the CLI only; the optional
Tauri dashboard in `dashboard/` is a separate crate.

## Quick start

```bash
GUARD=hermes-update-guard

$GUARD preflight                  # read-only: any surprise?
$GUARD export                     # pin the known-good provider surface (last-known)
$GUARD diff --baseline last-known # prove clean (exit 0)
$GUARD backup --dry-run           # prove the target is writable
$GUARD backup                     # WAL-safe snapshot of every profile
$GUARD update --close-desktop     # preflight → export → backup → update → verify
$GUARD verify                     # post-update integrity + drift
```

First time: `export`, `diff`, then `bless` to approve the current surface as the
baseline (`golden.json`). After any deliberate config, model or key change:
`export`, `diff` (expect 0), `bless`.

## Commands

| Command | Does | Gate |
|---|---|---|
| `preflight` | version, git, venv holders, markers, receipts, desktop app, fleet, MCP, thermal, gateway | — |
| `export` | provider-surface snapshot per profile (secrets masked); advances `last-known` | — |
| `diff` | live surface vs the approved baseline (`golden.json`, else `last-known`) | **exit 1 on drift** |
| `bless` | move the approved `golden.json` to the live surface | deliberate |
| `backup` | WAL-safe backup of every profile DB, config, secrets, content dirs | refuses if incomplete |
| `update` | preflight → export → backup → `hermes update --yes` → verify | refuses if venv held / desktop open / drift |
| `verify` | HEAD, DB integrity, restore point, drift, gateway `code_sha`, the updater receipt, interrupted runs | exit 1 on any failure |
| `restore` | restore a `pre-update-<stamp>/` point | — |
| `health` | duplicate live rows, archive bloat, stuck compression, oversized DB | exit 3 on findings |
| `self-check` | is this binary the one I think it is (`--repo` catches a stale install) | exit 3 on findings |
| `mcp` | enabled MCP servers, token state, headless-auth readiness | exit 3 on findings |
| `snapshot-logs` | baseline log signatures so a new error can be attributed to this update | — |
| `quarantine` | move stale markers aside; refuses a marker whose owner pid is alive | — |
| `retire` | record a profile as gone on purpose | refuses if it still exists |
| `status [--json]` | one read-only machine-readable snapshot (phase, run, baseline, backup target, thermal) | — |
| `watch` | live TUI view of a run | — |
| `overseer` | fill a handoff brief for another agent with measured state | — |
| `vibe` | identity banner | — |

Global flags worth knowing: `--home <path>` (report on a different `HERMES_HOME`),
`--backup-root <path>` (external backup target), `--allow-local-backup`,
`--no-secrets`, `--close-desktop`, `--detached`, `--allow-drift`, `--json`.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | pass |
| `1` | refused, drift found, backup incomplete, verify failure, runtime error |
| `2` | CLI usage error |
| `3` | data finding (`health`, `self-check`, `mcp`) |

## What verify actually measures

- **HEAD and version** moved to the target, the checkout is on the expected lineage.
- **Databases**: `pragma integrity_check` and message counts on every profile `state.db`.
- **Restore point**: every snapshot is opened and integrity-checked; when secrets
  were included, `.env` and `auth.json` must exist and be non-empty for profiles
  that had them at backup time.
- **Provider surface** versus the approved baseline; a difference from the
  pre-update export is a note (`BLESSED changes, not update drift`), never a fail.
- **The updater's receipt** (`logs/update_receipts/`): any `outcome` other than
  `success` fails; `running`/`interrupted` fails unless that pid is alive; a
  non-empty `user_action` fails even on `success`.
- **Interrupted runs**: a `guard-run.json` with a stage left `active` and a dead
  guard pid is reported as INTERRUPTED and fails.
- **Gateway** `code_sha` matches HEAD, plus per-profile served/parked state and
  the systemd user unit's restart count (Linux).
- **Context health** (duplicate live rows, archive bloat, stuck compression) and
  **log signatures** newer than the snapshot.
- Ends with a `== VERDICT ==` footer: a section roll-up, every failure numbered,
  and a next command per failure class.

## Safety guarantees

- Secrets are **masked before** the provider surface is written; backups live
  under `HERMES_HOME/backups/` with the same access controls as the originals.
- No subcommand edits a live config or `.env`; the only mutation of live state is
  through the official `hermes` CLI.
- The binary has no network client of its own. It runs `git` (read-only), the
  `hermes` CLI, `pgrep` / `ps`, `systemctl --user show` on Linux, and the mount
  table on Linux/macOS/Windows.
- **Backup target proof**: a target must be a real mount (or the control root
  `HERMES_HOME/backups`); an unplugged disk or a RAM-backed target is refused
  rather than silently becoming a directory on the root filesystem.
- **The guard does not reimplement updating.** It orchestrates the official
  updater and verifies what the updater says it did.

## Detached runs and servers

- `update --detached` forks the run and returns immediately; it prints whether it
  survives the caller's job (`CREATE_BREAKAWAY_FROM_JOB` on Windows, its own
  systemd scope on Linux). Poll `HERMES_HOME/backups/guard-run.json` (`stages[].state`,
  `exit_code`) and `backups/guard-update.log`.
- On a headless server nothing needs `--close-desktop`; every other gate applies.
- `verify` restarts nothing and waits on nothing it spawns: the gateway restart
  is spawned detached and the guard decides whether it came back.
- Not sure the update is safe to run? `preflight` is read-only. A green
  preflight is not a green update; `diff` and the receipt are the proofs.

## Backup targets

`backup` and `update` require the backup root to be a mount point unless it is
the control root (`<home>/backups`) or `--allow-local-backup` is passed. Prove
it first with `backup --dry-run` (prints target, device, fstype, free space and
the plan). A dirty NTFS volume mounts read-only and fails the write; a
RAM-backed (tmpfs/ramfs) target is refused unconditionally.

## Using it with Hermes

- Run it from a Hermes terminal tool call, a cron job, or a systemd unit
  (`Type=oneshot`, `WorkingDirectory` at the built clone, no `Restart`: exit 1
  is a refusal a human must see, next scheduled run is the retry).
- If the caller lives inside the gateway, use `update --detached`: the update
  restarts the gateway that is serving the turn that started it.
- **Omarchy desktop**: the `mcpvot.guard` bar widget
  ([MCPVOT/omarchy-hermes-guard](https://github.com/MCPVOT/omarchy-hermes-guard))
  starts a guarded run, watches the five stages and offers the re-verify /
  quarantine actions.

## Dashboard

`dashboard/` is an optional Tauri 2 app (Rust + a static web UI) that reads
`guard-run.json`, the log tail and the package's status JSON. Build it with a
Rust toolchain plus the Tauri CLI; it is not part of the CLI crate.

## Development

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --all-targets
cargo build --release --locked
```

200+ unit tests. The test suite never writes to `~/.hermes`; every fixture builds
its own temp home. `TMPDIR=~/.cache/tmp cargo test` proves the suite under a
disk-backed temp as well as a tmpfs one.

See [CONTRIBUTING.md](CONTRIBUTING.md) for the workflow, [SECURITY.md](SECURITY.md)
for the vulnerability policy, and [CHANGELOG.md](CHANGELOG.md) for history.

## License

MIT. See [LICENSE](LICENSE).
