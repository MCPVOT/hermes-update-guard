use anyhow::{bail, Context, Result};
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::env;

/// How old a recorded pre-update health baseline may be before it stops being an
/// attribution. `verify` runs minutes after its own run finishes; a baseline read
/// out of a state file that is hours old describes a different day's fleet, and
/// comparing against it reported "got WORSE during the update" for drift the
/// update never caused (measured: a verify 45h after the run).
const BASELINE_MAX_AGE_S: i64 = 6 * 3600;

/// Post-update verification: HEAD advanced, version sane, every live db integrity ok,
/// provider surface matches the pre-update export, gateway state present, and every
/// locally pinned file still applied.
///
/// FAIL-CLOSED CONTRACT: any check that cannot be *performed* is a failure, not a
/// pass. An earlier version printed `VERIFY: PASS` and exited 0 on an empty home
/// (no hermes-agent, unreadable HEAD, no venv) and even counted git's stderr as
/// "1 local modification re-applied". A verifier that cannot fail is worse than no
/// verifier, because it certifies a broken install.
/// Print how long a section took, but only when `HUG_TIMING` is set. Verify is
/// dominated by the DB integrity passes and it is easy to guess wrong about
/// where the minutes go; this makes the answer measurable instead.
fn mark(what: &str, since: &mut std::time::Instant) {
    if std::env::var_os("HUG_TIMING").is_some() {
        println!("  [timing] {what}: {:.1}s", since.elapsed().as_secs_f64());
    }
    *since = std::time::Instant::now();
}

/// Record a section's verdict: failed when it pushed anything since `before`.
fn close_section(
    name: &str,
    before: usize,
    failures: &[String],
    sections: &mut Vec<(String, bool)>,
) {
    sections.push((name.to_string(), failures.len() > before));
}

/// The next command for a failure, so the verdict answers "what do I do now"
/// instead of leaving the operator to re-read 80 lines of detail.
fn hint_for(failure: &str) -> &'static str {
    let f = failure.to_lowercase();
    if f.starts_with("build owed") {
        "let the host cool, then `hermes-update-guard update` (it finishes owed builds even when the version is current)"
    } else if f.contains("restore point") {
        "the backup itself is suspect - do NOT rely on it: `hermes-update-guard backup`, and restore from an older run if needed"
    } else if f.contains("provider drift") || f.contains("no provider baseline") {
        "if intentional: `hermes-update-guard export` then `hermes-update-guard bless`; otherwise revert the profile config"
    } else if f.contains("pinned patch") || f.contains("stashed patch") || f.contains("pinned file")
    {
        "re-apply your local patch: `git -C <hermes-src> stash list`, then `git stash show -p <ref>` (or re-apply from backups/patches)"
    } else if f.contains("git status") || f.contains("git stash list") {
        "the checkout cannot be read: `git -C <hermes-src> status`"
    } else if f.contains("integrity") || f.contains(" db: ") || f.contains("state.db") {
        "a state.db failed integrity - do not start agents on it; restore it from the pre-update backup"
    } else if f.contains("context health") {
        "`hermes-update-guard health` for the per-profile detail"
    } else if f.contains("gateway") {
        "`hermes gateway restart`, then `hermes-update-guard verify`"
    } else if f.contains("receipt") || f.contains("outcome=") || f.contains("user_action") {
        "read the newest receipt in logs/update_receipts - a dead pid means the updater never finished"
    } else if f.contains("guarded run") {
        "finish the owed work: `hermes-update-guard update --detached --close-desktop`"
    } else if f.contains("head unreadable") {
        "the checkout HEAD cannot be read: `git -C <hermes-src> status`"
    } else if f.contains("hermes cli") || f.contains("version") {
        "confirm the install: `hermes --version`"
    } else if f.contains("log-signature") {
        "re-run `hermes-update-guard verify`"
    } else {
        "re-run `hermes-update-guard verify` after fixing the above"
    }
}

/// The at-a-glance verdict: which sections failed, every failure numbered, and
/// the next command for each. The detail above stays; this is what to read first.
fn print_verdict_footer(sections: &[(String, bool)], failures: &[String]) {
    println!("\n== VERDICT ==");
    if !sections.is_empty() {
        let roll: Vec<String> = sections
            .iter()
            .map(|(n, failed)| format!("{n} {}", if *failed { "FAIL" } else { "ok" }))
            .collect();
        println!("  sections: {}", roll.join(" · "));
    }
    if failures.is_empty() {
        println!("  PASS - every section is clean; nothing to do");
        return;
    }
    println!("  FAIL - {} check(s) need attention:", failures.len());
    for (i, f) in failures.iter().enumerate() {
        println!("    {}. {}", i + 1, f);
        println!("       next: {}", hint_for(f));
    }
}

pub fn run(home: &Path, cfg: &Config) -> Result<()> {
    println!("== POST-UPDATE VERIFY ==");

    let mut t = std::time::Instant::now();
    let mut failures: Vec<String> = Vec::new();
    // Section roll-up for the verdict footer: (name, failed?). `fail_before` is the
    // failure count when the section STARTED, so a section is failed when it
    // pushed anything. Named `fail_before` because the context-health section
    // already binds a `before` of its own.
    let mut sections: Vec<(String, bool)> = Vec::new();
    let mut fail_before = 0usize;
    let repo = home.join("hermes-agent");

    // ---- 1. HEAD ------------------------------------------------------------
    println!("  HEAD:");
    match env::run_checked(
        Path::new("git"),
        &["rev-parse", "--short", "HEAD"],
        Some(&repo),
    ) {
        Ok((stdout, _)) => println!("  ok   HEAD {}", stdout.trim()),
        Err(e) => {
            println!("  FAIL HEAD unreadable: {}", e);
            failures.push(format!("HEAD unreadable: {}", e));
        }
    }

    // ---- 2. version ---------------------------------------------------------
    println!("  version:");
    match env::resolve_hermes(home) {
        None => {
            println!("  FAIL no hermes CLI found (venv, PATH, ~/.local/bin, /usr/local/bin)");
            failures.push("hermes CLI not found".into());
        }
        Some(hermes) => match env::run_checked(&hermes, &["--version"], None) {
            Ok((stdout, _)) => {
                let v = stdout.lines().next().unwrap_or("?").trim().to_string();
                if v.is_empty() {
                    println!("  FAIL --version printed nothing");
                    failures.push("version empty".into());
                } else {
                    println!("  ok   {}", v);
                }
            }
            Err(e) => {
                println!("  FAIL version check could not run: {}", e);
                failures.push(format!("version: {}", e));
            }
        },
    }

    mark("head+version", &mut t);
    close_section("head+version", fail_before, &failures, &mut sections);
    fail_before = failures.len();
    // ---- 3. database integrity ---------------------------------------------
    println!("  databases:");
    let names: Vec<String> = env::profiles(home)
        .into_iter()
        .filter(|p| env::state_db(home, p).exists())
        .collect();
    // Six serial `integrity_check` passes over ~4.7 GB cost about 75 s of the
    // 3m41s verify, and the checks are independent reads. Run them together;
    // print in profile order so the output stays diffable.
    let results: Vec<(String, Result<(String, i64)>)> = std::thread::scope(|scope| {
        let handles: Vec<_> = names
            .iter()
            .map(|p| {
                let db = env::state_db(home, p);
                let label = p.clone();
                scope.spawn(move || (label, integrity(&db)))
            })
            .collect();
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| ("?".into(), Err(anyhow::anyhow!("panic"))))
            })
            .collect()
    });
    let mut checked = 0usize;
    for (p, res) in results {
        checked += 1;
        match res {
            Ok((ok, msgs)) => {
                if ok != "ok" {
                    println!("  FAIL {} integrity={}", p, ok);
                    failures.push(format!("{} integrity={}", p, ok));
                } else {
                    println!("  ok   {} integrity=ok messages={}", p, msgs);
                }
            }
            Err(e) => {
                println!("  FAIL {} {}", p, e);
                failures.push(format!("{} db: {}", p, e));
            }
        }
    }
    if checked == 0 {
        println!("  FAIL no profile database found - nothing was verified");
        failures.push("no state.db found in any profile".into());
    }

    mark("databases", &mut t);
    close_section("databases", fail_before, &failures, &mut sections);
    fail_before = failures.len();
    // ---- 3b. the restore point's own manifest -------------------------------
    // A backup can be INTENTIONALLY partial (--no-secrets, --content). Silence
    // about that is the same failure mode as an unreadable section: an operator
    // reads "VERIFY: PASS" and believes the restore point is whole.
    println!("  builds:");
    crate::builds::check(home, &mut failures);
    mark("builds", &mut t);
    close_section("builds", fail_before, &failures, &mut sections);
    fail_before = failures.len();
    println!("  restore point:");
    match crate::backup::newest_run(&cfg.bulk_root) {
        None => println!(
            "  ! no pre-update backup on {} - nothing to restore from there",
            cfg.bulk_root.display()
        ),
        Some(run) => match crate::backup::read_manifest(&run) {
            Some(m) => {
                if m.secrets_included {
                    println!(
                        "  restore point is COMPLETE per its manifest (secrets included): {} files, {:.1} MB",
                        m.files,
                        m.bytes as f64 / 1_048_576.0
                    );
                } else {
                    println!(
                        "  restore point is PARTIAL: .env and auth.json were excluded (--no-secrets)"
                    );
                    println!(
                        "      {} files, {:.1} MB, {} skipped entr(ies)",
                        m.files,
                        m.bytes as f64 / 1_048_576.0,
                        m.skipped.len()
                    );
                }
                // The manifest is a CLAIM about the restore point. Read the point
                // itself: a truncated snapshot or a silently skipped secret is
                // discovered at restore time otherwise, which is the worst possible
                // moment to find out.
                let backup_created = chrono::DateTime::parse_from_rfc3339(&m.created)
                    .ok()
                    .map(|d| d.with_timezone(&chrono::Utc).into());
                check_restore_point(
                    home,
                    &run,
                    &m.profiles,
                    &m.skipped,
                    m.secrets_included,
                    backup_created,
                    &mut failures,
                );
            }
            None if run.join("manifest.json").exists() => println!(
                "  ! manifest.json is unreadable - cannot say whether this restore point is complete"
            ),
            None => println!("  no manifest (pre-0.4.0 run)"),
        },
    }

    close_section("restore point", fail_before, &failures, &mut sections);
    fail_before = failures.len();
    // ---- 4. local patch restoration ----------------------------------------
    println!("  local patch (stash/restore):");
    check_patch_restored(&repo, &mut failures, &cfg.bulk_root);

    // ---- 5. provider surface vs the APPROVED baseline -----------------------
    println!("  provider surface vs approved baseline:");
    check_drift(home, &mut failures);

    mark("patch+drift", &mut t);
    close_section("patch+drift", fail_before, &failures, &mut sections);
    fail_before = failures.len();
    // ---- 6. context health --------------------------------------------------
    // A guarded update must not report "VERIFY: PASS" over a transcript that
    // is duplicated: duplicate live rows double the prompt, so the next
    // session dies on "context length exceeded" hours later.
    //
    // Attribution: if the run captured a health baseline BEFORE the update, a
    // condition that is unchanged is PRE-EXISTING (a warning, not a failure);
    // only a regression the update introduced fails the verdict.
    println!("  context health:");
    // A baseline only attributes if it came from a recent run. Reading
    // `health_before` out of whatever state file is on disk made a verify hours
    // later blame the update for drift the update never caused.
    let before = crate::state::RunState::read(home).ok().and_then(|st| {
        let stamp = st.finished_at.clone().unwrap_or_else(|| st.started_at.clone());
        let age_s = crate::state::elapsed_since(&stamp);
        if age_s > BASELINE_MAX_AGE_S {
            println!(
                "    ! pre-update baseline is {}h old (run {}) - too old to attribute anything to this update; run a guarded update to re-take it",
                age_s / 3600,
                st.run_id
            );
            None
        } else {
            st.health_before
        }
    });
    let now = crate::context_health::summarize(home);
    println!(
        "    now: dup_uids={} max_bloat={:.1}x stuck={} at_risk={}",
        now.dup_uids, now.max_bloat, now.stuck, now.at_risk
    );
    match &before {
        Some(b) => {
            println!(
                "    before update: dup_uids={} max_bloat={:.1}x stuck={} at_risk={}",
                b.dup_uids, b.max_bloat, b.stuck, b.at_risk
            );
            if now.is_worse_than(b) {
                println!("  FAIL context health got WORSE during the update");
                failures.push("context health regressed during the update".to_string());
            } else if now.same_as(b) && !now.healthy() {
                // Equal numbers only mean "PRE-EXISTING condition" when the condition is
                // a problem. On a clean fleet the same reading is a clean fleet, and a
                // `!` warning on every healthy verify trains the reader to ignore it.
                println!("  ! context health unchanged - PRE-EXISTING condition, not caused by this update");
            } else {
                println!(
                    "  ok   context health improved (or unchanged) since the pre-update baseline"
                );
            }
        }
        None => {
            if crate::context_health::report(home)? {
                println!("  FAIL context health problems (see table above) - no pre-update baseline to attribute them to");
                failures.push(
                    "context health: duplicate live rows / archive bloat / stuck sessions"
                        .to_string(),
                );
            } else {
                println!("  ok   context health clean");
            }
        }
    }

    mark("context health", &mut t);
    close_section("context health", fail_before, &failures, &mut sections);
    fail_before = failures.len();
    // ---- 7. gateway state ---------------------------------------------------
    let gw = home.join("gateway_state.json");
    if gw.exists() {
        match std::fs::read_to_string(&gw)
            .context("gateway_state.json unreadable")
            .and_then(|s| serde_json::from_str::<serde_json::Value>(&s).context("bad json"))
        {
            Ok(_js) => {
                let g = gateway_status(home).unwrap_or_default();
                let pid = g.pid;
                let st = g.state.as_str();
                let sha = g.code_sha.as_str();
                println!("  gateway : pid={} state={}", pid, st);
                // The state file can outlive the process it describes - a stale
                // "running" gateway is indistinguishable from a healthy one
                // unless the pid is checked. (It lied repeatedly in 2026-10.)
                if pid > 0 && st == "running" {
                    match env::pid_running(pid) {
                        env::ProcState::Running => {
                            // A Restart=always user unit can hide a crash-restart loop:
                            // between restarts the pid is fresh and alive, so the pid
                            // check alone looks healthy. Report the restart count as a
                            // note only - never a failure and never changes the verdict.
                            if let Some(n) = gateway_systemd_restarts() {
                                if n > 0 {
                                    println!(
                                        "  ! systemd user unit hermes-gateway.service has restarted {} time(s) since the unit was last started — the pid check alone cannot rule out a crash-restart loop; check: journalctl --user -u hermes-gateway.service",
                                        n
                                    );
                                }
                            }
                        }
                        env::ProcState::Absent => {
                            println!("  FAIL gateway_state.json claims pid {} is running, but that process is gone", pid);
                            failures.push(format!(
                                "gateway pid {} is dead but recorded as running",
                                pid
                            ));
                        }
                        env::ProcState::Unknown(why) => {
                            // Fail closed: a gateway whose liveness cannot be
                            // established is not a verified gateway. This used to
                            // be a note, which let an unprovable state pass.
                            println!(
                                "  FAIL cannot determine whether gateway pid {} is alive ({}): unverifiable",
                                pid, why
                            );
                            failures.push(format!("gateway pid {} liveness unverifiable", pid));
                        }
                    }
                } else if state_file_is_stale(st, pid, &env::pid_running(pid)) {
                    // MEASURED 2026-11-06 (0.3.9, the v0.22.7 -> v0.23.0 update): the state file said
                    // state=stopped for pid 38876 while that very pid was alive and serving. The old line
                    // then printed "nothing is serving - not a failure if you stopped it deliberately",
                    // which is a reassurance built on a stale file and reads as "your gateway is down" to
                    // anyone who believes it. A state file is a CLAIM; the pid is the measurement.
                    println!(
                        "  ! gateway_state.json says state={} (pid={}), but that pid is ALIVE - the state file is stale, the gateway is up",
                        st, pid
                    );
                } else {
                    println!(
                        "  ! gateway is recorded as state={} (pid={}); nothing is serving - not a failure if you stopped it deliberately",
                        st, pid
                    );
                }
                // A gateway serving a DIFFERENT commit than the install is running
                // pre-update code. The old PowerShell wrapper checked this; the Rust
                // port lost it, and a stale-code gateway looks perfectly healthy.
                if sha.is_empty() {
                    // A live gateway that does not say which commit it serves is
                    // indistinguishable from one running pre-update code.
                    if pid > 0 {
                        println!("  FAIL gateway is running but records no code_sha - cannot prove which code it serves");
                        failures.push("gateway records no code_sha".to_string());
                    }
                } else {
                    if let Some(head) = head_sha(home) {
                        if !sha.starts_with(&head) {
                            println!(
                                "  FAIL gateway runs code {} but the install is on {} - it is serving PRE-UPDATE code",
                                sha.chars().take(10).collect::<String>(),
                                head
                            );
                            failures.push(format!(
                                "gateway runs sha {} but install is on {}",
                                sha.chars().take(10).collect::<String>(),
                                head
                            ));
                        } else {
                            println!("  gateway code_sha matches HEAD ({})", head);
                        }
                    }
                }

                // A MULTIPLEXED gateway parks a profile it could not bring up (its
                // session store was unusable) and answers `profile_parked` for it.
                // The code_sha check above is one process, so it says nothing about
                // whether every profile is actually being served.
                if !g.parked.is_empty() {
                    for (name, why) in &g.parked {
                        println!(
                            "  ! profile '{}' is PARKED by the gateway: {}",
                            name,
                            one_line(why)
                        );
                    }
                    println!(
                        "  ! a parked profile is served by nobody until a rescan; the gateway recorded the reason, so check that store before blaming the update"
                    );
                } else if !g.served.is_empty() {
                    println!(
                        "  gateway serves {} profile(s): {}",
                        g.served.len(),
                        g.served.join(", ")
                    );
                }
            }
            Err(e) => {
                println!("  FAIL gateway_state.json: {}", e);
                failures.push(format!("gateway state: {}", e));
            }
        }
    }

    // ---- 7b. update markers left behind -------------------------------------
    // The updater writes `.hermes-update*` markers and normally clears them. Two
    // survived the v0.23.0 run on this seat and sat in the home for hours, so a
    // finished verify should SAY it rather than leave the next operator to trip
    // over them. Never a failure: a marker held by a live pid means an update is
    // genuinely in flight, which is not this run's business.
    println!("  update markers:");
    let marker_entries = crate::quarantine::markers_with_owner(home);
    let (live, stale) = crate::quarantine::classify_markers(&marker_entries);
    if marker_entries.is_empty() {
        println!("  ok   no .hermes-update* markers left in the home");
    } else {
        for name in &stale {
            println!(
                "  ! {} was left behind by a run whose pid is gone - clear it with `hermes-update-guard quarantine --apply`",
                name
            );
        }
        for name in &live {
            println!(
                "  ! {} is held by a LIVE run - an update may be in flight; not a failure",
                name
            );
        }
    }

    // ---- 8. the updater's own receipt ---------------------------------------
    // verify proves HEAD/DBs/drift, but not whether the UPDATER reported success.
    // The receipts are the operator's audit trail, and the verdict now depends on
    // them: on 2026-11-04 the updater wrote outcome=partial with a `user_action`
    // saying two local patches were stashed and never restored, and the very next
    // guarded run printed VERIFY: PASS while that patch was missing from the tree.
    // A receipt is evidence. Reading it without acting on it is how a stranded
    // patch looked like a clean update.
    let receipts = home.join("logs").join("update_receipts");
    // Newest clean `outcome=success` receipt (name, finished_at) with no user_action.
    // Used in 8b so a direct `hermes update --yes` resume that finished cleanly
    // after a killed guarded run supersedes the stale interrupted guard-run.json.
    let mut newest_clean_success: Option<(String, String)> = None;
    if receipts.is_dir() {
        // (file, outcome, pid, started, finished, user_action)
        let mut newest: Option<(String, String, String, String, String, Option<String>)> = None;
        if let Ok(rd) = std::fs::read_dir(&receipts) {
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
                let finished = v
                    .get("finished_at")
                    .and_then(|x| x.as_str())
                    .unwrap_or("")
                    .to_string();
                let outcome = v
                    .get("outcome")
                    .and_then(|x| x.as_str())
                    .unwrap_or("?")
                    .to_string();
                let pid = v
                    .get("pid")
                    .and_then(|x| x.as_u64())
                    .map(|p| p.to_string())
                    .unwrap_or_else(|| "?".into());
                let user_action = v
                    .get("user_action")
                    .and_then(|x| x.get("reason").or(Some(x)))
                    .and_then(|x| x.as_str())
                    .map(|s| s.trim().to_string())
                    .filter(|s| !s.is_empty());
                let better = match &newest {
                    None => true,
                    Some((_, _, _, s, _, _)) => started > *s,
                };
                if better {
                    newest = Some((name, outcome, pid, started, finished, user_action));
                }
            }
        }
        match newest {
            Some((name, outcome, pid, started, finished, user_action)) => {
                println!(
                    "  receipt  : {} outcome={} pid={} started={}",
                    name, outcome, pid, started
                );
                let alive = pid
                    .parse::<u32>()
                    .map(|p| env::pid_is(p, "hermes"))
                    .unwrap_or(env::ProcState::Unknown("pid unreadable".into()));
                let in_flight = matches!(alive, env::ProcState::Running);
                if let Some(why) = receipt_failure(&outcome, in_flight, user_action.as_deref()) {
                    println!("  FAIL {}", why);
                    failures.push(why);
                } else if outcome == "success" && user_action.is_none() && !finished.is_empty() {
                    newest_clean_success = Some((name, finished));
                }
                if let Some(reason) = user_action.as_deref() {
                    let one = reason.lines().next().unwrap_or("").trim().to_string();
                    println!("       {}", one);
                    println!(
                        "       remediation: `git -C <hermes-src> stash list` then `git -C <hermes-src> stash show -p <ref>`"
                    );
                }
            }
            None => println!("  receipt  : none found (no update receipt in logs/update_receipts)"),
        }
    }

    // ---- 8b. was the guarded run itself interrupted? -------------------------
    // A run killed mid-flight (the caller timed out, the machine slept, a job
    // object died) leaves guard-run.json with a stage stuck on `active` and a
    // guard_pid that no longer exists. Nothing in HEAD/DBs/drift can see that,
    // so the verdict must come from the state file itself — UNLESS a strictly
    // newer updater receipt has already completed cleanly (`outcome=success`,
    // no `user_action`), which proves a direct resume finished the owed work.
    match crate::state::RunState::read(home) {
        Ok(st) => {
            if let Some(stage) = st
                .stages
                .iter()
                .find(|s| matches!(s.state, crate::state::StageState::Active))
            {
                if st.interrupted() {
                    let run_stamp = if !st.updated_at.is_empty() {
                        st.updated_at.as_str()
                    } else {
                        st.started_at.as_str()
                    };
                    if let Some((rname, rfin)) = newest_clean_success
                        .as_ref()
                        .filter(|(_, f)| receipt_supersedes_interrupted_run(run_stamp, f))
                    {
                        println!(
                            "  ! previous guarded run {} was interrupted at stage '{}' (guard pid {} dead), SUPERSEDED by clean updater receipt {} (outcome=success at {})",
                            st.run_id, stage.name, st.guard_pid, rname, rfin
                        );
                    } else {
                        println!(
                            "  FAIL previous guarded run {} was INTERRUPTED at stage '{}' (guard pid {} is dead)",
                            st.run_id, stage.name, st.guard_pid
                        );
                        println!(
                            "       no verify stage ran for it; re-run the update to finish the work it still owed"
                        );
                        failures.push(format!(
                            "guarded run {} interrupted at stage '{}'",
                            st.run_id, stage.name
                        ));
                    }
                }
            }
        }
        Err(e) => println!("  ! previous-run state unreadable: {e}"),
    }

    mark("gateway+receipt", &mut t);
    close_section("gateway+receipt", fail_before, &failures, &mut sections);
    fail_before = failures.len();
    // ---- log signatures introduced by this update ------------------------
    // The snapshot taken before the update is the baseline: anything that appeared
    // afterwards is a candidate regression, and the pre-existing noise stays noise.
    println!("  log signatures since the pre-update snapshot:");
    // M1 (2026-10-26 audit): a section that FAILS to run must not look like a section that found
    // nothing. Silence here read as "no new signatures" - a false clean on the one report that says
    // whether this update broke something.
    if let Err(e) = crate::logsignals::report_diff(home) {
        println!("  [FAIL] log-signature section could not run: {e}");
        failures.push(format!("log-signature section failed: {e}"));
    }

    mark("log signals", &mut t);
    close_section("log signals", fail_before, &failures, &mut sections);
    // ---- verdict ------------------------------------------------------------
    print_verdict_footer(&sections, &failures);
    // A standalone verify against the last finished run updates that run's
    // record (verify stage, blocker, exit code + `reverify`). Called from the
    // update flow the verify stage is still `active`, so the writer no-ops.
    crate::state::record_standalone_verify(home, failures.is_empty(), &failures);
    if failures.is_empty() {
        println!("\nVERIFY: PASS");
        Ok(())
    } else {
        println!("\nVERIFY: FAIL ({} check(s))", failures.len());
        for f in &failures {
            println!("  - {}", f);
        }
        bail!("{}", crate::state::failure_summary(&failures))
    }
}

/// True when a clean updater receipt (`outcome=success`, no `user_action`)
/// finished strictly AFTER an interrupted `guard-run.json` stamp.
/// Fail-closed: any unparsable timestamp returns false.
fn receipt_supersedes_interrupted_run(run_stamp: &str, receipt_finished_rfc3339: &str) -> bool {
    use chrono::{DateTime, Local, NaiveDateTime, TimeZone};
    let Ok(rec_dt) = DateTime::parse_from_rfc3339(receipt_finished_rfc3339) else {
        return false;
    };
    let run_ts = if let Ok(dt) = DateTime::parse_from_rfc3339(run_stamp) {
        dt.timestamp()
    } else if let Ok(naive) = NaiveDateTime::parse_from_str(run_stamp, "%Y-%m-%dT%H:%M:%S") {
        match Local.from_local_datetime(&naive).single() {
            Some(dt) => dt.timestamp(),
            None => return false,
        }
    } else {
        return false;
    };
    rec_dt.timestamp() > run_ts
}

/// Does the updater's own receipt contradict a PASS?
///
/// Pure so the rule can be tested without a home directory. `in_flight` is true
/// only when the receipt's pid is still alive, which is the one case where a
/// non-final outcome is legitimate.
fn receipt_failure(outcome: &str, in_flight: bool, user_action: Option<&str>) -> Option<String> {
    let outcome_failure = match outcome {
        "success" => None,
        "running" | "interrupted" if in_flight => None,
        "running" | "interrupted" => Some(format!(
            "update receipt outcome={} and that pid is dead - the run did not finish, so HEAD/DB state is not vouched for",
            outcome
        )),
        other => Some(format!(
            "update receipt outcome={} - the updater did not report success",
            other
        )),
    };
    // A `success` receipt can still carry work the updater declined to do; the
    // 2026-11-04 receipt did exactly that and the next run still said PASS.
    let action_failure = user_action
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| {
            format!(
                "receipt carries a user_action the updater left undone: {}",
                s.lines().next().unwrap_or("").trim()
            )
        });
    outcome_failure.or(action_failure)
}

/// Prove a locally pinned file is still applied.
///
/// Two distinct failures: a clean tree WITH stash entries (the updater parked the
/// patch) and a clean tree with NO stashes while the pre-update backup recorded a
/// working-tree patch (the change vanished entirely).
fn check_patch_restored(repo: &Path, failures: &mut Vec<String>, bulk_root: &Path) {
    let dirty = match env::run_checked(Path::new("git"), &["status", "--short"], Some(repo)) {
        Ok((stdout, _)) => stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_string())
            .collect::<Vec<_>>(),
        Err(e) => {
            println!("  FAIL cannot read working tree: {}", e);
            failures.push(format!("git status: {}", e));
            return;
        }
    };
    let stashes = match env::run_checked(Path::new("git"), &["stash", "list"], Some(repo)) {
        Ok((stdout, _)) => stdout
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_string())
            .collect::<Vec<_>>(),
        Err(e) => {
            println!("  FAIL cannot read stash list: {}", e);
            failures.push(format!("git stash list: {}", e));
            return;
        }
    };

    let expected = expected_patched_files(bulk_root);

    if !dirty.is_empty() {
        println!(
            "  ok   {} local modification(s) present in the tree:",
            dirty.len()
        );
        for d in &dirty {
            println!("         {}", d);
        }
        for f in &expected {
            if !dirty.iter().any(|d| d.ends_with(f.as_str())) {
                println!("  FAIL pinned file no longer modified: {}", f);
                failures.push(format!("pinned patch lost: {}", f));
            }
        }
        if !stashes.is_empty() {
            println!(
                "  !    {} stash entr{} also present (a partial restore?) - READ these before answering:",
                stashes.len(),
                if stashes.len() == 1 { "y" } else { "ies" }
            );
            // "a partial restore?" is a question this tool can answer for itself: the stash LIST already
            // names every entry. Measured 2026-11-06: the run left the NVIDIA catalog patch modified in the
            // tree AND the same hunk in stash@{0} from an earlier update, and the operator had to go dig to
            // find out which patch was in which place. Print the entries, and say where they should be
            // re-applied from when the tree already carries the pinned file.
            for s in &stashes {
                let verdict = crate::preflight::stash_ref(s)
                    .map(|rf| crate::preflight::stash_applicability(repo, rf))
                    .unwrap_or_else(|| "cannot parse stash ref".to_string());
                println!("       {}  [{}]", s, verdict);
            }
            println!(
                "       the working tree above already carries the pinned patch, so a stash of the same hunk is a leftover from an earlier update - inspect it with `git stash show -p stash@{{{}}}` and drop it only after confirming the tree has the change",
                stashes.len() - 1
            );
        }
        return;
    }

    if !stashes.is_empty() {
        // Triage every stash with the same `git apply --check` test preflight uses.
        // Measured 2026-12-03 (0.7.7, v0.23.5 -> v0.23.6): reverting our local patch
        // before the update left a clean tree alongside an already-OBSOLETE 2026-11-04
        // stash (whose target file copilot_auth.py was deleted upstream). Failing on
        // an OBSOLETE stash cried wolf about a "parked patch" that cannot apply.
        // Live or unreadable stashes STILL fail (fail-closed); obsolete-only stashes
        // warn and fall through to the `expected_patched_files` check below.
        let triaged: Vec<(String, String)> = stashes
            .iter()
            .map(|s| {
                let verdict = crate::preflight::stash_ref(s)
                    .map(|rf| crate::preflight::stash_applicability(repo, rf))
                    .unwrap_or_else(|| "cannot parse stash ref".to_string());
                (s.clone(), verdict)
            })
            .collect();
        let (live, obsolete) = partition_stashes(&triaged);
        if !live.is_empty() {
            println!(
                "  FAIL tree is clean but {} applicable stash entr{} remain - the update parked your local patch",
                live.len(),
                if live.len() == 1 { "y" } else { "ies" }
            );
            for (s, v) in &live {
                println!("         {}  [{}]", s, v);
            }
            for (s, v) in &obsolete {
                println!("         (obsolete) {}  [{}]", s, v);
            }
            failures.push(format!("{} stashed patch(es) not restored", live.len()));
            return;
        }
        println!(
            "  !    {} OBSOLETE stash entr{} remain (cannot restore anything; inspect and drop with `git stash drop`):",
            obsolete.len(),
            if obsolete.len() == 1 { "y" } else { "ies" }
        );
        for (s, v) in &obsolete {
            println!("         {}  [{}]", s, v);
        }
    }

    if expected.is_empty() {
        println!("  ok   working tree clean, nothing was pinned pre-update");
    } else {
        println!(
            "  FAIL tree is clean but the pre-update backup pinned {} file(s) - the patch was dropped:",
            expected.len()
        );
        for f in &expected {
            println!("         {}", f);
        }
        failures.push(format!(
            "{} pinned file(s) dropped by the update",
            expected.len()
        ));
    }
}

type TriagedStash = (String, String);

/// Partition triaged `(stash_line, verdict)` pairs into `(live_or_unknown, obsolete)`.
/// Pure so verify's stash verdict can be unit-tested without spawning git.
fn partition_stashes(triaged: &[TriagedStash]) -> (Vec<&TriagedStash>, Vec<&TriagedStash>) {
    let mut live = Vec::new();
    let mut obsolete = Vec::new();
    for entry in triaged {
        if crate::preflight::stash_is_obsolete(&entry.1) {
            obsolete.push(entry);
        } else {
            live.push(entry);
        }
    }
    (live, obsolete)
}

/// File paths recorded in the newest pre-update backup's working-tree.patch.
///
/// Read from the RESOLVED bulk root: when the run wrote to a removable disk the
/// patch is there, not under `<home>/backups`.
fn expected_patched_files(bulk_root: &Path) -> Vec<String> {
    let Some(newest) = crate::backup::newest_run(bulk_root) else {
        return vec![];
    };
    let patch = newest.join("working-tree.patch");
    let Ok(text) = std::fs::read_to_string(&patch) else {
        return vec![];
    };
    let mut files: Vec<String> = text
        .lines()
        .filter_map(|l| l.strip_prefix("+++ b/"))
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && s != "/dev/null")
        .collect();
    files.sort();
    files.dedup();
    files
}

/// The operator-APPROVED reference: the only baseline `diff` measures against.
fn approved_baseline(surface: &Path) -> Option<PathBuf> {
    let g = surface.join("golden.json");
    g.exists().then_some(g)
}

/// The export the last update started from, resolved through `last-export.txt`.
fn export_baseline(surface: &Path) -> Option<PathBuf> {
    let pointer = surface.join("last-export.txt");
    let stamp = std::fs::read_to_string(pointer).ok()?.trim().to_string();
    if stamp.is_empty() {
        return None;
    }
    let dir = surface.join(&stamp);
    dir.is_dir().then_some(dir)
}

fn check_drift(home: &Path, failures: &mut Vec<String>) {
    let surface = home.join("backups").join("provider-surface");
    // G15: `diff` measures against the APPROVED baseline (golden.json) while this
    // used the last export, so after an intentional `bless` the two commands
    // disagreed - `diff` clean, `verify` FAIL on seven lines - and the operator had
    // to guess which one was lying. One reference, one verdict: verify now measures
    // exactly what diff measures, and the export difference is reported as the
    // note it always was.
    let (baseline, label) = match approved_baseline(&surface) {
        Some(g) => (Some(g), "the approved baseline (golden.json)"),
        None => (export_baseline(&surface), "the pre-update export"),
    };
    let Some(baseline) = baseline else {
        println!(
            "  FAIL no provider baseline (no golden.json, no usable export pointer) - drift cannot be checked"
        );
        failures.push("no provider baseline".into());
        return;
    };
    // compare_against also emits a `baseline UNREADABLE` line for unparseable
    // baselines, so that case surfaces as drift instead of "clean".
    let lines = crate::drift::compare_against(home, &baseline);
    if lines.is_empty() {
        println!("  ok   no drift vs {}", label);
    } else {
        for l in &lines {
            println!("  ! {}", l.trim());
        }
        println!("  FAIL {} drift line(s) vs {}", lines.len(), label);
        // Say whose drift it is: a surface identical to the export taken just before
        // the update was already like this, so the update is not the suspect.
        if let Some(export) = approved_baseline(&surface).and_then(|_| export_baseline(&surface)) {
            if crate::drift::compare_against(home, &export).is_empty() {
                println!("       PRE-EXISTING: identical to the pre-update export, the update changed none of it");
            }
        }
        failures.push(format!(
            "{} provider drift line(s) vs {}",
            lines.len(),
            label
        ));
    }

    // Secondary, informational: what moved since the update's own starting point.
    // A deliberate change made after that export is real information, but it is not
    // an update regression while the approved baseline still matches.
    if approved_baseline(&surface).is_some() && lines.is_empty() {
        if let Some(export) = export_baseline(&surface) {
            let since_export = crate::drift::compare_against(home, &export);
            if !since_export.is_empty() {
                println!(
                    "  note {} line(s) differ from the pre-update export - the approved baseline matches, so these are BLESSED changes, not update drift",
                    since_export.len()
                );
            }
        }
    }
}

/// What the gateway state file claims, and whether that claim is still true.
#[derive(Debug, Clone, Default)]
pub struct GatewayStatus {
    pub pid: u32,
    pub state: String,
    pub code_sha: String,
    /// Profiles the gateway itself reports as served.
    pub served: Vec<String>,
    /// Profiles the gateway could NOT bring up, name → the reason it recorded.
    /// A parked profile is served by nobody: the gateway answers `profile_parked`
    /// instead of waiting, so its chats are down until a rescan picks it up.
    pub parked: std::collections::BTreeMap<String, String>,
}

/// Parse a gateway state file body. Pure so the shape can be tested without a
/// running gateway: `parked_profiles` is a map of name → reason, and a file that
/// predates the field simply has it absent.
pub fn parse_gateway_status(text: &str) -> Option<GatewayStatus> {
    let js: serde_json::Value = serde_json::from_str(text).ok()?;
    let parked = js
        .get("parked_profiles")
        .and_then(|v| v.as_object())
        .map(|m| {
            m.iter()
                .map(|(k, v)| {
                    (
                        k.clone(),
                        v.as_str()
                            .map(|s| s.to_string())
                            .unwrap_or_else(|| v.to_string()),
                    )
                })
                .collect()
        })
        .unwrap_or_default();
    let served = js
        .get("served_profiles")
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .unwrap_or_default();
    Some(GatewayStatus {
        pid: js.get("pid").and_then(|v| v.as_u64()).unwrap_or(0) as u32,
        state: js
            .get("gateway_state")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        code_sha: js
            .get("code_sha")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string(),
        served,
        parked,
    })
}

/// Read the root gateway state file.
pub fn gateway_status(home: &Path) -> Option<GatewayStatus> {
    let gw = home.join("gateway_state.json");
    if !gw.exists() {
        return None;
    }
    parse_gateway_status(&std::fs::read_to_string(&gw).ok()?)
}

/// Read the restore point itself, not just its manifest.
///
/// Every profile the manifest lists must have a snapshot that opens and passes
/// `pragma integrity_check`, and when the manifest claims secrets were included
/// `.env` and `auth.json` must actually be there and non-empty. A restore point
/// that fails here is a trap, because it is only ever read at the moment it is
/// needed.
fn check_restore_point(
    home: &Path,
    run: &Path,
    profiles: &[String],
    skipped: &[crate::backup::Skip],
    secrets: bool,
    backup_created: Option<std::time::SystemTime>,
    failures: &mut Vec<String>,
) {
    for p in profiles {
        let db = run.join(p).join("state.db");
        if !db.exists()
            && skipped.iter().any(|s| {
                s.path == format!("{p}/state.db") && s.reason == crate::backup::SKIP_NO_STATE_DB
            })
        {
            println!(
                "  ok   {}/state.db absent in source at backup time (cache-only profile, recorded skip)",
                p
            );
            continue;
        }
        match restore_db_summary(&db) {
            Ok((verdict, messages)) if verdict.eq_ignore_ascii_case("ok") => {
                if messages >= 0 {
                    println!("  ok   {}/state.db integrity=ok messages={}", p, messages);
                } else {
                    println!("  ok   {}/state.db integrity=ok messages=unknown", p);
                }
            }
            Ok((verdict, _)) => {
                println!(
                    "  FAIL {}/state.db integrity_check says: {}",
                    p,
                    one_line(&verdict)
                );
                failures.push(format!("restore point {p}/state.db failed integrity_check"));
            }
            Err(e) => {
                println!(
                    "  FAIL {}/state.db cannot be read back: {}",
                    p,
                    one_line(&e.to_string())
                );
                failures.push(format!("restore point {p}/state.db unreadable"));
            }
        }
    }

    if !secrets {
        return;
    }
    let mut missing: Vec<String> = Vec::new();
    for p in profiles {
        for f in [".env", "auth.json"] {
            // A profile that has never had a secret file cannot lose it. Requiring
            // the restore point to hold one that never existed in the source marks a
            // PERFECT backup as failed and blocks every future update (measured: a
            // profile with no auth.json failed verify on every run).
            let src = crate::env::profile_dir(home, p).join(f);
            let src_meta = std::fs::metadata(&src).ok();
            let src_has = src_meta.as_ref().map(|md| md.len() > 0).unwrap_or(false);
            if !src_has {
                continue;
            }
            let present = std::fs::metadata(run.join(p).join(f))
                .map(|md| md.len() > 0)
                .unwrap_or(false);
            if present {
                continue;
            }
            // A secret created/rewritten during the update (e.g. Hermes writes a
            // profile .env after the pre-update backup completed) was not part of
            // the restore point, so it cannot be missing from it. Do not fail a
            // complete backup because the live file is newer than the snapshot.
            let created_after_backup = match (
                backup_created,
                src_meta.as_ref().and_then(|md| md.modified().ok()),
            ) {
                (Some(created), Some(modified)) => modified > created,
                _ => false,
            };
            if created_after_backup {
                println!(
                    "  ok   {}/{} was created after the backup and is not part of the restore point",
                    p, f
                );
                continue;
            }
            missing.push(format!("{}/{}", p, f));
        }
    }
    if missing.is_empty() {
        println!("  ok   secrets present for every profile the manifest lists (.env, auth.json)");
    } else {
        for m in &missing {
            println!(
                "  FAIL {} is missing or empty but the manifest says secrets were included",
                m
            );
            failures.push(format!("restore point is missing {m}"));
        }
    }
}

/// `(integrity_check verdict, message count)` for a backed-up snapshot.
///
/// Read-only: verify must never touch the point it is checking. `-1` means the
/// snapshot opened but has no `messages` table, which is reported as unknown
/// rather than as zero.
fn restore_db_summary(db: &Path) -> Result<(String, i64)> {
    if !db.exists() {
        bail!("no file at {}", db.display());
    }
    let conn = rusqlite::Connection::open_with_flags(
        db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_URI,
    )
    .with_context(|| format!("opening {}", db.display()))?;
    let verdict: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .with_context(|| format!("integrity_check on {}", db.display()))?;
    let messages: i64 = conn
        .query_row("select count(*) from messages", [], |r| r.get(0))
        .unwrap_or(-1);
    Ok((verdict, messages))
}

/// Collapse a reason the gateway recorded into one printable line.
fn one_line(why: &str) -> String {
    let flat: String = why
        .chars()
        .map(|c| if c == '\n' || c == '\r' { ' ' } else { c })
        .collect();
    let trimmed = flat.trim();
    if trimmed.chars().count() > 160 {
        format!("{}...", trimmed.chars().take(160).collect::<String>())
    } else {
        trimmed.to_string()
    }
}

/// The commit the install is on (short form), if it is a git install.
pub fn head_sha(home: &Path) -> Option<String> {
    let repo = home.join("hermes-agent");
    let (code, out) = env::run_capture(
        Path::new("git"),
        &[
            "-C",
            repo.to_str().unwrap_or("."),
            "rev-parse",
            "--short",
            "HEAD",
        ],
        None,
    )
    .ok()?;
    if code != 0 {
        return None;
    }
    let sha = out.trim().to_string();
    if sha.is_empty() {
        None
    } else {
        Some(sha)
    }
}

fn integrity(db: &Path) -> Result<(String, i64)> {
    let conn =
        rusqlite::Connection::open_with_flags(db, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let ok: String = conn.query_row("pragma integrity_check", [], |r| r.get(0))?;
    let msgs: i64 = conn
        .query_row("select count(*) from messages", [], |r| r.get(0))
        .unwrap_or(-1);
    Ok((ok, msgs))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The restore point is evidence, not a claim: the snapshot must open and pass
    /// integrity_check, and a manifest that says "secrets included" must be true on
    /// disk. Both directions, because a hole here is only found at restore time.
    #[test]
    fn restore_point_is_read_not_assumed() {
        let dir = std::env::temp_dir().join(format!("hug-rp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        // home/profiles/<p> is the SOURCE; dir/backup/<p> is the restore point.
        let home = dir.join("home");
        let run = dir.join("backup");
        let src = home.join("profiles").join("work");
        let prof = run.join("work");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&prof).unwrap();
        {
            let conn = rusqlite::Connection::open(prof.join("state.db")).unwrap();
            conn.execute_batch(
                "create table messages (message_uid text);\
                 insert into messages values ('a'),('b');",
            )
            .unwrap();
        }
        std::fs::write(src.join(".env"), "KEY=1\n").unwrap();
        std::fs::write(src.join("auth.json"), "{}\n").unwrap();
        std::fs::write(prof.join(".env"), "KEY=1\n").unwrap();
        std::fs::write(prof.join("auth.json"), "{}\n").unwrap();
        let profiles = vec!["work".to_string()];

        let mut failures = Vec::new();
        check_restore_point(&home, &run, &profiles, &[], true, None, &mut failures);
        assert!(
            failures.is_empty(),
            "a whole restore point must pass: {failures:?}"
        );

        // A manifest that claims secrets while the file is gone.
        std::fs::remove_file(prof.join(".env")).unwrap();
        let mut failures = Vec::new();
        check_restore_point(&home, &run, &profiles, &[], true, None, &mut failures);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains(".env"), "{failures:?}");

        // A source profile that never had auth.json must NOT fail: there was
        // nothing to back up. This is the c402 case that blocked every update.
        std::fs::write(prof.join(".env"), "KEY=1\n").unwrap();
        std::fs::remove_file(src.join("auth.json")).unwrap();
        std::fs::remove_file(prof.join("auth.json")).unwrap();
        let mut failures = Vec::new();
        check_restore_point(&home, &run, &profiles, &[], true, None, &mut failures);
        assert!(
            failures.is_empty(),
            "a secret the source never had is not a missing secret: {failures:?}"
        );

        // A snapshot that cannot be read back at all.
        std::fs::write(prof.join("state.db"), b"not a database").unwrap();
        let mut failures = Vec::new();
        check_restore_point(&home, &run, &profiles, &[], false, None, &mut failures);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("unreadable"), "{failures:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A cache-only profile has no DB to restore, but only an explicit manifest
    /// skip may excuse it. A legacy manifest that silently lists a profile with
    /// no snapshot must still fail closed.
    #[test]
    fn restore_point_accepts_recorded_dbless_profile_only_with_skip() {
        let dir = std::env::temp_dir().join(format!("hug-rp-skip-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let run = dir.join("backup");
        std::fs::create_dir_all(home.join("profiles/work/cache")).unwrap();
        std::fs::create_dir_all(run.join("work")).unwrap();
        let profiles = vec!["work".to_string()];
        let skips = vec![crate::backup::Skip {
            path: "work/state.db".to_string(),
            reason: crate::backup::SKIP_NO_STATE_DB.to_string(),
        }];

        let mut failures = Vec::new();
        check_restore_point(&home, &run, &profiles, &skips, false, None, &mut failures);
        assert!(
            failures.is_empty(),
            "a recorded cache-only profile may lack a restore DB: {failures:?}"
        );

        // Legacy manifest (no skip record) must still be fail-closed.
        let mut failures = Vec::new();
        check_restore_point(&home, &run, &profiles, &[], false, None, &mut failures);
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains("work/state.db"), "{failures:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A secret first created during the update (after the backup snapshot) is
    /// not part of the restore point; requiring it would mark a complete backup
    /// as failed. A missing older secret must still fail closed.
    #[test]
    fn restore_point_ignores_secret_created_after_backup() {
        use std::time::{Duration, SystemTime};
        let dir = std::env::temp_dir().join(format!("hug-rp-newer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let home = dir.join("home");
        let run = dir.join("backup");
        let src = home.join("profiles").join("work");
        let prof = run.join("work");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&prof).unwrap();
        {
            let conn = rusqlite::Connection::open(prof.join("state.db")).unwrap();
            conn.execute_batch("create table messages (message_uid text);")
                .unwrap();
        }
        std::fs::write(src.join(".env"), "KEY=1\n").unwrap();
        let profiles = vec!["work".to_string()];

        // Backup finished before the source .env existed: skip, do not fail.
        let mut failures = Vec::new();
        check_restore_point(
            &home,
            &run,
            &profiles,
            &[],
            true,
            Some(SystemTime::UNIX_EPOCH),
            &mut failures,
        );
        assert!(
            failures.is_empty(),
            "new secret must not fail the backup: {failures:?}"
        );

        // Backup finished after the source .env existed: missing is still fail-closed.
        let future = SystemTime::now() + Duration::from_secs(86_400);
        let mut failures = Vec::new();
        check_restore_point(
            &home,
            &run,
            &profiles,
            &[],
            true,
            Some(future),
            &mut failures,
        );
        assert_eq!(failures.len(), 1, "{failures:?}");
        assert!(failures[0].contains(".env"), "{failures:?}");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A multiplexed gateway records what it serves and what it parked. Both shapes
    /// must parse, including a state file that predates the field, because the old
    /// struct ignored both and verify could not tell a parked profile from a
    /// healthy one.
    #[test]
    fn gateway_state_reports_served_and_parked_profiles() {
        let healthy = r#"{"pid": 2394633, "gateway_state": "running",
                          "code_sha": "2bd378ed1b8d",
                          "served_profiles": ["default","work","ops"],
                          "parked_profiles": {}}"#;
        let g = parse_gateway_status(healthy).unwrap();
        assert_eq!(g.pid, 2394633);
        assert_eq!(g.served.len(), 3);
        assert!(g.parked.is_empty(), "nothing parked is the healthy shape");

        let parked = r#"{"pid": 7, "gateway_state": "running", "code_sha": "abc",
                         "served_profiles": ["default"],
                         "parked_profiles": {"work": "session store unusable: disk I/O error"}}"#;
        let g = parse_gateway_status(parked).unwrap();
        assert_eq!(g.parked.len(), 1);
        assert!(g.parked["work"].contains("session store unusable"));
        assert_eq!(g.served, vec!["default".to_string()]);

        // A state file written before the field existed: empty, never an error.
        let legacy = r#"{"pid": 1, "gateway_state": "running", "code_sha": "x"}"#;
        let g = parse_gateway_status(legacy).unwrap();
        assert!(g.parked.is_empty() && g.served.is_empty());
        assert!(parse_gateway_status("not json").is_none());
    }

    /// A recorded reason can carry newlines; a report line must not.
    #[test]
    fn a_parked_reason_stays_on_one_line() {
        assert_eq!(
            one_line("store unusable\nretry pending"),
            "store unusable retry pending"
        );
        assert_eq!(one_line("  padded  "), "padded");
        let long = "x".repeat(400);
        let out = one_line(&long);
        assert_eq!(out.chars().count(), 163, "160 chars plus an ellipsis");
        assert!(out.ends_with("..."));
    }

    /// The pre-update working-tree.patch is the record of what was pinned. If we
    /// cannot read the file list back, verify can never notice a dropped patch.
    #[test]
    fn expected_patched_files_reads_newest_backup() {
        let root = std::env::temp_dir().join(format!("hug-verify-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let old = root.join("backups").join("pre-update-20260101-000000");
        let new = root.join("backups").join("pre-update-20260102-000000");
        std::fs::create_dir_all(&old).unwrap();
        std::fs::create_dir_all(&new).unwrap();
        std::fs::write(old.join("working-tree.patch"), "+++ b/old.py\n").unwrap();
        std::fs::write(
            new.join("working-tree.patch"),
            "--- a/hermes_cli/models_catalog_static.py\n\
             +++ b/hermes_cli/models_catalog_static.py\n\
             --- a/pkg/x.py\n\
             +++ b/pkg/x.py\n\
             --- /dev/null\n\
             +++ /dev/null\n",
        )
        .unwrap();

        let files = expected_patched_files(&root.join("backups"));
        assert_eq!(
            files,
            vec![
                "hermes_cli/models_catalog_static.py".to_string(),
                "pkg/x.py".to_string()
            ],
            "newest backup only, /dev/null excluded, sorted+deduped"
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    /// No backup at all must yield an empty list (not a panic, not a fake entry).
    #[test]
    fn expected_patched_files_empty_without_backups() {
        assert!(expected_patched_files(Path::new("C:/definitely-not-here-xyz/backups")).is_empty());
    }

    /// The 2026-11-04 receipt: outcome=partial with a user_action saying two local
    /// patches were stashed and never restored. The next guarded run printed PASS.
    #[test]
    fn a_partial_receipt_with_a_user_action_fails_verify() {
        let why = receipt_failure(
            "partial",
            false,
            Some("hermes update stashed 2 local modification(s) and did NOT restore them."),
        )
        .expect("a partial receipt must fail");
        assert!(why.contains("partial"), "got: {why}");
    }

    /// A success receipt with nothing left undone is the only clean answer.
    #[test]
    fn a_clean_success_receipt_passes() {
        assert!(receipt_failure("success", false, None).is_none());
        assert!(receipt_failure("success", false, Some("   ")).is_none());
    }

    /// A success receipt that still carries a user_action is not clean: the updater
    /// reported success while telling the operator work was left undone.
    #[test]
    fn a_success_receipt_with_a_user_action_still_fails() {
        let why = receipt_failure("success", false, Some("restore hit conflicts"))
            .expect("an unresolved user_action must fail");
        assert!(why.contains("user_action"), "got: {why}");
    }

    /// `running` is only legitimate while that pid is alive. A dead pid means the
    /// finaliser never wrote its verdict - the 2026-11-17 kill.
    #[test]
    fn a_running_receipt_with_a_dead_pid_fails() {
        assert!(receipt_failure("running", true, None).is_none());
        let why = receipt_failure("running", false, None).expect("dead pid must fail");
        assert!(why.contains("did not finish"), "got: {why}");
        assert!(receipt_failure("interrupted", false, None).is_some());
    }
}

/// Parse `NRestarts=N` from `systemctl show` output. Pure so the shape is testable
/// on every platform without a systemd user manager.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) fn parse_nrestarts(output: &str) -> Option<u32> {
    output.lines().find_map(|line| {
        let (key, val) = line.trim().split_once('=')?;
        if key.trim() == "NRestarts" {
            val.trim().parse::<u32>().ok()
        } else {
            None
        }
    })
}

/// Restart count of the Hermes gateway systemd USER unit, when systemd is present
/// and the query succeeds. Silent (None) on any error; only the real query is
/// Linux-only. Never used to change verify's verdict.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn gateway_systemd_restarts() -> Option<u32> {
    #[cfg(target_os = "linux")]
    {
        let (code, out) = env::run_capture_stdout(
            Path::new("systemctl"),
            &[
                "--user",
                "show",
                "hermes-gateway.service",
                "-p",
                "NRestarts",
            ],
            None,
            None,
        )
        .ok()?;
        if code != 0 {
            return None;
        }
        parse_nrestarts(&out)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// Is the gateway state file contradicting a live process?
///
/// MEASURED 2026-11-06 (0.3.9, v0.22.7 -> v0.23.0): the state file read `state=stopped` for pid 38876 while
/// that pid was alive and serving, and the old code printed "nothing is serving - not a failure if you
/// stopped it deliberately". That reassurance is built on a file and it tells an operator their gateway is
/// down when it is not. A state file is a CLAIM; the pid is the measurement.
///
/// Pure, so both directions are testable without a live gateway on the box.
pub(crate) fn state_file_is_stale(state: &str, pid: u32, alive: &env::ProcState) -> bool {
    pid > 0 && state != "running" && matches!(alive, env::ProcState::Running)
}

#[cfg(test)]
mod gateway_state_tests {
    use super::{parse_nrestarts, state_file_is_stale};
    use crate::env::ProcState;

    #[test]
    fn parse_nrestarts_reads_the_property_line() {
        assert_eq!(parse_nrestarts("NRestarts=0\n"), Some(0));
        assert_eq!(parse_nrestarts("NRestarts=3\n"), Some(3));
        assert_eq!(
            parse_nrestarts("Type=simple\nMainPID=4242\nNRestarts=7\nActiveEnterTimestamp=now\n"),
            Some(7)
        );
        assert_eq!(parse_nrestarts("  NRestarts = 12 \n"), Some(12));
    }

    #[test]
    fn parse_nrestarts_is_none_when_missing_or_unparseable() {
        assert_eq!(parse_nrestarts(""), None);
        assert_eq!(parse_nrestarts("MainPID=4242\n"), None);
        assert_eq!(parse_nrestarts("NRestarts=abc\n"), None);
        assert_eq!(parse_nrestarts("NRestarts=\n"), None);
        assert_eq!(parse_nrestarts("NRestarts=-1\n"), None);
        assert_eq!(parse_nrestarts("not a property\n"), None);
    }

    #[test]
    fn stale_file_is_caught_when_the_pid_lives() {
        // the exact shape measured on 2026-11-06: the file says stopped, the pid is alive
        assert!(state_file_is_stale("stopped", 38876, &ProcState::Running));
        assert!(state_file_is_stale("", 38876, &ProcState::Running));
    }

    #[test]
    fn it_does_not_fire_when_the_gateway_really_is_down() {
        // negative controls: a dead pid, no pid, and the branch that already handles running
        assert!(!state_file_is_stale("stopped", 38876, &ProcState::Absent));
        assert!(!state_file_is_stale("stopped", 0, &ProcState::Running));
        assert!(!state_file_is_stale("running", 38876, &ProcState::Running));
    }

    /// Measured 2026-12-03 (0.7.7, v0.23.5 -> v0.23.6): a clean tree alongside an
    /// already-OBSOLETE stash failed verify as "parked patch". Only applicable or
    /// unreadable stashes belong in `live`.
    #[test]
    fn partition_stashes_separates_obsolete_from_live_and_unreadable() {
        let entries = vec![
            (
                "stash@{0}: On (no branch): hermes-update-autostash-20261104".to_string(),
                "OBSOLETE (target missing or hunk superseded: error: copilot_auth.py)".to_string(),
            ),
            (
                "stash@{1}: On (no branch): hermes-update-autostash-20261203".to_string(),
                "applies cleanly".to_string(),
            ),
            (
                "stash@{2}: On (no branch): mystery".to_string(),
                "cannot read this stash: io error".to_string(),
            ),
        ];
        let (live, obsolete) = super::partition_stashes(&entries);
        assert_eq!(obsolete.len(), 1);
        assert_eq!(live.len(), 2, "live + fail-closed unreadable");
        assert!(obsolete[0].0.starts_with("stash@{0}"));
    }

    /// Measured 2026-12-12 (v0.23.6 -> v1.0.2): a guarded run timed out at 07:48,
    /// then a direct `hermes update --yes` resume completed cleanly at 17:05Z.
    /// The strictly newer clean receipt supersedes the stale interrupted guard-run.json;
    /// an older receipt or unparsable stamp must NOT supersede (fail-closed).
    #[test]
    fn clean_newer_receipt_supersedes_interrupted_guard_run() {
        assert!(super::receipt_supersedes_interrupted_run(
            "2026-12-12T07:48:39-05:00",
            "2026-12-12T17:05:27.156307+00:00"
        ));
        assert!(!super::receipt_supersedes_interrupted_run(
            "2026-12-12T18:00:00+00:00",
            "2026-12-12T17:05:27+00:00"
        ));
        assert!(!super::receipt_supersedes_interrupted_run(
            "not-a-timestamp",
            "2026-12-12T17:05:27+00:00"
        ));
        assert!(!super::receipt_supersedes_interrupted_run(
            "2026-12-12T07:48:39",
            ""
        ));
    }
}

#[cfg(test)]
mod verdict_tests {
    use super::{close_section, hint_for};

    /// Every failure class `verify` can emit must produce a next command, and the
    /// specific ones must not fall through to the generic answer.
    #[test]
    fn every_known_failure_class_gets_a_specific_hint() {
        let cases: Vec<(&str, &str)> = vec![
            ("HEAD unreadable: fatal", "git"),
            ("hermes CLI not found", "hermes --version"),
            ("work integrity=corrupt", "restore"),
            ("default db: locked", "restore"),
            ("no state.db found in any profile", "restore"),
            (
                "build owed: the web UI is stale, the updater's build failed",
                "owed builds",
            ),
            (
                "restore point work/state.db failed integrity_check",
                "backup",
            ),
            ("restore point is missing .env", "backup"),
            (
                "pinned patch lost: hermes_cli/models_catalog_static.py",
                "stash",
            ),
            ("1 stashed patch(es) not restored", "stash"),
            ("1 pinned file(s) dropped by the update", "stash"),
            ("git status: permission denied", "git"),
            (
                "8 provider drift line(s) vs the approved baseline (golden.json)",
                "bless",
            ),
            ("no provider baseline", "bless"),
            ("context health regressed during the update", "health"),
            (
                "gateway pid 24852 is dead but recorded as running",
                "gateway restart",
            ),
            (
                "gateway runs sha a1b2c3d4e5 but install is on 750c82d8c6",
                "gateway restart",
            ),
            (
                "update receipt outcome=running and that pid is dead",
                "receipt",
            ),
            (
                "guarded run 20261212-074551 interrupted at stage 'update'",
                "hermes-update-guard update",
            ),
            ("log-signature section failed: io", "verify"),
        ];
        for (failure, needle) in cases {
            let hint = hint_for(failure);
            assert!(
                hint.contains(needle),
                "hint for {failure:?} was {hint:?}, expected it to mention {needle:?}"
            );
        }
        // An unrecognised failure still gets a usable answer.
        assert!(hint_for("something nobody predicted").contains("verify"));
    }

    #[test]
    fn a_section_is_failed_only_when_it_pushed() {
        let mut sections = Vec::new();
        let mut failures: Vec<String> = Vec::new();
        close_section("clean", 0, &failures, &mut sections);
        failures.push("boom".into());
        close_section("dirty", 0, &failures, &mut sections);
        close_section("after", 1, &failures, &mut sections);
        assert_eq!(
            sections,
            vec![
                ("clean".to_string(), false),
                ("dirty".to_string(), true),
                ("after".to_string(), false),
            ]
        );
    }
}
