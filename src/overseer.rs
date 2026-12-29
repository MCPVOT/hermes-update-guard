//! `overseer` — print the skill's overseer prompt with measured placeholders filled.
//!
//! Read-only: every probe reads a file or runs a read-only command, and a probe
//! that fails becomes `unknown (<why>)` instead of failing the whole brief.

use anyhow::Result;
use serde::Serialize;
use serde_json::Value;
use std::path::{Path, PathBuf};

use crate::env;

const TEMPLATE: &str = include_str!("../templates/overseer-prompt.md");

/// The template reuses a few placeholder names in different sections with
/// different meanings (`<VERSION>` is both the guard and the Hermes install,
/// `<PATH>` is both the binary and the backup root, `<SHA>` is both HEAD and
/// origin/master). Rename those occurrences to section-scoped tokens before the
/// plain replacement pass so `fill_template` can stay a simple string replacer.
fn scope_template(tpl: &str) -> String {
    tpl.replace(
        "  repo       <BRANCH>, HEAD <SHA>, origin/master <SHA>, Cargo.toml <VERSION>, tree <clean|dirty>",
        "  repo       <G_BRANCH>, HEAD <G_SHA>, origin/master <G_ORIGIN_MASTER>, Cargo.toml <G_CARGO_VERSION>, tree <G_TREE>",
    )
    .replace(
        "  installed binary <identical to|different from> target/release/hermes-update-guard",
        "  installed binary <B_INSTALLED_CMP>",
    )
    .replace(
        "  installed  <VERSION> (<RELEASE DATE>) <CHANNEL>, local <SHORT SHA>",
        "  installed  <H_INSTALLED>",
    )
    .replace(
        "  target     <VERSION> (<SHORT SHA>) on <CHANNEL>",
        "  target     <H_TARGET>",
    )
    .replace(
        "  gateway    pid <PID>, <STATE>, NRestarts <N>",
        "  gateway    pid <GW_PID>, <GW_STATE>, NRestarts <GW_NRESTARTS>",
    )
    .replace(
        "  run_id     <ID>, guard v<VERSION>",
        "  run_id     <RUN_ID>, guard v<RUN_GUARD_VERSION>",
    )
    .replace(
        "  root       <PATH>, device <DEVICE>, mount <true|false>, keep <N>",
        "  root       <B_ROOT>, device <B_DEVICE>, mount <B_MOUNT>, keep <N>",
    )
}

/// Plain `<NAME>` token replacement. A placeholder with no entry in `map` is
/// left visible on purpose so the operator sees what could not be measured.
fn fill_template(tpl: &str, map: &[(&str, String)]) -> String {
    let mut out = tpl.to_string();
    for (key, value) in map {
        out = out.replace(&format!("<{key}>"), value);
    }
    out
}

/// Run the `overseer` command: print the filled prompt to stdout, or one JSON
/// object with `--json`.
pub fn run(home: &Path, repo: Option<&Path>, json: bool) -> Result<()> {
    let measured = measure(home, repo);
    if json {
        let brief = build_json_brief(&measured);
        println!("{}", serde_json::to_string(&brief)?);
    } else {
        print!("{}", render_prose(&measured));
    }
    Ok(())
}

#[derive(Debug, Clone)]
struct BaselineMeasured {
    stamp: String,
    age_s: Option<i64>,
    prose: String,
}

struct Measured {
    host: String,
    utc: String,
    hermes_home: String,
    // guard repo
    guard_repo_path: String,
    guard_remote: String,
    g_branch: String,
    g_sha: String,
    g_origin_master: String,
    g_cargo_version: String,
    g_tree: String,
    tree_clean: Option<bool>,
    // guard binary
    bin_path: String,
    bin_sha: String,
    installed_cmp: String,
    binary_matches_repo_build: Option<bool>,
    // hermes
    hermes_version_line: String,
    installed_line: String,
    hermes_version: String,
    release_date: String,
    channel: String,
    local_sha: String,
    method: String,
    install_dir: String,
    product_repo_path: String,
    product_remote: String,
    checkout_state: String,
    target_raw: String,
    target_version: String,
    from_version: String,
    to_version: String,
    venv_state: String,
    gw_pid: String,
    gw_pid_int: Option<i64>,
    gw_state: String,
    nrestarts: String,
    nrestarts_int: Option<i64>,
    desktop: String,
    // last guarded run
    run_probe: std::result::Result<Option<Value>, String>,
    run_values: Option<GuardRunValues>,
    // backup
    b_root: String,
    b_device: String,
    b_mount: String,
    mount_bool: Option<bool>,
    b_gb: String,
    free_gb: Option<f64>,
    b_files: String,
    b_size: String,
    // baseline
    baseline: BaselineMeasured,
}

fn measure(home: &Path, repo: Option<&Path>) -> Measured {
    let host = hostname();
    let utc = chrono::Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string();

    // ---- guard repo --------------------------------------------------------
    let guard_repo = guard_repo_candidate(repo);
    let no_guard_repo = "no guard repo (pass --repo or set HERMES_GUARD_REPO)".to_string();
    let guard_repo_path = guard_repo
        .as_ref()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|| unknown(&no_guard_repo));
    let guard_remote = match &guard_repo {
        Some(r) => or_unknown(git_out(r, &["remote", "get-url", "origin"])),
        None => unknown(&no_guard_repo),
    };
    let (g_branch, g_sha, g_origin_master, g_cargo_version) = match &guard_repo {
        Some(r) => {
            let branch = match git_out(r, &["rev-parse", "--abbrev-ref", "HEAD"]) {
                Ok(b) if b == "HEAD" => "HEAD (detached)".to_string(),
                Ok(b) if !b.is_empty() => b,
                Ok(_) => unknown("empty branch output"),
                Err(e) => unknown(&e),
            };
            let sha = or_unknown(git_out(r, &["rev-parse", "HEAD"]));
            let origin_master = origin_master_sha(r);
            let cargo_version = match std::fs::read_to_string(r.join("Cargo.toml")) {
                Ok(text) => parse_cargo_toml_version(&text)
                    .unwrap_or_else(|| unknown("Cargo.toml has no [package] version")),
                Err(e) => unknown(&format!(
                    "Cargo.toml unreadable: {}",
                    short_reason(&e.to_string())
                )),
            };
            (branch, sha, origin_master, cargo_version)
        }
        None => (
            unknown(&no_guard_repo),
            unknown(&no_guard_repo),
            unknown(&no_guard_repo),
            unknown(&no_guard_repo),
        ),
    };
    let (g_tree, tree_clean) = match &guard_repo {
        Some(r) => match git_out(r, &["status", "--porcelain"]) {
            Ok(out) if out.is_empty() => ("clean".to_string(), Some(true)),
            Ok(_) => ("dirty".to_string(), Some(false)),
            Err(e) => (unknown(&e), None),
        },
        None => (unknown(&no_guard_repo), None),
    };

    // ---- guard binary ------------------------------------------------------
    let exe_result = std::env::current_exe();
    let (bin_path, bin_sha, exe_path) = match &exe_result {
        Ok(p) => {
            let sha = match std::fs::read(p) {
                Ok(bytes) => {
                    use sha2::{Digest, Sha256};
                    format!("{:x}", Sha256::digest(&bytes))
                }
                Err(e) => unknown(&format!(
                    "binary unreadable: {}",
                    short_reason(&e.to_string())
                )),
            };
            (p.display().to_string(), sha, Some(p.clone()))
        }
        Err(e) => (
            unknown(&format!(
                "current_exe failed: {}",
                short_reason(&e.to_string())
            )),
            unknown("current_exe failed"),
            None,
        ),
    };
    let (installed_cmp, binary_matches_repo_build) = match (&exe_path, &guard_repo) {
        (Some(exe), Some(r)) => {
            let rel = if cfg!(windows) {
                "target/release/hermes-update-guard.exe"
            } else {
                "target/release/hermes-update-guard"
            };
            let built = r.join(rel);
            if !built.is_file() {
                (format!("repo build missing ({rel} absent)"), None)
            } else {
                match (std::fs::read(exe), std::fs::read(&built)) {
                    (Ok(a), Ok(b)) if a == b => (format!("identical to {rel}"), Some(true)),
                    (Ok(_), Ok(_)) => (format!("different from {rel}"), Some(false)),
                    (Err(e), _) => (
                        unknown(&format!(
                            "current binary unreadable: {}",
                            short_reason(&e.to_string())
                        )),
                        None,
                    ),
                    (_, Err(e)) => (
                        unknown(&format!(
                            "repo build unreadable: {}",
                            short_reason(&e.to_string())
                        )),
                        None,
                    ),
                }
            }
        }
        (None, _) => (unknown("current_exe failed"), None),
        (_, None) => (
            "repo build missing (no guard repo resolved)".to_string(),
            None,
        ),
    };

    // ---- product / Hermes --------------------------------------------------
    let hermes_cli = env::resolve_hermes(home);
    let (hermes_info, hermes_why) = match &hermes_cli {
        Some(h) => match env::run_capture_stdout_timeout(
            h,
            &["--version"],
            None,
            Some(home),
            std::time::Duration::from_secs(10),
        ) {
            Ok((code, out)) => match parse_hermes_version(&out) {
                Some(info) => (Some(info), None),
                None if code == 0 => (
                    None,
                    Some("hermes --version output unparseable".to_string()),
                ),
                None => (None, Some(format!("hermes --version exit {code}"))),
            },
            Err(e) => (
                None,
                Some(format!(
                    "hermes --version failed: {}",
                    short_reason(&e.to_string())
                )),
            ),
        },
        None => (None, Some("hermes CLI not found".to_string())),
    };
    let hermes_why_str = hermes_why
        .clone()
        .unwrap_or_else(|| "hermes --version output unparseable".to_string());
    let installed_line = match &hermes_info {
        Some(i) => format!(
            "{} ({}) {}, local {}",
            i.version, i.release_date, i.channel, i.short_sha
        ),
        None => unknown(&hermes_why_str),
    };
    let hermes_version_line = hermes_info
        .as_ref()
        .map(|i| i.version_line.clone())
        .unwrap_or_else(|| unknown(&hermes_why_str));
    let hermes_version = hermes_info
        .as_ref()
        .map(|i| i.version.clone())
        .unwrap_or_else(|| unknown(&hermes_why_str));
    let release_date = hermes_info
        .as_ref()
        .map(|i| i.release_date.clone())
        .unwrap_or_else(|| unknown(&hermes_why_str));
    let channel = hermes_info
        .as_ref()
        .map(|i| i.channel.clone())
        .unwrap_or_else(|| unknown(&hermes_why_str));
    let local_sha = hermes_info
        .as_ref()
        .map(|i| i.short_sha.clone())
        .unwrap_or_else(|| unknown(&hermes_why_str));
    let method = hermes_info
        .as_ref()
        .and_then(|i| i.method.clone())
        .unwrap_or_else(|| unknown("install method not in hermes --version output"));
    let install_dir = hermes_info
        .as_ref()
        .and_then(|i| i.install_dir.clone())
        .unwrap_or_else(|| unknown("install directory not in hermes --version output"));
    let product_repo = hermes_info
        .as_ref()
        .and_then(|i| i.install_dir.as_deref())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join("hermes-agent"));
    let product_repo_path = product_repo.display().to_string();
    let product_remote = or_unknown(git_out(&product_repo, &["remote", "get-url", "origin"]));
    let checkout_state = checkout_state(&product_repo);

    let (check_code, check_out, check_err) = match &hermes_cli {
        Some(h) => match env::run_capture_stdout_timeout(
            h,
            &["update", "--check"],
            None,
            Some(home),
            std::time::Duration::from_secs(25),
        ) {
            Ok((code, out)) => (code, out, None),
            Err(e) => (
                -1,
                String::new(),
                Some(format!(
                    "hermes update --check failed: {}",
                    short_reason(&e.to_string())
                )),
            ),
        },
        None => (-1, String::new(), Some("hermes CLI not found".to_string())),
    };
    let target_info = if check_err.is_none() && check_code == 0 {
        parse_update_check(&check_out)
    } else {
        None
    };
    let target_why = check_err.unwrap_or_else(|| {
        if check_code != 0 {
            format!("hermes update --check exit {check_code}")
        } else {
            "hermes update --check output unparseable".to_string()
        }
    });
    let target_raw = match &target_info {
        Some(t) => {
            let channel = t.channel.as_deref().unwrap_or("unknown");
            match &t.short_sha {
                Some(sha) => format!("{} ({sha}) on {channel}", t.version),
                None => format!("{} on {channel}", t.version),
            }
        }
        None => unknown(&target_why),
    };
    let target_version = match &target_info {
        Some(t) => t.version.clone(),
        None => unknown(&target_why),
    };
    let from_version = hermes_version.clone();
    let to_version = match &target_info {
        Some(t) if !t.version.starts_with("none") => t.version.clone(),
        _ => from_version.clone(),
    };

    // ---- venv, gateway, desktop -------------------------------------------
    let (holders, probe_code, parsed) = env::venv_holders_probe(home);
    let venv_state = if !parsed {
        format!("UNKNOWN (probe exit {probe_code})")
    } else if holders.is_empty() {
        format!("free (probe exit {probe_code})")
    } else {
        format!("held by {}", holders.join("; "))
    };
    let (gw_pid, gw_pid_int, gw_state) = match crate::verify::gateway_status(home) {
        Some(g) => {
            let has_pid = g.pid > 0;
            (
                if has_pid {
                    g.pid.to_string()
                } else {
                    "none".to_string()
                },
                if has_pid { Some(g.pid as i64) } else { None },
                if g.state.is_empty() {
                    unknown("gateway_state field empty")
                } else {
                    g.state
                },
            )
        }
        None => ("none".to_string(), None, unknown("no gateway_state.json")),
    };
    let (nrestarts, nrestarts_int) = gateway_nrestarts_probe();
    let desktop = match env::desktop_app_state() {
        env::ProcState::Running => "RUNNING".to_string(),
        env::ProcState::Absent => "not running".to_string(),
        env::ProcState::Unknown(why) => format!("Unknown ({})", short_reason(&why)),
    };

    // ---- last guarded run --------------------------------------------------
    let baseline = baseline_measured(home);
    let run_probe = read_guard_run(home);
    let run_values = match &run_probe {
        Ok(Some(run)) => {
            let short = crate::builds::newest_shortfall(home);
            let mut outcome = crate::state::newest_updater_progress(home)
                .map(|p| p.outcome)
                .unwrap_or_else(|| unknown("no updater receipt"));
            // `success` with a failed build is how a run missing its web UI and
            // desktop app was briefed as clean. Never hand on the bare word.
            if let Some(s) = short.filter(|s| !s.is_empty()) {
                let mut parts = s.stages.clone();
                if s.build {
                    parts.push("build".into());
                }
                if !parts.is_empty() {
                    outcome.push_str(&format!(" BUT failed: {}", parts.join(", ")));
                }
                if !s.owed.is_empty() {
                    outcome.push_str(&format!(" (owed: {})", s.owed.join(", ")));
                }
            }
            Some(GuardRunValues {
                run_id: json_str(run, "run_id"),
                guard_version: json_str(run, "version"),
                started: json_str(run, "started_at"),
                finished: run
                    .get("finished_at")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(|s| s.to_string())
                    .unwrap_or_else(|| "not finished".to_string()),
                exit_code: run
                    .get("exit_code")
                    .and_then(|v| v.as_i64())
                    .map(|n| n.to_string())
                    .unwrap_or_else(|| "none".to_string()),
                stages: format_run_stages(run),
                outcome,
                status: effective_status(run),
                baseline_age: baseline.prose.clone(),
                reverify: run.get("reverify").and_then(|r| {
                    if !r.is_object() {
                        return None;
                    }
                    Some(JsonReverify {
                        at: r
                            .get("at")
                            .and_then(|x| x.as_str())
                            .map(local_stamp_with_offset)
                            .unwrap_or_default(),
                        passed: r.get("passed").and_then(|x| x.as_bool()).unwrap_or(false),
                        failures: r
                            .get("failures")
                            .and_then(|x| x.as_array())
                            .map(|a| {
                                a.iter()
                                    .filter_map(|x| x.as_str().map(String::from))
                                    .collect()
                            })
                            .unwrap_or_default(),
                    })
                }),
            })
        }
        _ => None,
    };

    // ---- backup target -----------------------------------------------------
    let control = env::control_root(home);
    let (b_root, b_device, b_mount, mount_bool, b_gb, free_gb, b_files, b_size) =
        match env::bulk_root(home, None) {
            Err(e) => {
                let why = unknown(&short_reason(&e.to_string()));
                (
                    why.clone(),
                    why.clone(),
                    why.clone(),
                    None,
                    why,
                    None,
                    "n/a".to_string(),
                    "n/a".to_string(),
                )
            }
            Ok(root) => {
                let proof = env::prove_backup_target(&root, &control, false);
                let (device, mount, mount_bool) = match &proof {
                    Ok(p) => (
                        if p.device.is_empty() {
                            "(unknown)".to_string()
                        } else {
                            p.device.clone()
                        },
                        p.is_mountpoint.to_string(),
                        Some(p.is_mountpoint),
                    ),
                    Err(e) => {
                        let why = unknown(&short_reason(&e.to_string()));
                        (why.clone(), why, None)
                    }
                };
                let free_bytes = env::free_space_bytes(&root)
                    .or_else(|| env::free_space_bytes(&env::nearest_existing(&root)));
                let (free, free_gb) = match free_bytes {
                    Some(b) => {
                        let gb = b as f64 / 1e9;
                        (format!("{gb:.1} GB"), Some((gb * 10.0).round() / 10.0))
                    }
                    None => (unknown("free space unavailable"), None),
                };
                let (files, size) = match crate::backup::newest_run(&root) {
                    Some(run) => match crate::backup::read_manifest(&run) {
                        Some(m) => (m.files.to_string(), format_bytes(m.bytes)),
                        None => ("n/a".to_string(), "n/a".to_string()),
                    },
                    None => ("n/a".to_string(), "n/a".to_string()),
                };
                (
                    root.display().to_string(),
                    device,
                    mount,
                    mount_bool,
                    free,
                    free_gb,
                    files,
                    size,
                )
            }
        };

    Measured {
        host,
        utc,
        hermes_home: home.display().to_string(),
        guard_repo_path,
        guard_remote,
        g_branch,
        g_sha,
        g_origin_master,
        g_cargo_version,
        g_tree,
        tree_clean,
        bin_path,
        bin_sha,
        installed_cmp,
        binary_matches_repo_build,
        hermes_version_line,
        installed_line,
        hermes_version,
        release_date,
        channel,
        local_sha,
        method,
        install_dir,
        product_repo_path,
        product_remote,
        checkout_state,
        target_raw,
        target_version,
        from_version,
        to_version,
        venv_state,
        gw_pid,
        gw_pid_int,
        gw_state,
        nrestarts,
        nrestarts_int,
        desktop,
        run_probe,
        run_values,
        b_root,
        b_device,
        b_mount,
        mount_bool,
        b_gb,
        free_gb,
        b_files,
        b_size,
        baseline,
    }
}

fn render_prose(m: &Measured) -> String {
    let mut tpl = TEMPLATE.to_string();
    match &m.run_probe {
        Err(why) => {
            tpl = tpl.replace(
                LAST_RUN_BLOCK,
                &format!("LAST GUARDED RUN\n  {}", unknown(why)),
            );
        }
        Ok(None) => {
            tpl = tpl.replace(LAST_RUN_BLOCK, "LAST GUARDED RUN\n  none on disk");
        }
        Ok(Some(_)) => {}
    }

    let tpl = scope_template(&tpl);
    let mut map: Vec<(&str, String)> = vec![
        ("HOST", m.host.clone()),
        ("UTC TIMESTAMP", m.utc.clone()),
        ("GUARD_REPO_PATH", m.guard_repo_path.clone()),
        ("GUARD_REPO", m.guard_repo_path.clone()),
        ("GUARD_REMOTE", m.guard_remote.clone()),
        ("PRODUCT_REPO_PATH", m.product_repo_path.clone()),
        ("PRODUCT_REMOTE", m.product_remote.clone()),
        ("PATH", m.bin_path.clone()),
        ("VERSION", env!("CARGO_PKG_VERSION").to_string()),
        ("SHA256", m.bin_sha.clone()),
        ("G_BRANCH", m.g_branch.clone()),
        ("G_SHA", m.g_sha.clone()),
        ("G_ORIGIN_MASTER", m.g_origin_master.clone()),
        ("G_CARGO_VERSION", m.g_cargo_version.clone()),
        ("G_TREE", m.g_tree.clone()),
        ("B_INSTALLED_CMP", m.installed_cmp.clone()),
        ("H_INSTALLED", m.installed_line.clone()),
        ("H_TARGET", m.target_raw.clone()),
        ("METHOD", m.method.clone()),
        ("INSTALL DIR", m.install_dir.clone()),
        ("detached at tag|branch", m.checkout_state.clone()),
        ("free|held by ...", m.venv_state.clone()),
        ("GW_PID", m.gw_pid.clone()),
        ("GW_STATE", m.gw_state.clone()),
        ("GW_NRESTARTS", m.nrestarts.clone()),
        ("RUNNING|not running", m.desktop.clone()),
        ("TARGET VERSION", m.target_version.clone()),
        ("FROM", m.from_version.clone()),
        ("TO", m.to_version.clone()),
        ("B_ROOT", m.b_root.clone()),
        ("B_DEVICE", m.b_device.clone()),
        ("B_MOUNT", m.b_mount.clone()),
        ("GB", m.b_gb.clone()),
        ("FILES", m.b_files.clone()),
        ("SIZE", m.b_size.clone()),
        (
            "MARKERS LEFT BEHIND AND WHERE THEY WERE QUARANTINED",
            "see preflight".to_string(),
        ),
        ("HERMES_HOME", m.hermes_home.clone()),
        ("N", "all (default keep 0)".to_string()),
    ];
    if let Some(v) = &m.run_values {
        map.extend([
            ("RUN_ID", v.run_id.clone()),
            ("RUN_GUARD_VERSION", v.guard_version.clone()),
            ("START", v.started.clone()),
            ("END", v.finished.clone()),
            ("CODE", v.exit_code.clone()),
            ("STAGES", v.stages.clone()),
            ("OUTCOME", v.outcome.clone()),
            ("AGE OF THE PRE-UPDATE EXPORT", v.baseline_age.clone()),
        ]);
    }
    fill_template(&tpl, &map)
}

#[derive(Debug, Clone, Serialize)]
struct JsonGuard {
    repo_path: String,
    remote: String,
    branch: String,
    head: String,
    origin_master: String,
    cargo_version: String,
    tree_clean: Option<bool>,
    binary_path: String,
    version: String,
    sha256: String,
    binary_matches_repo_build: Option<bool>,
}

#[derive(Debug, Clone, Serialize)]
struct JsonHermes {
    version_line: String,
    version: String,
    release_date: String,
    channel: String,
    local_sha: String,
    install_method: String,
    install_dir: String,
    product_repo_path: String,
    product_remote: String,
    target_line: String,
    target_version: String,
    venv: String,
    gateway_pid: Option<i64>,
    gateway_state: String,
    nrestarts: Option<i64>,
    desktop: String,
}

#[derive(Debug, Clone, Serialize)]
struct JsonReverify {
    at: String,
    passed: bool,
    failures: Vec<String>,
}

#[derive(Debug, Clone, Serialize)]
struct JsonLastRun {
    run_id: String,
    guard_version: String,
    started: String,
    finished: String,
    exit_code: String,
    stages: String,
    outcome: String,
    status: String,
    baseline_age: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    reverify: Option<JsonReverify>,
}

#[derive(Debug, Clone, Serialize)]
struct JsonBackup {
    root: String,
    device: String,
    mount: Option<bool>,
    free_gb: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct JsonBaseline {
    stamp: String,
    age_s: Option<i64>,
}

#[derive(Debug, Clone, Serialize)]
struct JsonBrief {
    host: String,
    utc: String,
    guard: JsonGuard,
    hermes: JsonHermes,
    last_run: Option<JsonLastRun>,
    backup: JsonBackup,
    baseline: JsonBaseline,
    unfilled: Vec<String>,
}

fn build_json_brief(m: &Measured) -> JsonBrief {
    let unfilled = unfilled_placeholders(&render_prose(m));
    let last_run = m.run_values.as_ref().map(|v| JsonLastRun {
        run_id: v.run_id.clone(),
        guard_version: v.guard_version.clone(),
        started: local_stamp_with_offset(&v.started),
        finished: local_stamp_with_offset(&v.finished),
        exit_code: v.exit_code.clone(),
        stages: v.stages.clone(),
        outcome: v.outcome.clone(),
        status: v.status.clone(),
        baseline_age: v.baseline_age.clone(),
        reverify: v.reverify.clone(),
    });
    JsonBrief {
        host: m.host.clone(),
        utc: m.utc.clone(),
        guard: JsonGuard {
            repo_path: m.guard_repo_path.clone(),
            remote: m.guard_remote.clone(),
            branch: m.g_branch.clone(),
            head: m.g_sha.clone(),
            origin_master: m.g_origin_master.clone(),
            cargo_version: m.g_cargo_version.clone(),
            tree_clean: m.tree_clean,
            binary_path: m.bin_path.clone(),
            version: env!("CARGO_PKG_VERSION").to_string(),
            sha256: m.bin_sha.clone(),
            binary_matches_repo_build: m.binary_matches_repo_build,
        },
        hermes: JsonHermes {
            version_line: m.hermes_version_line.clone(),
            version: m.hermes_version.clone(),
            release_date: m.release_date.clone(),
            channel: m.channel.clone(),
            local_sha: m.local_sha.clone(),
            install_method: m.method.clone(),
            install_dir: m.install_dir.clone(),
            product_repo_path: m.product_repo_path.clone(),
            product_remote: m.product_remote.clone(),
            target_line: m.target_raw.clone(),
            target_version: m.target_version.clone(),
            venv: m.venv_state.clone(),
            gateway_pid: m.gw_pid_int,
            gateway_state: m.gw_state.clone(),
            nrestarts: m.nrestarts_int,
            desktop: m.desktop.clone(),
        },
        last_run,
        backup: JsonBackup {
            root: m.b_root.clone(),
            device: m.b_device.clone(),
            mount: m.mount_bool,
            free_gb: m.free_gb,
        },
        baseline: JsonBaseline {
            stamp: m.baseline.stamp.clone(),
            age_s: m.baseline.age_s,
        },
        unfilled,
    }
}

/// `<NAME>` tokens still present after the fill pass, sorted and deduped.
fn unfilled_placeholders(rendered: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut rest = rendered;
    while let Some(start) = rest.find('<') {
        let after = &rest[start + 1..];
        let Some(end) = after.find('>') else {
            break;
        };
        let inner = &after[..end];
        if !inner.is_empty()
            && inner.starts_with(|c: char| c.is_ascii_uppercase())
            && inner.chars().all(|c| {
                c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_' || c == ' ' || c == '|'
            })
        {
            let tok = format!("<{inner}>");
            if !out.contains(&tok) {
                out.push(tok);
            }
        }
        rest = &after[end + 1..];
    }
    out.sort();
    out
}

const LAST_RUN_BLOCK: &str = "LAST GUARDED RUN
  run_id     <ID>, guard v<VERSION>
  window     <START> → <END>, exit <CODE>
  stages     <NAME> <DURATION>, ...
  result     <FROM> → <TO>, receipt outcome=<OUTCOME>, <VERIFY VERDICT>
  markers    <MARKERS LEFT BEHIND AND WHERE THEY WERE QUARANTINED>
  baseline   <AGE OF THE PRE-UPDATE EXPORT>";

struct GuardRunValues {
    run_id: String,
    guard_version: String,
    started: String,
    finished: String,
    exit_code: String,
    stages: String,
    outcome: String,
    status: String,
    baseline_age: String,
    reverify: Option<JsonReverify>,
}

/// One-word verdict for scripts that should not re-derive it from stages/blockers:
/// `running` (unfinished, stage active), `verified`, `failed`, or `unknown`.
fn effective_status(run: &Value) -> String {
    let finished = run
        .get("finished_at")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty());
    let stages = run.get("stages").and_then(|v| v.as_array());
    let has_active = stages.is_some_and(|a| {
        a.iter()
            .any(|s| s.get("state").and_then(|v| v.as_str()) == Some("active"))
    });
    if !finished {
        // A recorded pid that is no longer the guard means nobody will finish this.
        let gone = run
            .get("guard_pid")
            .and_then(|v| v.as_u64())
            .is_some_and(|p| {
                !matches!(
                    env::pid_is(p as u32, "hermes-update-guard"),
                    env::ProcState::Running
                )
            });
        return match (has_active, gone) {
            (true, true) => "interrupted",
            (true, false) => "running",
            _ => "unknown",
        }
        .to_string();
    }
    let exit_zero = run.get("exit_code").and_then(|v| v.as_i64()) == Some(0);
    let no_blockers = run
        .get("blockers")
        .and_then(|v| v.as_array())
        .is_none_or(|a| a.is_empty());
    let any_failed = stages.is_some_and(|a| {
        a.iter()
            .any(|s| s.get("state").and_then(|v| v.as_str()) == Some("failed"))
    });
    if exit_zero && no_blockers && !any_failed {
        return "verified".to_string();
    }
    let reverified = run
        .get("reverify")
        .and_then(|r| r.get("passed"))
        .and_then(|v| v.as_bool())
        == Some(true);
    let non_verify_failed = stages.is_some_and(|a| {
        a.iter().any(|s| {
            s.get("state").and_then(|v| v.as_str()) == Some("failed")
                && s.get("name").and_then(|v| v.as_str()) != Some("verify")
        })
    });
    if reverified && no_blockers && !non_verify_failed {
        return "verified".to_string();
    }
    if no_blockers && !any_failed {
        return "unknown".to_string();
    }
    "failed".to_string()
}

/// `guard-run.json` timestamps are LOCAL wall-clock without an offset
/// (`2026-12-19T18:47:06`), while the JSON brief also carries `utc`. Emitting
/// them with the local offset keeps the two comparable instead of inviting a
/// "stale by 5 hours" reading on a run that just finished.
fn local_stamp_with_offset(stamp: &str) -> String {
    if let Ok(naive) = chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S") {
        if let Some(dt) = naive.and_local_timezone(chrono::Local).single() {
            return dt.format("%Y-%m-%dT%H:%M:%S%:z").to_string();
        }
    }
    stamp.to_string()
}

fn json_str(v: &Value, key: &str) -> String {
    v.get(key)
        .and_then(|x| x.as_str())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .unwrap_or_else(|| unknown(&format!("{key} missing from guard-run.json")))
}

fn read_guard_run(home: &Path) -> std::result::Result<Option<Value>, String> {
    let path = crate::state::state_path(home);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => {
            return Err(format!(
                "guard-run.json unreadable: {}",
                short_reason(&e.to_string())
            ))
        }
    };
    match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
        Ok(v) => Ok(Some(v)),
        Err(e) => Err(format!(
            "guard-run.json parse failed: {}",
            short_reason(&e.to_string())
        )),
    }
}

/// Format the guard's stages as `name:state (duration), ...` without inventing
/// fields the state file does not carry.
fn format_run_stages(v: &Value) -> String {
    let Some(arr) = v.get("stages").and_then(|x| x.as_array()) else {
        return unknown("no stages in guard-run.json");
    };
    let parts: Vec<String> = arr
        .iter()
        .filter_map(|s| {
            let name = s.get("name").and_then(|x| x.as_str())?;
            let state = s.get("state").and_then(|x| x.as_str()).unwrap_or("?");
            let dur = stage_duration_secs(
                s.get("started_at").and_then(|x| x.as_str()),
                s.get("finished_at").and_then(|x| x.as_str()),
            );
            Some(match dur {
                Some(secs) => format!("{name}:{state} ({})", fmt_duration(secs)),
                None => format!("{name}:{state}"),
            })
        })
        .collect();
    if parts.is_empty() {
        unknown("no stages in guard-run.json")
    } else {
        parts.join(", ")
    }
}

fn stage_duration_secs(start: Option<&str>, end: Option<&str>) -> Option<i64> {
    let s = chrono::NaiveDateTime::parse_from_str(start?, "%Y-%m-%dT%H:%M:%S").ok()?;
    let e = chrono::NaiveDateTime::parse_from_str(end?, "%Y-%m-%dT%H:%M:%S").ok()?;
    Some((e - s).num_seconds().max(0))
}

fn fmt_duration(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s")
    } else if s < 3600 {
        format!("{}m{}s", s / 60, s % 60)
    } else {
        format!("{}h{}m", s / 3600, (s % 3600) / 60)
    }
}

fn fmt_age(secs: i64) -> String {
    let s = secs.max(0);
    if s < 60 {
        format!("{s}s ago")
    } else if s < 3600 {
        format!("{}m ago", s / 60)
    } else if s < 86_400 {
        format!("{}h {}m ago", s / 3600, (s % 3600) / 60)
    } else {
        format!("{}d {}h ago", s / 86400, (s % 86400) / 3600)
    }
}

fn baseline_measured(home: &Path) -> BaselineMeasured {
    let path = home
        .join("backups")
        .join("provider-surface")
        .join("last-export.txt");
    let Ok(text) = std::fs::read_to_string(&path) else {
        let why = unknown("no provider-surface/last-export.txt");
        return BaselineMeasured {
            stamp: why.clone(),
            age_s: None,
            prose: why,
        };
    };
    let stamp = text.trim();
    if stamp.is_empty() {
        let why = unknown("last-export.txt is empty");
        return BaselineMeasured {
            stamp: why.clone(),
            age_s: None,
            prose: why,
        };
    }
    match age_seconds_for_stamp(stamp) {
        Some(secs) if secs >= 0 => BaselineMeasured {
            stamp: stamp.to_string(),
            age_s: Some(secs),
            prose: format!("{stamp} ({})", fmt_age(secs)),
        },
        Some(secs) => BaselineMeasured {
            stamp: stamp.to_string(),
            age_s: Some(secs),
            prose: format!("{stamp} ({} in the future)", fmt_age(-secs)),
        },
        None => BaselineMeasured {
            stamp: stamp.to_string(),
            age_s: None,
            prose: format!("{stamp} (age unknown: unrecognised stamp)"),
        },
    }
}

fn age_seconds_for_stamp(stamp: &str) -> Option<i64> {
    if let Ok(t) = chrono::NaiveDateTime::parse_from_str(stamp, "%Y%m%d-%H%M%S") {
        let then = t.and_local_timezone(chrono::Local).single()?;
        return Some((chrono::Local::now() - then).num_seconds());
    }
    if chrono::NaiveDateTime::parse_from_str(stamp, "%Y-%m-%dT%H:%M:%S").is_ok() {
        return Some(crate::state::elapsed_since(stamp));
    }
    None
}

fn format_bytes(bytes: u64) -> String {
    if bytes >= 1_000_000_000 {
        format!("{:.1} GB", bytes as f64 / 1e9)
    } else if bytes >= 1_000_000 {
        format!("{:.1} MB", bytes as f64 / 1e6)
    } else if bytes >= 1_000 {
        format!("{:.1} KB", bytes as f64 / 1e3)
    } else {
        format!("{bytes} B")
    }
}

// ---------------------------------------------------------------------------
// probes and pure parsers
// ---------------------------------------------------------------------------

fn unknown(why: &str) -> String {
    format!("unknown ({why})")
}

/// Shorten an error for a one-line measured brief.
fn short_reason(msg: &str) -> String {
    let one = msg.lines().next().unwrap_or("").trim();
    if one.contains("not a mount point") {
        return "not a mount point".to_string();
    }
    if one.contains("RAM-backed") {
        return "RAM-backed filesystem".to_string();
    }
    let s = one.split(". ").next().unwrap_or(one).trim();
    truncate_chars(s, 100)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max).collect();
        out.push_str("...");
        out
    }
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
    unknown("hostname unreadable")
}

fn home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

fn guard_repo_candidate(repo: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = repo {
        return Some(p.to_path_buf());
    }
    if let Some(v) = std::env::var_os("HERMES_GUARD_REPO") {
        if !v.is_empty() {
            return Some(PathBuf::from(v));
        }
    }
    let cand = home_dir()?.join("repos").join("hermes-update-guard");
    if cand.is_dir() {
        Some(cand)
    } else {
        None
    }
}

fn git_out(dir: &Path, args: &[&str]) -> std::result::Result<String, String> {
    let dir_s = dir.to_string_lossy().into_owned();
    let mut full: Vec<&str> = Vec::with_capacity(args.len() + 2);
    full.push("-C");
    full.push(&dir_s);
    full.extend_from_slice(args);
    match env::run_capture_stdout(Path::new("git"), &full, None, None) {
        Ok((0, out)) => Ok(out.trim().to_string()),
        Ok((code, out)) => {
            let detail = out.trim();
            if detail.is_empty() {
                Err(format!("git exit {code}"))
            } else {
                Err(format!("git exit {code}: {}", short_reason(detail)))
            }
        }
        Err(e) => Err(format!(
            "git could not run: {}",
            short_reason(&e.to_string())
        )),
    }
}

fn or_unknown(r: std::result::Result<String, String>) -> String {
    match r {
        Ok(s) if !s.is_empty() => s,
        Ok(_) => unknown("empty output"),
        Err(why) => unknown(&why),
    }
}

fn origin_master_sha(repo: &Path) -> String {
    let first = git_out(repo, &["rev-parse", "origin/master"]);
    if let Ok(s) = &first {
        if !s.is_empty() {
            return s.clone();
        }
    }
    match git_out(repo, &["rev-parse", "origin/HEAD"]) {
        Ok(s) if !s.is_empty() => s,
        _ => match first {
            Err(why) => unknown(&why),
            Ok(_) => unknown("origin/master and origin/HEAD both empty"),
        },
    }
}

fn checkout_state(repo: &Path) -> String {
    match git_out(repo, &["rev-parse", "--abbrev-ref", "HEAD"]) {
        Ok(branch) if branch == "HEAD" => {
            match git_out(repo, &["describe", "--tags", "--exact-match", "HEAD"]) {
                Ok(tag) if !tag.is_empty() => format!("detached at tag {tag}"),
                _ => "detached (no exact tag)".to_string(),
            }
        }
        Ok(branch) if !branch.is_empty() => format!("branch {branch}"),
        Ok(_) => unknown("empty branch output"),
        Err(e) => unknown(&e),
    }
}

#[cfg(target_os = "linux")]
fn gateway_nrestarts_probe() -> (String, Option<i64>) {
    match env::run_capture_stdout(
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
    ) {
        Ok((0, out)) => match crate::verify::parse_nrestarts(&out) {
            Some(n) => (n.to_string(), Some(n as i64)),
            None => (unknown("NRestarts missing from systemctl output"), None),
        },
        Ok((code, _)) => (unknown(&format!("systemctl exit {code}")), None),
        Err(e) => (
            unknown(&format!(
                "systemctl could not run: {}",
                short_reason(&e.to_string())
            )),
            None,
        ),
    }
}

#[cfg(not(target_os = "linux"))]
fn gateway_nrestarts_probe() -> (String, Option<i64>) {
    ("n/a".to_string(), None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HermesVersion {
    version_line: String,
    version: String,
    release_date: String,
    channel: String,
    short_sha: String,
    install_dir: Option<String>,
    method: Option<String>,
}

/// Parse the measured `hermes --version` shape:
/// `Hermes Agent v1.0.4+199.g3466ada (2026.9.24) · stable · local 3466adaba8ff`
/// plus the `Install directory:` / `Install method:` lines.
fn parse_hermes_version(out: &str) -> Option<HermesVersion> {
    let mut version_line: Option<&str> = None;
    let mut install_dir = None;
    let mut method = None;
    for raw in out.lines() {
        let line = raw.trim();
        if version_line.is_none() && line.starts_with("Hermes Agent ") {
            version_line = Some(line);
        } else if let Some(rest) = line.strip_prefix("Install directory:") {
            let v = rest.trim();
            if !v.is_empty() {
                install_dir = Some(v.to_string());
            }
        } else if let Some(rest) = line.strip_prefix("Install method:") {
            let v = rest.trim();
            if !v.is_empty() {
                method = Some(v.to_string());
            }
        }
    }
    let line = version_line?;
    let rest = line.strip_prefix("Hermes Agent")?.trim();
    let version = rest.split_whitespace().next()?;
    let version_rest = version.strip_prefix(['v', 'V'])?;
    if !version_rest.starts_with(|c: char| c.is_ascii_digit()) {
        return None;
    }
    let after_version = rest[version.len()..].trim_start();
    let after_paren = after_version.strip_prefix('(')?;
    let close = after_paren.find(')')?;
    let release_date = after_paren[..close].trim();
    if release_date.is_empty() {
        return None;
    }
    let mut channel = None;
    let mut short_sha = None;
    for part in rest.split('·').map(|s| s.trim()).skip(1) {
        if let Some(sha) = part.strip_prefix("local ") {
            let sha = sha.trim();
            if !sha.is_empty() {
                short_sha = Some(sha.to_string());
            }
        } else if !part.is_empty() && channel.is_none() {
            channel = Some(part.to_string());
        }
    }
    Some(HermesVersion {
        version_line: line.to_string(),
        version: version.to_string(),
        release_date: release_date.to_string(),
        channel: channel?,
        short_sha: short_sha?,
        install_dir,
        method,
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TargetInfo {
    version: String,
    short_sha: Option<String>,
    channel: Option<String>,
}

/// Parse `hermes update --check` output. Both the current shapes
/// (`Selected release available: stable v0.22.7 (088f657)`,
/// `No newer release: stable v1.0.4; ...`) and a preflight-style `TARGET :`
/// line are accepted; unparseable output is `None`, never a guess.
fn parse_update_check(out: &str) -> Option<TargetInfo> {
    let header_channel = out.lines().find_map(|line| {
        let l = line.trim();
        let (_, v) = l.rsplit_once("Update channel:")?;
        let ch = v.trim();
        if ch.is_empty() {
            None
        } else {
            Some(ch.to_string())
        }
    });

    for line in out.lines() {
        let l = line.trim();
        if l.contains("Selected release available") || l.contains("Update available") {
            if let Some(info) = parse_release_line(l, header_channel.clone()) {
                return Some(info);
            }
        }
    }

    for line in out.lines() {
        let l = line.trim();
        if !l.contains("TARGET") {
            continue;
        }
        let Some(pos) = l.find(':') else { continue };
        let val = l[pos + 1..].trim();
        let lower = val.to_ascii_lowercase();
        if lower.starts_with("none") || lower.contains("no-op") {
            return Some(TargetInfo {
                version: "none (newest stable)".to_string(),
                short_sha: None,
                channel: header_channel,
            });
        }
        if let Some(info) = parse_release_line(val, header_channel.clone()) {
            return Some(info);
        }
    }

    let no_newer = out.lines().any(|l| l.contains("No newer release"));
    let up_to_date = out.lines().any(|l| l.contains("Up to date"));
    if no_newer || up_to_date {
        let channel = out
            .lines()
            .find_map(|line| {
                let l = line.trim();
                if l.contains("No newer release") {
                    channel_before_version(l)
                } else {
                    None
                }
            })
            .or(header_channel);
        return Some(TargetInfo {
            version: "none (newest stable)".to_string(),
            short_sha: None,
            channel,
        });
    }
    None
}

fn parse_release_line(line: &str, header_channel: Option<String>) -> Option<TargetInfo> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let version_idx = tokens.iter().position(|t| is_version_token(t))?;
    let version = trim_token(tokens[version_idx]).to_string();
    let short_sha = {
        let after = line.find(&version)? + version.len();
        let rest = &line[after..];
        rest.find('(').and_then(|open| {
            let inner = &rest[open + 1..];
            let close = inner.find(')')?;
            let sha = inner[..close].trim();
            if sha.len() >= 6 && sha.chars().all(|c| c.is_ascii_hexdigit()) {
                Some(sha.to_string())
            } else {
                None
            }
        })
    };
    let channel = tokens
        .get(version_idx.wrapping_sub(1))
        .copied()
        .filter(|_| version_idx > 0)
        .map(trim_token)
        .filter(|t| !t.is_empty() && !t.ends_with(':'))
        .map(|t| t.to_string())
        .or(header_channel);
    Some(TargetInfo {
        version,
        short_sha,
        channel,
    })
}

fn channel_before_version(line: &str) -> Option<String> {
    let tokens: Vec<&str> = line.split_whitespace().collect();
    let idx = tokens.iter().position(|t| is_version_token(t))?;
    if idx == 0 {
        return None;
    }
    let ch = trim_token(tokens[idx - 1]);
    if ch.is_empty() || ch.ends_with(':') {
        None
    } else {
        Some(ch.to_string())
    }
}

fn is_version_token(token: &str) -> bool {
    let t = trim_token(token);
    let Some(rest) = t.strip_prefix(['v', 'V']) else {
        return false;
    };
    rest.starts_with(|c: char| c.is_ascii_digit()) && rest.contains('.')
}

fn trim_token(token: &str) -> &str {
    token.trim_matches(|c: char| !(c.is_ascii_alphanumeric() || c == '.' || c == '-' || c == '_'))
}

/// Parse `version = "x.y.z"` from Cargo.toml's `[package]` section. Pure.
fn parse_cargo_toml_version(text: &str) -> Option<String> {
    let mut in_package = false;
    for raw in text.lines() {
        let line = raw.split('#').next().unwrap_or("").trim();
        if line.starts_with('[') {
            in_package = line == "[package]";
            continue;
        }
        if !in_package {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            if key.trim() == "version" {
                let v = val.trim().trim_matches('"').trim_matches('\'').trim();
                if !v.is_empty() {
                    return Some(v.to_string());
                }
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fill_template_replaces_known_and_leaves_unknown() {
        let tpl = "host <HOST> at <UTC TIMESTAMP>; scope <HOSTS_TO_LEAVE_ALONE>; keep <N>";
        let map = vec![
            ("HOST", "seat-1".to_string()),
            ("UTC TIMESTAMP", "2026-12-15T00:00:00Z".to_string()),
        ];
        let out = fill_template(tpl, &map);
        assert_eq!(
            out,
            "host seat-1 at 2026-12-15T00:00:00Z; scope <HOSTS_TO_LEAVE_ALONE>; keep <N>"
        );
    }

    #[test]
    fn fill_template_replaces_from_and_to_in_the_real_template() {
        let tpl = scope_template(TEMPLATE);
        let map = vec![
            ("FROM", "v1.0.4+199.g3466ada".to_string()),
            ("TO", "v1.0.5".to_string()),
        ];
        let out = fill_template(&tpl, &map);
        assert!(!out.contains("<FROM>"));
        assert!(!out.contains("<TO>"));
        assert!(out.contains("`✓ Update complete! (v1.0.4+199.g3466ada → v1.0.5)`"));
    }

    #[test]
    fn unfilled_placeholders_lists_upper_tokens_only() {
        let rendered =
            "host seat-1; set <HOSTS_TO_LEAVE_ALONE>; stages <NAME> <DURATION>; code `<home>` <NAME>";
        assert_eq!(
            unfilled_placeholders(rendered),
            vec![
                "<DURATION>".to_string(),
                "<HOSTS_TO_LEAVE_ALONE>".to_string(),
                "<NAME>".to_string(),
            ]
        );
    }

    fn sample_brief() -> JsonBrief {
        JsonBrief {
            host: "seat-1".to_string(),
            utc: "2026-12-15T00:00:00Z".to_string(),
            guard: JsonGuard {
                repo_path: "/home/user/repos/hermes-update-guard".to_string(),
                remote: "git@example:guard.git".to_string(),
                branch: "feat/overseer-json".to_string(),
                head: "c6710c7".to_string(),
                origin_master: "c6710c7".to_string(),
                cargo_version: "0.8.2".to_string(),
                tree_clean: Some(true),
                binary_path: "/usr/local/bin/hermes-update-guard".to_string(),
                version: "0.8.2".to_string(),
                sha256: "abc123".to_string(),
                binary_matches_repo_build: Some(true),
            },
            hermes: JsonHermes {
                version_line:
                    "Hermes Agent v1.0.4+199.g3466ada (2026.9.24) · stable · local 3466adaba8ff"
                        .to_string(),
                version: "v1.0.4+199.g3466ada".to_string(),
                release_date: "2026.9.24".to_string(),
                channel: "stable".to_string(),
                local_sha: "3466adaba8ff".to_string(),
                install_method: "git".to_string(),
                install_dir: "/home/user/.hermes/hermes-agent".to_string(),
                product_repo_path: "/home/user/.hermes/hermes-agent".to_string(),
                product_remote: "git@example:hermes-agent.git".to_string(),
                target_line: "none (newest stable) on stable".to_string(),
                target_version: "none (newest stable)".to_string(),
                venv: "free (probe exit 0)".to_string(),
                gateway_pid: Some(4242),
                gateway_state: "active".to_string(),
                nrestarts: Some(0),
                desktop: "not running".to_string(),
            },
            last_run: None,
            backup: JsonBackup {
                root: "/mnt/backup/hermes".to_string(),
                device: "/dev/sdb1".to_string(),
                mount: Some(true),
                free_gb: Some(12.5),
            },
            baseline: JsonBaseline {
                stamp: "20261215-000000".to_string(),
                age_s: Some(60),
            },
            unfilled: vec!["<HOSTS_TO_LEAVE_ALONE>".to_string()],
        }
    }

    #[test]
    fn json_brief_serializes_to_parseable_object_with_expected_keys() {
        let brief = sample_brief();
        let text = serde_json::to_string(&brief).expect("brief must serialize");
        let value: Value = serde_json::from_str(&text).expect("brief must be valid JSON");
        for key in [
            "host", "utc", "guard", "hermes", "last_run", "backup", "baseline", "unfilled",
        ] {
            assert!(value.get(key).is_some(), "missing top-level key {key}");
        }
        for key in [
            "repo_path",
            "remote",
            "branch",
            "head",
            "origin_master",
            "cargo_version",
            "tree_clean",
            "binary_path",
            "version",
            "sha256",
            "binary_matches_repo_build",
        ] {
            assert!(value["guard"].get(key).is_some(), "missing guard key {key}");
        }
        for key in [
            "version_line",
            "version",
            "release_date",
            "channel",
            "local_sha",
            "install_method",
            "install_dir",
            "product_repo_path",
            "product_remote",
            "target_line",
            "target_version",
            "venv",
            "gateway_pid",
            "gateway_state",
            "nrestarts",
            "desktop",
        ] {
            assert!(
                value["hermes"].get(key).is_some(),
                "missing hermes key {key}"
            );
        }
        assert_eq!(value["guard"]["tree_clean"], true);
        assert_eq!(value["hermes"]["gateway_pid"], 4242);
        assert_eq!(value["backup"]["mount"], true);
        assert_eq!(value["baseline"]["age_s"], 60);
        assert_eq!(value["unfilled"][0], "<HOSTS_TO_LEAVE_ALONE>");
        assert_eq!(
            text,
            serde_json::to_string(&brief).unwrap(),
            "serialization order must be deterministic"
        );
    }

    #[test]
    fn parse_hermes_version_reads_the_real_sample() {
        let sample = "Hermes Agent v1.0.4+199.g3466ada (2026.9.24) · stable · local 3466adaba8ff\n\
Install directory: /home/user/.hermes/hermes-agent\n\
Install method: git\n\
Python: 3.14.9\n\
OpenAI SDK: 2.54.0\n";
        let info = parse_hermes_version(sample).expect("real --version output must parse");
        assert_eq!(info.version, "v1.0.4+199.g3466ada");
        assert_eq!(info.release_date, "2026.9.24");
        assert_eq!(info.channel, "stable");
        assert_eq!(info.short_sha, "3466adaba8ff");
        assert_eq!(
            info.install_dir.as_deref(),
            Some("/home/user/.hermes/hermes-agent")
        );
        assert_eq!(info.method.as_deref(), Some("git"));
    }

    #[test]
    fn parse_hermes_version_rejects_garbage() {
        assert!(parse_hermes_version("").is_none());
        assert!(parse_hermes_version("not a version line\n").is_none());
        assert!(parse_hermes_version("Hermes Agent (2026.9.24) · stable").is_none());
        assert!(parse_hermes_version("Hermes Agent v (2026) · stable · local abc").is_none());
        assert!(parse_hermes_version("Hermes Agent v1.0.4 (2026.9.24) · stable").is_none());
    }

    #[test]
    fn parse_update_check_reads_no_newer_release() {
        let sample = "→ Update channel: stable\n\
✓ No newer release: stable v1.0.4; this checkout is newer and waits for the next release (`hermes update --set-channel main` follows every commit).\n";
        let t = parse_update_check(sample).expect("no-newer output must parse");
        assert_eq!(t.version, "none (newest stable)");
        assert_eq!(t.short_sha, None);
        assert_eq!(t.channel.as_deref(), Some("stable"));
    }

    #[test]
    fn parse_update_check_reads_an_available_release() {
        let sample = "→ Update channel: stable\n\
✓ Selected release available: stable v0.22.7 (088f657)\n";
        let t = parse_update_check(sample).expect("selected-release output must parse");
        assert_eq!(t.version, "v0.22.7");
        assert_eq!(t.short_sha.as_deref(), Some("088f657"));
        assert_eq!(t.channel.as_deref(), Some("stable"));

        let target_line =
            "  TARGET : none - this update would be a NO-OP (already on the newest release)";
        let t = parse_update_check(target_line).expect("TARGET none must parse");
        assert_eq!(t.version, "none (newest stable)");
    }

    #[test]
    fn parse_update_check_rejects_garbage() {
        assert!(parse_update_check("").is_none());
        assert!(parse_update_check("fatal: could not resolve stable channel\n").is_none());
        assert!(parse_update_check("✓ Selected release available: main (088f657)\n").is_none());
    }

    #[test]
    fn parse_cargo_toml_version_reads_package_section_only() {
        let toml = "[package]\n\
name = \"hermes-update-guard\"\n\
version = \"0.8.1\"\n\
edition = \"2021\"\n\
\n\
[dependencies]\n\
serde = { version = \"1\" }\n";
        assert_eq!(parse_cargo_toml_version(toml), Some("0.8.1".to_string()));
        assert_eq!(
            parse_cargo_toml_version("[package]\nversion = '1.2.3' # comment\n"),
            Some("1.2.3".to_string())
        );
    }

    #[test]
    fn parse_cargo_toml_version_rejects_missing_or_non_package() {
        assert_eq!(parse_cargo_toml_version("garbage"), None);
        assert_eq!(
            parse_cargo_toml_version("[dependencies]\nfoo = { version = \"1\" }\n"),
            None
        );
        assert_eq!(parse_cargo_toml_version("[package]\nname = \"x\"\n"), None);
    }

    #[test]
    fn duration_and_age_formatting_are_plain_numbers() {
        assert_eq!(fmt_duration(0), "0s");
        assert_eq!(fmt_duration(65), "1m5s");
        assert_eq!(fmt_duration(3720), "1h2m");
        assert_eq!(fmt_age(45), "45s ago");
        assert_eq!(fmt_age(125), "2m ago");
        assert_eq!(fmt_age(9000), "2h 30m ago");
        assert!(format_bytes(1_500_000).contains("MB"));
    }

    #[test]
    fn local_run_stamps_are_emitted_with_an_offset_and_other_strings_pass_through() {
        let stamped = local_stamp_with_offset("2026-12-19T18:47:06");
        assert!(
            chrono::DateTime::parse_from_rfc3339(&stamped).is_ok(),
            "expected an offset on {stamped}"
        );
        assert_eq!(local_stamp_with_offset("not finished"), "not finished");
        assert_eq!(local_stamp_with_offset(""), "");
    }

    #[test]
    fn effective_status_names_each_run_state() {
        let running = serde_json::json!({
            "finished_at": null,
            "stages": [{"name":"preflight","state":"active"}]
        });
        assert_eq!(effective_status(&running), "running");
        let unknown = serde_json::json!({"finished_at": null, "stages": []});
        assert_eq!(effective_status(&unknown), "unknown");
        let verified = serde_json::json!({
            "finished_at": "2026-12-19T18:50:52", "exit_code": 0, "blockers": [],
            "stages": [{"name":"verify","state":"done"}]
        });
        assert_eq!(effective_status(&verified), "verified");
        let failed = serde_json::json!({
            "finished_at": "2026-12-19T18:50:52", "exit_code": 1,
            "blockers": ["verify: 1 verification check(s) failed"],
            "stages": [{"name":"verify","state":"failed"}]
        });
        assert_eq!(effective_status(&failed), "failed");
        let reverified = serde_json::json!({
            "finished_at": "2026-12-19T18:50:52", "exit_code": 0, "blockers": [],
            "stages": [{"name":"verify","state":"done"}],
            "reverify": {"at": "2026-12-19T20:35:26", "passed": true, "failures": []}
        });
        assert_eq!(effective_status(&reverified), "verified");
        let failed_update = serde_json::json!({
            "finished_at": "2026-12-19T18:50:52", "exit_code": 1, "blockers": ["update failed"],
            "stages": [{"name":"update","state":"failed"},{"name":"verify","state":"waiting"}],
            "reverify": {"passed": true}
        });
        assert_eq!(
            effective_status(&failed_update),
            "failed",
            "a later verify pass cannot bless a failed update stage"
        );
    }
}
