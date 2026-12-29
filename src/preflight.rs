use anyhow::Result;
use std::path::{Path, PathBuf};

use crate::config::Config;
use crate::env;
use serde::Deserialize;

/// Read-only preflight: surface every condition that decides an update.
pub fn run(home: &Path, cfg: &Config) -> Result<()> {
    crate::vibe::print_compact(env!("CARGO_PKG_VERSION"));
    println!("== HERMES UPDATE PREFLIGHT ==");
    println!("home: {}", home.display());
    // Which binary is answering matters: a stale `~/.cargo/bin` copy reports
    // features the repo has removed and lacks the ones it added.
    println!(
        "guard: v{} at {}",
        env!("CARGO_PKG_VERSION"),
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_else(|_| "(unknown path)".into())
    );

    // ---- backup target ------------------------------------------------------
    // Printed, never created: preflight stays read-only even when the proof
    // fails. The commands that would write refuse for the same reason.
    println!("\n[backup target]");
    println!("  control: {}", cfg.control_root.display());
    println!(
        "  bulk   : {}{}",
        cfg.bulk_root.display(),
        if cfg.bulk_is_control() {
            " (default control root - no mount proof required)"
        } else {
            ""
        }
    );
    println!(
        "  content: {}  secrets: {}  keep: {}",
        if cfg.content.is_empty() {
            "(none)".to_string()
        } else {
            cfg.content.join(",")
        },
        if cfg.no_secrets {
            "EXCLUDED (--no-secrets)"
        } else {
            "included"
        },
        if cfg.keep == 0 {
            "all".to_string()
        } else {
            cfg.keep.to_string()
        }
    );
    match env::prove_backup_target(&cfg.bulk_root, &cfg.control_root, cfg.allow_local_backup) {
        Ok(proof) => {
            proof.print();
            if cfg.allow_local_backup && !proof.is_mountpoint {
                println!("  note   : --allow-local-backup accepted a non-mount target");
            }
        }
        Err(e) => {
            println!("  REFUSED: {e}");
            println!("  backup/update would refuse this target; preflight wrote nothing");
        }
    }

    // version + update-channel state
    // Resolve the CLI the way hermes itself does. A venv-only assumption is wrong on every
    // install that is not a source checkout: this guard was shipped to a droplet whose CLI is
    // ~/.local/bin/hermes, so preflight printed "cannot run hermes --version" and could not
    // name the channel target it would install (measured 2026-11-08).
    let venv = env::venv_hermes(home);
    let hermes = env::resolve_hermes(home);
    let no_cli = format!(
        "cannot find the hermes CLI: no executable at {} and none on PATH",
        venv.display()
    );
    let (vcode, vout) = hermes
        .as_deref()
        .and_then(|h| env::run_capture_home(h, &["--version"], None, Some(home)).ok())
        .unwrap_or((-1, no_cli.clone()));
    println!("\n[version] (exit {})", vcode);
    for l in vout.lines().take(4) {
        println!("  {}", l);
    }

    let (ccode, cout) = hermes
        .as_deref()
        .and_then(|h| env::run_capture_home(h, &["update", "--check"], None, Some(home)).ok())
        .unwrap_or((-1, no_cli.clone()));
    println!("\n[update --check] (exit {})", ccode);
    for l in cout.trim().lines().take(4) {
        println!("  {}", l);
    }
    // What will the update actually install? "Up to date" is ambiguous: the
    // channel decides the target, and the repo can still be N commits behind
    // origin/main without that mattering (stable tracks releases, not main).
    let target = cout
        .lines()
        .find(|l| l.contains("Selected release available") || l.contains("Update available"))
        .map(|l| l.trim().to_string());
    // The commit the update would install. Needed because the updater DETACHES at
    // the tag it lands on, so a detached HEAD is the NORMAL post-update state, not
    // an edge case (G17).
    let target_sha: Option<String> = target
        .as_deref()
        .and_then(|t| t.split('(').nth(1))
        .and_then(|rest| rest.split(')').next())
        .map(|s| s.trim().to_string())
        .filter(|s| s.len() >= 7);
    let target_tag = crate::lineage::parse_target_tag(&cout);
    match target {
        Some(t) => println!("  TARGET : {}", t),
        None => {
            if cout.contains("Up to date") || cout.contains("No newer release") {
                println!(
                    "  TARGET : none - this update would be a NO-OP (already on the newest release)"
                );
            }
        }
    }

    // Hermes 1.1.0 added a read-only saved-state compatibility probe: exit 0
    // when the running build can read every profile's saved-state features,
    // exit 4 when a profile is blocked/unverified. A future release can change
    // the state schema; running this before backup/update prevents an update
    // from walking into an incompatible fleet.
    println!("\n[state compatibility]");
    let compat = check_state_compat(home);
    print_state_compat(&compat);

    // git state
    let repo = home.join("hermes-agent");
    if repo.join(".git").exists() {
        println!("[git @ {}]", repo.display());
        let (_, head) = env::run_capture(
            Path::new("git"),
            &[
                "-C",
                repo.to_string_lossy().as_ref(),
                "rev-parse",
                "--short",
                "HEAD",
            ],
            None,
        )
        .unwrap_or((-1, "?".into()));
        let (_, dirty) = env::run_capture(
            Path::new("git"),
            &["-C", repo.to_string_lossy().as_ref(), "status", "--short"],
            None,
        )
        .unwrap_or((-1, String::new()));
        // A detached HEAD has no upstream, and `rev-list HEAD..@{u}` then prints
        // "fatal: HEAD does not point to a branch" on stderr — which run_capture
        // merges into stdout, so the old code printed the fatal text as the count.
        // Ask for the branch first, and never let an error string become a number.
        let (_, branch_raw) = env::run_capture(
            Path::new("git"),
            &[
                "-C",
                repo.to_string_lossy().as_ref(),
                "rev-parse",
                "--abbrev-ref",
                "HEAD",
            ],
            None,
        )
        .unwrap_or((-1, "?".into()));
        let branch = branch_raw.trim().to_string();
        let detached = branch == "HEAD" || branch.is_empty();
        let behind = if detached {
            // G17: a detached HEAD has no upstream, so this printed `n/a` - which
            // reads like "up to date" and let a whole release (v0.22.5) sit
            // invisible behind an install the updater had detached at its tag.
            // Measure against the target `update --check` named instead.
            detached_distance(&repo, target_sha.as_deref())
        } else {
            match env::run_checked(
                Path::new("git"),
                &["rev-list", "--count", "HEAD..@{u}"],
                Some(&repo),
            ) {
                Ok((stdout, _)) => format!("{} commits", stdout.trim()),
                Err(_) => "n/a (no upstream configured)".to_string(),
            }
        };
        let (_, stashes) = env::run_capture(
            Path::new("git"),
            &["-C", repo.to_string_lossy().as_ref(), "stash", "list"],
            None,
        )
        .unwrap_or((-1, String::new()));
        println!("  HEAD     : {}", head.trim());
        println!(
            "  branch   : {}",
            if branch == "HEAD" {
                "(detached)"
            } else {
                branch.as_str()
            }
        );
        if detached {
            if let Ok((tag, _)) = env::run_checked(
                Path::new("git"),
                &["describe", "--tags", "--exact-match", "HEAD"],
                Some(&repo),
            ) {
                let t = tag.trim();
                if !t.is_empty() {
                    println!("  tag      : {} (detached at this tag)", t);
                }
            }
        }
        println!("  behind   : {}", behind);
        println!("  stashes  : {}", stashes.lines().count());
        // A stash is only as durable as its target. `git stash list` counts entries
        // whether or not they can still be applied: on 2026-11-17 this repo held two,
        // and both failed `git apply --check` because the file one patched had been
        // deleted upstream. Reporting a bare count left the operator believing two
        // restore points existed when none did.
        let stash_refs: Vec<String> = stashes
            .lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| l.split(':').next().map(|s| s.trim().to_string()))
            .filter(|s| s.starts_with("stash@{"))
            .collect();
        for rf in &stash_refs {
            println!("           {}: {}", rf, stash_applicability(&repo, rf));
        }
        if !stash_refs.is_empty() {
            println!(
                "  note     : an OBSOLETE stash cannot restore anything - confirm the working tree already carries the change, then drop it"
            );
        }
        // Read-only lineage report: no fetch is run here, so a tag that has not
        // been fetched locally is reported as such instead of guessed at.
        println!(
            "  lineage  : {}",
            lineage_line(&repo, target_tag.as_deref())
        );
        let dirty_lines: Vec<&str> = dirty.lines().collect();
        if dirty_lines.is_empty() {
            println!("  dirty    : (clean)");
        } else {
            println!(
                "  dirty    : {} file(s) — WILL be stashed by updater",
                dirty_lines.len()
            );
            for d in &dirty_lines {
                println!("             {}", d);
            }
            if let Some(t) = target_sha.as_deref().or(target_tag.as_deref()) {
                let dpaths = dirty_paths(&dirty_lines);
                let hits = dirty_target_collisions(&repo, t, &dpaths);
                if !hits.is_empty() {
                    println!(
                        "  ! collision: target release ({t}) ALSO modifies {} dirty file(s): {}",
                        hits.len(),
                        hits.join(", ")
                    );
                    println!(
                        "  ! on Windows, Hermes's pause-record gate (tree_is_whole) can judge a re-applied patch whose bytes differ from pre-pause as 'half-written' and leave the gateway stopped"
                    );
                    println!(
                        "  ! safer flow: save a durable patch, `git checkout -- {}`, run the guarded update, then re-apply",
                        hits.join(" ")
                    );
                }
            }
        }
    } else {
        println!("\n[git] no .git at {} (not a git install?)", repo.display());
    }

    // venv holders + update plan
    println!("\n[venv holders]");
    let (holders, vexit, parsed) = env::venv_holders_probe(home);
    if !parsed {
        // hermes answered with prose, not the documented JSON list: that is what
        // it does while an update is already in flight. Never call this "free".
        for h in &holders {
            println!("  ! {}", h);
        }
        println!("  ! venv state UNKNOWN — hermes could not answer the probe; treat as HELD");
    } else if holders.is_empty() {
        #[cfg(not(windows))]
        {
            let _ = vexit;
            println!("  (none from hermes probe) — `hermes update --list-venv-holders` is Windows-only; see the local scan below (informational, not a gate)");
        }
        #[cfg(windows)]
        println!("  (none) — probe exit {} (0 = venv free)", vexit);
    } else {
        for h in &holders {
            println!("  {}", h);
        }
        println!(
            "  probe exit {} (3 = holders present) — the update must wait for these",
            vexit
        );
    }
    // Windows-only gate: `hermes update --list-venv-holders` documents `[]` off
    // Windows, so the probe above cannot see POSIX holders. Show what a local
    // process scan sees as INFORMATION ONLY — POSIX replaces venv files by unlink
    // and the updater restarts the gateway itself, so holders there do not block
    // the update.
    #[cfg(not(windows))]
    {
        let (pholders, pcode, pp) = env::posix_venv_holders_info(home);
        if !pp {
            println!(
                "  local scan unavailable (probe exit {}) — informational only, not a gate",
                pcode
            );
        } else if pholders.is_empty() {
            println!("  local scan: none");
        } else {
            println!(
                "  {} process(es) hold the checkout on this host (informational — the venv gate is Windows-only):",
                pholders.len()
            );
            for h in &pholders {
                println!("    {}", h);
            }
        }
    }

    // stale locks / interrupted-update markers
    println!("\n[locks / interrupted markers]");
    let mut found = false;
    for marker in update_markers(home) {
        let p = home.join(&marker);
        if p.exists() {
            // Not a blocker, and saying "!" made it look like one: the updater
            // quarantines these itself and the guarded update only WARNS. Say what
            // it is, plus how to clear it, so the flag cannot be read as a refusal.
            println!(
                "  [warn] {} present (a previous update did not finish) - the updater clears it; not a blocker",
                marker
            );
            println!("         clear it now with `hermes-update-guard quarantine --apply`");
            found = true;
        }
    }
    let qdir = home.join("backups").join("update-state-quarantine");
    if qdir.is_dir() {
        if let Ok(entries) = std::fs::read_dir(&qdir) {
            let mut dirs: Vec<_> = entries
                .filter_map(|e| e.ok())
                .filter(|e| e.path().is_dir())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect();
            dirs.sort();
            let detail = if dirs.is_empty() {
                String::new()
            } else {
                format!(" ({})", dirs.join(", "))
            };
            println!("  quarantine dir has {}{}", dirs.len(), detail);
        }
    }
    if !found {
        println!("  (no stale update markers)");
    }

    // interrupted-update receipts: a receipt still marked `running` is the exact
    // failure this tool exists for (a build step that dies mid-run and leaves a
    // stale receipt), and it is why every later launch retries the owed work.
    println!("\n[update receipts]");
    report_stale_receipts(home);

    // Desktop app is running (a blocker for the update). Probe every name the
    // app can have on this platform: the old hard-coded `.exe` answered
    // "absent" on a Linux host where the packaged app was running.
    match env::desktop_app_state() {
        env::ProcState::Running => {
            println!("\n[desktop app] RUNNING — update phase needs it closed")
        }
        env::ProcState::Absent => println!("\n[desktop app] not running"),
        env::ProcState::Unknown(why) => println!(
            "\n[desktop app] ! could not verify ({}) — treat as RUNNING",
            why
        ),
    }

    // A second installation leaves a second launcher, usually with the same
    // `Name=Hermes`; the menu then shows two icons and one starts a stale build.
    println!("\n[desktop launchers]");
    report_desktop_launchers();

    // provider drift status (read-only)
    println!("\n[provider surface drift]");
    drift_summary(home)?;

    // ---- context health -----------------------------------------------------
    // The transcript is a first-class health signal: a healthy DB can still be a
    // dying session. On 2026-10-19 the fleet carried 1,785 duplicate live rows
    // (2 active rows per message_uid) and 5.2x archive bloat - the actual cause
    // of the five-week "context too long" incident, invisible to a surface-only
    // tripwire.
    println!();
    let _ = crate::context_health::report(home)?;

    // A custom compression engine bypasses the built-in summariser. If the
    // summariser's route is also dead, the fleet cannot compress at all.
    println!("\n[compression engine]");
    let mut custom = false;
    for p in env::profiles(home) {
        if let Some(e) = crate::context_health::custom_compression_engine(home, &p) {
            println!(
                "  ! {}: custom engine '{}' (built-in summariser bypassed)",
                p, e
            );
            custom = true;
        }
    }
    if !custom {
        println!("  (built-in everywhere)");
    }

    // Readiness: how close is the host to the update's thermal start gate? The
    // update itself waits for <= start_c before heavy stages; showing the live
    // reading here lets the operator cool first instead of starting into a pause.
    let policy = crate::thermal::Policy::from_env();
    let thermal = crate::thermal::read();
    println!("\n[thermal]");
    match &thermal {
        Some((t, src)) => {
            println!("  Tctl   : {:.1} C ({})", t, src);
            println!("  gate   : {}", thermal_readiness(Some(*t), &policy));
            println!(
                "  policy : start <= {:.0} C, hot {:.0} C, wait {} s",
                policy.start_c, policy.hot_c, policy.wait_s
            );
        }
        None => {
            println!("  Tctl   : unavailable");
            println!("  gate   : {}", thermal_readiness(None, &policy));
        }
    }

    // gateway state (root)
    let gw = home.join("gateway_state.json");
    if gw.exists() {
        if let Ok(js) = serde_json::from_str::<serde_json::Value>(&std::fs::read_to_string(&gw)?) {
            let pid = js.get("pid").and_then(|v| v.as_u64()).unwrap_or(0);
            let st = js
                .get("gateway_state")
                .and_then(|v| v.as_str())
                .unwrap_or("?");
            let (line, active) = gateway_summary(&js, pid, st);
            println!("{}", line);
            if active > 0 {
                println!(
                    "  note   : {} active agent turn(s); the updater pauses the gateway and waits for in-flight turns",
                    active
                );
            }
        }
    }

    // Failed systemd user units are read-only context for the operator: a broken
    // bot/agent unit does not block a Hermes update, but it is part of readiness and
    // used to be visible only after something else failed. Linux-only; silent skip
    // where systemctl is not installed.
    println!("\n[systemd user]");
    match env::run_capture(
        Path::new("systemctl"),
        &["--user", "--failed", "--no-legend", "--plain"],
        None,
    ) {
        Ok((0, out)) => {
            let units = failed_user_units(&out);
            if units.is_empty() {
                println!("  no failed user units");
            } else {
                println!(
                    "  ! {} failed user unit(s): {}",
                    units.len(),
                    units.join(", ")
                );
                println!("  (readiness note, not an update gate: inspect with `systemctl --user status <unit>`)");
            }
        }
        Ok((code, _)) => println!("  ! `systemctl --user --failed` exited {code} - state unknown"),
        Err(_) => println!("  (systemctl not available - skipped)"),
    }

    // MCP readiness: an OAuth server whose token is expired or unregistered cannot
    // authenticate in a headless gateway, so every call to it fails. That was
    // ~1,200 error lines in one afternoon and it reads as a slow profile, not a
    // broken credential.
    println!("\n[mcp readiness]");
    // M1: if this section cannot run, say so and fail - an unreadable section is not a clean one.
    // `report` returns its own verdict (Ok(bad)); only an ERROR means the section could not run.
    let mcp_unreadable = match crate::mcpcheck::report(home) {
        Ok(_) => false,
        Err(e) => {
            println!("  [FAIL] MCP readiness could not be read: {e}");
            true
        }
    };

    if mcp_unreadable {
        return Err(anyhow::anyhow!(
            "an unreadable preflight section is not a clean preflight"
        ));
    }
    println!("\nPREFLIGHT DONE — see flags above.");
    Ok(())
}

/// Result of the read-only Hermes saved-state compatibility probe
/// (`hermes update --check-state-compat`, Hermes 1.1.0+).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StateCompat {
    /// Hermes is older than 1.1.0 and does not know the flag: skip, not a failure.
    Unsupported(String),
    Compatible {
        target: String,
        profiles: usize,
    },
    /// Exit 4 / compatible=false: the update must not start.
    Blocked {
        status: String,
        reason: String,
        details: Vec<String>,
    },
    /// The probe ran but gave no answer we can trust (or hermes is missing).
    Error(String),
}

impl StateCompat {
    /// The line the update gate refuses with, or None when the run may proceed.
    pub fn refusal(&self) -> Option<String> {
        match self {
            StateCompat::Unsupported(_) | StateCompat::Compatible { .. } => None,
            StateCompat::Blocked {
                status,
                reason,
                details,
            } => {
                let mut msg = format!(
                    "saved state is NOT compatible with this Hermes build (status={status})"
                );
                if !reason.trim().is_empty() {
                    msg.push_str(": ");
                    msg.push_str(reason.trim());
                }
                if let Some(first) = details.first() {
                    msg.push_str(" — ");
                    msg.push_str(first.trim());
                }
                Some(msg)
            }
            StateCompat::Error(why) => Some(format!(
                "saved-state compatibility UNKNOWN ({why}) - refusing to update against an unverified state"
            )),
        }
    }
}

/// Run `hermes update --check-state-compat` read-only and classify its answer.
pub fn check_state_compat(home: &Path) -> StateCompat {
    let Some(hermes) = env::resolve_hermes(home) else {
        return StateCompat::Error("cannot find the hermes CLI".to_string());
    };
    let (code, out) = env::run_capture_home(
        &hermes,
        &["update", "--check-state-compat"],
        None,
        Some(home),
    )
    .unwrap_or((
        -1,
        "failed to run hermes update --check-state-compat".to_string(),
    ));
    classify_state_compat(code, &out)
}

/// Pure classifier so the parser is testable without a Hermes install.
pub fn classify_state_compat(code: i32, output: &str) -> StateCompat {
    if let Some(v) = parse_state_compat_json(output) {
        let compatible = v
            .get("compatible")
            .and_then(|x| x.as_bool())
            .unwrap_or(false);
        let target = v
            .get("target")
            .and_then(|t| t.get("version"))
            .and_then(|x| x.as_str())
            .unwrap_or("unknown state version")
            .to_string();
        let profiles = v
            .get("profiles")
            .and_then(|p| p.as_array())
            .cloned()
            .unwrap_or_default();
        if compatible {
            return StateCompat::Compatible {
                target,
                profiles: profiles.len(),
            };
        }
        let status = v
            .get("status")
            .and_then(|x| x.as_str())
            .unwrap_or("blocked")
            .to_string();
        let mut reason = v
            .get("reason")
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .to_string();
        let mut details: Vec<String> = Vec::new();
        for p in &profiles {
            if p.get("compatible").and_then(|x| x.as_bool()) == Some(true) {
                continue;
            }
            let name = p
                .get("profile")
                .and_then(|x| x.as_str())
                .unwrap_or("(unknown profile)");
            let pstatus = p
                .get("status")
                .and_then(|x| x.as_str())
                .unwrap_or("unknown");
            let preason = p
                .get("reason")
                .and_then(|x| x.as_str())
                .unwrap_or("no reason given");
            let blocking: Vec<&str> = p
                .get("blocking_features")
                .and_then(|x| x.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_str()).collect())
                .unwrap_or_default();
            let feat = if blocking.is_empty() {
                String::new()
            } else {
                format!(" [blocking: {}]", blocking.join(", "))
            };
            details.push(format!("{name}: {pstatus} — {preason}{feat}"));
        }
        if details.is_empty() {
            if let Some(terr) = v
                .get("target")
                .and_then(|t| t.get("error"))
                .and_then(|x| x.as_str())
                .filter(|s| !s.is_empty())
            {
                details.push(format!("target: {terr}"));
            }
        }
        if reason.trim().is_empty() {
            reason = "Hermes reported saved-state incompatibility".to_string();
        }
        return StateCompat::Blocked {
            status,
            reason,
            details,
        };
    }
    let lower = output.to_lowercase();
    if code == 2
        && (lower.contains("unrecognized arguments")
            || lower.contains("invalid choice")
            || lower.contains("no such option"))
    {
        return StateCompat::Unsupported(
            "Hermes CLI has no --check-state-compat (Hermes < 1.1.0); skipped".to_string(),
        );
    }
    let first = output
        .lines()
        .map(str::trim)
        .find(|l| !l.is_empty())
        .unwrap_or("no output");
    let short: String = first.chars().take(160).collect();
    StateCompat::Error(format!("probe exit {code}: {short}"))
}

/// Parse the first JSON value in the combined stdout+stderr output. Hermes writes
/// warnings (e.g. dangling profile links) to stderr AFTER the JSON report, and
/// `run_capture_home` concatenates both streams, so trailing text is expected.
fn parse_state_compat_json(output: &str) -> Option<serde_json::Value> {
    let mut de = serde_json::Deserializer::from_str(output);
    let v = serde_json::Value::deserialize(&mut de).ok()?;
    (v.get("compatible").is_some() && v.get("profiles").is_some()).then_some(v)
}

fn print_state_compat(compat: &StateCompat) {
    match compat {
        StateCompat::Unsupported(why) => println!("  skipped: {why}"),
        StateCompat::Compatible { target, profiles } => {
            println!("  status : compatible");
            println!("  target : {target}");
            println!("  profiles: {profiles} checked, all compatible");
        }
        StateCompat::Blocked {
            status,
            reason,
            details,
        } => {
            println!("  status : {status} — saved state is NOT compatible with this build");
            if !reason.trim().is_empty() {
                println!("  reason : {}", reason.trim());
            }
            for l in details.iter().take(12) {
                println!("  ! {l}");
            }
            println!(
                "  update gate: REFUSES before backup - do not update this install until resolved"
            );
        }
        StateCompat::Error(why) => {
            println!("  status : UNKNOWN — {why}");
            println!("  update gate: REFUSES rather than update against an unverified state");
        }
    }
}

/// Extract the `stash@{N}` reference from a `git stash list` line.
pub(crate) fn stash_ref(line: &str) -> Option<&str> {
    let rf = line.split(':').next()?.trim();
    rf.starts_with("stash@{").then_some(rf)
}

/// True when `stash_applicability` proved the stash cannot restore anything.
/// Unreadable / untestable verdicts return false (fail-closed).
pub(crate) fn stash_is_obsolete(verdict: &str) -> bool {
    verdict.starts_with("OBSOLETE") || verdict.starts_with("empty patch")
}

/// Extract repo-relative paths from `git status --short` lines.
pub(crate) fn dirty_paths(status_lines: &[&str]) -> Vec<String> {
    let mut out: Vec<String> = status_lines
        .iter()
        .filter_map(|line| {
            // `XY path` or `XY old -> new`; strip the 2-char status + space prefix.
            let trimmed = line.trim_end();
            let raw = if trimmed.len() > 3 && trimmed.as_bytes()[2] == b' ' {
                &trimmed[3..]
            } else {
                trimmed.split_whitespace().last()?
            };
            let dest = raw.rsplit(" -> ").next().unwrap_or(raw).trim();
            let unquoted = dest.trim_matches('"');
            (!unquoted.is_empty()).then(|| unquoted.to_string())
        })
        .collect();
    out.sort();
    out.dedup();
    out
}

/// Which of `paths` does the local target commit ALSO modify relative to HEAD?
/// Returns empty if `target` is not yet in the local object store (preflight is
/// read-only and never fetches).
fn dirty_target_collisions(repo: &Path, target: &str, paths: &[String]) -> Vec<String> {
    if paths.is_empty() {
        return Vec::new();
    }
    let spec = format!("{target}^{{commit}}");
    if env::run_checked(Path::new("git"), &["cat-file", "-e", &spec], Some(repo)).is_err() {
        return Vec::new();
    }
    let mut args: Vec<&str> = vec!["diff", "--name-only", "HEAD", target, "--"];
    for p in paths {
        args.push(p.as_str());
    }
    match env::run_checked(Path::new("git"), &args, Some(repo)) {
        Ok((out, _)) => out
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .map(String::from)
            .collect(),
        Err(_) => Vec::new(),
    }
}

/// Human-readable lineage verdict for the read-only preflight.
/// Can this stash still restore anything?
///
/// The only honest test is the one the restore would run: feed the stash's patch
/// to `git apply --check`. A stash whose target file was deleted upstream reports
/// "obsolete" instead of counting as a restore point the operator can rely on.
pub(crate) fn stash_applicability(repo: &Path, reference: &str) -> String {
    let patch = match env::run_checked(
        Path::new("git"),
        &["stash", "show", "-p", reference],
        Some(repo),
    ) {
        Ok((p, _)) => p,
        Err(e) => return format!("cannot read this stash: {e}"),
    };
    if patch.trim().is_empty() {
        return "empty patch - nothing to restore".to_string();
    }
    match env::run_capture_stdin(
        Path::new("git"),
        &["apply", "--check", "-"],
        Some(repo),
        &patch,
    ) {
        Ok((code, out)) => classify_stash_apply(code, &out),
        Err(e) => format!("cannot test applicability: {e}"),
    }
}

/// Turn `git apply --check`'s answer into the sentence the operator needs.
fn classify_stash_apply(code: i32, out: &str) -> String {
    if code == 0 {
        return "applies cleanly".to_string();
    }
    let first = out
        .lines()
        .find(|l| l.contains("error:") || l.contains("No such file"))
        .map(|l| l.trim().to_string())
        .unwrap_or_else(|| "patch does not apply".to_string());
    format!("OBSOLETE (target missing or hunk superseded: {first})")
}

fn lineage_line(repo: &Path, tag: Option<&str>) -> String {
    use crate::lineage::Lineage;
    let Some(tag) = tag else {
        return "no release tag named by `hermes update --check`".to_string();
    };
    match crate::lineage::classify(repo, tag) {
        Ok(Lineage::TagMissing) => "release tag not fetched locally: run preflight after `git fetch --tags` or let update test it".to_string(),
        Ok(Lineage::UpToDate { .. }) => format!("HEAD is already at {tag}"),
        Ok(Lineage::FastForward { add, drop }) => {
            format!("fast-forward to {tag} (+{add} commit(s), {drop} dropped)")
        }
        Ok(Lineage::Rewind { add, drop }) => format!(
            "! {tag} is an ANCESTOR of HEAD: the update would REWIND ({add} added, {drop} dropped); it will BLOCK unless --allow-lineage-change"
        ),
        Ok(Lineage::Divergent { add, drop }) => format!(
            "! {tag} has DIVERGED from HEAD ({add} added, {drop} dropped); the update will BLOCK unless --allow-lineage-change"
        ),
        Err(e) => format!("cannot classify: {e}"),
    }
}

/// How far a DETACHED install is from the commit the update would install.
///
/// Never returns `n/a`: "unknown" and "up to date" are different answers, and the
/// old text collapsed them. If the target object is not in the local store the
/// honest answer is that the distance cannot be measured yet, with the reason.
fn detached_distance(repo: &Path, target: Option<&str>) -> String {
    let Some(t) = target else {
        return "unknown (detached; `hermes update --check` named no target commit)".to_string();
    };
    let spec = format!("{t}^{{commit}}");
    if env::run_checked(Path::new("git"), &["cat-file", "-e", &spec], Some(repo)).is_err() {
        return format!(
            "unknown (detached; target {t} is not in the local object store - `git fetch --tags` makes the distance visible)"
        );
    }
    match env::run_checked(
        Path::new("git"),
        &["rev-list", "--count", &format!("HEAD..{t}")],
        Some(repo),
    ) {
        Ok((out, _)) => {
            let n = out.trim();
            if n == "0" {
                format!("0 commits (detached AT the update target {t})")
            } else {
                format!("{n} commits (detached; distance to update target {t})")
            }
        }
        Err(_) => "unknown (detached; `git rev-list` failed)".to_string(),
    }
}

/// Scan `logs/update_receipts/*.json` for updates that never finished.
/// A receipt with `outcome == "running"` or `finished_at == null` means the last
/// update died mid-flight; hermes keeps retrying the work it owed on every
/// launch until a real `hermes update` completes it.
/// Returns one line per unfinished receipt.
pub fn stale_receipts(home: &Path) -> Vec<String> {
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
    let mut out: Vec<String> = Vec::new();
    for f in &files {
        let Ok(txt) = std::fs::read_to_string(f) else {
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
        let started = v.get("started_at").and_then(|x| x.as_str()).unwrap_or("?");
        let target = v
            .get("plan")
            .and_then(|p| p.get("expected_version"))
            .and_then(|x| x.as_str())
            .unwrap_or("?");
        let pid = v.get("pid").and_then(|x| x.as_u64()).unwrap_or(0);
        // Liveness decides the meaning: the same "running" receipt is either an
        // update in flight or a corpse from a kill. Reporting a dead pid as
        // "mid-flight" (as this did for a receipt from 2026-10-09) teaches the
        // operator to ignore the check.
        let liveness = match crate::env::pid_is(pid as u32, "hermes") {
            env::ProcState::Running => "pid LIVE - update in flight",
            env::ProcState::Absent => "pid dead - stale receipt, nothing in flight",
            env::ProcState::Unknown(_) => "pid unknown - cannot prove it dead",
        };
        out.push(format!(
            "{} : outcome={} finished_at=null (pid {}, {}, started {}, was pulling v{})",
            f.file_name().unwrap_or_default().to_string_lossy(),
            outcome,
            pid,
            liveness,
            started,
            target
        ));
    }
    out
}

fn report_stale_receipts(home: &Path) {
    let lines = stale_receipts(home);
    if lines.is_empty() {
        println!("  no receipt left in a running state");
    } else {
        for l in &lines {
            println!("  ! {}", l);
        }
        let live = lines.iter().filter(|l| l.contains("pid LIVE")).count();
        if live == 0 {
            println!(
                "  {} stale receipt(s), no live pid - history, not an update in flight",
                lines.len()
            );
        } else {
            println!(
                "  {} receipt(s) never finished, {} with a live pid - an update is genuinely in flight",
                lines.len(),
                live
            );
        }
    }
}

fn drift_summary(home: &Path) -> Result<()> {
    let surface = home.join("backups").join("provider-surface");
    let golden = surface.join("golden.json");
    let lk = surface.join("last-known");
    let baseline: Option<PathBuf> = if golden.exists() {
        Some(golden)
    } else if lk.is_dir() {
        Some(lk)
    } else {
        None
    };
    let Some(base) = baseline else {
        println!("  no golden/last-known baseline (run export first)");
        return Ok(());
    };
    let basef = base.clone();
    let lines = crate::drift::compare_against(home, &basef);
    if lines.is_empty() {
        println!("  all present profiles match baseline");
    } else {
        for l in &lines {
            println!("  ! {}", l.trim());
        }
        println!(
            "  {} profile(s) drifted",
            lines.iter().filter(|l| l.contains(" drifted vs ")).count()
        );
    }
    let missing = crate::drift::profiles_missing_from_baseline(home, &basef);
    if !missing.is_empty() {
        println!(
            "  ! {} live profile(s) have no baseline entry: {} — drift is not protecting them yet; run `export` then `bless`",
            missing.len(),
            missing.join(", ")
        );
    }
    Ok(())
}

/// Report every launcher that claims Hermes and warn when more than one is
/// visible. Read-only: it never edits or removes an entry.
fn report_desktop_launchers() {
    let launchers = env::desktop_launchers();
    if launchers.is_empty() {
        println!("  none found");
        return;
    }
    for l in &launchers {
        println!(
            "  {:<7} {:<6} {}  (Exec={})",
            if l.visible { "visible" } else { "hidden" },
            l.scope,
            l.path.display(),
            l.exec
        );
    }
    let visible = launchers.iter().filter(|l| l.visible).count();
    if visible > 1 {
        println!(
            "  ! {visible} visible entries claim Hermes Desktop - the launcher shows {visible} icons and one may start a stale install"
        );
        println!(
            "  ! keep one install: hide the stale entry (Hidden=true in ~/.local/share/applications) or remove the package that owns it"
        );
    }
}

#[cfg(test)]
mod tests {
    use super::classify_stash_apply;

    /// A stash that still applies is a real restore point.
    #[test]
    fn an_applicable_stash_says_so() {
        assert_eq!(classify_stash_apply(0, ""), "applies cleanly");
    }

    /// The 2026-11-17 case: the file the stash patched was deleted upstream, so the
    /// entry counted as a restore point while being unable to restore anything.
    #[test]
    fn a_stash_whose_target_is_gone_is_obsolete() {
        let out = "error: hermes_cli/copilot_auth.py: No such file or directory\n\
                   error: patch failed: hermes_cli/models_catalog_static.py:203";
        let verdict = classify_stash_apply(1, out);
        assert!(verdict.starts_with("OBSOLETE"), "got: {verdict}");
        assert!(verdict.contains("No such file"), "got: {verdict}");
    }

    /// A superseded hunk (file exists, context moved) is obsolete too, and the
    /// reason must be quoted rather than swallowed.
    #[test]
    fn a_superseded_hunk_is_obsolete_with_its_reason() {
        let verdict = classify_stash_apply(
            1,
            "error: patch failed: a.py:10\nerror: a.py: patch does not apply",
        );
        assert!(verdict.contains("patch failed"), "got: {verdict}");
    }

    #[test]
    fn stash_is_obsolete_only_for_proven_unapplicable_verdicts() {
        assert!(super::stash_is_obsolete(
            "OBSOLETE (target missing or hunk superseded: error: x)"
        ));
        assert!(super::stash_is_obsolete("empty patch - nothing to restore"));
        assert!(!super::stash_is_obsolete("applies cleanly"));
        assert!(
            !super::stash_is_obsolete("cannot read this stash: permission denied"),
            "fail-closed when a stash cannot be read"
        );
        assert_eq!(
            super::stash_ref("stash@{0}: On (no branch): hermes-update-autostash-20261104"),
            Some("stash@{0}")
        );
    }

    #[test]
    fn dirty_paths_extracts_modified_and_renamed_entries() {
        let lines = [
            " M hermes_cli/models_catalog_static.py",
            "R  old.py -> new/path.py",
            "MM \"quoted path.py\"",
        ];
        assert_eq!(
            super::dirty_paths(&lines),
            vec![
                "hermes_cli/models_catalog_static.py".to_string(),
                "new/path.py".to_string(),
                "quoted path.py".to_string(),
            ]
        );
    }
}
/// Every update-state marker in the home, whatever its exact name.
///
/// WHY A SCAN AND NOT A PAIR (measured 2026-11-06, 0.3.9, during the v0.22.7 -> v0.23.0 update): that run left
/// `.hermes-update-paused-gateways.lock` in the home, and this path named exactly two variants
/// (`.hermes-update-in-progress`, `.hermes-update-in-progress.lock`). The one file that was actually present
/// was invisible to preflight while it sat there, and the operator had to find it by hand. `quarantine`
/// already scans by prefix for this reason; the reporting paths now agree with it, so a marker introduced by
/// a future Hermes version is reported the first time it appears rather than never.
pub(crate) fn update_markers(home: &std::path::Path) -> Vec<String> {
    let mut out: Vec<String> = std::fs::read_dir(home)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .filter_map(|e| {
                    let name = e.file_name().to_string_lossy().into_owned();
                    let len = e.metadata().map(|m| m.len()).unwrap_or(0);
                    if name.starts_with(".hermes-update")
                        && !crate::quarantine::is_empty_lock_sidecar(&name, len)
                    {
                        Some(name)
                    } else {
                        None
                    }
                })
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// Readiness sentence for the update's thermal start gate.
fn thermal_readiness(tctl: Option<f64>, policy: &crate::thermal::Policy) -> String {
    if policy.ignore {
        return "not applied (HERMES_GUARD_IGNORE_THERMAL=1)".to_string();
    }
    match tctl {
        None => "not applied (no CPU package sensor on this host)".to_string(),
        Some(t) if t <= policy.start_c => format!(
            "ready at {:.1} C (start gate <= {:.0} C)",
            t, policy.start_c
        ),
        Some(t) => format!(
            "update will wait at {:.1} C for <= {:.0} C (up to {} s)",
            t, policy.start_c, policy.wait_s
        ),
    }
}

/// One-line gateway readiness summary plus active turn count from gateway_state.json.
fn gateway_summary(js: &serde_json::Value, pid: u64, state: &str) -> (String, u64) {
    let active = js
        .get("active_agents")
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let count = |key: &str| {
        js.get(key)
            .and_then(|v| {
                v.as_array()
                    .map(|a| a.len() as u64)
                    .or_else(|| v.as_object().map(|o| o.len() as u64))
            })
            .unwrap_or(0)
    };
    let served = count("served_profiles");
    let parked = count("parked_profiles");
    let line = format!(
        "[gateway] pid={} state={} active_agents={} served={} parked={}",
        pid, state, active, served, parked
    );
    (line, active)
}

/// Unit names from `systemctl --user --failed --no-legend --plain` (first column).
pub(crate) fn failed_user_units(output: &str) -> Vec<String> {
    output
        .lines()
        .filter_map(|l| {
            let mut parts = l.split_whitespace();
            let unit = parts.next()?;
            let _load = parts.next()?;
            let active = parts.next()?;
            (active == "failed").then(|| unit.to_string())
        })
        .collect()
}

#[cfg(test)]
mod readiness_tests {
    use super::*;

    #[test]
    fn thermal_readiness_reports_ready_wait_ignored_and_missing() {
        let mut p = crate::thermal::Policy {
            start_c: 65.0,
            hot_c: 78.0,
            wait_s: 600,
            ignore: false,
        };
        assert!(thermal_readiness(Some(55.0), &p).contains("ready"));
        assert!(thermal_readiness(Some(72.0), &p).contains("will wait"));
        assert!(thermal_readiness(None, &p).contains("no CPU package sensor"));
        p.ignore = true;
        assert!(thermal_readiness(Some(72.0), &p).contains("IGNORE_THERMAL"));
    }

    #[test]
    fn gateway_summary_counts_agents_and_profiles() {
        let js = serde_json::json!({
            "active_agents": 2,
            "served_profiles": ["default", "work"],
            "parked_profiles": {"vot": "reason"}
        });
        let (line, active) = gateway_summary(&js, 1446, "running");
        assert_eq!(active, 2);
        assert!(line.contains("pid=1446 state=running active_agents=2 served=2 parked=1"));
        let empty = serde_json::json!({});
        let (line, active) = gateway_summary(&empty, 1, "running");
        assert_eq!(active, 0);
        assert!(line.contains("active_agents=0 served=0 parked=0"));
    }

    #[test]
    fn failed_user_units_reads_names_and_ignores_noise() {
        let out = "agent-stack.service loaded failed failed EVO-X2 agents\n\
                   agent-stack-verdict.timer loaded failed failed timer\n\
                   oops.service loaded inactive dead\n\
                   not-a-unit header\n";
        assert_eq!(
            failed_user_units(out),
            vec![
                "agent-stack.service".to_string(),
                "agent-stack-verdict.timer".to_string()
            ]
        );
        assert!(failed_user_units("").is_empty());
    }
}

#[cfg(test)]
mod state_compat_tests {
    use super::*;

    #[test]
    fn compatible_json_with_trailing_stderr_warning_is_parsed() {
        let out = r#"{
          "schema": 1,
          "compatible": true,
          "status": "compatible",
          "stop_class": null,
          "target": {"state": "ok", "version": "state-35+4a762afe", "schema_version": 35},
          "profiles": [
            {"profile": "default", "status": "compatible", "compatible": true},
            {"profile": "work", "status": "compatible", "compatible": true}
          ]
        }
        warning: some dangling profile link"#;
        let got = classify_state_compat(0, out);
        assert_eq!(
            got,
            StateCompat::Compatible {
                target: "state-35+4a762afe".to_string(),
                profiles: 2
            }
        );
        assert!(got.refusal().is_none());
    }

    #[test]
    fn incompatible_json_exit_4_blocks_and_names_the_profile() {
        let out = r#"{
          "compatible": false,
          "status": "blocked",
          "reason": "saved state uses features this build cannot read",
          "target": {"version": "state-36+deadbeef"},
          "profiles": [
            {"profile": "default", "status": "compatible", "compatible": true},
            {"profile": "vot", "status": "blocked", "compatible": false,
             "reason": "target drops a feature", "blocking_features": ["worker_receipt", "deferred_pick"]}
          ]
        }"#;
        let got = classify_state_compat(4, out);
        match &got {
            StateCompat::Blocked {
                status, details, ..
            } => {
                assert_eq!(status, "blocked");
                assert!(details[0].contains("vot: blocked"));
                assert!(details[0].contains("worker_receipt"));
            }
            other => panic!("expected Blocked, got {other:?}"),
        }
        let refusal = got.refusal().expect("blocked must refuse");
        assert!(refusal.contains("NOT compatible"));
        assert!(refusal.contains("vot"));
    }

    #[test]
    fn old_hermes_argparse_error_is_skipped_not_failed() {
        let out = "usage: hermes update [-h] [--check] ...\nhermes update: error: unrecognized arguments: --check-state-compat\n";
        let got = classify_state_compat(2, out);
        assert!(matches!(got, StateCompat::Unsupported(_)), "{got:?}");
        assert!(got.refusal().is_none(), "older Hermes must still update");
    }

    #[test]
    fn missing_or_garbled_output_is_unknown_and_refuses() {
        for (code, out) in [(1, ""), (0, "not json at all"), (4, "")] {
            let got = classify_state_compat(code, out);
            assert!(
                matches!(got, StateCompat::Error(_)),
                "{code} {out:?}: {got:?}"
            );
            assert!(got.refusal().is_some());
        }
    }
}

#[cfg(test)]
mod marker_scan_tests {
    use super::update_markers;

    /// Positive control: a real leftover marker (a pid-bearing file) is found.
    /// Negative control: an unrelated dotfile is not, and the producer's EMPTY
    /// `.lock` mutex sidecar is not a marker either - it is recreated by any
    /// process that judges the marker and its own contract says never delete it.
    #[test]
    fn finds_the_leftover_and_ignores_neighbours() {
        let d = std::env::temp_dir().join(format!("hug-markers-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join(".hermes-update-paused-gateways.lock"), "").unwrap();
        std::fs::write(d.join(".hermes-update-in-progress.lock"), "").unwrap();
        std::fs::write(d.join(".hermes-update-in-progress"), "27224\n1791896026\n").unwrap();
        std::fs::write(d.join(".hermes-update-legacy.lock"), "27224\n").unwrap();
        std::fs::write(d.join(".env"), "X=1\n").unwrap();
        let found = update_markers(&d);
        assert!(
            found.contains(&".hermes-update-in-progress".to_string()),
            "{found:?}"
        );
        assert!(
            found.contains(&".hermes-update-legacy.lock".to_string()),
            "a non-empty .lock is still a marker: {found:?}"
        );
        assert!(
            !found.contains(&".hermes-update-in-progress.lock".to_string()),
            "the empty mutex sidecar must not be reported: {found:?}"
        );
        assert!(
            !found.iter().any(|n| n == ".env"),
            "unrelated dotfile reported: {found:?}"
        );
        assert_eq!(found.len(), 2, "{found:?}");
        let _ = std::fs::remove_dir_all(&d);
    }
}
