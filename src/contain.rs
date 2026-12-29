//! Containment: run heavy commands in their own systemd scope, under a CPU quota that
//! follows the package temperature.
//!
//! Two separate failures need the same answer:
//!
//! 1. SURVIVAL. A run started from inside `hermes-gateway` lives in that unit's cgroup,
//!    and the update restarts that unit. systemd kills the whole cgroup, guard included.
//!    Its own scope is the only thing that makes a "detached" run detached on Linux.
//! 2. HEAT. `verify` checks nine databases in parallel. Peak package temperature on the
//!    EVO-X2, one run each on a desktop in use (2026-12-22):
//!
//!    | quota | period | peak |
//!    |---|---|---|
//!    | 200% | 100 ms (systemd default) | 88 C |
//!    | 150% | 100 ms | 89 C |
//!    | 100% | 100 ms | 85 C |
//!    | 100% | 10 ms | 82 C, stopped there by the test |
//!    | 75% | 10 ms | 80 C |
//!    | 50% | 10 ms | 77 C |
//!
//!    The short period is there because several threads can spend a 100 ms allowance in
//!    one simultaneous burst. Hermes' web UI build under 75% / 10 ms: 29 s, 67 C.
//!
//! The quota is applied only where a CPU sensor is readable or the operator asked for
//! one, so a small server without a sensor is not slowed for a reading nobody took.

use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use crate::thermal;

/// Total CPU for the whole scope, in percent of one core.
pub const DEFAULT_QUOTA_PCT: u32 = 75;
/// What the governor falls back to while the package is hot.
const THROTTLED_PCT: u32 = 20;
const PERIOD_US: u32 = 10_000;
/// Restore the full quota only this far below `hot_c`, or it would flap.
const HYSTERESIS_C: f64 = 8.0;

const UNIT_ENV: &str = "HERMES_GUARD_SCOPE_UNIT";
/// The pid that already tried. `exec` keeps the pid, so this is what stops a scope that
/// cannot be recognised from re-executing itself forever.
#[cfg(target_os = "linux")]
const TRIED_ENV: &str = "HERMES_GUARD_SCOPE_TRIED";

static PEAK_MILLI: AtomicI64 = AtomicI64::new(i64::MIN);

/// The hottest package temperature this process has sampled.
pub fn peak_c() -> Option<f64> {
    match PEAK_MILLI.load(Ordering::Relaxed) {
        i64::MIN => None,
        v => Some(v as f64 / 1000.0),
    }
}

/// `off`/`0` disables; a number (with or without `%`) sets it; junk means the default.
fn parse_quota(raw: Option<&str>, has_sensor: bool) -> Option<u32> {
    let default = has_sensor.then_some(DEFAULT_QUOTA_PCT);
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default;
    };
    if raw.eq_ignore_ascii_case("off") {
        return None;
    }
    match raw.trim_end_matches('%').parse::<u32>() {
        Ok(0) => None,
        Ok(n) => Some(n),
        Err(_) => default,
    }
}

fn quota_pct() -> Option<u32> {
    let raw = std::env::var("HERMES_GUARD_CPU_QUOTA").ok();
    parse_quota(raw.as_deref(), thermal::read().is_some())
}

/// The cgroup v2 path out of `/proc/<pid>/cgroup` (`0::/user.slice/...`).
fn parse_cgroup(text: &str) -> Option<String> {
    text.lines()
        .find_map(|l| l.strip_prefix("0::"))
        .map(|s| s.trim().to_string())
}

pub fn cgroup_of(pid: u32) -> Option<String> {
    parse_cgroup(&std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?)
}

/// True when this process already sits in the scope `enter` made for it.
pub fn in_scope() -> bool {
    let Ok(unit) = std::env::var(UNIT_ENV) else {
        return false;
    };
    cgroup_of(std::process::id()).is_some_and(|c| c.ends_with(&format!("/{unit}.scope")))
}

/// Re-exec this command inside its own scope. On success it does not return.
/// `Err` carries why the command is running uncontained, for the caller to print.
pub fn enter(label: &str) -> Result<(), String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::process::CommandExt;
        use std::process::{Command, Stdio};

        if in_scope() {
            return Ok(());
        }
        if std::env::var("HERMES_GUARD_NO_SCOPE").as_deref() == Ok("1") {
            return Err("HERMES_GUARD_NO_SCOPE=1".into());
        }
        let pid = std::process::id();
        if std::env::var(TRIED_ENV).ok() == Some(pid.to_string()) {
            return Err("systemd did not place this run in its scope".into());
        }
        // Probe first: exec replaces this process, so a systemd-run that cannot reach
        // the user manager would turn "no containment" into "no update".
        let usable = Command::new("systemd-run")
            .args(["--user", "--scope", "--quiet", "--collect", "--", "true"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .is_ok_and(|s| s.success());
        if !usable {
            return Err("no systemd user manager to create a scope".into());
        }
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let unit = format!("hermes-update-guard-{label}-{pid}");
        let mut cmd = Command::new("systemd-run");
        cmd.args(["--user", "--scope", "--quiet", "--collect"])
            .arg(format!("--unit={unit}"));
        if let Some(q) = quota_pct() {
            cmd.arg("-p").arg(format!("CPUQuota={q}%"));
            cmd.arg("-p")
                .arg(format!("CPUQuotaPeriodSec={}ms", PERIOD_US / 1000));
        }
        cmd.arg("--")
            .arg(exe)
            .args(std::env::args_os().skip(1))
            .env(UNIT_ENV, &unit)
            .env(TRIED_ENV, pid.to_string());
        Err(format!("could not exec systemd-run: {}", cmd.exec()))
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = label;
        Err("scopes are Linux-only".into())
    }
}

/// `cpu.max` text for a percentage of one core.
fn cpu_max(pct: Option<u32>) -> String {
    match pct {
        Some(p) => format!("{} {PERIOD_US}", PERIOD_US / 100 * p),
        None => format!("max {PERIOD_US}"),
    }
}

/// Write the quota straight to our own cgroup: no D-Bus call per temperature change.
fn set_quota(pct: Option<u32>) -> bool {
    if !in_scope() {
        return false;
    }
    let Some(cg) = cgroup_of(std::process::id()) else {
        return false;
    };
    std::fs::write(format!("/sys/fs/cgroup{cg}/cpu.max"), cpu_max(pct)).is_ok()
}

/// Should the scope be throttled now, given whether it already is?
fn throttle(tctl: f64, throttled: bool, hot_c: f64) -> bool {
    if throttled {
        tctl > hot_c - HYSTERESIS_C
    } else {
        tctl >= hot_c
    }
}

/// Samples the package for the life of a command: records the peak and, inside a
/// scope with a quota, throttles while hot. Dropping it lifts the quota, because
/// anything the updater left running in this scope must not stay capped forever.
pub struct Governor {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
    lift: bool,
}

impl Governor {
    pub fn start() -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let quota = if in_scope() { quota_pct() } else { None };
        let hot_c = thermal::Policy::from_env().hot_c;
        let handle = thermal::read().map(|_| {
            let stop = stop.clone();
            std::thread::spawn(move || {
                let mut throttled = false;
                while !stop.load(Ordering::Relaxed) {
                    if let Some((t, _)) = thermal::read() {
                        PEAK_MILLI.fetch_max((t * 1000.0) as i64, Ordering::Relaxed);
                        if let Some(full) = quota {
                            let want = throttle(t, throttled, hot_c);
                            let pct = if want { THROTTLED_PCT.min(full) } else { full };
                            if want != throttled && set_quota(Some(pct)) {
                                throttled = want;
                            }
                        }
                    }
                    std::thread::sleep(Duration::from_millis(250));
                }
            })
        });
        Self {
            stop,
            handle,
            lift: quota.is_some(),
        }
    }
}

impl Drop for Governor {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
        if self.lift {
            set_quota(None);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_default_quota_needs_a_sensor_and_an_explicit_one_does_not() {
        assert_eq!(parse_quota(None, true), Some(DEFAULT_QUOTA_PCT));
        assert_eq!(parse_quota(None, false), None);
        assert_eq!(parse_quota(Some("150%"), false), Some(150));
        assert_eq!(parse_quota(Some("40"), true), Some(40));
        assert_eq!(parse_quota(Some("off"), true), None);
        assert_eq!(parse_quota(Some("0"), true), None);
        assert_eq!(parse_quota(Some("lots"), true), Some(DEFAULT_QUOTA_PCT));
    }

    #[test]
    fn cpu_max_keeps_the_short_period_in_every_state() {
        assert_eq!(cpu_max(Some(75)), "7500 10000");
        assert_eq!(cpu_max(Some(20)), "2000 10000");
        assert_eq!(cpu_max(None), "max 10000");
    }

    #[test]
    fn the_governor_throttles_when_hot_and_does_not_flap_on_the_way_down() {
        assert!(!throttle(77.9, false, 78.0));
        assert!(throttle(78.0, false, 78.0));
        assert!(throttle(74.0, true, 78.0), "still cooling: stay throttled");
        assert!(!throttle(70.0, true, 78.0));
    }

    #[test]
    fn the_v2_cgroup_line_is_found_among_v1_lines() {
        let text = "12:cpu:/legacy\n0::/user.slice/app.slice/hermes-gateway.service\n";
        assert_eq!(
            parse_cgroup(text).as_deref(),
            Some("/user.slice/app.slice/hermes-gateway.service")
        );
        assert_eq!(parse_cgroup("12:cpu:/legacy\n"), None);
    }
}
