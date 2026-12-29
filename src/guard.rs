use anyhow::{bail, Result};
use std::path::Path;

use crate::backup;
use crate::config::Config;
use crate::drift;
use crate::env;
use crate::lineage;
use crate::state::{RunLock, RunState, StageState};
use crate::{builds, contain, thermal};

/// The `update` flags that are not part of the shared [`Config`].
#[derive(Debug, Clone, Default)]
pub struct UpdateOpts {
    pub close_desktop: bool,
    pub skip_preflight: bool,
    pub detached: bool,
    pub channel: Option<String>,
    pub dashboard: bool,
    /// Start although the live provider surface already differs from golden.json.
    pub allow_drift: bool,
}

/// Full guarded update: preflight -> drift export -> WAL-safe backup -> hermes update --yes -> verify.
///
/// Writes `backups/guard-run.json` at every stage transition so `watch` can render
/// the run live without touching the updater.
pub fn run(home: &Path, opts: &UpdateOpts, cfg: &Config) -> Result<()> {
    if opts.detached {
        return spawn_detached(home, opts, cfg);
    }

    crate::vibe::print_compact(env!("CARGO_PKG_VERSION"));
    println!("== HERMES UPDATE GUARDIAN ==");

    // Before anything is written: the loser must not touch the live run's record.
    let _lock = RunLock::acquire(home)?;
    // A detached parent already archived the previous run and created THIS
    // run's log before spawning us; archiving again here (while guard-run.json
    // still names the old run) would move the live log over its history entry
    // and leave log_path pointing at a file that does not exist.
    let detached_child = std::env::var_os(crate::state::LOG_ENV).is_some();
    crate::state::archive_previous_for_run(home, detached_child);

    let mut st = RunState::new(home, env!("CARGO_PKG_VERSION"));
    st.seed_profiles(&env::profiles(home));
    let _ = st.write(home);

    // Open the watch window only now: the state file exists, so it renders THIS
    // run instead of the previous one. Optional by construction — an update must
    // never depend on a GUI being present or startable.
    if opts.dashboard {
        match start_dashboard(home) {
            Some(p) => println!("  dashboard : \"{}\" - live view", p.display()),
            None => println!(
                "  dashboard : not built (cd dashboard && cargo build --release) - terminal views still work"
            ),
        }
    }

    let result = run_stages(home, opts, &mut st, cfg);
    if let Err(e) = &result {
        // Every early exit must leave a reason and a failed stage behind. Several
        // `?` paths (lineage, backup, export) returned with neither, so the record
        // said exit 1 with a stage still `active` and an empty blocker list.
        let active = st
            .stages
            .iter()
            .find(|s| matches!(s.state, StageState::Active))
            .map(|s| s.name.clone());
        if let Some(name) = active {
            st.stage(&name, StageState::Failed);
        }
        if st.blockers.is_empty() {
            let first = e.to_string();
            st.blocker(first.lines().next().unwrap_or("update failed"));
        }
    }
    st.thermal_peak_c = contain::peak_c();
    if let Some(p) = st.thermal_peak_c {
        println!("  hottest CPU package reading during this run: {p:.0} C");
    }

    st.finish(if result.is_ok() { 0 } else { 1 });
    let _ = st.write(home);
    result
}

fn run_stages(home: &Path, opts: &UpdateOpts, st: &mut RunState, cfg: &Config) -> Result<()> {
    // ---- PREFLIGHT ---------------------------------------------------------
    st.stage("preflight", StageState::Active);
    let _ = st.write(home);

    if !opts.skip_preflight {
        println!("\n-- PREFLIGHT GATE --");
        drift_gate(home, opts, st)?;

        // Hermes 1.1.0+ saved-state compatibility: an incompatible/unverified
        // state is refused before backup or gateway pause. Older CLIs that do
        // not know the flag are skipped (Unsupported), not treated as failed.
        let compat = crate::preflight::check_state_compat(home);
        if let Some(msg) = compat.refusal() {
            println!("  state compatibility: {}", msg);
            st.blocker(&msg);
            st.stage("preflight", StageState::Failed);
            let _ = st.write(home);
            bail!("{}", msg);
        }
        match &compat {
            crate::preflight::StateCompat::Compatible { target, profiles } => {
                println!("  state compatibility: compatible ({target}, {profiles} profiles)");
            }
            crate::preflight::StateCompat::Unsupported(why) => {
                println!("  state compatibility: skipped ({why})");
            }
            _ => {}
        }

        // --list-venv-holders exits 3 when holders are present, so the probe's
        // exit code is part of the answer, not an error to be discarded. An
        // unparseable answer (hermes is mid-update) counts as held.
        let (holders, vexit, parsed) = env::venv_holders_probe(home);
        if !parsed || !holders.is_empty() || vexit == 3 {
            let msg = if !parsed {
                format!("venv state UNKNOWN (probe exit {vexit}) - treat as held")
            } else {
                format!("venv held by {} (probe exit {vexit})", holders.join(", "))
            };
            st.blocker(&msg);
            st.stage("preflight", StageState::Failed);
            let _ = st.write(home);
            bail!(
                "{} - update would refuse or strand the install. Stop them first.",
                msg
            );
        }

        // Tri-state: `Unknown` (probe broken) is NOT "closed". The old bool
        // probe answered false on any error, so a broken tool let the update run
        // while the app still held every profile's state.db.
        //
        // The probe covers every name the app runs under on this platform; a
        // Windows-only image name made the whole gate a no-op on Linux.
        match env::desktop_app_state() {
            env::ProcState::Absent => println!("  Desktop app not running"),
            env::ProcState::Unknown(why) => {
                let msg = format!(
                    "cannot verify whether the Desktop app is running ({why}) - treating it as RUNNING"
                );
                st.blocker(&msg);
                st.stage("preflight", StageState::Failed);
                let _ = st.write(home);
                bail!("{}", msg);
            }
            env::ProcState::Running if !opts.close_desktop => {
                st.blocker("Desktop app is RUNNING (pass --close-desktop)");
                st.stage("preflight", StageState::Failed);
                let _ = st.write(home);
                bail!("Desktop app is RUNNING - pass --close-desktop or close it manually");
            }
            env::ProcState::Running => {
                println!("  Desktop app running - closing it (graceful, then forced)...");
                let report = match env::close_desktop_app(
                    std::time::Duration::from_secs(8),
                    std::time::Duration::from_secs(12),
                ) {
                    Ok(r) => r,
                    Err(e) => {
                        let msg = format!("failed to close the Desktop app: {e}");
                        st.blocker(&msg);
                        st.stage("preflight", StageState::Failed);
                        let _ = st.write(home);
                        bail!("{}", msg);
                    }
                };
                if !report.closed {
                    let pids = if report.survivors.is_empty() {
                        "pids unknown".to_string()
                    } else {
                        format!("pids {:?}", report.survivors)
                    };
                    let msg = format!(
                        "Desktop app {} ({}) - close it from the tray and re-run; an app that respawns itself cannot be killed from here",
                        report.detail, pids
                    );
                    st.blocker(&msg);
                    st.stage("preflight", StageState::Failed);
                    let _ = st.write(home);
                    bail!("{}", msg);
                }
                println!("  Desktop app {}", report.detail);
            }
        }

        // Same prefix scan as preflight (2026-11-06): a fixed pair missed
        // `.hermes-update-paused-gateways.lock`, which the update left behind.
        for m in crate::preflight::update_markers(home) {
            if home.join(&m).exists() {
                // A leftover marker is a warning, not a refusal: hermes quarantines
                // these itself, and blocking on them strands an install forever.
                println!(
                    "  [warn] stale marker {} present - previous update did not finish",
                    m
                );
                st.warn(&format!("stale marker {m}"));
            }
        }
        let no_cfg = env::profiles_without_config(home);
        if !no_cfg.is_empty() {
            println!(
                "  [warn] {} profile dir(s) have no config.yaml: {}",
                no_cfg.len(),
                no_cfg.join(", ")
            );
            st.warn(&format!("{} profile(s) without config.yaml", no_cfg.len()));
        }

        let stale = crate::preflight::stale_receipts(home);
        if !stale.is_empty() {
            let live = stale.iter().filter(|l| l.contains("pid LIVE")).count();
            if live == 0 {
                // One line, not one per receipt. Three dead receipts from a week
                // ago are history; printing them in full every run teaches the
                // reader to skip exactly the band that matters.
                println!(
                    "  [warn] {} stale receipt(s), dead pids, history, not in flight",
                    stale.len()
                );
                println!("         clear with `hermes-update-guard quarantine --receipts --apply`");
            } else {
                // This said "finish it first" and then carried on, starting a second
                // updater on a checkout the first one was still writing.
                for s in stale.iter().filter(|l| l.contains("pid LIVE")).take(3) {
                    println!("         {s}");
                }
                bail!("{live} update receipt(s) belong to a LIVE updater - let it finish first");
            }
            // A dead-pid receipt never stops the update, so it is a warning.
            st.warn(&format!("{} unfinished update receipt(s)", stale.len()));
        }
        // Last: closing the desktop app is itself a large part of cooling the host.
        thermal_gate(st)?;
        println!("  preflight gate passed");
    } else {
        println!("  preflight gate SKIPPED (--skip-preflight)");
        st.warn("preflight SKIPPED (--skip-preflight)");
    }
    st.stage("preflight", StageState::Done);
    let _ = st.write(home);

    // ---- EXPORT ------------------------------------------------------------
    st.stage("export", StageState::Active);
    let _ = st.write(home);
    println!("\n-- DRIFT EXPORT (pre-update) --");
    drift::export(home)?;
    st.stage("export", StageState::Done);
    let _ = st.write(home);

    // ---- BACKUP ------------------------------------------------------------
    st.stage("backup", StageState::Active);
    let _ = st.write(home);
    // ---- TAG PREFETCH ------------------------------------------------------
    // Hermes refreshes its tags during `update` on a 30 s budget. On this machine
    // that timed out, so it derived the version label from stale tags
    // (v0.22.2+3030 while the tree WAS the v0.22.4 commit) and warned the label
    // might be stale. The backup below takes minutes; fetching tags now makes
    // Hermes' own refresh a no-op.
    prefetch_tags(home);

    println!("\n-- WAL-SAFE BACKUP --");
    let backup_dir = {
        let mut on_db = |profile: &str, ok: bool| {
            st.profile(
                profile,
                if ok {
                    StageState::Done
                } else {
                    StageState::Failed
                },
                if ok {
                    "state.db verified"
                } else {
                    "state.db FAILED"
                },
            );
            let _ = st.write(home);
        };
        backup::run_with(home, false, cfg, &mut on_db)?
    };
    st.stage("backup", StageState::Done);
    let _ = st.write(home);

    // Snapshot the fleet's log signatures BEFORE the update. The verify step then
    // reports which error signatures are NEW, so a regression is attributed to this
    // update instead of guessed at afterwards (the same trick that made the
    // context-health verdict honest).
    match crate::logsignals::snapshot(home) {
        Ok(p) => println!("  log-signal snapshot: {}", p.display()),
        Err(e) => println!("  ! log-signal snapshot failed: {}", e),
    }

    // ---- LINEAGE GATE -----------------------------------------------------
    // The selected release must move the checkout FORWARD. On this machine HEAD
    // is a canary checkout 112 commits past v0.22.5 and stable offers v0.22.7,
    // an ANCESTOR of HEAD: updated blindly the resolver would walk the tree
    // backwards 1,075 commits and call it an update.
    lineage_gate(home, cfg)?;

    // ---- UPDATE ------------------------------------------------------------
    // Capture the fleet's context health BEFORE the update. `verify` compares
    // against it, so a transcript that was already broken is reported as
    // pre-existing instead of being blamed on the update.
    st.health_before = Some(crate::context_health::summarize(home));
    if let Some(hb) = &st.health_before {
        println!(
            "  context health before update: dup_uids={} max_bloat={:.1}x stuck={} at_risk={}",
            hb.dup_uids, hb.max_bloat, hb.stuck, hb.at_risk
        );
    }
    st.stage("update", StageState::Active);
    let _ = st.write(home);
    println!("\n-- HERMES UPDATE --");
    let hermes = match env::resolve_hermes(home) {
        Some(p) => p,
        None => {
            st.blocker("no hermes CLI found");
            st.stage("update", StageState::Failed);
            let _ = st.write(home);
            bail!("no hermes CLI found (venv, PATH, ~/.local/bin, /usr/local/bin) - cannot update")
        }
    };
    println!("  using {}", hermes.display());
    if !opts.skip_preflight {
        // The backup just read and hashed gigabytes: cool down again before the builds.
        thermal_gate(st)?;
    }
    // --channel is a TRANSIENT override for this run only (hermes keeps the
    // persisted channel untouched), so a guarded run can pull the newest main
    // without silently moving the install off its release channel.
    let mut upd_args: Vec<&str> = vec!["update", "--yes"];
    if let Some(ch) = opts.channel.as_deref() {
        println!("  channel override for this run only: {}", ch);
        upd_args.push("--channel");
        upd_args.push(ch);
    }
    let update = || {
        let mut slim = builds::Slimmer::default();
        env::run_stream_home(&hermes, &upd_args, home, &mut |line| {
            if let Some(l) = slim.line(line) {
                println!("{l}");
            }
        })
    };
    let (mut code, mut out) = update()?;

    // M2 (2026-10-26 audit): on the stale-ref / channel-resolution class, refresh the refs once and
    // retry ONCE. Refreshed, never retried blind - if the refresh itself fails we refuse and say so,
    // because a retry from a still-stale cache only produces the same failure.
    if code != 0 && is_stale_ref(&out) {
        let repo = home.join("hermes-agent");
        let repo_s = repo.to_string_lossy().into_owned();
        println!("\n  stale ref detected - refreshing refs, then retrying the update ONCE");
        let (fc, fout) = env::run_capture(
            std::path::Path::new("git"),
            &["-C", &repo_s, "fetch", "origin", "--tags", "--prune"],
            None,
        )?;
        if !fout.trim().is_empty() {
            println!("  fetch: {}", fout.trim());
        }
        if fc == 0 {
            (code, out) = update()?;
        } else {
            println!("  ! ref refresh failed (exit {fc}) - refusing rather than retrying blind");
        }
    }

    if code != 0 {
        println!("\n*** UPDATE FAILED (exit {}) ***", code);
        println!("    backup retained at: {}", backup_dir.display());
        println!("    run `hermes-update-guard verify` only after you restore/harden");
        st.blocker(&format!("hermes update failed (exit {code})"));
        st.stage("update", StageState::Failed);
        let _ = st.write(home);
        return Err(anyhow::anyhow!(
            "hermes update failed (exit {}) - backup at {} for restore",
            code,
            backup_dir.display()
        ));
    }
    println!("  hermes update exit 0");
    retry_killed_build(home, st, &out, update)?;
    st.stage("update", StageState::Done);
    let _ = st.write(home);

    // ---- GATEWAY RECOVERY --------------------------------------------------
    // The updater stops the gateway to swap the code, and it REFUSES to restart
    // it when the checkout has a locally modified file ("git left half-written").
    // The result is an install whose gateway is DOWN - the single most common
    // post-update failure, and the reason "the update succeeded but Hermes is
    // dead" kept happening. Recover it here, then verify.
    println!("\n-- GATEWAY RECOVERY --");
    // The updater restarts the gateway asynchronously, and its own `--replace`
    // can kill the process it just started: a single "alive" read was true at
    // 20:44:33 and stale 18 seconds later. One pid has to survive two probes.
    if crate::verify::gateway_status(home).is_none() {
        println!("  no gateway_state.json - nothing to recover");
    } else if let Some(pid) = settle_gateway(home, std::time::Duration::from_secs(90)) {
        println!("  gateway stable (pid={})", pid);
    } else {
        let down = crate::verify::gateway_status(home)
            .map(|g| g.pid)
            .unwrap_or(0);
        println!("  gateway pid {} did not settle - restarting it", down);
        // Down then recovered is a warning: the run continues and verify re-checks.
        st.warn(&format!("gateway pid {} was down after the update", down));
        if let Some(h) = env::resolve_hermes(home) {
            // DETACHED, never waited on: where no gateway service exists,
            // `gateway restart` runs the gateway in the foreground and never
            // returns. Waiting for it hung a whole run on vot (15+ min, killed by
            // hand). The banner is not a result worth capturing; the pid is.
            match env::spawn_detached(&h, &["gateway", "restart"], Some(home)) {
                Ok(pid) => println!("  started `hermes gateway restart` (pid {pid}, detached)"),
                Err(e) => println!("  ! could not start `hermes gateway restart`: {e}"),
            }
        }
        // A real gateway boot measured ~78 s on this machine; the old 15 s
        // budget could never have seen one, so "failed to restart" was noise.
        match settle_gateway(home, std::time::Duration::from_secs(120)) {
            Some(pid) => println!("  gateway back up (pid={})", pid),
            None => println!("  ! gateway did not come back within 120s - verify will fail"),
        }
    }
    let _ = st.write(home);

    // ---- VERIFY ------------------------------------------------------------
    st.stage("verify", StageState::Active);
    let _ = st.write(home);
    println!("\n-- POST-UPDATE VERIFY --");
    let verified = crate::verify::run(home, cfg);
    match &verified {
        Ok(()) => st.stage("verify", StageState::Done),
        Err(e) => {
            st.stage("verify", StageState::Failed);
            st.blocker(&format!("verify: {e}"));
        }
    }
    let _ = st.write(home);
    verified?;

    println!(
        "\nUPDATE FLOW COMPLETE - backup at {}",
        backup_dir.display()
    );
    Ok(())
}

/// Refuse to start a heavy stage on a hot host (see `thermal`).
fn thermal_gate(st: &mut RunState) -> Result<()> {
    let policy = thermal::Policy::from_env();
    match thermal::wait_until_cool(&policy) {
        thermal::Gate::NotApplied(why) => println!("  thermal gate not applied: {why}"),
        thermal::Gate::Cool { tctl_c, waited_s } => {
            println!("  thermal: {tctl_c:.0} C (waited {waited_s} s)");
        }
        thermal::Gate::TooHot { tctl_c, waited_s } => {
            let msg = format!(
                "host is too hot to start: {tctl_c:.0} C after {waited_s} s, needs {:.0} C - stop the heavy load and retry",
                policy.start_c
            );
            st.blocker(&msg);
            bail!("{}", msg);
        }
    }
    Ok(())
}

/// Refuse to update over provider drift nobody approved.
///
/// `verify` measures against golden.json, so a surface that already differs makes the
/// run end in `VERIFY: FAIL` whatever the update does. On 2026-12-19 that was 46 lines
/// of deliberate config changes, and they hid two builds that really had failed.
fn drift_gate(home: &Path, opts: &UpdateOpts, st: &mut RunState) -> Result<()> {
    let golden = home.join("backups/provider-surface/golden.json");
    if !golden.is_file() {
        println!("  no approved provider baseline yet (`hermes-update-guard bless` sets one)");
        return Ok(());
    }
    let lines = drift::compare_against(home, &golden);
    if lines.is_empty() {
        println!("  provider surface matches the approved baseline");
        return Ok(());
    }
    let msg = format!(
        "{} provider drift line(s) already exist before the update",
        lines.len()
    );
    if opts.allow_drift {
        println!("  [warn] {msg} (--allow-drift)");
        st.warn(&msg);
        return Ok(());
    }
    for l in lines.iter().take(6) {
        println!("  {}", l.trim());
    }
    let msg = format!(
        "{msg} - review `hermes-update-guard diff`, then `export` + `bless` if intended, or pass --allow-drift"
    );
    st.blocker(&msg);
    bail!("{}", msg);
}

/// `hermes update` exits 0 when a build fails: the code moved, the build is "owed".
/// Re-running it is Hermes' documented way to finish owed work, but only a build that
/// was KILLED can succeed on a second try; a compile error would just fail again.
fn retry_killed_build(
    home: &Path,
    st: &mut RunState,
    out: &str,
    update: impl Fn() -> Result<(i32, String)>,
) -> Result<()> {
    if !builds::newest_shortfall(home).is_some_and(|s| s.build) {
        return Ok(());
    }
    if !builds::was_killed(out) {
        println!("  ! the updater's build failed - verify reports which product is stale");
        st.warn("the updater's build failed");
        return Ok(());
    }
    println!("\n  a build was KILLED (out of memory or a thermal watchdog) - cooling down, then finishing it ONCE");
    st.warn("a build was killed during the update; retried once");
    let _ = st.write(home);
    if let thermal::Gate::TooHot { tctl_c, .. } =
        thermal::wait_until_cool(&thermal::Policy::from_env())
    {
        println!("  ! still {tctl_c:.0} C - not retrying; verify will report the owed build");
        return Ok(());
    }
    let (code, _) = update()?;
    println!("  build retry: hermes update exit {code}");
    Ok(())
}

/// Classify the move to the selected release and block a rewind or a divergence.
///
/// Read-only: it runs `hermes update --check` and `git` only. A tag that is not in
/// the local object store is a note, not a refusal: the update's own fetch can
/// still bring it, and blocking on an unfetched tag would strand every install.
fn lineage_gate(home: &Path, cfg: &Config) -> Result<()> {
    println!("\n-- LINEAGE GATE --");
    let Some(hermes) = env::resolve_hermes(home) else {
        println!("  no hermes CLI found - gate skipped");
        return Ok(());
    };
    let (_, check) = env::run_capture_home(&hermes, &["update", "--check"], None, Some(home))
        .unwrap_or((-1, String::new()));
    let Some(tag) = lineage::parse_target_tag(&check) else {
        println!("  `hermes update --check` named no release tag - gate skipped");
        return Ok(());
    };
    let repo = home.join("hermes-agent");
    if !repo.join(".git").exists() {
        println!("  no git checkout at {} - gate skipped", repo.display());
        return Ok(());
    }
    println!("  target release: {}", tag);

    match lineage::classify(&repo, &tag)? {
        lineage::Lineage::TagMissing => println!(
            "  release tag not fetched locally: run preflight after `git fetch --tags` or let update test it"
        ),
        lineage::Lineage::UpToDate { .. } => {
            println!("  ok HEAD is already at {} - no move", tag)
        }
        lineage::Lineage::FastForward { add, drop } => println!(
            "  ok fast-forward: {} commit(s) added, {} dropped",
            add, drop
        ),
        lineage::Lineage::Rewind { add, drop } => {
            let verdict = "is an ANCESTOR of HEAD: updating would REWIND the install";
            if cfg.allow_lineage_change {
                println!("  ! {}", lineage_message(&repo, &tag, verdict, add, drop));
                println!("  --allow-lineage-change: proceeding anyway");
            } else {
                bail!("{}", lineage_message(&repo, &tag, verdict, add, drop));
            }
        }
        lineage::Lineage::Divergent { add, drop } => {
            let verdict = "has DIVERGED from HEAD: neither history contains the other";
            if cfg.allow_lineage_change {
                println!("  ! {}", lineage_message(&repo, &tag, verdict, add, drop));
                println!("  --allow-lineage-change: proceeding anyway");
            } else {
                bail!("{}", lineage_message(&repo, &tag, verdict, add, drop));
            }
        }
    }
    Ok(())
}

fn lineage_message(repo: &Path, tag: &str, verdict: &str, add: u64, drop: u64) -> String {
    format!(
        "lineage: BLOCKED - {tag} {verdict}\n  \
         HEAD     : {}\n  \
         target   : {tag}\n  \
         commits  : {add} to add, {drop} to drop\n  \
         ways out : pass --allow-lineage-change to proceed anyway, or switch to the channel that matches this checkout",
        lineage::describe(repo)
    )
}

/// Where the dashboard lives, if it has been built. The window is optional, so
/// this never fails a run — it only decides what to print.
fn dashboard_exe() -> Option<std::path::PathBuf> {
    let name = if cfg!(windows) {
        "hermes-guard-dashboard.exe"
    } else {
        "hermes-guard-dashboard"
    };
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            let c = dir.join(name);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    if let Ok(path) = std::env::var("PATH") {
        for d in std::env::split_paths(&path) {
            let c = d.join(name);
            if c.is_file() {
                return Some(c);
            }
        }
    }
    None
}

/// Does an update failure look like the STALE-REF / channel-resolution class?
///
/// M2 (2026-10-26 audit). A stale remote-tracking ref makes the channel resolver compare against a
/// cached value and fail with `Could not resolve the stable source channel` while the local tree is
/// fine - a green preflight does not rule it out. The repair is a REF REFRESH, not a blind retry.
fn is_stale_ref(out: &str) -> bool {
    out.contains("Could not resolve the stable source channel")
        || out.contains("not our ref")
        || out.contains("upload-pack")
}

/// Refresh the checkout's tags in the background.
///
/// Not waited on: a slow fetch must never delay an update, and by the time the
/// backup stage ends it has had minutes to finish. Failure is a note, not a
/// blocker - `verify` still compares code_sha, which is the fact that matters.
fn prefetch_tags(home: &Path) {
    use std::process::Stdio;

    let repo = home.join("hermes-agent");
    if !repo.join(".git").exists() {
        return;
    }
    let spawned = std::process::Command::new("git")
        .arg("-C")
        .arg(&repo)
        .args([
            "-c",
            "gc.autoDetach=false",
            "fetch",
            "--tags",
            "--quiet",
            "origin",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn();
    match spawned {
        Ok(_) => {
            println!("  tags: refreshing in the background (hermes' own fetch has a 30s budget)")
        }
        Err(_) => {
            println!("  tags: could not start `git fetch --tags` - the version label may be stale")
        }
    }
}

/// Return a gateway pid only once the SAME pid is alive on two probes.
///
/// "Alive right now" is not a verdict: the updater replaces its own gateway,
/// and a process observed at one instant can be gone seconds later. Two probes
/// 8 s apart turn a snapshot into a (short) observation.
fn settle_gateway(home: &Path, budget: std::time::Duration) -> Option<u32> {
    let start = std::time::Instant::now();
    let mut seen: Option<u32> = None;
    while start.elapsed() < budget {
        match crate::verify::gateway_status(home) {
            Some(g) if matches!(env::pid_running(g.pid), env::ProcState::Running) => {
                if seen == Some(g.pid) {
                    return Some(g.pid);
                }
                seen = Some(g.pid);
            }
            _ => seen = None,
        }
        std::thread::sleep(std::time::Duration::from_secs(8));
    }
    None
}

/// Open the watch window on demand (`hermes-update-guard dashboard`).
pub fn open_dashboard(home: &Path) -> Result<()> {
    match start_dashboard(home) {
        Some(p) => {
            println!("dashboard : \"{}\"", p.display());
            Ok(())
        }
        None => bail!(
            "dashboard did not start: build it with `cd dashboard && cargo build --release`, \
             and keep WebView2Loader.dll next to the executable"
        ),
    }
}

/// Open the pop-up watch window for this run.
///
/// Detached, so it outlives the Hermes desktop app that `--close-desktop` stops —
/// which is the whole reason it exists. Every failure path returns `None`: a
/// window that will not open is a missing convenience, never a failed update.
fn start_dashboard(home: &Path) -> Option<std::path::PathBuf> {
    use std::process::{Command, Stdio};

    let exe = dashboard_exe()?;
    // Inside our scope the window would spend the update's CPU quota on rendering.
    let mut cmd = if contain::in_scope() {
        let mut c = Command::new("systemd-run");
        c.args(["--user", "--scope", "--quiet", "--collect", "--"])
            .arg(&exe);
        c
    } else {
        Command::new(&exe)
    };
    cmd.arg("--home").arg(home);
    cmd.stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(windows)]
    let spawned = {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        // A window that is still inside the shell's job object dies with the
        // shell — and the shell IS what the update kills. Breakaway is what makes
        // "outlives the desktop app" true. Not every job allows it, so fall back.
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(c) => Ok(c),
            Err(_) => {
                cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
                cmd.spawn()
            }
        }
    };
    #[cfg(not(windows))]
    let spawned = cmd.spawn();

    let mut child = spawned.ok()?;

    // A spawn that succeeds proves nothing: the window can die in milliseconds
    // (missing WebView2Loader.dll, no desktop session). Claiming the window is up
    // when it is not would send the operator looking for something that cannot
    // exist, so the child has to survive a moment before it counts.
    std::thread::sleep(std::time::Duration::from_millis(900));
    match child.try_wait() {
        // A second launch tells the running window to show/focus itself and exits 0:
        // that is a live dashboard, not a failed spawn.
        Ok(None) => Some(exe),
        Ok(Some(status)) if status.success() => Some(exe),
        _ => None,
    }
}

/// Run the update in its own process, detached from this terminal.
///
/// Two of the historical update failures were finalisers killed by a caller's
/// timeout, each leaving a marker that blocked every later command. A detached
/// child outlives the shell that started it, so a closed lid or a timed-out agent
/// call can no longer kill an update halfway through its build.
fn spawn_detached(home: &Path, opts: &UpdateOpts, cfg: &Config) -> Result<()> {
    use std::process::{Command, Stdio};

    let exe = std::env::current_exe()?;
    let log = crate::state::log_path(home);
    if let Some(dir) = log.parent() {
        std::fs::create_dir_all(dir)?;
    }
    // Refuse BEFORE creating the log: it truncated the live run's log, then failed.
    // Released again at once; the child takes it for the length of the run.
    drop(RunLock::acquire(home)?);
    crate::state::archive_previous(home);
    let file = std::fs::File::create(&log)?;

    let mut cmd = Command::new(&exe);
    cmd.arg("update");
    cmd.arg("--home").arg(home);
    cmd.env(crate::state::LOG_ENV, &log);
    if opts.close_desktop {
        cmd.arg("--close-desktop");
    }
    if opts.skip_preflight {
        cmd.arg("--skip-preflight");
    }
    if opts.allow_drift {
        cmd.arg("--allow-drift");
    }
    if let Some(ch) = opts.channel.as_deref() {
        cmd.arg("--channel").arg(ch);
    }
    // The child must resolve the SAME backup target: a detached run that fell
    // back to the control root would put the restore point on the wrong disk.
    if !cfg.bulk_is_control() {
        cmd.arg("--backup-root").arg(&cfg.bulk_root);
    }
    if cfg.no_secrets {
        cmd.arg("--no-secrets");
    }
    if !cfg.content.is_empty() && cfg.content.len() != crate::config::CONTENT_KINDS.len() {
        cmd.arg("--content").arg(cfg.content.join(","));
    }
    if cfg.keep > 0 {
        cmd.arg("--keep").arg(cfg.keep.to_string());
    }
    if cfg.allow_local_backup {
        cmd.arg("--allow-local-backup");
    }
    if cfg.allow_lineage_change {
        cmd.arg("--allow-lineage-change");
    }
    // The child opens the window, not this parent (two windows otherwise).
    if !opts.dashboard {
        cmd.arg("--no-dashboard");
    }
    cmd.stdin(Stdio::null());
    cmd.stdout(Stdio::from(file.try_clone()?));
    cmd.stderr(Stdio::from(file));

    #[cfg(windows)]
    let (child, survives) = {
        use std::os::windows::process::CommandExt;
        const DETACHED_PROCESS: u32 = 0x0000_0008;
        const CREATE_NEW_PROCESS_GROUP: u32 = 0x0000_0200;
        const CREATE_BREAKAWAY_FROM_JOB: u32 = 0x0100_0000;
        // DETACHED_PROCESS alone is not enough. When the caller runs us inside a job
        // object (a task runner, a CI step, an agent harness that kills its job on
        // timeout) a child that stays in that job dies with it - which is exactly how
        // the 2026-11-17 run lost its updater mid-checkout, two minutes in, while the
        // guard had reported a detached pid. Ask for breakaway first and fall back
        // only when the job forbids it, then SAY which mode we got.
        cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP | CREATE_BREAKAWAY_FROM_JOB);
        match cmd.spawn() {
            Ok(c) => (c, "the caller's job (breakaway granted)".to_string()),
            Err(_) => {
                cmd.creation_flags(DETACHED_PROCESS | CREATE_NEW_PROCESS_GROUP);
                (cmd.spawn()?, "only this shell - the caller's job FORBIDS breakaway: a timeout or job kill takes this run with it".to_string())
            }
        }
    };
    #[cfg(not(windows))]
    let (child, survives) = {
        use std::os::unix::process::CommandExt;
        // Its own process group: Ctrl-C or a closed terminal reaches ours, not its.
        let child = cmd.process_group(0).spawn()?;
        let survives = survival(child.id());
        (child, survives)
    };

    crate::vibe::print_compact(env!("CARGO_PKG_VERSION"));
    println!("== HERMES UPDATE GUARDIAN (detached) ==");
    println!("  child pid : {}", child.id());
    println!("  survives  : {survives}");
    println!("  log       : {}", log.display());
    println!("  state     : {}", crate::state::state_path(home).display());
    println!("\n  watch it  : hermes-update-guard watch");
    println!("  snapshot  : hermes-update-guard watch --no-tui");
    match (opts.dashboard, dashboard_exe()) {
        (true, Some(p)) => println!(
            "  dashboard : \"{}\"  (opens with the run, survives the desktop closing)",
            p.display()
        ),
        (true, None) => println!(
            "  dashboard : not built (cd dashboard && cargo build --release) - the terminal views above still work"
        ),
        (false, _) => println!("  dashboard : disabled by --no-dashboard"),
    }
    Ok(())
}

/// What a detached POSIX run really outlives, read from its cgroup.
///
/// This used to print "breakaway granted" on Linux without checking anything, while
/// the child sat in the caller's cgroup. Started from the Hermes gateway, that is the
/// unit the update restarts, and systemd kills everything in it.
#[cfg(not(windows))]
fn survival(child: u32) -> String {
    let ours = contain::cgroup_of(std::process::id());
    let Some(ours) = ours else {
        return "this terminal closing (no cgroups on this host)".into();
    };
    // The child re-execs itself into its scope; give it a moment.
    for _ in 0..40 {
        match contain::cgroup_of(child) {
            Some(c) if c != ours => {
                let unit = c.rsplit('/').next().unwrap_or("").to_string();
                return format!("a gateway restart and this terminal closing (own scope {unit})");
            }
            Some(_) => std::thread::sleep(std::time::Duration::from_millis(100)),
            None => return "unknown - the child already exited, read the log".into(),
        }
    }
    let unit = ours.rsplit('/').next().unwrap_or("").to_string();
    format!("this terminal closing ONLY - it still runs inside {unit}: restarting that unit kills this run")
}

#[cfg(test)]
mod tests {
    use super::is_stale_ref;

    #[test]
    fn stale_ref_signatures_are_recognised() {
        // The two shapes seen in the wild, plus the raw git error that carries the same cause.
        assert!(is_stale_ref(
            "Could not resolve the stable source channel: git merge-base --is-ancestor failed"
        ));
        assert!(is_stale_ref(
            "fatal: remote error: upload-pack: not our ref 4d04303818"
        ));
        assert!(is_stale_ref("error: upload-pack: not our ref"));
    }

    #[test]
    fn ordinary_update_failures_are_not_mistaken_for_stale_refs() {
        // A refresh+retry is only correct for the ref class; these must NOT trigger it.
        assert!(!is_stale_ref("error: could not resolve host: github.com"));
        assert!(!is_stale_ref("fatal: not a git repository (or any parent)"));
        assert!(!is_stale_ref("update refused: venv is held by pid 1234"));
        assert!(!is_stale_ref(""));
    }
}
