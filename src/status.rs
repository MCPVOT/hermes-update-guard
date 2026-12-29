//! `status` — one read-only, machine-readable snapshot of the guard's current state.
//!
//! The Omarchy bar widget, the OpenCode overseer and the dashboard all need the same
//! facts: is a run live (and is that PID really the guard?), what was the last verdict,
//! how old is the baseline, what does the backup target look like, and how hot is the
//! host. Each client used to re-derive these from files and text. This module owns the
//! contract (`schema_version: 1`) so they cannot disagree.
//!
//! Read-only: reads `guard-run.json`, `last-export.txt`, the backup target proof
//! (mount/free), and `/sys/class/hwmon` on Linux. It never writes a file, starts a run,
//! or calls a model.

use anyhow::Result;
use serde::Serialize;
use std::path::Path;

use crate::config::Config;
use crate::env;
use crate::state::{FirstVerdict, Reverify, RunState, StageState};

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Serialize)]
struct StatusDoc {
    schema_version: u32,
    generated_utc: String,
    generated_local: String,
    host: String,
    guard: GuardInfo,
    phase: String,
    run: Option<RunInfo>,
    baseline: BaselineInfo,
    backup: BackupInfo,
    thermal: ThermalInfo,
    updater: Option<UpdaterInfo>,
}

/// What the newest updater receipt admits it did not finish. `outcome` alone is
/// `success` even when every build failed. The receipt describes that run; the last
/// `verify` says whether the products have been rebuilt since.
#[derive(Debug, Serialize)]
struct UpdaterInfo {
    receipt: String,
    build_failed: bool,
    failed_stages: Vec<String>,
    owed: Vec<String>,
}

#[derive(Debug, Serialize)]
struct GuardInfo {
    version: String,
    binary: String,
}

#[derive(Debug, Serialize)]
struct RunInfo {
    run_id: String,
    version: String,
    started_at: String,
    updated_at: String,
    finished_at: Option<String>,
    exit_code: Option<i32>,
    guard_pid: u32,
    guard_pid_alive: bool,
    guard_pid_verified: bool,
    stages: Vec<StageInfo>,
    blockers: Vec<String>,
    warnings: Vec<String>,
    reverify: Option<Reverify>,
    first_verdict: Option<FirstVerdict>,
    thermal_peak_c: Option<f64>,
    log_path: String,
}

#[derive(Debug, Serialize)]
struct StageInfo {
    name: String,
    state: StageState,
    started_at: Option<String>,
    finished_at: Option<String>,
}

#[derive(Debug, Serialize)]
struct BaselineInfo {
    /// The pre-update export stamp (last-export.txt), when present and non-empty.
    stamp: Option<String>,
    /// Age of the stamp in seconds; negative means the stamp is in the future.
    age_s: Option<i64>,
    /// The path that was read, useful when the reading is absent.
    path: String,
}

#[derive(Debug, Serialize)]
struct BackupInfo {
    root: String,
    is_control_root: bool,
    exists: bool,
    /// Proof result: device/fstype/mount/free. `error` explains a refusal or unreadable target.
    device: Option<String>,
    fstype: Option<String>,
    mount: Option<bool>,
    free_bytes: Option<u64>,
    error: Option<String>,
    keep: usize,
    no_secrets: bool,
}

#[derive(Debug, Serialize)]
struct ThermalInfo {
    /// CPU package / Tctl temperature in degrees Celsius when readable.
    tctl_c: Option<f64>,
    /// Where the reading came from (hwmon path/label), or null.
    source: Option<String>,
}

pub fn run(home: &Path, cfg: &Config, json: bool) -> Result<()> {
    let doc = collect(home, cfg);
    if json {
        println!("{}", serde_json::to_string(&doc)?);
    } else {
        print_human(&doc);
    }
    Ok(())
}

fn collect(home: &Path, cfg: &Config) -> StatusDoc {
    let now = chrono::Local::now();
    let run_state = RunState::read(home).ok();
    let (phase, run) = match run_state {
        Some(st) => {
            let phase = run_phase(&st, st.interrupted()).to_string();
            let info = build_run_info(st);
            (phase, Some(info))
        }
        None => ("idle".to_string(), None),
    };

    let bin = std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|e| format!("unknown ({})", e));

    StatusDoc {
        schema_version: SCHEMA_VERSION,
        generated_utc: chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string(),
        generated_local: now.format("%Y-%m-%dT%H:%M:%S%:z").to_string(),
        host: hostname(),
        guard: GuardInfo {
            version: env!("CARGO_PKG_VERSION").to_string(),
            binary: bin,
        },
        phase,
        run,
        baseline: baseline_info(home),
        backup: backup_info(cfg),
        thermal: thermal_info(),
        updater: crate::builds::newest_shortfall(home).map(|s| UpdaterInfo {
            receipt: s.receipt,
            build_failed: s.build,
            failed_stages: s.stages,
            owed: s.owed,
        }),
    }
}

fn build_run_info(st: RunState) -> RunInfo {
    let finished = st
        .finished_at
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    // A finished run's PID is history: the number can be reused by an unrelated
    // process and must never be reported as a live guard (the bar widget used to
    // surface `guardPidAlive: true` for a run that finished days earlier).
    let (alive, verified) = if finished {
        (false, false)
    } else {
        (pid_alive(st.guard_pid), pid_is_guard(st.guard_pid))
    };
    let stages = st
        .stages
        .into_iter()
        .map(|s| StageInfo {
            name: s.name,
            state: s.state,
            started_at: s.started_at,
            finished_at: s.finished_at,
        })
        .collect();
    RunInfo {
        run_id: st.run_id,
        version: st.version,
        started_at: st.started_at,
        updated_at: st.updated_at,
        finished_at: st.finished_at,
        exit_code: st.exit_code,
        guard_pid: st.guard_pid,
        guard_pid_alive: alive,
        guard_pid_verified: verified,
        stages,
        blockers: st.blockers,
        warnings: st.warnings,
        reverify: st.reverify,
        first_verdict: st.first_verdict,
        thermal_peak_c: st.thermal_peak_c,
        log_path: st.log_path,
    }
}

/// running | interrupted | verified | failed | unknown. `interrupted` is an unfinished
/// run whose guard process is gone; it used to read as `running` forever.
fn run_phase(st: &RunState, interrupted: bool) -> &'static str {
    let finished = st
        .finished_at
        .as_deref()
        .is_some_and(|s| !s.trim().is_empty());
    let has_active = st
        .stages
        .iter()
        .any(|s| matches!(s.state, StageState::Active));
    if !finished {
        return match (interrupted, has_active) {
            (true, _) => "interrupted",
            (false, true) => "running",
            (false, false) => "unknown",
        };
    }
    let exit_zero = st.exit_code == Some(0);
    let no_blockers = st.blockers.is_empty();
    let any_failed = st
        .stages
        .iter()
        .any(|s| matches!(s.state, StageState::Failed));
    if exit_zero && no_blockers && !any_failed {
        return "verified";
    }
    let reverified = st.reverify.as_ref().is_some_and(|r| r.passed);
    let non_verify_failed = st
        .stages
        .iter()
        .any(|s| matches!(s.state, StageState::Failed) && s.name != "verify");
    if reverified && no_blockers && !non_verify_failed {
        return "verified";
    }
    if no_blockers && !any_failed {
        return "unknown";
    }
    "failed"
}

/// True when the PID exists. On Linux a zombie has an empty cmdline and is not alive
/// for our purposes; on other POSIX hosts fall back to `kill -0`.
fn pid_alive(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(bytes) => !bytes.is_empty(),
            Err(_) => false,
        }
    }
    #[cfg(all(unix, not(target_os = "linux")))]
    {
        std::process::Command::new("kill")
            .args(["-0", &pid.to_string()])
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(windows)]
    {
        let _ = pid;
        false
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = pid;
        false
    }
}

/// On Linux, prove the PID belongs to a guard process by reading its argv, not just
/// trusting `kill -0`: a recycled PID must not make a dead run look live.
fn pid_is_guard(pid: u32) -> bool {
    if !pid_alive(pid) {
        return false;
    }
    #[cfg(target_os = "linux")]
    {
        match std::fs::read(format!("/proc/{pid}/cmdline")) {
            Ok(bytes) => {
                let cmdline = String::from_utf8_lossy(&bytes).replace('\0', " ");
                cmdline.contains("hermes-update-guard")
            }
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // No portable argv read without adding a process-inspection crate; report
        // alive but unverified rather than claiming a match we cannot show.
        false
    }
}

fn baseline_info(home: &Path) -> BaselineInfo {
    let path = home
        .join("backups")
        .join("provider-surface")
        .join("last-export.txt");
    let path_s = path.display().to_string();
    let Ok(text) = std::fs::read_to_string(&path) else {
        return BaselineInfo {
            stamp: None,
            age_s: None,
            path: path_s,
        };
    };
    let stamp = text.trim();
    if stamp.is_empty() {
        return BaselineInfo {
            stamp: None,
            age_s: None,
            path: path_s,
        };
    }
    let age_s = if let Ok(t) = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S") {
        t.and_local_timezone(chrono::Local)
            .single()
            .map(|then| (chrono::Local::now() - then).num_seconds())
    } else if chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S").is_ok() {
        Some(crate::state::elapsed_since(stamp))
    } else {
        None
    };
    BaselineInfo {
        stamp: Some(stamp.to_string()),
        age_s,
        path: path_s,
    }
}

fn backup_info(cfg: &Config) -> BackupInfo {
    let root = cfg.bulk_root.clone();
    let exists = root.exists();
    let is_control_root = cfg.bulk_is_control();
    let fallback_free = env::free_space_bytes(&root);
    match env::prove_backup_target(&root, &cfg.control_root, cfg.allow_local_backup) {
        Ok(proof) => BackupInfo {
            root: root.display().to_string(),
            is_control_root,
            exists,
            device: Some(proof.device),
            fstype: Some(proof.fstype),
            mount: Some(proof.is_mountpoint),
            free_bytes: proof.free_bytes.or(fallback_free),
            error: None,
            keep: cfg.keep,
            no_secrets: cfg.no_secrets,
        },
        Err(e) => BackupInfo {
            root: root.display().to_string(),
            is_control_root,
            exists,
            device: None,
            fstype: None,
            mount: None,
            free_bytes: fallback_free,
            error: Some(e.to_string()),
            keep: cfg.keep,
            no_secrets: cfg.no_secrets,
        },
    }
}

fn thermal_info() -> ThermalInfo {
    let (tctl_c, source) = crate::thermal::read().unzip();
    ThermalInfo { tctl_c, source }
}

fn hostname() -> String {
    #[cfg(target_os = "linux")]
    {
        if let Ok(h) = std::fs::read_to_string("/proc/sys/kernel/hostname") {
            let h = h.trim();
            if !h.is_empty() {
                return h.to_string();
            }
        }
    }
    for key in ["HOSTNAME", "COMPUTERNAME"] {
        if let Ok(v) = std::env::var(key) {
            let v = v.trim();
            if !v.is_empty() {
                return v.to_string();
            }
        }
    }
    "unknown".to_string()
}

fn print_human(doc: &StatusDoc) {
    println!(
        "hermes-update-guard {}  host {}",
        doc.guard.version, doc.host
    );
    println!(
        "  generated : {} ({})",
        doc.generated_local, doc.generated_utc
    );
    println!("  phase     : {}", doc.phase);
    if let Some(run) = &doc.run {
        println!(
            "  run       : {} v{}  started {}  finished {}  exit {}",
            run.run_id,
            run.version,
            run.started_at,
            run.finished_at.as_deref().unwrap_or("not finished"),
            run.exit_code
                .map(|c| c.to_string())
                .unwrap_or_else(|| "none".to_string())
        );
        println!(
            "  guard pid : {} alive={} verified={}",
            run.guard_pid, run.guard_pid_alive, run.guard_pid_verified
        );
        let stages: Vec<String> = run
            .stages
            .iter()
            .map(|s| format!("{}={:?}", s.name, s.state).to_lowercase())
            .collect();
        println!("  stages    : {}", stages.join(" "));
        if let Some(p) = run.thermal_peak_c {
            println!("  peak temp : {p:.0} C during the run");
        }
        if let Some(fv) = run.first_verdict.as_ref().filter(|f| f.exit_code != 0) {
            println!(
                "  first     : exit {} at {} - {}",
                fv.exit_code,
                fv.at,
                fv.blockers.join("; ")
            );
        }
        if let Some(rv) = &run.reverify {
            println!(
                "  reverify  : {} passed={} failures={}",
                rv.at,
                rv.passed,
                rv.failures.len()
            );
        }
    }
    match (&doc.baseline.stamp, doc.baseline.age_s) {
        (Some(stamp), Some(age)) => println!("  baseline  : {stamp} ({age}s ago)"),
        (Some(stamp), None) => println!("  baseline  : {stamp} (age unknown)"),
        (None, _) => println!("  baseline  : none ({})", doc.baseline.path),
    }
    println!(
        "  backup    : {}  mount={:?}  free={}  keep={}",
        doc.backup.root,
        doc.backup.mount,
        doc.backup
            .free_bytes
            .map(|b| format!("{:.1} GB", b as f64 / 1_073_741_824.0))
            .unwrap_or_else(|| "unknown".to_string()),
        doc.backup.keep
    );
    if let Some(err) = &doc.backup.error {
        println!("  backup !  : {err}");
    }
    if let Some(u) = &doc.updater {
        println!(
            "  updater   : {} build {}{}",
            u.receipt,
            if u.build_failed {
                "FAILED in that run (`verify` says whether it has healed)"
            } else {
                "ok"
            },
            if u.failed_stages.is_empty() {
                String::new()
            } else {
                format!(", failed: {}", u.failed_stages.join(", "))
            }
        );
    }
    match (doc.thermal.tctl_c, doc.thermal.source.as_deref()) {
        (Some(t), Some(src)) => println!("  thermal   : Tctl {:.1} °C ({src})", t),
        (Some(t), None) => println!("  thermal   : Tctl {:.1} °C", t),
        _ => println!("  thermal   : Tctl unavailable"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::Stage;

    fn run_with(
        exit: Option<i32>,
        finished: bool,
        stages: Vec<Stage>,
        blockers: Vec<String>,
        reverify: Option<Reverify>,
    ) -> RunState {
        RunState {
            version: "0.8.9".into(),
            run_id: "20261222-000000".into(),
            started_at: "2026-12-22T00:00:00".into(),
            updated_at: "2026-12-22T00:00:00".into(),
            stages,
            profiles: vec![],
            blockers,
            warnings: vec![],
            log_path: String::new(),
            guard_pid: std::process::id(),
            child_pid: None,
            exit_code: exit,
            finished_at: finished.then(|| "2026-12-22T00:01:00".to_string()),
            health_before: None,
            reverify,
            first_verdict: None,
            thermal_peak_c: None,
        }
    }

    fn stage(name: &str, state: StageState) -> Stage {
        Stage {
            name: name.into(),
            state,
            started_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn phase_uses_the_same_verdict_rules_as_overseer() {
        let done = vec![stage("verify", StageState::Done)];
        assert_eq!(
            run_phase(&run_with(Some(0), true, done.clone(), vec![], None), false),
            "verified"
        );
        assert_eq!(
            run_phase(
                &run_with(Some(1), true, done.clone(), vec!["bad".into()], None),
                false
            ),
            "failed"
        );
        let reverified = Some(Reverify {
            at: "2026-12-22T00:02:00".into(),
            passed: true,
            failures: vec![],
        });
        assert_eq!(
            run_phase(
                &run_with(
                    Some(1),
                    true,
                    vec![stage("verify", StageState::Failed)],
                    vec![],
                    reverified.clone()
                ),
                false
            ),
            "verified"
        );
        // A blocker that was not cleared keeps the run failed even with a reverify record.
        assert_eq!(
            run_phase(
                &run_with(
                    Some(1),
                    true,
                    vec![stage("verify", StageState::Failed)],
                    vec!["verify: x".into()],
                    reverified
                ),
                false
            ),
            "failed"
        );
        assert_eq!(
            run_phase(
                &run_with(
                    None,
                    false,
                    vec![stage("backup", StageState::Active)],
                    vec![],
                    None
                ),
                false
            ),
            "running"
        );
    }

    #[test]
    fn an_unfinished_run_without_its_guard_is_interrupted_not_running() {
        let st = run_with(
            None,
            false,
            vec![stage("update", StageState::Active)],
            vec![],
            None,
        );
        assert_eq!(run_phase(&st, true), "interrupted");
        assert_eq!(run_phase(&st, false), "running");
    }

    #[test]
    fn finished_run_pid_is_never_reported_alive() {
        let st = run_with(
            Some(0),
            true,
            vec![stage("verify", StageState::Done)],
            vec![],
            None,
        );
        let info = build_run_info(st);
        assert!(!info.guard_pid_alive);
        assert!(!info.guard_pid_verified);
    }
}
