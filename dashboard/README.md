# hermes-guard-dashboard

A pop-up window that shows a guarded update while it runs — **in the active
dark navy palette**, so it sits beside Hermes and the bar rather than
looking like a second product.

## Why it exists

`hermes update` closes the Hermes desktop app. The preflight gate insists on it,
because a running desktop holds the venv and a half-live app during a dependency
build is how installs get stranded. That leaves two problems:

1. the `watch` TUI needs a terminal, and
2. the operator has no window to look at while the build runs.

This is that window. It is a separate process with its own WebView2 instance, so
the desktop closing does not close it, and it can be pinned on top.

## How it gets opened

`hermes-update-guard update` opens it by itself, right after `backups/guard-run.json`
is written for the current run — so the window shows *this* run, not the last one.
It is spawned detached, which is what lets it outlive the desktop app the update
closes. Opening it is optional in every direction: if it is missing, or dies on
start, the update prints a note and continues.

The window is single-instance: `guard-dashboard.addr` in `backups/` holds a loopback
socket the running window listens on. A second launch (DASH, or the next update's
auto-open) sends `show`, focuses/unminimizes the existing window and exits 0 — no
duplicate window. Under the updater rail it shows the plugin's `OPENCODE OVERSEER`
reading (`harness.json`) so the operator sees what OpenCode is
doing while the update runs.

| You want | Do |
|---|---|
| the window during an update | nothing — it opens |
| the window without an update | `hermes-update-guard dashboard` |
| no window (cron, ssh, CI) | `update --no-dashboard` |

## Installing it

There are three files, not one. On Windows the executable needs the loader beside
it or it dies instantly with `WebView2Loader.dll: cannot open shared object file`:

```
hermes-guard-dashboard.exe
WebView2Loader.dll
```

Copy both next to `hermes-update-guard.exe` (the guard looks there first, then on
`PATH`). `start_dashboard` waits ~900 ms and checks the child is still alive, so a
broken install is reported instead of being mistaken for a running window.

## Read-only by construction

The window has exactly three commands, none of which touch a run:

| command | effect |
|---|---|
| `snapshot()` | reads `backups/guard-run.json` + tails `guard-update.log` |
| `set_always_on_top(on)` | pins the window |
| `close_window()` | closes the window (Esc) |

`close_window` exists as an app command rather than `plugin:window|close` because
this crate ships no `capabilities/` file: a plugin call would be ACL-denied and
Esc would silently do nothing.

It cannot start, stop or alter an update. The same rule the TUI follows: a viewer
that can break an update is a liability, and a viewer crash must never strand an
install.

## Palette

Matches the active Omarchy **dark navy** theme: midnight navy canvas, steel
text, muted cyan accents. No white surfaces, no pink. Change only the `:root`
block in `ui/style.css`; nothing else in the app hardcodes a colour.

| token | value | used for |
|---|---|---|
| `--bg` | `#05080d` | window chrome |
| `--bg-sidebar` | `#03060a` | header / footer bars |
| `--card` | `#0a0e14` | panels |
| `--elevated` | `#0c1420` | inputs |
| `--accent` | `#22c7d8` | active stage, running verdict |
| `--ok` | `#7fb34a` | done / pass |
| `--fail` | `#d9533f` | failed stage / verification failure |
| `--warn` | `#c9a548` | blockers / stale warning |
| `--text` / `--text-2` / `--text-3` | `#a8bac8` / `#8fa3b4` / `#6f8494` | primary / secondary / tertiary |
| `--border` / `--border-strong` | `#1c2836` / `#2a4050` | strokes |
| `--radius` | `12px` | panels |

The window adapts down to 520 px wide: below 820 px the panes stack (and scroll)
and the updater note wraps; the stage rails keep their own rows. The Tauri
`minWidth` is 520 so a tiled narrow column is not clipped by a wider minimum
viewport.

## Build and run

WebView2 is required on Windows (ships with Windows 11 and current Edge). No Node
toolchain, no bundler: the UI is plain HTML/CSS/JS emitted straight from `ui/`.

```bash
cd dashboard
cargo build --release
./target/release/hermes-guard-dashboard.exe            # uses the default Hermes home
./target/release/hermes-guard-dashboard.exe --home C:/Users/you/AppData/Local/hermes
```

The window polls `snapshot()` every 600 ms. It shows an honest empty state
("waiting for a run") when no `guard-run.json` exists — it never invents data.

## Deliberately not in this crate

- **No installer / bundling.** `bundle.active = false`; this ships as a bare exe.
  Add the Tauri CLI and an icon set only if it ever needs an MSI.
- **No workspace membership.** The CLI must build with `cargo build` and nothing
  else, on Linux CI included. A GUI crate would drag `webkit2gtk` into that
  matrix, so this crate is excluded from packaging and built on demand.

## Files

```
dashboard/
├── Cargo.toml          tauri 2, serde, chrono
├── build.rs            tauri_build::build()
├── tauri.conf.json     window 1120×740, dark, withGlobalTauri
├── src/main.rs         snapshot() + set_always_on_top()
└── ui/
    ├── index.html      structure
    ├── style.css       Hermes palette, panels, stage rail
    └── app.js          poll loop + render
```

## State contract

It reads the same file the TUI reads, so both views can be open at once:

```json
{
  "run_id": "20261021-204000",
  "version": "0.3.4",
  "started_at": "2026-10-21T20:40:00",
  "finished_at": null,
  "exit_code": null,
  "stages":  [{ "name": "preflight", "state": "done" }],
  "profiles":[{ "name": "work", "state": "done", "detail": "state.db verified" }],
  "blockers":["3 unfinished update receipt(s)"],
  "log_path": ".../backups/guard-update.log"
}
```

`state` values are `waiting | active | done | failed`.
