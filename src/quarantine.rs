//! `quarantine` - move stale update markers out of the way.
//!
//! WHY
//!   An interrupted update leaves `.hermes-update-in-progress` /
//!   `.hermes-update-*.lock` behind, and Hermes then treats the install as
//!   "an update is in flight" - every command blocks on the reconcile, and the
//!   next update refuses. This happened three times in 2026-10 alone.
//!
//!   The markers are state, not data: nothing is lost by moving them into
//!   `backups/update-state-quarantine/<stamp>/`. The marker CONTENTS are kept
//!   (pid, timestamps) so an interrupted run can still be attributed.
//!
//!   NOT markers: Hermes keeps an EMPTY `<marker>.lock` beside every marker as
//!   the kernel-mutex sidecar for read/modify/write, and its own contract says
//!   that file is "Never deleted (deleting it would split the lock across two
//!   inodes)" (`hermes_cli/update_lock.py:marker_mutex_path`). Any process that
//!   judges the marker recreates it, so an empty one is normal state, not
//!   evidence of an interrupted run. Moving it was a false positive that told
//!   the operator to clear a file the producer requires.
//!
//! SAFETY
//!   - Read-only by default: it PRINTS what it would move. `--apply` moves.
//!   - It refuses to touch a marker whose owner pid is still ALIVE: that is a
//!     real update in flight, and moving its marker would break it.
//!   - Nothing is ever deleted; everything is moved.

use anyhow::Result;
use std::path::Path;

use crate::env;

const MARKER_PREFIX: &str = ".hermes-update";

/// An empty `.lock` sibling of a `.hermes-update*` marker is Hermes' mutex
/// sidecar, not run state. Kept OUT of the marker set so neither `preflight`,
/// `verify` nor `quarantine` ever reports or moves it. A NON-empty one is still
/// a marker: an older Hermes wrote the pid into that name.
pub(crate) fn is_empty_lock_sidecar(name: &str, len: u64) -> bool {
    len == 0 && name.starts_with(MARKER_PREFIX) && name.ends_with(".lock")
}

/// Every update-state marker in the home, whatever its exact name.
/// A fixed list misses variants (`.*.claim`, `.retired`, ...) that different
/// Hermes versions leave behind, and every one of them can block a later update.
fn markers(home: &Path) -> Vec<(String, std::path::PathBuf)> {
    let mut out = Vec::new();
    let Ok(rd) = std::fs::read_dir(home) else {
        return out;
    };
    for e in rd.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with(MARKER_PREFIX) {
            continue;
        }
        let len = e.metadata().map(|m| m.len()).unwrap_or(0);
        if is_empty_lock_sidecar(&name, len) {
            continue;
        }
        out.push((name, e.path()));
    }
    out.sort();
    out
}

/// The pid recorded in a marker file, if any.
fn marker_pid(path: &Path) -> Option<u32> {
    let text = std::fs::read_to_string(path).ok()?;
    text.lines()
        .next()
        .and_then(|l| l.trim().parse::<u32>().ok())
}

/// Unfinished update receipts and what their recorded pid is doing.
///
/// A receipt with a dead pid is history: Hermes only retries work from a receipt
/// whose run is genuinely unfinished, but the file itself is re-read by every
/// preflight forever, which is why three of them from a week ago still appear on
/// every run.
fn unfinished_receipts(home: &Path) -> Vec<(std::path::PathBuf, u32, env::ProcState)> {
    let dir = home.join("logs").join("update_receipts");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        return Vec::new();
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.is_file()
                && p.extension()
                    .map(|x| x.eq_ignore_ascii_case("json"))
                    .unwrap_or(false)
        })
        .collect();
    files.sort();
    let mut out = Vec::new();
    for f in files {
        let Ok(txt) = std::fs::read_to_string(&f) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<serde_json::Value>(&txt) else {
            continue;
        };
        let outcome = v.get("outcome").and_then(|x| x.as_str()).unwrap_or("");
        let unfinished = v.get("finished_at").map(|x| x.is_null()).unwrap_or(false);
        if outcome != "running" && !unfinished {
            continue;
        }
        let pid = v.get("pid").and_then(|x| x.as_u64()).unwrap_or(0) as u32;
        let state = if pid == 0 {
            env::ProcState::Absent
        } else {
            env::pid_is(pid, "hermes")
        };
        out.push((f, pid, state));
    }
    out
}

/// Move dead-pid receipts aside. A receipt whose pid cannot be proven dead is
/// never touched: that is either a live update or an unanswerable probe.
fn quarantine_receipts(home: &Path, apply: bool) -> Result<usize> {
    let all = unfinished_receipts(home);
    if all.is_empty() {
        println!("  no unfinished update receipts");
        return Ok(0);
    }
    let held: Vec<_> = all
        .iter()
        .filter(|(_, _, s)| !matches!(s, env::ProcState::Absent))
        .collect();
    if !held.is_empty() {
        for (p, pid, s) in &held {
            println!(
                "  ! receipt {} (pid {}) is {} - could be a live update; not touching it",
                p.file_name().unwrap_or_default().to_string_lossy(),
                pid,
                match s {
                    env::ProcState::Running => "LIVE".to_string(),
                    env::ProcState::Unknown(why) => format!("UNVERIFIABLE ({why})"),
                    env::ProcState::Absent => "absent".to_string(),
                }
            );
        }
        println!(
            "\nREFUSING to quarantine receipts: {} of them are not provably dead.",
            held.len()
        );
        return Ok(0);
    }
    for (p, pid, _) in &all {
        println!(
            "  - receipt {} (pid {}) - {}",
            p.file_name().unwrap_or_default().to_string_lossy(),
            pid,
            if apply { "will move" } else { "would move" }
        );
    }
    if !apply {
        println!("  (dry run: receipts are listed, nothing moved)");
        return Ok(0);
    }
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let dest = home
        .join("backups")
        .join("update-state-quarantine")
        .join(&stamp)
        .join("receipts");
    std::fs::create_dir_all(&dest)?;
    let mut moved = 0usize;
    for (p, _, _) in &all {
        let name = p.file_name().unwrap_or_default();
        std::fs::rename(p, dest.join(name))?;
        moved += 1;
    }
    println!("  quarantined {} receipt(s) into {}", moved, dest.display());
    Ok(moved)
}

/// Every `.hermes-update*` marker in the home, with the pid it records (if any)
/// and what that pid is doing.
///
/// Shared by `quarantine` and `verify` so both read the same set with the same
/// rule: `Unknown` (the probe could not answer) counts as HELD.
pub fn markers_with_owner(home: &Path) -> Vec<(String, Option<u32>, env::ProcState)> {
    markers(home)
        .into_iter()
        .map(|(name, p)| {
            let pid = marker_pid(&p);
            let state = match pid {
                Some(v) => env::pid_is(v, "hermes"),
                None => env::ProcState::Absent,
            };
            (name, pid, state)
        })
        .collect()
}

/// Split markers into `(held by a live or unverifiable run, left behind by a run
/// whose pid is gone)`. Pure, so both directions are testable without a home.
pub fn classify_markers(
    entries: &[(String, Option<u32>, env::ProcState)],
) -> (Vec<String>, Vec<String>) {
    let mut live = Vec::new();
    let mut stale = Vec::new();
    for (name, _, state) in entries {
        if matches!(state, env::ProcState::Absent) {
            stale.push(name.clone());
        } else {
            live.push(name.clone());
        }
    }
    (live, stale)
}

pub fn run(home: &Path, apply: bool, receipts: bool) -> Result<()> {
    println!("== UPDATE-STATE QUARANTINE ==");
    if receipts {
        let n = quarantine_receipts(home, apply)?;
        if n > 0 {
            println!("  receipts handled: {n}");
        }
        println!();
    }

    // Read every marker and ask what its owner is doing. `Unknown` (the probe
    // could not answer) is treated like `Running`, because moving a marker
    // because we could not tell whether it was live is exactly the mistake that
    // breaks a real update.
    let mut entries: Vec<(String, std::path::PathBuf, Option<u32>, env::ProcState)> = Vec::new();
    for (name, p) in markers(home) {
        let pid = marker_pid(&p);
        let state = match pid {
            Some(v) => env::pid_is(v, "hermes"),
            None => env::ProcState::Absent,
        };
        entries.push((name, p, pid, state));
    }
    if entries.is_empty() {
        println!("  no stale update markers to move");
        return Ok(());
    }

    // Markers are a SET, not independent files: an empty `.lock` belongs to
    // whatever run wrote the pid into the sibling `.hermes-update-in-progress`.
    // Moving the empty lock while that run is alive would break a real update,
    // so any live (or unverifiable) owner holds the entire set.
    let held: Vec<&(String, std::path::PathBuf, Option<u32>, env::ProcState)> = entries
        .iter()
        .filter(|(_, _, _, s)| !matches!(s, env::ProcState::Absent))
        .collect();

    let fmt_pid = |p: Option<u32>| p.map(|v| v.to_string()).unwrap_or_else(|| "?".into());
    let reason = |s: &env::ProcState| match s {
        env::ProcState::Running => "LIVE".to_string(),
        env::ProcState::Unknown(why) => format!("UNVERIFIABLE ({why})"),
        env::ProcState::Absent => "absent".into(),
    };

    if !held.is_empty() {
        for (name, _, pid, state) in &held {
            println!(
                "  ! {} owner {} (pid {}) - an update really is in flight; not touching it",
                name,
                reason(state),
                fmt_pid(*pid)
            );
        }
        println!(
            "\nREFUSING to quarantine: {} marker(s) in this home are held. Nothing moved.",
            held.len()
        );
        return Ok(());
    }

    for (name, _, pid, _) in &entries {
        println!(
            "  - {} (owner pid {}) - {}",
            name,
            fmt_pid(*pid),
            if apply { "will move" } else { "would move" }
        );
    }

    if !apply {
        println!("\nDRY RUN - nothing moved. Re-run with --apply to quarantine them.");
        return Ok(());
    }

    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S").to_string();
    let dest = home
        .join("backups")
        .join("update-state-quarantine")
        .join(&stamp);
    std::fs::create_dir_all(&dest)?;
    let mut moved = 0usize;
    for (name, path, _, _) in &entries {
        let target = dest.join(name);
        std::fs::rename(path, &target)?;
        println!("  moved {} -> {}", name, target.display());
        moved += 1;
    }
    println!("\nQuarantined {} marker(s) into {}", moved, dest.display());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Real markers start with a bare pid line followed by timestamps.
    #[test]
    fn marker_pid_reads_the_pid_line() {
        let d = std::env::temp_dir().join(format!("hug-q-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let f = d.join(".hermes-update-in-progress");
        std::fs::write(&f, "27224\n1791896026\nct:1791896014.929\n").unwrap();
        assert_eq!(marker_pid(&f), Some(27224));
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Markers split by owner: a live pid holds the set, a dead one is leftover.
    /// `Unknown` counts as held, because moving a marker we could not judge is how
    /// a real update gets broken.
    #[test]
    fn markers_split_into_live_and_leftover() {
        use crate::env::ProcState;
        let entries = vec![
            (
                ".hermes-update-in-progress.lock".to_string(),
                None,
                ProcState::Absent,
            ),
            (
                ".hermes-update-in-progress".to_string(),
                Some(1234),
                ProcState::Running,
            ),
            (
                ".hermes-update-other".to_string(),
                Some(2),
                ProcState::Unknown("probe could not run".into()),
            ),
        ];
        let (live, stale) = classify_markers(&entries);
        assert_eq!(stale, vec![".hermes-update-in-progress.lock".to_string()]);
        assert_eq!(live.len(), 2, "Running and Unknown are both HELD: {live:?}");
        let (live0, stale0) = classify_markers(&[]);
        assert!(live0.is_empty() && stale0.is_empty());
    }

    /// An empty lock has no owner, which is why the aggregate hold exists:
    /// the empty file itself can never be judged live on its own.
    #[test]
    fn marker_pid_is_none_for_empty_or_garbage() {
        let d = std::env::temp_dir().join(format!("hug-q2-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        let empty = d.join(".hermes-update-in-progress.lock");
        std::fs::write(&empty, "").unwrap();
        assert_eq!(marker_pid(&empty), None);
        let junk = d.join(".hermes-update-other");
        std::fs::write(&junk, "not-a-pid\n").unwrap();
        assert_eq!(marker_pid(&junk), None);
        assert_eq!(marker_pid(&d.join("nope")), None);
        let _ = std::fs::remove_dir_all(&d);
    }

    /// A receipt whose pid is alive may be a real update in flight, so the whole
    /// batch is refused - including the dead ones beside it.
    #[test]
    fn receipts_with_a_live_pid_are_never_moved() {
        let d = std::env::temp_dir().join(format!("hug-q4-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.join("logs").join("update_receipts");
        std::fs::create_dir_all(&dir).unwrap();
        let live = dir.join("live.json");
        std::fs::write(
            &live,
            format!(
                r#"{{"outcome":"running","finished_at":null,"pid":{}}}"#,
                std::process::id()
            ),
        )
        .unwrap();
        let dead = dir.join("dead.json");
        std::fs::write(
            &dead,
            r#"{"outcome":"interrupted","finished_at":null,"pid":0}"#,
        )
        .unwrap();

        assert_eq!(quarantine_receipts(&d, true).unwrap(), 0);
        assert!(live.exists(), "a live receipt must never be moved");
        assert!(dead.exists(), "and neither may its dead neighbour");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Dead receipts are moved, never deleted, and the receipt content survives.
    #[test]
    fn dead_receipts_are_moved_not_deleted() {
        let d = std::env::temp_dir().join(format!("hug-q5-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let dir = d.join("logs").join("update_receipts");
        std::fs::create_dir_all(&dir).unwrap();
        let dead = dir.join("dead.json");
        std::fs::write(
            &dead,
            r#"{"outcome":"interrupted","finished_at":null,"pid":0}"#,
        )
        .unwrap();

        assert_eq!(quarantine_receipts(&d, true).unwrap(), 1);
        assert!(!dead.exists(), "the source receipt should be gone");
        let dest = d.join("backups").join("update-state-quarantine");
        let found = std::fs::read_dir(&dest)
            .unwrap()
            .flatten()
            .map(|e| e.path().join("receipts").join("dead.json"))
            .any(|p| p.exists());
        assert!(found, "the receipt should exist under the quarantine dir");
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Only `.hermes-update*` entries in the home are markers; `.deleted` and
    /// unrelated files must never be touched. An EMPTY `.lock` is the producer's
    /// mutex sidecar, not a marker; a non-empty one is still a marker.
    #[test]
    fn markers_are_prefix_scoped_and_skip_the_mutex_sidecar() {
        let d = std::env::temp_dir().join(format!("hug-q3-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(".hermes-update-in-progress.lock"), "").unwrap();
        std::fs::write(d.join(".hermes-update-paused-gateways.lock"), "").unwrap();
        std::fs::write(d.join(".hermes-update-in-progress"), "27224\n1791896026\n").unwrap();
        std::fs::write(d.join(".hermes-update-legacy.lock"), "27224\n").unwrap();
        std::fs::write(d.join(".deleted"), "client").unwrap();
        std::fs::write(d.join("config.yaml"), "x: 1\n").unwrap();
        let names: Vec<String> = markers(&d).into_iter().map(|(n, _)| n).collect();
        assert_eq!(
            names,
            vec![
                ".hermes-update-in-progress".to_string(),
                ".hermes-update-legacy.lock".to_string()
            ],
            "empty sidecars must be skipped, real markers kept: {names:?}"
        );
        let _ = std::fs::remove_dir_all(&d);
    }
}
