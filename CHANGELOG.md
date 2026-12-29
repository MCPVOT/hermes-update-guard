# Changelog

All notable changes to this project are documented here. The format is based on
[Keep a Changelog](https://keepachangelog.com/en/1.0.0/), and this project
adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [1.0.0] - 2026-12-29

First public release. The tool has been guarding updates on a mixed fleet
(Linux desktops, a Linux server, Windows seats) since October 2026; this tag is
the same code, published under MIT with a fresh repository history and private
fleet details removed.

### Gates in 1.0.0

- **preflight** — version, git state, venv holders, stale update markers,
  unfinished receipts, desktop app, profile fleet, MCP readiness, thermal
  readiness, gateway state, failed user units.
- **export / diff / bless** — provider-surface snapshot per profile, secrets
  masked; `diff` and `verify` compare against the approved baseline and exit 1
  on drift; `bless` is the only command that moves that baseline.
- **backup** — WAL-safe copy of every profile `state.db`, config, `.env`,
  `auth.json` and content dirs, with `pragma integrity_check` and message
  counts; refuses an incomplete backup; proves the target is a real mount
  (Linux, macOS, Windows) and refuses RAM-backed targets.
- **update** — the whole chain, then `hermes update --yes`; refuses while a venv
  holder or the desktop app is running; then verify.
- **verify** — HEAD advanced, DB integrity, restore-point read-back, drift,
  gateway `code_sha`, the updater's own receipt (`partial` fails), interrupted
  runs, build freshness, context health, log-signature attribution.
- **health / self-check / mcp / snapshot-logs / quarantine / retire / restore**
  — read-only diagnostics and the clean-up paths.
- **status --json**, **watch** (TUI), **overseer** (a brief for another agent),
  and the optional Tauri dashboard in `dashboard/`.

### Fixed and hardened along the way

- A guarded run killed mid-flight is reported as INTERRUPTED instead of letting
  HEAD/DB checks pass on a run that never finished.
- The updater's receipt is treated as a verdict: any outcome other than
  `success`, or a non-empty `user_action`, fails `verify`.
- A missing baseline fails closed (it used to read as "no drift").
- An unreadable `config.yaml` is a failed reading, not a clean profile; an
  unreadable MCP list is an error, not an empty fleet.
- A secret created after the backup is not reported as missing from the
  restore point.
- Empty `.hermes-update*.lock` sidecars are Hermes' mutex inodes, not stale
  markers; a pid-bearing marker still is.
- Detached runs use a breakaway job / their own scope so a caller timeout
  cannot kill an update mid-build; the gateway restart is spawned, never waited on.
- Partial clone + stale remote-tracking ref: "Could not resolve the stable
  source channel" is handled by refreshing refs once and retrying once.
- Log signals attribute only signatures newer than the snapshot; rotated logs
  keep their stream identity.

### Earlier 0.x releases

The 0.1.0 to 0.9.6 line built the tool: the five-stage flow, the backup target
proof, the drift tripwire, the restore-point read-back, the updater receipt as a
verdict, the detached-run handoff, the TUI watch view, the dashboard, the
overseer brief, the status JSON, the thermal and CPU-quota scope for the
updater, and the state-compatibility preflight. Every behaviour is in this tree.
