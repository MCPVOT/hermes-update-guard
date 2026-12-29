//! Did the update actually BUILD what it shipped?
//!
//! WHY (run 20261219-184706): the web UI and desktop builds were both SIGKILLed. Hermes
//! treats a failed build as owed work, not a failed update: it exits 0 and writes
//! `outcome=success`, with the truth one level down in `stages[build]=failed` and
//! `followups[]`. The guard read only `outcome`, printed `gateway+receipt ok`, and the
//! overseers downstream called the run "verified clean".
//!
//! The receipt says what failed THEN; it is never rewritten when a later launch heals
//! the build. So the verdict pairs it with a measurement of NOW: Hermes' own
//! `scripts/build/freshness.mjs`, which hashes the sources against the build output.

use serde_json::Value;
use std::path::{Path, PathBuf};
use std::time::Duration;

use crate::env;

/// Follow-up steps that mean a product was not built (Hermes' `BUILD_FOLLOWUPS`).
const BUILD_STEPS: [&str; 3] = ["launchers", "build", "completion"];

/// What the newest updater receipt admits it did not finish.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Shortfall {
    pub receipt: String,
    /// The build stage failed, or a build follow-up is owed.
    pub build: bool,
    /// Any other stage the updater recorded as failed.
    pub stages: Vec<String>,
    /// Owed steps that are not builds. Hermes retries these itself.
    pub owed: Vec<String>,
}

impl Shortfall {
    pub fn is_empty(&self) -> bool {
        !self.build && self.stages.is_empty() && self.owed.is_empty()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fresh {
    Current,
    Stale,
    Unknown(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Product {
    pub name: &'static str,
    pub fresh: Fresh,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Verdict {
    pub failures: Vec<String>,
    pub notes: Vec<String>,
}

fn shortfall_of(file: &str, v: &Value) -> Shortfall {
    let mut s = Shortfall {
        receipt: file.to_string(),
        ..Default::default()
    };
    let list = |key: &str| v.get(key).and_then(Value::as_array).cloned();
    let text = |x: &Value, key: &str| x.get(key).and_then(Value::as_str).map(str::to_string);
    for stage in list("stages").unwrap_or_default() {
        if text(&stage, "outcome").as_deref() != Some("failed") {
            continue;
        }
        match text(&stage, "name").unwrap_or_else(|| "?".into()) {
            n if n == "build" => s.build = true,
            n => s.stages.push(n),
        }
    }
    for f in list("followups").unwrap_or_default() {
        match text(&f, "step").unwrap_or_else(|| "?".into()) {
            n if BUILD_STEPS.contains(&n.as_str()) => s.build = true,
            n if !s.owed.contains(&n) => s.owed.push(n),
            _ => {}
        }
    }
    s
}

/// The newest `update_*.json` receipt by `started_at`. Unparsable files are skipped.
pub fn newest_shortfall(home: &Path) -> Option<Shortfall> {
    let dir = home.join("logs").join("update_receipts");
    let mut best: Option<(String, Shortfall)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let name = e.file_name().to_string_lossy().to_string();
        if !name.starts_with("update_") {
            continue;
        }
        let Some(v) = std::fs::read_to_string(e.path())
            .ok()
            .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        else {
            continue;
        };
        let started = v
            .get("started_at")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if best.as_ref().is_none_or(|(s, _)| started > *s) {
            best = Some((started, shortfall_of(&name, &v)));
        }
    }
    best.map(|(_, s)| s)
}

/// Was a build killed from outside rather than broken? Exit 137 is 128 + SIGKILL: an
/// OOM killer or a thermal watchdog. The source is fine, so a cooler retry can work,
/// while a compile error would only fail again.
pub fn was_killed(output: &str) -> bool {
    output.contains("exited 137") || output.contains("signal: 'SIGKILL'")
}

/// The last run's section of Hermes' own update log.
fn last_update_log(home: &Path) -> String {
    let text = std::fs::read_to_string(home.join("logs").join("update.log")).unwrap_or_default();
    match text.rfind("=== hermes update started") {
        Some(i) => text[i..].to_string(),
        None => text,
    }
}

fn version_key(p: &Path) -> Vec<u64> {
    p.file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .split(|c: char| !c.is_ascii_digit())
        .filter_map(|s| s.parse().ok())
        .collect()
}

/// Hermes' managed Node runtimes, newest first. Only these may read the build
/// receipt: it records the Node version, so a system `node` would call it stale.
fn managed_nodes(home: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = std::fs::read_dir(home.join("tools"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .is_some_and(|n| n.to_string_lossy().starts_with("node-"))
        })
        .collect();
    dirs.sort_by_key(|p| std::cmp::Reverse(version_key(p)));
    dirs.into_iter()
        .map(|d| {
            if cfg!(windows) {
                d.join("node.exe")
            } else {
                d.join("bin").join("node")
            }
        })
        .filter(|p| p.is_file())
        .collect()
}

fn measure(repo: &Path, nodes: &[PathBuf], product: &str, out: &Path) -> Fresh {
    let script = repo.join("scripts").join("build").join("freshness.mjs");
    let (script, repo_s, out_s) = (
        script.to_string_lossy().into_owned(),
        repo.to_string_lossy().into_owned(),
        out.to_string_lossy().into_owned(),
    );
    let args = [
        script.as_str(),
        "--source",
        repo_s.as_str(),
        "--product",
        product,
        "--out",
        out_s.as_str(),
    ];
    let mut why = "no managed Node runtime under tools/".to_string();
    let mut stale = false;
    for node in nodes {
        match env::run_capture_stdout_timeout(
            node,
            &args,
            Some(repo),
            None,
            Duration::from_secs(90),
        ) {
            Ok((0, o)) if o.trim() == "true" => return Fresh::Current,
            Ok((0, o)) if o.trim() == "false" => stale = true,
            Ok((c, _)) => why = format!("freshness.mjs exited {c}"),
            Err(e) => why = e.to_string(),
        }
    }
    if stale {
        Fresh::Stale
    } else {
        Fresh::Unknown(why)
    }
}

/// Measure every product this checkout builds. Empty when the install has no
/// frontend sources or predates `freshness.mjs`: nothing to claim either way.
pub fn products(home: &Path) -> Vec<Product> {
    let repo = home.join("hermes-agent");
    if !repo.join("scripts/build/freshness.mjs").is_file() {
        return Vec::new();
    }
    let nodes = managed_nodes(home);
    let mut out = Vec::new();
    let mut add = |name, product, dir: &str| {
        out.push(Product {
            name,
            fresh: measure(&repo, &nodes, product, &repo.join(dir)),
        })
    };
    if repo.join("ui-tui/package.json").is_file() {
        add("TUI", "tui", "ui-tui/dist");
    }
    if repo.join("web/package.json").is_file() {
        add("web UI", "web", "hermes_cli/web_dist");
    }
    // Only a host that has packaged the desktop app owes one.
    if repo.join("apps/desktop/release").is_dir() {
        add("desktop app", "desktop", "apps/desktop/dist");
    }
    out
}

/// Combine what the receipt admits with what is on disk now.
///
/// A stale product with a clean receipt is a note: local source edits make it stale and
/// the next launch rebuilds it. A FAILED build is a failure unless every product is
/// proven current, and "could not measure" is not proof.
pub fn judge(short: Option<&Shortfall>, products: &[Product], killed: bool) -> Verdict {
    let mut v = Verdict::default();
    let build_failed = short.is_some_and(|s| s.build);
    let cause = if killed {
        " (killed by SIGKILL: out of memory or a thermal watchdog, not a compile error)"
    } else {
        ""
    };
    for p in products {
        match (&p.fresh, build_failed) {
            (Fresh::Current, _) => {}
            (Fresh::Stale, true) => v.failures.push(format!(
                "build owed: the {} is stale, the updater's build failed{cause}",
                p.name
            )),
            (Fresh::Stale, false) => v.notes.push(format!(
                "the {} is older than its sources; the next launch rebuilds it",
                p.name
            )),
            (Fresh::Unknown(why), true) => v.failures.push(format!(
                "build owed: the updater's build failed{cause} and the {} could not be measured: {why}",
                p.name
            )),
            (Fresh::Unknown(why), false) => v
                .notes
                .push(format!("the {} could not be measured: {why}", p.name)),
        }
    }
    let Some(s) = short else {
        return v;
    };
    if build_failed && products.is_empty() {
        v.failures.push(format!(
            "build owed: the updater's build failed{cause} and this checkout has no freshness check to prove it healed"
        ));
    } else if build_failed && v.failures.is_empty() {
        v.notes.push(
            "the updater's build failed during that run and has since been rebuilt".to_string(),
        );
    }
    for stage in &s.stages {
        v.failures.push(format!(
            "updater stage '{stage}' failed although the receipt says success"
        ));
    }
    if !s.owed.is_empty() {
        v.notes.push(format!(
            "the updater still owes: {} (it retries on the next launch)",
            s.owed.join(", ")
        ));
    }
    v
}

/// The verify section: print each product, then push every failure.
pub fn check(home: &Path, failures: &mut Vec<String>) {
    let short = newest_shortfall(home);
    let products = products(home);
    for p in &products {
        match &p.fresh {
            Fresh::Current => println!("  ok   {} matches its sources", p.name),
            Fresh::Stale => println!("  !    {} is STALE", p.name),
            Fresh::Unknown(why) => println!("  !    {} not measured: {why}", p.name),
        }
    }
    let killed = short.as_ref().is_some_and(|s| s.build) && was_killed(&last_update_log(home));
    let v = judge(short.as_ref(), &products, killed);
    for n in &v.notes {
        println!("  !    {n}");
    }
    for f in &v.failures {
        println!("  FAIL {f}");
    }
    if products.is_empty() && v.failures.is_empty() {
        println!("  no frontend builds to check in this install");
    }
    failures.extend(v.failures);
}

/// Drops the updater's embedded launcher source from its failure text. One killed
/// build prints 120 lines of Python around the one line that matters; the run of
/// 2026-12-19 did it twice and buried both failures. Hermes keeps the raw copy in
/// `logs/update.log`.
#[derive(Default)]
pub struct Slimmer {
    skipping: bool,
    skipped: usize,
}

impl Slimmer {
    pub fn line(&mut self, line: &str) -> Option<String> {
        let t = line.trim_start();
        if self.skipping {
            // `<fds> <command> exited <code>` closes the dump. A new updater step
            // means the closing line never came, so stop hiding output.
            let closes = t.starts_with(|c: char| c.is_ascii_digit()) && t.contains(" exited ");
            let step = t.starts_with(['→', '✓', '✗', '⚠', '☤', '↻', '▶']);
            if !closes && !step {
                self.skipped += 1;
                return None;
            }
            self.skipping = false;
            let n = std::mem::take(&mut self.skipped);
            return Some(format!(
                "    [{n} lines of launcher source omitted]\n{line}"
            ));
        }
        if line.trim_end().ends_with(" -I -S -c") {
            self.skipping = true;
        }
        Some(line.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The 2026-12-19 receipt, reduced to the fields that matter.
    fn dec19() -> Value {
        serde_json::json!({
            "outcome": "success",
            "stages": [
                {"name": "deps", "outcome": "success"},
                {"name": "build", "outcome": "failed"},
                {"name": "restart", "outcome": "success"}
            ],
            "followups": [{"step": "build", "reason": "web UI build: ..."}]
        })
    }

    fn product(name: &'static str, fresh: Fresh) -> Product {
        Product { name, fresh }
    }

    #[test]
    fn a_success_receipt_with_a_failed_build_is_a_shortfall() {
        let s = shortfall_of("update_x.json", &dec19());
        assert!(s.build);
        assert!(s.stages.is_empty() && s.owed.is_empty());

        let clean = serde_json::json!({
            "outcome": "success",
            "stages": [{"name": "snapshot", "outcome": "skipped"},
                       {"name": "build", "outcome": "success"}]
        });
        assert!(shortfall_of("u", &clean).is_empty());
    }

    #[test]
    fn a_failed_build_fails_until_every_product_is_proven_current() {
        let s = shortfall_of("u", &dec19());
        let stale = judge(
            Some(&s),
            &[
                product("TUI", Fresh::Current),
                product("web UI", Fresh::Stale),
            ],
            true,
        );
        assert_eq!(stale.failures.len(), 1);
        assert!(stale.failures[0].contains("web UI") && stale.failures[0].contains("SIGKILL"));

        // Healed by a later launch: the receipt still says failed, the disk says fine.
        let healed = judge(Some(&s), &[product("web UI", Fresh::Current)], true);
        assert!(healed.failures.is_empty());
        assert_eq!(healed.notes.len(), 1);

        // Could not measure is not proof, and neither is having nothing to measure.
        let unknown = judge(
            Some(&s),
            &[product("web UI", Fresh::Unknown("no node".into()))],
            false,
        );
        assert_eq!(unknown.failures.len(), 1);
        assert_eq!(judge(Some(&s), &[], false).failures.len(), 1);
    }

    #[test]
    fn a_stale_product_without_a_failed_build_is_only_a_note() {
        let v = judge(None, &[product("web UI", Fresh::Stale)], false);
        assert!(v.failures.is_empty());
        assert_eq!(v.notes.len(), 1);
    }

    #[test]
    fn another_failed_stage_fails_and_another_followup_is_a_note() {
        let v = serde_json::json!({
            "stages": [{"name": "restart", "outcome": "failed"}],
            "followups": [{"step": "maintenance"}, {"step": "maintenance"}]
        });
        let s = shortfall_of("u", &v);
        assert!(!s.build);
        let j = judge(Some(&s), &[], false);
        assert_eq!(j.failures.len(), 1);
        assert!(j.failures[0].contains("restart"));
        assert_eq!(j.notes.len(), 1);
    }

    #[test]
    fn only_a_real_kill_counts_as_killed() {
        assert!(was_killed("node web.mjs exited 137"));
        assert!(was_killed("  signal: 'SIGKILL',"));
        // The launcher's own source mentions SIGKILL in every failure it prints.
        assert!(!was_killed("KILL = signal.SIGKILL  # windows-footgun"));
        assert!(!was_killed("pnpm run build exited 1"));
    }

    #[test]
    fn the_newest_receipt_wins_and_junk_is_skipped() {
        let root = std::env::temp_dir().join(format!("hug-short-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = root.join("logs/update_receipts");
        std::fs::create_dir_all(&dir).unwrap();
        let mut old = dec19();
        old["started_at"] = "2026-12-14T00:00:00+00:00".into();
        std::fs::write(dir.join("update_old.json"), old.to_string()).unwrap();
        std::fs::write(
            dir.join("update_new.json"),
            r#"{"started_at":"2026-12-19T00:00:00+00:00","outcome":"success","stages":[]}"#,
        )
        .unwrap();
        std::fs::write(dir.join("update_bad.json"), "{nope").unwrap();
        let s = newest_shortfall(&root).unwrap();
        assert_eq!(s.receipt, "update_new.json");
        assert!(s.is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn node_versions_sort_by_number_not_by_text() {
        let key = |s: &str| version_key(Path::new(s));
        assert!(key("node-26.12.1-linux-x64") > key("node-26.9.0-linux-x64"));
    }

    #[test]
    fn the_launcher_dump_collapses_and_the_verdict_line_survives() {
        let mut s = Slimmer::default();
        let out: Vec<String> = [
            "  ✗ Building the web UI failed",
            "  ⚠ web UI build failed: /venv/bin/python -I -S -c ",
            "import os, signal",
            "    kill(live)",
            " 9 /tools/node web.mjs exited 137",
            "→ Building desktop packaged app…",
        ]
        .iter()
        .filter_map(|l| s.line(l))
        .collect();
        let text = out.join("\n");
        assert!(!text.contains("import os"));
        assert!(text.contains("[2 lines of launcher source omitted]"));
        assert!(text.contains("exited 137") && text.contains("Building desktop"));
    }

    #[test]
    fn a_dump_without_its_closing_line_stops_at_the_next_step() {
        let mut s = Slimmer::default();
        s.line("  ⚠ x failed: python -I -S -c");
        assert!(s.line("import os").is_none());
        assert!(s.line("  ✓ Building the TUI").is_some());
        assert!(s.line("plain text").is_some());
    }
}
