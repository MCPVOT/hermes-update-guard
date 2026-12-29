// Pop-up dashboard for a running guarded update.
//
// WHY A SEPARATE WINDOW
//   `hermes update` closes the Hermes desktop app (the preflight gate insists on
//   it), and the ratatui `watch` view needs a terminal. This window is neither:
//   it is its own WebView2 process, it survives the desktop closing, and it can
//   sit on top of whatever the operator is doing.
//
// READ-ONLY BY CONSTRUCTION
//   The only command is `snapshot()`: it reads `<home>/backups/guard-run.json` and
//   the tail of the guard's log. It cannot modify a run, so this window can never
//   strand an install — the same rule the TUI follows.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use serde_json::{json, Value};
use std::io::{Read, Seek, SeekFrom, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::time::Duration;
use tauri::Manager;

struct Home(PathBuf);

/// Resolve the Hermes home the same way the guard binary does.
fn default_home() -> PathBuf {
    if let Ok(h) = std::env::var("HERMES_HOME") {
        let p = PathBuf::from(&h);
        if p.join("profiles").is_dir() || p.join("hermes-agent").is_dir() {
            return p;
        }
    }
    if cfg!(windows) {
        if let Ok(la) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(la).join("hermes");
        }
        return PathBuf::from(std::env::var("USERPROFILE").unwrap_or_default()).join(".hermes");
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default()).join(".hermes")
}

const DASHBOARD_USAGE: &str = "\
hermes-guard-dashboard — live read-only dashboard for hermes-update-guard

USAGE:
    hermes-guard-dashboard [--home <HERMES_HOME>]

OPTIONS:
    --home <PATH>     Hermes home whose backups/guard-run.json to render
    -V, --version     Print the version and exit
    -h, --help        Print this help and exit

The window is single-instance: a second launch tells the running window to show
and focus itself. It reads guard-run.json, the log tail, and the plugin's
harness.json/overseer.json; it cannot modify a run.
";

fn parse_home_arg<I: IntoIterator<Item = String>>(args: I) -> Option<PathBuf> {
    let mut args = args.into_iter();
    let mut explicit: Option<PathBuf> = None;
    while let Some(a) = args.next() {
        match a.as_str() {
            "--home" => {
                if let Some(v) = args.next() {
                    explicit = Some(PathBuf::from(v));
                }
            }
            _ if a.starts_with("--home=") => {
                explicit = Some(PathBuf::from(a.trim_start_matches("--home=")));
            }
            _ => {}
        }
    }
    explicit
}

/// Last `max_lines` lines of a file, reading at most `max_bytes` from the end.
///
/// Bounded on purpose: a guard log can grow to megabytes during a node build, and
/// reading it whole on every 600 ms poll would make the window the problem.
fn tail(path: &Path, max_bytes: u64, max_lines: usize) -> Vec<String> {
    let Ok(mut f) = std::fs::File::open(path) else {
        return Vec::new();
    };
    let len = f.metadata().map(|m| m.len()).unwrap_or(0);
    let start = len.saturating_sub(max_bytes);
    if f.seek(SeekFrom::Start(start)).is_err() {
        return Vec::new();
    }
    let mut buf = Vec::new();
    if f.read_to_end(&mut buf).is_err() {
        return Vec::new();
    }
    let text = String::from_utf8_lossy(&buf);
    let mut lines: Vec<String> = text.lines().map(|s| s.to_string()).collect();
    if start > 0 && !lines.is_empty() {
        // the first line is very likely cut mid-way
        lines.remove(0);
    }
    let n = lines.len();
    lines.split_off(n.saturating_sub(max_lines))
}

fn read_state_json(home: &Path) -> Result<Value, String> {
    let p = home.join("backups").join("guard-run.json");
    let text = std::fs::read_to_string(&p).map_err(|e| format!("{}: {e}", p.display()))?;
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str::<Value>(text).map_err(|e| format!("bad json in {}: {e}", p.display()))
}

/// The log this run wrote: `guard-run.json.log_path` when it exists, otherwise
/// the newest rotated log in `backups/guard-history/`. Guard 0.9.1 and earlier
/// could move a detached run's live log into history under the previous run id
/// (fixed in 0.9.2), leaving log_path pointing at a missing file.
fn resolve_log_path(home: &Path, st: &Value) -> PathBuf {
    let primary = st
        .get("log_path")
        .and_then(|v| v.as_str())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("backups").join("guard-update.log"));
    if primary.is_file() {
        return primary;
    }
    let hist = home.join("backups").join("guard-history");
    let mut logs: Vec<PathBuf> = std::fs::read_dir(&hist)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "log"))
                .collect()
        })
        .unwrap_or_default();
    logs.sort_by_key(|p| p.metadata().and_then(|m| m.modified()).ok());
    logs.pop().unwrap_or(primary)
}

/// Newest updater receipt, so the window can show the UPDATER's own stages
/// (`plan` .. `restart`). The guard's five stages cannot see inside `update`, so
/// without this the window says nothing but "update: active" for 30-60 minutes.
/// Read-only, newest by `started_at`; an unparsable file is skipped.
fn newest_updater(home: &Path) -> Option<Value> {
    let dir = home.join("logs").join("update_receipts");
    let rd = std::fs::read_dir(&dir).ok()?;
    let mut best: Option<(String, Value)> = None;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("update_") {
            continue;
        }
        let Ok(txt) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(&txt) else {
            continue;
        };
        let started = v
            .get("started_at")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        if best.as_ref().map(|(s, _)| started > *s).unwrap_or(true) {
            best = Some((
                started,
                json!({
                    "file": name,
                    "outcome": v.get("outcome").and_then(|x| x.as_str()).unwrap_or("?"),
                    "pid": v.get("pid"),
                    "started_at": v.get("started_at"),
                    "finished_at": v.get("finished_at"),
                    "stages": v.get("stages").cloned().unwrap_or(Value::Array(Vec::new())),
                }),
            ));
        }
    }
    best.map(|(_, v)| v)
}

/// Where the guard's plugin state lives (the bar widget's overseer + harness readings).
fn plugin_state_dir() -> PathBuf {
    if let Ok(d) = std::env::var("OMARCHY_GUARD_STATE_DIR") {
        if !d.trim().is_empty() {
            return PathBuf::from(d);
        }
    }
    if let Ok(d) = std::env::var("XDG_STATE_HOME") {
        if !d.trim().is_empty() {
            return PathBuf::from(d).join("omarchy-guard");
        }
    }
    PathBuf::from(std::env::var("HOME").unwrap_or_default())
        .join(".local")
        .join("state")
        .join("omarchy-guard")
}

fn read_optional_json(path: &Path) -> Value {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Value::Null;
    };
    serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null)
}

/// A second launch (DASH, or the guard opening the window for a new run) must not
/// spawn a duplicate window: tell the running dashboard to show/focus itself.
fn focus_existing(addr_path: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(addr_path) else {
        return false;
    };
    let Ok(addr) = raw.trim().parse::<SocketAddr>() else {
        return false;
    };
    let Ok(mut s) = TcpStream::connect_timeout(&addr, Duration::from_millis(300)) else {
        return false;
    };
    let _ = s.set_write_timeout(Some(Duration::from_millis(300)));
    s.write_all(b"show\n").is_ok()
}

fn addr_path(home: &Path) -> PathBuf {
    home.join("backups").join("guard-dashboard.addr")
}

/// Bind the single-instance show/focus socket and publish its address.
fn serve_focus(app: &tauri::AppHandle, home: &Path) -> Option<()> {
    let listener = TcpListener::bind("127.0.0.1:0").ok()?;
    let addr = listener.local_addr().ok()?;
    let path = addr_path(home);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let _ = std::fs::write(&path, addr.to_string());
    let handle = app.clone();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut buf = [0u8; 32];
            let n = stream.read(&mut buf).unwrap_or(0);
            if !String::from_utf8_lossy(&buf[..n]).contains("show") {
                continue;
            }
            let h = handle.clone();
            let _ = handle.run_on_main_thread(move || {
                if let Some(w) = h.get_webview_window("main") {
                    let _ = w.unminimize();
                    let _ = w.show();
                    let _ = w.set_focus();
                }
            });
        }
    });
    Some(())
}

/// Unfinished, and its guard process is gone: nobody will ever finish this record.
/// The same rule as `status --json`; without it a killed run read RUNNING forever.
fn interrupted(st: &Value) -> bool {
    if !st.get("finished_at").is_none_or(Value::is_null) {
        return false;
    }
    let Some(pid) = st.get("guard_pid").and_then(Value::as_u64) else {
        return false;
    };
    if !cfg!(target_os = "linux") {
        return false;
    }
    match std::fs::read(format!("/proc/{pid}/cmdline")) {
        Ok(argv) => !String::from_utf8_lossy(&argv).contains("hermes-update-guard"),
        Err(e) => e.kind() == std::io::ErrorKind::NotFound,
    }
}

#[tauri::command]
fn snapshot(state: tauri::State<Home>) -> Value {
    let home = &state.0;
    let updater = newest_updater(home);
    let pstate = plugin_state_dir();
    let harness = read_optional_json(&pstate.join("harness.json"));
    let overseer = read_optional_json(&pstate.join("overseer.json"));
    match read_state_json(home) {
        Ok(st) => {
            let log_path = resolve_log_path(home, &st);
            json!({
                "ok": true,
                "home": home.display().to_string(),
                "interrupted": interrupted(&st),
                "state": st,
                "log": tail(&log_path, 512 * 1024, 400),
                "updater": updater,
                "harness": harness,
                "overseer": overseer,
                "now": chrono::Local::now().format("%H:%M:%S").to_string(),
                "error": Value::Null,
            })
        }
        Err(e) => json!({
            "ok": false,
            "home": home.display().to_string(),
            "state": Value::Null,
            "log": Vec::<String>::new(),
            "updater": updater,
            "harness": harness,
            "overseer": overseer,
            "now": chrono::Local::now().format("%H:%M:%S").to_string(),
            "error": e,
        }),
    }
}

#[tauri::command]
fn set_always_on_top(window: tauri::Window, on: bool) -> Result<(), String> {
    window.set_always_on_top(on).map_err(|e| e.to_string())
}

/// The native title is the only status visible when the window is behind
/// something. `document.title` does not change it, and the JS `setTitle` would
/// need a capability file — so it goes through a command instead.
#[tauri::command]
fn set_window_title(window: tauri::Window, text: String) -> Result<(), String> {
    window.set_title(&text).map_err(|e| e.to_string())
}

/// Escape closes the window. A command rather than `plugin:window|close`, which
/// would need a capabilities file this crate deliberately does not ship.
#[tauri::command]
fn close_window(window: tauri::Window) -> Result<(), String> {
    window.close().map_err(|e| e.to_string())
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.iter().any(|a| a == "-h" || a == "--help") {
        print!("{DASHBOARD_USAGE}");
        return;
    }
    if args.iter().any(|a| a == "-V" || a == "--version") {
        println!("hermes-guard-dashboard {}", env!("CARGO_PKG_VERSION"));
        return;
    }
    let home = parse_home_arg(args).unwrap_or_else(default_home);
    let ap = addr_path(&home);
    if focus_existing(&ap) {
        // Already open: the running window was told to show/focus itself.
        return;
    }
    let home_for_setup = home.clone();
    tauri::Builder::default()
        .manage(Home(home))
        .setup(move |app| {
            serve_focus(app.handle(), &home_for_setup);
            if let Some(w) = app.get_webview_window("main") {
                let _ = w.unminimize();
                let _ = w.show();
                let _ = w.set_focus();
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            snapshot,
            set_always_on_top,
            set_window_title,
            close_window
        ])
        .run(tauri::generate_context!())
        .expect("failed to start the dashboard window");
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(tag: &str) -> PathBuf {
        let p = std::env::temp_dir().join(format!("hgd-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_file(&p);
        p
    }

    #[test]
    fn parse_home_arg_reads_both_spellings_and_ignores_unknown_flags() {
        let args = |xs: &[&str]| xs.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(parse_home_arg(args(&[])), None);
        assert_eq!(
            parse_home_arg(args(&["--home", "/tmp/h"])),
            Some(PathBuf::from("/tmp/h"))
        );
        assert_eq!(
            parse_home_arg(args(&["--other", "--home=/tmp/x", "junk"])),
            Some(PathBuf::from("/tmp/x"))
        );
        assert_eq!(
            parse_home_arg(args(&["--home"])),
            None,
            "missing value ignored"
        );
    }

    #[test]
    fn tail_reads_only_the_requested_tail_within_the_byte_budget() {
        let p = temp_path("tail");
        let body = "one\ntwo\nthree\nfour\nfive\n";
        std::fs::write(&p, body).unwrap();
        assert_eq!(
            tail(&p, 1024, 2),
            vec!["four".to_string(), "five".to_string()]
        );
        // A tiny byte budget drops a partially read first line instead of returning garbage.
        let got = tail(&p, 6, 10);
        assert!(got.len() <= 1, "partial line must be dropped, got {got:?}");
        assert!(tail(&temp_path("missing"), 1024, 4).is_empty());
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn log_path_falls_back_to_newest_guard_history_log_when_primary_is_missing() {
        let home = temp_path("home");
        let _ = std::fs::remove_dir_all(&home);
        let backups = home.join("backups");
        let hist = backups.join("guard-history");
        std::fs::create_dir_all(&hist).unwrap();
        let old = hist.join("20261219-184706.log");
        let newer = hist.join("20261224-001305.log");
        std::fs::write(&old, "old\n").unwrap();
        // Some filesystems/mounts coarsen mtime; make the winner unambiguous.
        std::thread::sleep(Duration::from_millis(20));
        std::fs::write(&newer, "newer\n").unwrap();
        let st = json!({"log_path": backups.join("guard-update.log").display().to_string()});
        assert_eq!(resolve_log_path(&home, &st), newer);
        // A present primary always wins over history.
        std::fs::write(backups.join("guard-update.log"), "primary\n").unwrap();
        assert_eq!(
            resolve_log_path(&home, &st),
            backups.join("guard-update.log")
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn optional_json_tolerates_missing_and_corrupt_files() {
        let p = temp_path("json");
        assert_eq!(read_optional_json(&p), Value::Null);
        std::fs::write(&p, "{broken").unwrap();
        assert_eq!(read_optional_json(&p), Value::Null);
        std::fs::write(&p, "{\"status\":\"clear\"}").unwrap();
        assert_eq!(read_optional_json(&p)["status"], "clear");
        let _ = std::fs::remove_file(&p);
    }
}
