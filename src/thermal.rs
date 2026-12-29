//! CPU temperature: one reader, and the gate that keeps a heavy stage from starting hot.
//!
//! WHY (run 20261219-184706): the update started on a host already at 83 C. A host
//! watchdog then SIGKILLed the web UI build (79 C) and the desktop build (86 C); the
//! updater exits 0 for that, so the run looked clean with both products missing.
//! Starting cool and staying under the watchdog's threshold is what prevents it.
//!
//! No sensor means no gate: hosts without a readable AMD package sensor are never
//! blocked by a reading nobody took.

use std::path::Path;
use std::time::Duration;

/// Start a heavy stage only at or below this package temperature.
pub const DEFAULT_START_C: f64 = 65.0;
/// Above this the governor cuts the CPU quota (see `contain`).
pub const DEFAULT_HOT_C: f64 = 78.0;
/// How long to wait for the host to cool before refusing.
pub const DEFAULT_WAIT_S: u64 = 600;
/// One cool sample can be a dip between two bursts; this many in a row is cool.
const COOL_SAMPLES: u32 = 3;
const SAMPLE_EVERY: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, PartialEq)]
pub struct Policy {
    pub start_c: f64,
    pub hot_c: f64,
    pub wait_s: u64,
    pub ignore: bool,
}

impl Policy {
    pub fn from_env() -> Self {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Self {
        let num = |k: &str, default: f64| {
            get(k)
                .and_then(|v| v.trim().parse::<f64>().ok())
                .filter(|v| v.is_finite() && *v > 0.0)
                .unwrap_or(default)
        };
        Self {
            start_c: num("HERMES_GUARD_START_C", DEFAULT_START_C),
            hot_c: num("HERMES_GUARD_HOT_C", DEFAULT_HOT_C),
            wait_s: num("HERMES_GUARD_THERMAL_WAIT_S", DEFAULT_WAIT_S as f64) as u64,
            ignore: get("HERMES_GUARD_IGNORE_THERMAL").as_deref() == Some("1"),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Gate {
    /// No sensor on this host, or the operator waived the gate.
    NotApplied(&'static str),
    Cool {
        tctl_c: f64,
        waited_s: u64,
    },
    TooHot {
        tctl_c: f64,
        waited_s: u64,
    },
}

/// Wait until the package has been at or below `start_c` for several samples in a row.
pub fn wait_until_cool(policy: &Policy) -> Gate {
    wait_with(policy, || read().map(|r| r.0), std::thread::sleep)
}

fn wait_with(
    policy: &Policy,
    mut sample: impl FnMut() -> Option<f64>,
    mut sleep: impl FnMut(Duration),
) -> Gate {
    if policy.ignore {
        return Gate::NotApplied("HERMES_GUARD_IGNORE_THERMAL=1");
    }
    let mut waited = 0u64;
    let mut cool = 0u32;
    let mut announced = false;
    loop {
        let Some(t) = sample() else {
            return Gate::NotApplied("no CPU package sensor on this host");
        };
        if t <= policy.start_c {
            cool += 1;
            if cool >= COOL_SAMPLES {
                return Gate::Cool {
                    tctl_c: t,
                    waited_s: waited,
                };
            }
        } else {
            cool = 0;
            if waited >= policy.wait_s {
                return Gate::TooHot {
                    tctl_c: t,
                    waited_s: waited,
                };
            }
            if !announced {
                println!(
                    "  thermal: {t:.0} C, waiting for <= {:.0} C (up to {} s)",
                    policy.start_c, policy.wait_s
                );
                announced = true;
            }
        }
        sleep(SAMPLE_EVERY);
        waited += SAMPLE_EVERY.as_secs();
    }
}

/// Package temperature in C plus where it was read, preferring a `Tctl` label.
pub fn read() -> Option<(f64, String)> {
    #[cfg(target_os = "linux")]
    {
        read_from(Path::new("/sys/class/hwmon"))
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn read_from(base: &Path) -> Option<(f64, String)> {
    let mut fallback: Option<(f64, String)> = None;
    for entry in std::fs::read_dir(base).ok()?.flatten() {
        let dir = entry.path();
        let text = |f: String| {
            std::fs::read_to_string(dir.join(f))
                .unwrap_or_default()
                .trim()
                .to_string()
        };
        let name = text("name".into());
        if !matches!(name.as_str(), "k10temp" | "zenpower" | "k8temp") {
            continue;
        }
        for idx in 1..=12 {
            let Some(c) = parse_millideg(&text(format!("temp{idx}_input"))) else {
                continue;
            };
            let label = text(format!("temp{idx}_label"));
            let suffix = if label.is_empty() {
                String::new()
            } else {
                format!("({label})")
            };
            let src = format!("hwmon:{name}/temp{idx}_input{suffix}");
            if label.eq_ignore_ascii_case("Tctl") {
                return Some((c, src));
            }
            if idx == 1 && fallback.is_none() {
                fallback = Some((c, src));
            }
        }
    }
    fallback
}

fn parse_millideg(raw: &str) -> Option<f64> {
    raw.trim().parse::<i64>().ok().map(|v| v as f64 / 1000.0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(wait_s: u64) -> Policy {
        Policy {
            start_c: 65.0,
            hot_c: 78.0,
            wait_s,
            ignore: false,
        }
    }

    fn feed(samples: &[f64]) -> impl FnMut() -> Option<f64> + '_ {
        let mut i = 0;
        move || {
            let v = samples[i.min(samples.len() - 1)];
            i += 1;
            Some(v)
        }
    }

    #[test]
    fn millidegree_parsing_is_bounded_to_numbers() {
        assert_eq!(parse_millideg("54300\n"), Some(54.3));
        assert_eq!(parse_millideg("n/a"), None);
    }

    #[test]
    fn one_cool_dip_between_bursts_is_not_cool() {
        // 60 is a dip; the streak restarts and only the last three samples count.
        let g = wait_with(
            &policy(600),
            feed(&[83.0, 60.0, 80.0, 60.0, 59.0, 58.0]),
            |_| {},
        );
        assert_eq!(
            g,
            Gate::Cool {
                tctl_c: 58.0,
                waited_s: 10
            }
        );
    }

    #[test]
    fn a_host_that_never_cools_is_refused_after_the_budget() {
        let g = wait_with(&policy(10), feed(&[83.0]), |_| {});
        assert_eq!(
            g,
            Gate::TooHot {
                tctl_c: 83.0,
                waited_s: 10
            }
        );
    }

    #[test]
    fn no_sensor_and_an_explicit_waiver_never_block() {
        assert!(matches!(
            wait_with(&policy(10), || None, |_| {}),
            Gate::NotApplied(_)
        ));
        let mut p = policy(10);
        p.ignore = true;
        assert!(matches!(
            wait_with(&p, feed(&[99.0]), |_| {}),
            Gate::NotApplied(_)
        ));
    }

    #[test]
    fn junk_in_the_environment_falls_back_to_the_defaults() {
        let p = Policy::from_lookup(|k| match k {
            "HERMES_GUARD_START_C" => Some("warm".into()),
            "HERMES_GUARD_HOT_C" => Some("-3".into()),
            _ => None,
        });
        assert_eq!(p.start_c, DEFAULT_START_C);
        assert_eq!(p.hot_c, DEFAULT_HOT_C);
        assert_eq!(p.wait_s, DEFAULT_WAIT_S);
        assert!(!p.ignore);
    }

    #[test]
    fn the_tctl_label_wins_over_another_sensor() {
        let root = std::env::temp_dir().join(format!("hug-hwmon-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        for (dir, name, temp, label) in [
            ("hwmon0", "acpitz", "20000", ""),
            ("hwmon1", "k10temp", "61500", "Tctl"),
        ] {
            let d = root.join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(d.join("name"), name).unwrap();
            std::fs::write(d.join("temp1_input"), temp).unwrap();
            std::fs::write(d.join("temp1_label"), label).unwrap();
        }
        let (c, src) = read_from(&root).unwrap();
        assert_eq!(c, 61.5);
        assert!(src.contains("Tctl"));
        let _ = std::fs::remove_dir_all(&root);
    }
}
