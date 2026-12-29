//! Run state shared between the updater and the TUI.
//!
//! The TUI is a READ-ONLY viewer: the guard writes this file as it works and the
//! `watch` command renders it. Nothing in the TUI can influence an update, so a
//! viewer crash can never strand an install.

use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

pub const STAGES: [&str; 5] = ["preflight", "export", "backup", "update", "verify"];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StageState {
    Waiting,
    Active,
    Done,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Stage {
    pub name: String,
    pub state: StageState,
    pub started_at: Option<String>,
    pub finished_at: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Profile {
    pub name: String,
    pub state: StageState,
    pub detail: String,
}

/// A STANDALONE `verify` run against the latest finished guarded run.
///
/// The update flow's own verify writes its stage and blocker into the run, and
/// a failure there used to be terminal: after the operator fixed the cause
/// (`export` + `bless` for intentional provider drift, or reverting a config)
/// and re-ran `hermes-update-guard verify`, the command printed PASS while
/// `guard-run.json` — which the TUI, `overseer --json` and the bar widget read —
/// still said `verify: failed`, `exit_code: 1`. Recording the re-verification
/// lets the verdict move without erasing that the first verify failed.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Reverify {
    pub at: String,
    pub passed: bool,
    #[serde(default)]
    pub failures: Vec<String>,
}

/// What the run itself concluded, before any later re-verify.
///
/// A passing re-verify sets `exit_code` to 0 and clears the verify blocker, which
/// is right for "what is true now" and erased "what happened then": the 2026-12-19
/// run ended in `VERIFY: FAIL` and its record later showed no trace of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FirstVerdict {
    pub at: String,
    pub exit_code: i32,
    #[serde(default)]
    pub blockers: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RunState {
    pub version: String,
    pub run_id: String,
    pub started_at: String,
    pub updated_at: String,
    pub stages: Vec<Stage>,
    pub profiles: Vec<Profile>,
    /// Reasons the run did NOT proceed. A non-empty `blockers` means failure.
    pub blockers: Vec<String>,
    /// Problems noticed during a run that still proceeded: dead-pid receipts, a
    /// recovered gateway, a skipped preflight. Kept out of `blockers` because a
    /// PASS with `blockers: ["3 unfinished update receipt(s)"]` read as a lie -
    /// the reader cannot tell whether the run was safe.
    #[serde(default)]
    pub warnings: Vec<String>,
    pub log_path: String,
    pub guard_pid: u32,
    pub child_pid: Option<u32>,
    pub exit_code: Option<i32>,
    pub finished_at: Option<String>,
    /// Context health captured BEFORE the update, so `verify` can tell a
    /// regression from a pre-existing condition.
    #[serde(default)]
    pub health_before: Option<crate::context_health::Summary>,
    /// The latest standalone `verify` re-run against this finished run, if any.
    #[serde(default)]
    pub reverify: Option<Reverify>,
    #[serde(default)]
    pub first_verdict: Option<FirstVerdict>,
    /// Hottest CPU package temperature sampled during the run, in C.
    #[serde(default)]
    pub thermal_peak_c: Option<f64>,
}

fn now() -> String {
    chrono::Local::now().format("%Y-%m-%dT%H:%M:%S").to_string()
}

/// `<home>/backups/guard-run.json` — one file, always the latest run.
pub fn state_path(home: &Path) -> PathBuf {
    home.join("backups").join("guard-run.json")
}

/// The log a detached run writes.
pub fn log_path(home: &Path) -> PathBuf {
    home.join("backups").join("guard-update.log")
}

/// Set by the parent of a detached run, whose stdout IS the log file.
pub const LOG_ENV: &str = "HERMES_GUARD_LOG";

/// Finished runs kept under `backups/guard-history/`.
const HISTORY_KEEP: usize = 20;

/// Archive the previous run once per run.
///
/// A detached child inherits `HERMES_GUARD_LOG` from the parent that already
/// archived the previous run and created this run's log. Calling `archive_previous`
/// a second time in that child renamed the live log over the previous run's
/// history entry and left `guard-run.json`'s log_path missing after a clean update.
pub fn archive_previous_for_run(home: &Path, detached_child: bool) {
    if !detached_child {
        archive_previous(home);
    }
}

/// Move the previous run's record and log to `backups/guard-history/`.
///
/// Every new run overwrites both files, so the evidence of a bad update used to last
/// exactly until the retry. The log is MOVED: a foreground run writes no log, and
/// leaving the old one in place made viewers show another run's output as this one's.
pub fn archive_previous(home: &Path) {
    let Ok(prev) = RunState::read(home) else {
        return;
    };
    let safe = |c: char| c.is_ascii_alphanumeric() || c == '-';
    if prev.run_id.is_empty() || !prev.run_id.chars().all(safe) {
        return;
    }
    let dir = home.join("backups").join("guard-history");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::copy(state_path(home), dir.join(format!("{}.json", prev.run_id)));
    let log = log_path(home);
    if log.is_file() {
        let _ = std::fs::rename(&log, dir.join(format!("{}.log", prev.run_id)));
    }
    let Ok(rd) = std::fs::read_dir(&dir) else {
        return;
    };
    let mut records: Vec<PathBuf> = rd
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "json"))
        .collect();
    records.sort();
    let excess = records.len().saturating_sub(HISTORY_KEEP);
    for old in &records[..excess] {
        let _ = std::fs::remove_file(old);
        let _ = std::fs::remove_file(old.with_extension("log"));
    }
}

/// Held for the whole of an `update`. Two guarded updates on one home would share a
/// checkout, a state file and a log, and nothing stopped a second START.
/// The kernel drops the lock with the process, so a killed run never leaves it stuck.
pub struct RunLock(#[allow(dead_code)] std::fs::File);

impl RunLock {
    pub fn acquire(home: &Path) -> Result<Self> {
        let path = home.join("backups").join("guard-run.lock");
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(&path)?;
        match file.try_lock() {
            Ok(()) => Ok(Self(file)),
            Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
                "another guarded update is already running - watch it with `hermes-update-guard watch`"
            ),
            Err(std::fs::TryLockError::Error(e)) => {
                Err(anyhow::anyhow!("cannot lock {}: {e}", path.display()))
            }
        }
    }
}

impl RunState {
    pub fn new(_home: &Path, version: &str) -> Self {
        let run_id = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
        // Only a detached run has a log file. Naming one for a foreground run sent
        // every viewer to a previous run's output.
        let log_path = std::env::var(LOG_ENV)
            .unwrap_or_else(|_| "(foreground run: output is in its terminal)".to_string());
        Self {
            version: version.to_string(),
            run_id,
            started_at: now(),
            updated_at: now(),
            stages: STAGES
                .iter()
                .map(|s| Stage {
                    name: s.to_string(),
                    state: StageState::Waiting,
                    started_at: None,
                    finished_at: None,
                })
                .collect(),
            profiles: Vec::new(),
            blockers: Vec::new(),
            warnings: Vec::new(),
            log_path,
            guard_pid: std::process::id(),
            child_pid: None,
            exit_code: None,
            health_before: None,
            reverify: None,
            first_verdict: None,
            thermal_peak_c: None,
            finished_at: None,
        }
    }

    pub fn seed_profiles(&mut self, names: &[String]) {
        self.profiles = names
            .iter()
            .map(|n| Profile {
                name: n.clone(),
                state: StageState::Waiting,
                detail: String::new(),
            })
            .collect();
    }

    pub fn stage(&mut self, name: &str, state: StageState) {
        if let Some(s) = self.stages.iter_mut().find(|s| s.name == name) {
            s.state = state;
            match state {
                StageState::Active => s.started_at = Some(now()),
                StageState::Done | StageState::Failed => s.finished_at = Some(now()),
                StageState::Waiting => {}
            }
        }
        self.updated_at = now();
    }

    pub fn profile(&mut self, name: &str, state: StageState, detail: &str) {
        if let Some(p) = self.profiles.iter_mut().find(|p| p.name == name) {
            p.state = state;
            p.detail = detail.to_string();
        } else {
            self.profiles.push(Profile {
                name: name.to_string(),
                state,
                detail: detail.to_string(),
            });
        }
        self.updated_at = now();
    }

    pub fn blocker(&mut self, msg: &str) {
        if !self.blockers.iter().any(|b| b == msg) {
            self.blockers.push(msg.to_string());
        }
        self.updated_at = now();
    }

    /// A problem the run noted and continued past. Never affects the verdict.
    pub fn warn(&mut self, msg: &str) {
        if !self.warnings.iter().any(|w| w == msg) {
            self.warnings.push(msg.to_string());
        }
        self.updated_at = now();
    }

    pub fn finish(&mut self, code: i32) {
        self.exit_code = Some(code);
        self.finished_at = Some(now());
        self.updated_at = now();
        self.first_verdict = Some(FirstVerdict {
            at: now(),
            exit_code: code,
            blockers: self.blockers.clone(),
        });
    }

    /// Unfinished, and its guard process is gone (or its pid now belongs to
    /// something else): nobody will ever finish this record.
    pub fn interrupted(&self) -> bool {
        self.finished_at.is_none()
            && !matches!(
                crate::env::pid_is(self.guard_pid, "hermes-update-guard"),
                crate::env::ProcState::Running
            )
    }

    pub fn write(&self, home: &Path) -> Result<()> {
        let p = state_path(home);
        if let Some(dir) = p.parent() {
            std::fs::create_dir_all(dir)?;
        }
        // write-then-rename so the viewer never reads a half-written file
        let tmp = p.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(self)?)?;
        std::fs::rename(&tmp, &p)?;
        Ok(())
    }

    pub fn read(home: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(state_path(home))?;
        let text = text.trim_start_matches('\u{feff}');
        Ok(serde_json::from_str(text)?)
    }
}

/// Fold a standalone `verify` outcome into the latest FINISHED guarded run.
///
/// `verify::run` calls this at its verdict; a run that is still live (or has a
/// stage stuck on `active`) owns its own file and is never rewritten here. A
/// pass marks the verify stage done, drops verify blockers, and moves
/// `exit_code` to 0 only when nothing else is blocking. A failure marks verify
/// failed and keeps/installs the blocker. Either way the attempt is recorded
/// under `reverify` so the original failed verify is still visible in history.
pub fn record_standalone_verify(home: &Path, passed: bool, failures: &[String]) -> bool {
    let Ok(mut st) = RunState::read(home) else {
        return false;
    };
    if st.finished_at.is_none()
        || st
            .stages
            .iter()
            .any(|s| matches!(s.state, StageState::Active))
    {
        return false;
    }
    let stamp = now();
    // Records written before `first_verdict` existed: keep what they say now, before
    // this verify replaces it. Only while nothing has re-verified them yet: after that,
    // `exit_code` is the re-verify's answer, and copying it would put a PASS in the
    // mouth of a run that failed.
    if st.first_verdict.is_none() && st.reverify.is_none() {
        if let (Some(at), Some(exit_code)) = (st.finished_at.clone(), st.exit_code) {
            st.first_verdict = Some(FirstVerdict {
                at,
                exit_code,
                blockers: st.blockers.clone(),
            });
        }
    }
    if let Some(v) = st.stages.iter_mut().find(|s| s.name == "verify") {
        if passed {
            v.state = StageState::Done;
        } else {
            v.state = StageState::Failed;
        }
        // Keep the update run's own verify window when it already has one: the
        // standalone re-run is recorded in `reverify.at`, not by stretching the
        // stage duration across the gap between failure and fix.
        if v.started_at.is_none() {
            v.started_at = Some(stamp.clone());
        }
        if v.finished_at.is_none() {
            v.finished_at = Some(stamp.clone());
        }
    }
    st.blockers.retain(|b| !b.starts_with("verify:"));
    if passed {
        let all_done = st
            .stages
            .iter()
            .all(|s| matches!(s.state, StageState::Done));
        if st.blockers.is_empty() && all_done {
            st.exit_code = Some(0);
        }
    } else {
        st.blockers
            .push(format!("verify: {}", failure_summary(failures)));
        st.exit_code = Some(1);
    }
    st.reverify = Some(Reverify {
        at: stamp,
        passed,
        failures: failures.iter().take(25).cloned().collect(),
    });
    st.updated_at = now();
    st.write(home).is_ok()
}

/// `N verification check(s) failed: a; b; +1 more`. The count alone told the bar and
/// the overseers that something was wrong and nothing about what.
pub fn failure_summary(failures: &[String]) -> String {
    let shown: Vec<String> = failures
        .iter()
        .take(3)
        .map(|f| f.chars().take(160).collect())
        .collect();
    let more = match failures.len().saturating_sub(shown.len()) {
        0 => String::new(),
        n => format!("; +{n} more"),
    };
    format!(
        "{} verification check(s) failed: {}{more}",
        failures.len(),
        shown.join("; ")
    )
}

/// Tail the last `n` lines of the log the guard writes, tolerating absence.
pub fn tail_log(path: &str, n: usize) -> Vec<String> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return vec![];
    };
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    lines[start..].iter().map(|s| s.to_string()).collect()
}

/// Seconds since a `%Y-%m-%dT%H:%M:%S` stamp, or 0 when it cannot be parsed.
pub fn elapsed_since(stamp: &str) -> i64 {
    match chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S") {
        Ok(t) => {
            let then = t.and_local_timezone(chrono::Local).single();
            then.map(|d| (chrono::Local::now() - d).num_seconds())
                .unwrap_or(0)
        }
        Err(_) => 0,
    }
}

/// One stage of the UPDATER's own receipt (`plan`, `snapshot`, `apply`, `deps`,
/// `build`, `restart`). The guard's five stages cannot see inside `update`, so
/// for 30-60 minutes the viewers showed nothing but `update: active`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct UpdaterStage {
    pub name: String,
    pub outcome: String,
    #[serde(default)]
    pub at: String,
}

/// The newest updater receipt, read for the viewers. Read-only: the viewers never
/// write, and the receipt is the updater's own audit trail.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct UpdaterProgress {
    pub file: String,
    pub outcome: String,
    pub pid: Option<u64>,
    pub started_at: String,
    pub finished_at: Option<String>,
    pub stages: Vec<UpdaterStage>,
}

/// Newest `update_*.json` under `<home>/logs/update_receipts`, as progress.
/// Newest by `started_at`; unparsable files are skipped, never fatal.
pub fn newest_updater_progress(home: &Path) -> Option<UpdaterProgress> {
    let dir = home.join("logs").join("update_receipts");
    let rd = std::fs::read_dir(&dir).ok()?;
    let mut best: Option<UpdaterProgress> = None;
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("update_") {
            continue;
        }
        let Ok(txt) = std::fs::read_to_string(e.path()) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
            continue;
        };
        let started = v
            .get("started_at")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let stages = v
            .get("stages")
            .and_then(|x| x.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|s| {
                        Some(UpdaterStage {
                            name: s.get("name")?.as_str()?.to_string(),
                            outcome: s
                                .get("outcome")
                                .and_then(|x| x.as_str())
                                .unwrap_or("?")
                                .to_string(),
                            at: s
                                .get("at")
                                .and_then(|x| x.as_str())
                                .unwrap_or("")
                                .to_string(),
                        })
                    })
                    .collect()
            })
            .unwrap_or_default();
        let p = UpdaterProgress {
            file: name,
            outcome: v
                .get("outcome")
                .and_then(|x| x.as_str())
                .unwrap_or("?")
                .to_string(),
            pid: v.get("pid").and_then(|x| x.as_u64()),
            started_at: started.clone(),
            finished_at: v
                .get("finished_at")
                .and_then(|x| x.as_str())
                .map(|s| s.to_string()),
            stages,
        };
        if best
            .as_ref()
            .map(|b| started > b.started_at)
            .unwrap_or(true)
        {
            best = Some(p);
        }
    }
    best
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The defect from run 20261021-201542: a PASS wrote a dead receipt into
    /// `blockers`, so the state file said "blocked" and "exit 0" at once.
    #[test]
    fn warnings_never_land_in_blockers() {
        let root = std::env::temp_dir().join(format!("hug-warn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut s = RunState::new(&root, "0.3.7");
        s.warn("3 unfinished update receipt(s)");
        s.warn("3 unfinished update receipt(s)"); // deduped
        s.blocker("venv held by pid 123");
        s.finish(0);
        s.write(&root).unwrap();

        let back = RunState::read(&root).unwrap();
        assert_eq!(back.warnings.len(), 1);
        assert_eq!(back.blockers, vec!["venv held by pid 123"]);
        assert_eq!(back.exit_code, Some(0));
        let _ = std::fs::remove_dir_all(&root);
    }

    /// A state file written before `warnings` existed must still load: the field
    /// is additive and defaults to empty rather than failing the read.
    #[test]
    fn old_state_without_warnings_still_reads() {
        let root = std::env::temp_dir().join(format!("hug-compat-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let s = RunState::new(&root, "0.3.7");
        s.write(&root).unwrap();
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state_path(&root)).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("warnings");
        std::fs::write(state_path(&root), serde_json::to_string(&v).unwrap()).unwrap();

        let back = RunState::read(&root).unwrap();
        assert!(back.warnings.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn state_round_trips_and_tracks_stage_times() {
        let root = std::env::temp_dir().join(format!("hug-state-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();

        let mut s = RunState::new(&root, "0.3.0");
        s.seed_profiles(&["alpha".to_string(), "beta".to_string()]);
        s.stage("preflight", StageState::Active);
        s.stage("preflight", StageState::Done);
        s.profile("alpha", StageState::Done, "state.db 12.4 MB");
        s.blocker("venv held by pid 123");
        s.blocker("venv held by pid 123"); // deduped
        s.finish(0);
        s.write(&root).unwrap();

        let back = RunState::read(&root).unwrap();
        assert_eq!(back.profiles.len(), 2);
        assert_eq!(back.profiles[0].state, StageState::Done);
        assert_eq!(back.blockers.len(), 1, "blockers are deduped");
        assert_eq!(back.exit_code, Some(0));
        let pf = back.stages.iter().find(|s| s.name == "preflight").unwrap();
        assert_eq!(pf.state, StageState::Done);
        assert!(pf.started_at.is_some() && pf.finished_at.is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_record_already_reverified_never_gains_an_invented_first_verdict() {
        let root = std::env::temp_dir().join(format!("hug-first-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        // An old-format record that FAILED, then passed a re-verify under 0.8.x.
        let mut s = RunState::new(&root, "0.8.3");
        s.finish(0);
        s.first_verdict = None;
        s.reverify = Some(Reverify {
            at: now(),
            passed: true,
            failures: vec![],
        });
        s.write(&root).unwrap();
        assert!(record_standalone_verify(&root, true, &[]));
        assert_eq!(RunState::read(&root).unwrap().first_verdict, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_second_run_is_refused_while_the_first_holds_the_lock() {
        let root = std::env::temp_dir().join(format!("hug-lock-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let first = RunLock::acquire(&root).unwrap();
        let err = RunLock::acquire(&root).err().unwrap().to_string();
        assert!(err.contains("already running"), "{err}");
        drop(first);
        // `flock` on macOS is per-process rather than per-descriptor, so the same
        // process can briefly see its own released lock. Retry, and keep the last
        // error for the message: a real leak must still fail the test.
        let mut last_err = None;
        let mut released = false;
        for _ in 0..25 {
            match RunLock::acquire(&root) {
                Ok(lock) => {
                    drop(lock);
                    released = true;
                    break;
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                    std::thread::sleep(std::time::Duration::from_millis(20));
                }
            }
        }
        assert!(released, "released with its holder: {last_err:?}");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn the_previous_run_is_archived_and_history_is_bounded() {
        let root = std::env::temp_dir().join(format!("hug-hist-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("backups")).unwrap();
        for i in 0..HISTORY_KEEP + 3 {
            let mut s = RunState::new(&root, "0.9.0");
            s.run_id = format!("20261219-{i:06}");
            s.write(&root).unwrap();
            std::fs::write(log_path(&root), format!("log {i}")).unwrap();
            archive_previous(&root);
            assert!(!log_path(&root).exists(), "the old log must not linger");
        }
        let dir = root.join("backups/guard-history");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), HISTORY_KEEP * 2);
        assert!(!dir.join("20261219-000000.json").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("20261219-000022.log")).unwrap(),
            "log 22"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn a_detached_child_does_not_rearchive_the_parents_new_log() {
        let root = std::env::temp_dir().join(format!("hug-detachlog-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("backups")).unwrap();
        let mut prev = RunState::new(&root, "0.9.2");
        prev.run_id = "20261219-184706".to_string();
        prev.write(&root).unwrap();
        std::fs::write(log_path(&root), "old run log").unwrap();

        // Parent of the detached run: archive previous, then create this run's log.
        archive_previous_for_run(&root, false);
        std::fs::write(log_path(&root), "new run log").unwrap();

        // Child (HERMES_GUARD_LOG set): must NOT touch the live log or history.
        archive_previous_for_run(&root, true);
        assert_eq!(
            std::fs::read_to_string(log_path(&root)).unwrap(),
            "new run log",
            "the detached child moved the live log away"
        );
        let dir = root.join("backups/guard-history");
        assert_eq!(
            std::fs::read_to_string(dir.join("20261219-184706.log")).unwrap(),
            "old run log",
            "history must keep the previous run's log, not this run's"
        );
        assert!(std::fs::read_to_string(dir.join("20261219-184706.json"))
            .unwrap()
            .contains("20261219-184706"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn an_unfinished_run_with_a_foreign_pid_is_interrupted() {
        let root = std::env::temp_dir();
        let mut s = RunState::new(&root, "0.9.0");
        s.guard_pid = 0;
        assert!(s.interrupted());
        s.finish(1);
        assert!(!s.interrupted(), "a finished run is not interrupted");
    }

    #[test]
    fn tail_log_handles_missing_file() {
        assert!(tail_log("C:/definitely-not-here.log", 10).is_empty());
    }

    /// The viewers need the UPDATER's own stages (`plan` .. `restart`), newest
    /// receipt wins, and a junk file in the directory must not break the read.
    #[test]
    fn newest_updater_progress_picks_the_newest_receipt_and_skips_junk() {
        let root = std::env::temp_dir().join(format!("hug-upd-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("logs").join("update_receipts");
        std::fs::create_dir_all(&dir).unwrap();

        std::fs::write(
            dir.join("update_old.json"),
            r#"{"started_at":"2026-12-12T10:00:00+00:00","outcome":"success","pid":1,
                "stages":[{"name":"plan","outcome":"success","at":"2026-12-12T10:00:01+00:00"}]}"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("update_new.json"),
            r#"{"started_at":"2026-12-12T12:00:00+00:00","outcome":"running","pid":26144,
                "finished_at":null,
                "stages":[{"name":"plan","outcome":"success","at":"2026-12-12T12:00:01+00:00"},
                          {"name":"apply","outcome":"success","at":"2026-12-12T12:05:00+00:00"},
                          {"name":"deps","outcome":"success","at":"2026-12-12T12:11:00+00:00"}]}"#,
        )
        .unwrap();
        std::fs::write(dir.join("update_broken.json"), "{not json").unwrap();
        std::fs::write(dir.join("unrelated.json"), r#"{"started_at":"2099"}"#).unwrap();

        let p = newest_updater_progress(&root).expect("a receipt must be found");
        assert_eq!(p.file, "update_new.json");
        assert_eq!(p.outcome, "running");
        assert_eq!(p.pid, Some(26144));
        assert_eq!(p.stages.len(), 3);
        assert_eq!(p.stages[2].name, "deps");
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn newest_updater_progress_is_none_without_receipts() {
        let root = std::env::temp_dir().join(format!("hug-upd-none-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        assert!(newest_updater_progress(&root).is_none());
        let _ = std::fs::remove_dir_all(&root);
    }

    fn failed_verify_run(root: &Path) -> RunState {
        let mut s = RunState::new(root, "0.8.4");
        for name in STAGES {
            s.stage(name, StageState::Active);
            if name == "verify" {
                s.stage(name, StageState::Failed);
            } else {
                s.stage(name, StageState::Done);
            }
        }
        s.blocker("verify: 1 verification check(s) failed");
        s.finish(1);
        s.write(root).unwrap();
        s
    }

    #[test]
    fn standalone_verify_pass_clears_a_verify_only_failure() {
        let root = std::env::temp_dir().join(format!("hug-reverify-pass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        failed_verify_run(&root);
        let orig_finished = RunState::read(&root)
            .unwrap()
            .stages
            .into_iter()
            .find(|s| s.name == "verify")
            .unwrap()
            .finished_at;

        assert!(record_standalone_verify(&root, true, &[]));
        let back = RunState::read(&root).unwrap();
        let v = back.stages.iter().find(|s| s.name == "verify").unwrap();
        assert_eq!(v.state, StageState::Done);
        assert_eq!(
            v.finished_at, orig_finished,
            "the original verify window is kept"
        );
        assert_eq!(back.exit_code, Some(0));
        assert!(back.blockers.is_empty());
        let rv = back.reverify.expect("reverify must be recorded");
        assert!(rv.passed && rv.failures.is_empty());
        let first = back.first_verdict.expect("the original verdict is kept");
        assert_eq!(first.exit_code, 1);
        assert_eq!(
            first.blockers,
            vec!["verify: 1 verification check(s) failed"]
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn standalone_verify_pass_does_not_hide_another_blocker() {
        let root = std::env::temp_dir().join(format!("hug-reverify-other-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let mut s = failed_verify_run(&root);
        s.blocker("venv held by pid 123");
        s.write(&root).unwrap();

        assert!(record_standalone_verify(&root, true, &[]));
        let back = RunState::read(&root).unwrap();
        assert_eq!(
            back.exit_code,
            Some(1),
            "an unrelated blocker keeps the failure"
        );
        assert_eq!(back.blockers, vec!["venv held by pid 123"]);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn standalone_verify_failure_sets_verify_failed_and_the_blocker() {
        let root = std::env::temp_dir().join(format!("hug-reverify-fail-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        failed_verify_run(&root);

        assert!(record_standalone_verify(
            &root,
            false,
            &["provider drift".to_string(), "receipt".to_string()]
        ));
        let back = RunState::read(&root).unwrap();
        assert_eq!(
            back.stages
                .iter()
                .find(|s| s.name == "verify")
                .unwrap()
                .state,
            StageState::Failed
        );
        assert_eq!(back.exit_code, Some(1));
        assert_eq!(
            back.blockers,
            vec!["verify: 2 verification check(s) failed: provider drift; receipt"]
        );
        let rv = back.reverify.unwrap();
        assert!(!rv.passed);
        assert_eq!(rv.failures.len(), 2);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn standalone_verify_never_rewrites_a_live_or_missing_run() {
        let root = std::env::temp_dir().join(format!("hug-reverify-live-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        assert!(!record_standalone_verify(&root, true, &[]));

        let mut s = RunState::new(&root, "0.8.4");
        s.stage("preflight", StageState::Active);
        s.write(&root).unwrap();
        assert!(!record_standalone_verify(&root, true, &[]));
        let back = RunState::read(&root).unwrap();
        assert!(back.reverify.is_none());
        assert_eq!(back.exit_code, None);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn old_state_without_reverify_still_reads() {
        let root = std::env::temp_dir().join(format!("hug-compat-rv-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(&root).unwrap();
        let s = RunState::new(&root, "0.8.4");
        s.write(&root).unwrap();
        let mut v: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(state_path(&root)).unwrap()).unwrap();
        v.as_object_mut().unwrap().remove("reverify");
        std::fs::write(state_path(&root), serde_json::to_string(&v).unwrap()).unwrap();

        let back = RunState::read(&root).unwrap();
        assert!(back.reverify.is_none());
        let _ = std::fs::remove_dir_all(&root);
    }
}
