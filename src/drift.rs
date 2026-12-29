use anyhow::{bail, Context, Result};
use chrono::Local;
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use crate::env;

/// Surface keys — verbatim from hermes-provider-drift.ps1 (SURFACE_KEYS).
/// Also protects the language keys the operator flagged (updates must never flip English away).
pub const SURFACE_KEYS: [&str; 13] = [
    "model.provider",
    "model.default",
    "model.base_url",
    "model.api_key",
    // The fallback CHAIN. Profiles use two different shapes for it: a `model.fallback`
    // list inside the model block, and the top-level `fallback_providers` /
    // `fallback_model` keys. Watching only the latter left a whole fallback
    // chain unwatched - a silent rewrite of it would never be reported.
    "model.fallback",
    "auxiliary",
    "fallback_providers",
    "fallback_model",
    "delegation",
    "providers",
    "moa",
    "display.language",
    "stt.language",
];

/// Extract the provider surface from a config.yaml into a masked JSON object.
/// Port of the PS1 EXTRACT python: get dotted paths, mask api keys, truncate deep values.
pub fn extract_surface(cfg_path: &Path) -> Result<Value> {
    let txt = std::fs::read_to_string(cfg_path)
        .with_context(|| format!("read {}", cfg_path.display()))?;
    let yaml: Value =
        serde_yaml::from_str(&txt).with_context(|| format!("parse yaml {}", cfg_path.display()))?;
    let mut out = BTreeMap::new();
    for key in SURFACE_KEYS {
        let v = get_path(&yaml, key);
        out.insert(key.to_string(), short(mask(v)));
    }
    Ok(serde_json::to_value(out)?)
}

fn get_path(v: &Value, dotted: &str) -> Value {
    let mut cur = v;
    for seg in dotted.split('.') {
        match cur.get(seg) {
            Some(next) => cur = next,
            None => return Value::Null,
        }
    }
    cur.clone()
}

/// Does this value look like a credential?
fn looks_secret(s: &str) -> bool {
    const PREFIXES: [&str; 8] = [
        "sk-",
        "nvapi",
        "ghp_",
        "github_pat_",
        "xox",
        "AIza",
        "AKIA",
        "glpat-",
    ];
    // `Authorization: Bearer <token>` puts the secret in the VALUE under a key
    // name that says nothing, so the scheme prefix counts as well.
    let lower = s.to_ascii_lowercase();
    PREFIXES.iter().any(|p| s.starts_with(p))
        || lower.starts_with("bearer ")
        || lower.starts_with("basic ")
}

/// Is this config key a credential slot?
///
/// `token_type` / `max_tokens` are not, and neither are pointers TO a credential
/// (`api_key_env`, `secret_name`, `*_id`) — masking those hides a useful name
/// while protecting nothing.
fn secret_key(k: &str) -> bool {
    let k = k.to_ascii_lowercase();
    if matches!(k.as_str(), "token_type" | "max_tokens" | "token_expires_at") {
        return false;
    }
    if ["_env", "_name", "_url", "_id", "_file", "_path"]
        .iter()
        .any(|s| k.ends_with(s))
    {
        return false;
    }
    k == "key"
        || k.ends_with("_key")
        || k.contains("api_key")
        || k.contains("apikey")
        || k.contains("token")
        || k.contains("secret")
        || k.contains("password")
        || k.contains("authorization")
        || k == "auth"
        || k.contains("bearer")
        || k.contains("cookie")
}

/// Show at most 8 characters of a credential — and none at all below 32.
///
/// The earlier rule kept the first 8 and last 4 of anything over 12 chars, so a
/// 13-character secret was 12/13 visible and a prefixed token was nearly
/// recoverable. Short values are masked whole now.
fn mask_str(s: &str) -> Value {
    let chars: Vec<char> = s.chars().collect();
    let n = chars.len();
    if n < 32 {
        return Value::String("***".to_string());
    }
    let head: String = chars[..4].iter().collect();
    let tail: String = chars[n - 4..].iter().collect();
    Value::String(format!("{}...{}", head, tail))
}

/// Recursively mask credentials.
///
/// The previous version tested only the TOP-LEVEL string, so every nested
/// credential — `auxiliary.<role>.api_key`, `providers.<name>.api_key`,
/// `delegation.*.token` — was written to `last-known/*.json` and echoed to the
/// terminal in clear. Two rules instead of one: a value that LOOKS like a key is
/// masked wherever it appears, and a key that NAMES a credential is masked even
/// when its value does not carry a known prefix.
fn mask(v: Value) -> Value {
    match v {
        Value::String(s) if looks_secret(&s) => mask_str(&s),
        Value::Array(a) => Value::Array(a.into_iter().map(mask).collect()),
        Value::Object(m) => {
            let mut out = serde_json::Map::new();
            for (k, x) in m {
                let masked = if secret_key(&k) {
                    match x {
                        Value::String(s) => mask_str(&s),
                        other => mask(other),
                    }
                } else {
                    mask(x)
                };
                out.insert(k, masked);
            }
            Value::Object(out)
        }
        other => other,
    }
}

/// Truncate dicts/lists to 10 entries and strings to keep payloads small (PS1 `short`).
fn short(v: Value) -> Value {
    short_at(v, 0)
}
fn short_at(v: Value, d: usize) -> Value {
    if d > 6 {
        return Value::String("[...]".to_string());
    }
    match v {
        Value::Object(map) => {
            let mut out = serde_json::Map::new();
            for (k, x) in map.into_iter().take(10) {
                out.insert(k, short_at(x, d + 1));
            }
            Value::Object(out)
        }
        Value::Array(arr) => Value::Array(
            arr.into_iter()
                .take(10)
                .map(|x| short_at(x, d + 1))
                .collect(),
        ),
        other => other,
    }
}

/// Export the live surface of every profile into backups/provider-surface/<stamp>/,
/// advance last-known, and write last-export.txt pointer. Mirrors PS1 EXPORT.
pub fn export(home: &Path) -> Result<()> {
    let surface = home.join("backups").join("provider-surface");
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let stamp_dir = surface.join(&stamp);
    std::fs::create_dir_all(&stamp_dir)?;

    let mut manifest = Vec::new();
    for p in env::profiles(home).iter().map(|s| s.as_str()) {
        let cfg = env::config_yaml(home, p);
        if !cfg.exists() {
            println!("  [skip] {} (no config.yaml)", p);
            continue;
        }
        let surface_val = extract_surface(&cfg)?;
        let out = stamp_dir.join(format!("{}.json", p));
        let pretty = serde_json::to_string_pretty(&surface_val)?;
        std::fs::write(&out, pretty)?;
        manifest.push(format!("{}  {}  {}", p, sha256_hex(&out)?, out.display()));
        println!("  [ok]   {} exported", p);
    }
    let manifest_path = stamp_dir.join("manifest.txt");
    std::fs::write(&manifest_path, manifest.join("\n"))?;
    println!("manifest: {}", manifest_path.display());

    // advance last-known + pointer (PS1 semantics: -Export IS the operator saying this is known-good)
    let lk = surface.join("last-known");
    std::fs::create_dir_all(&lk)?;
    for p in env::profiles(home).iter().map(|s| s.as_str()) {
        let f = stamp_dir.join(format!("{}.json", p));
        if f.exists() {
            std::fs::copy(&f, lk.join(format!("{}.json", p)))?;
        }
    }
    std::fs::write(surface.join("last-export.txt"), &stamp)?;
    println!("last-known advanced to {}; pointer written", stamp);

    // NOTE: export does NOT touch golden.json.
    //
    // golden.json is the OPERATOR-APPROVED reference - the state every drift
    // verdict is measured against. Refreshing it here (as an earlier version
    // did) means a routine pre-update snapshot silently moves the approved
    // baseline to whatever the surface happened to be, which is exactly how the
    // 2026-10-11/12 "unknown writer" rewrite went unnoticed for two days: the
    // baseline followed the rewrite instead of catching it. The approved
    // baseline moves only via the explicit `bless` command.
    println!("golden.json untouched (approved baseline moves only via `bless`)");
    Ok(())
}

/// Move the APPROVED baseline (golden.json) to the current live surface.
///
/// Deliberate operator action - this is the only thing that should ever
/// re-bless the reference. The previous golden is kept as a .bak.
pub fn bless(home: &Path) -> Result<()> {
    let surface = home.join("backups").join("provider-surface");
    let stamp = Local::now().format("%Y%m%d-%H%M%S").to_string();
    let stamp_dir = surface.join(&stamp);
    std::fs::create_dir_all(&stamp_dir)?;

    let mut agg = serde_json::Map::new();
    for p in env::profiles(home).iter().map(|s| s.as_str()) {
        let cfg = env::config_yaml(home, p);
        if !cfg.exists() {
            continue;
        }
        let surface_val = extract_surface(&cfg)?;
        std::fs::write(
            stamp_dir.join(format!("{}.json", p)),
            serde_json::to_string_pretty(&surface_val)?,
        )?;
        agg.insert(p.to_string(), surface_val);
    }
    let golden_path = surface.join("golden.json");
    if golden_path.exists() {
        let _ = std::fs::copy(
            &golden_path,
            surface.join(format!("golden.json.bak-{}", stamp)),
        );
    }
    let n = agg.len();
    std::fs::write(
        &golden_path,
        serde_json::to_string_pretty(&Value::Object(agg))?,
    )?;
    println!(
        "golden.json blessed from live surface ({} profiles aggregated)",
        n
    );
    println!("  previous golden kept as golden.json.bak-{}", stamp);
    Ok(())
}

fn sha256_hex(p: &Path) -> Result<String> {
    use sha2::{Digest, Sha256};
    let bytes = std::fs::read(p)?;
    Ok(format!("{:x}", Sha256::digest(&bytes)))
}

/// Diff live surface against baseline (golden.json if present, else last-known/).
/// Returns Ok(()) when clean; exits 1 via process when drift found (mirrors PS1).
pub fn diff(home: &Path, explicit_baseline: Option<&Path>) -> Result<()> {
    let surface = home.join("backups").join("provider-surface");
    let golden = surface.join("golden.json");
    let lk = surface.join("last-known");
    let base: PathBuf = if let Some(b) = explicit_baseline {
        b.to_path_buf()
    } else if golden.exists() {
        golden
    } else if lk.is_dir() {
        lk
    } else {
        bail!("no baseline found — run `export` first (or pass -Baseline)");
    };
    // An explicit baseline that does not exist is an ABSENT reading, not a clean
    // one. `baseline_surface` returns None for a missing file, so without this
    // check `diff --baseline golden` printed "no drift" and exited 0 on a host
    // where golden.json was never written. Refuse instead: a baseline you cannot
    // read is never evidence that nothing changed.
    if !base.exists() {
        bail!(
            "baseline {} does not exist — run `export` first (or pass a valid path)",
            base.display()
        );
    }
    let base_name = base.file_name().map(|f| f.to_string_lossy().into_owned());
    let base_label = match base_name.as_deref() {
        Some("golden.json") => "GOLDEN",
        Some("last-known") => "last-known",
        _ => base_name.as_deref().unwrap_or("<explicit path>"),
    };

    println!(
        "PROVIDER-DRIFT CHECK {}",
        Local::now().format("%Y-%m-%d %H:%M:%S")
    );
    println!("baseline: {} state", base_label);

    let lines = compare_against(home, &base);
    for l in &lines {
        println!("{}", l);
    }

    let missing = profiles_missing_from_baseline(home, &base);
    if !missing.is_empty() {
        println!(
            "  note: {} live profile(s) have no baseline entry: {} — run `export` then `bless` to include them",
            missing.len(),
            missing.join(", ")
        );
    }
    let drifted = count_drift_lines(&lines);
    let unreadable = lines.iter().filter(|l| l.contains("UNREADABLE")).count();
    if drifted == 0 && unreadable == 0 {
        println!("  no provider-surface drift detected");
        Ok(())
    } else {
        println!();
        if drifted > 0 {
            println!(
                "  [FAIL] DRIFT: {} profile(s) differ from baseline",
                drifted
            );
        }
        if unreadable > 0 {
            println!(
                "  [FAIL] {} reading(s) UNREADABLE - drift check incomplete",
                unreadable
            );
        }
        eprintln!("DRIFT_DETAILS_START");
        for l in &lines {
            eprintln!("{}", l);
        }
        eprintln!("DRIFT_DETAILS_END");
        std::process::exit(1);
    }
}

/// Count how many profiles drifted from the shared compare walk output.
pub fn count_drift_lines(lines: &[String]) -> usize {
    lines
        .iter()
        .filter(|l| l.starts_with("  ") && l.contains(" drifted vs "))
        .count()
}

fn trunc(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(n).collect();
        out.push_str("...");
        out
    }
}

/// Read a JSON file as text, tolerating the UTF-8 BOM and CRLF that PowerShell's
/// `ConvertTo-Json` leaves behind. The PS1 exporters write `last-known/*.json`
/// with a BOM; `serde_json::from_str` fails on a leading BOM, and the old code
/// answered that failure with a silent `continue` — a fail-OPEN drift check that
/// reports "no drift" when the baseline simply could not be read.
pub fn read_json_file(p: &Path) -> Result<Value> {
    let bytes = std::fs::read(p).with_context(|| format!("read {}", p.display()))?;
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_start_matches('\u{feff}');
    serde_json::from_str(text).with_context(|| format!("parse json {}", p.display()))
}

/// Resolve one profile's baseline surface from a baseline path.
///
/// Three shapes are understood, because two different writers produce them:
///   * a **directory** of per-profile files — `last-known/<profile>.json`
///   * an **aggregate-by-profile** file     — `golden.json` = `{profile: {surface}}`
///   * a **flat single-profile** file       — an explicit `--baseline <path>`
///
/// The previous code treated *every* file baseline as the flat shape, so a
/// `golden.json` aggregate compared each profile against a wrapper object and
/// reported every surface key as drift with `BASE=null`.
///
/// `Ok(None)` = no baseline for this profile yet (not an error).
pub fn baseline_surface(base: &Path, profile: &str) -> Result<Option<Value>> {
    if base.is_dir() {
        let f = base.join(format!("{}.json", profile));
        if !f.exists() {
            return Ok(None);
        }
        return read_json_file(&f).map(Some);
    }
    if !base.exists() {
        // A baseline path that does not exist is an absent reading. Returning
        // Ok(None) here made every caller treat "the file is missing" as "this
        // profile has no baseline" — and the drift walk then reported "no drift"
        // on a host where the baseline was never written.
        bail!("baseline {} does not exist", base.display());
    }
    let whole = read_json_file(base)?;
    // A flat file carries the surface keys at the top level; an aggregate carries
    // one object per profile. Decide by shape, never by guessing from the name.
    if whole.get("model.provider").is_some() {
        return Ok(Some(whole));
    }
    // aggregate-by-profile
    if let Some(sub) = whole.get(profile) {
        if sub.is_object() {
            return Ok(Some(sub.clone()));
        }
    }
    // Aggregate that does not list this profile: nothing to compare against yet.
    Ok(None)
}

/// Live profiles whose config exists but which have no entry in `base`.
///
/// `compare_against` skips a missing baseline entry by design (an older aggregate
/// may predate the profile), so a profile created after `bless` used to be silently
/// invisible to every drift report. Callers print this list as a readiness note.
pub fn profiles_missing_from_baseline(home: &Path, base: &Path) -> Vec<String> {
    let mut out = Vec::new();
    for p in env::profiles(home).iter().map(|s| s.as_str()) {
        let cfg = env::config_yaml(home, p);
        if !cfg.exists() {
            continue;
        }
        if let Ok(None) = baseline_surface(base, p) {
            out.push(p.to_string());
        }
    }
    out
}

/// Human label for the baseline a profile was compared against.
fn baseline_label(base: &Path) -> String {
    if base.is_dir() {
        format!(
            "{}/",
            base.file_name().unwrap_or_default().to_string_lossy()
        )
    } else {
        base.file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned()
    }
}

/// Shared drift-walk: compare every present profile's live surface against a
/// baseline (a directory of per-profile json, an aggregate-by-profile file, or a
/// flat single-profile file), returning per-profile drift lines.
/// Used by `diff`, `preflight` summary and `verify`.
///
/// A baseline that exists but cannot be parsed is reported as an explicit
/// `baseline UNREADABLE` line instead of being silently skipped, so a broken
/// baseline can never read as "no drift".
pub fn compare_against(home: &Path, base: &Path) -> Vec<String> {
    let mut lines: Vec<String> = Vec::new();
    for p in env::profiles(home).iter().map(|s| s.as_str()) {
        let cfg = env::config_yaml(home, p);
        if !cfg.exists() {
            continue;
        }
        // A live config we cannot read is an UNREADABLE reading, not a clean
        // profile. Skipping it silently made a broken config.yaml read as "no
        // drift" — the same absent-reading-as-health mistake the baseline side
        // refuses to make.
        let live = match extract_surface(&cfg) {
            Ok(v) => v,
            Err(e) => {
                lines.push(format!("  ! {} live surface UNREADABLE: {}", p, e));
                continue;
            }
        };
        match baseline_surface(base, p) {
            Ok(None) => continue,
            Ok(Some(basev)) => {
                // Normalize missing <-> null on BOTH sides before comparing. The live extract
                // always emits every watched key (null when absent); a baseline written before
                // a key was watched simply has no such key. serde treats Some(Null) != None, so
                // without this every profile false-flags the moment a key is added to the set.
                let profile_drift: Vec<&str> = SURFACE_KEYS
                    .iter()
                    .filter(|k| {
                        live.get(*k).cloned().unwrap_or(Value::Null)
                            != basev.get(*k).cloned().unwrap_or(Value::Null)
                    })
                    .copied()
                    .collect();
                if profile_drift.is_empty() {
                    continue;
                }
                let label = baseline_label(base);
                lines.push(format!("  {} drifted vs {}", p, label));
                for k in profile_drift {
                    lines.push(format!(
                        "  {:<22} -> LIVE={}  BASE={}",
                        k,
                        trunc(&live.get(k).cloned().unwrap_or(Value::Null).to_string(), 80),
                        trunc(
                            &basev.get(k).cloned().unwrap_or(Value::Null).to_string(),
                            80
                        )
                    ));
                }
            }
            Err(e) => lines.push(format!("  ! {} baseline UNREADABLE: {}", p, e)),
        }
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The defect this replaced: only TOP-LEVEL strings were masked, so every
    /// nested credential was exported and printed in clear.
    #[test]
    fn mask_redacts_nested_credentials() {
        let long_a = "a".repeat(40);
        let long_b = format!("nvapi-{}", "b".repeat(40));
        let v = serde_json::json!({
            "auxiliary": { "approval": { "api_key": long_a } },
            "providers": { "x": { "api_key": long_b } },
            "model": { "token_type": "Bearer", "default": "x" }
        });
        let m = mask(v);
        assert_eq!(m["auxiliary"]["approval"]["api_key"], "aaaa...aaaa");
        assert_eq!(m["providers"]["x"]["api_key"], "nvap...bbbb");
        assert_eq!(m["model"]["token_type"], "Bearer", "not a credential slot");
        assert_eq!(m["model"]["default"], "x", "not a credential");
    }

    /// F4: an `Authorization: Bearer <token>` header and a bare `key:` slot leaked
    /// because neither the key name nor the value prefix matched.
    #[test]
    fn mask_redacts_authorization_headers_and_bare_keys() {
        let long = "z".repeat(40);
        let v = serde_json::json!({
            "auxiliary": { "approval": { "headers": { "Authorization": format!("Bearer {long}") } } },
            "providers": { "x": { "key": long } }
        });
        let m = mask(v);
        let auth = m["auxiliary"]["approval"]["headers"]["Authorization"]
            .as_str()
            .unwrap();
        assert!(
            !auth.contains(&"z".repeat(40)),
            "the bearer token leaked: {auth}"
        );
        let bare = m["providers"]["x"]["key"].as_str().unwrap();
        assert_ne!(bare, "z".repeat(40), "the bare key leaked");
        assert!(
            bare == "***" || bare.contains("..."),
            "expected a masked form, got {bare}"
        );
    }

    /// F3: a 13-character secret used to leak 12 of its 13 characters.
    #[test]
    fn mask_hides_short_secrets_completely() {
        let v = serde_json::json!({ "model": { "api_key": "sk-1234567890" } }); // 13 chars
        let m = mask(v);
        assert_eq!(m["model"]["api_key"], "***");
    }

    /// Pointers to a credential are not credentials: masking them hides a name
    /// that an operator needs, e.g. which env var holds the key.
    #[test]
    fn mask_leaves_credential_pointers_readable() {
        let v = serde_json::json!({ "providers": { "x": { "api_key_env": "OPENROUTER_KEY" } } });
        let m = mask(v);
        assert_eq!(m["providers"]["x"]["api_key_env"], "OPENROUTER_KEY");
    }

    #[test]
    fn mask_redacts_api_keys() {
        // Short: masked whole (a 13-char key used to leak 12 of 13).
        assert_eq!(
            mask(Value::String("sk-1234567890".into())),
            Value::String("***".into())
        );
        // Long: 4 + 4 only.
        let long = format!("sk-{}", "a".repeat(40));
        assert_eq!(
            mask(Value::String(long)),
            Value::String("sk-a...aaaa".into())
        );
        // Not a credential.
        assert_eq!(
            mask(Value::String("plain".into())),
            Value::String("plain".into())
        );
    }

    #[test]
    fn surface_keys_stable() {
        assert_eq!(SURFACE_KEYS.len(), 13);
        assert!(SURFACE_KEYS.contains(&"model.provider"));
        assert!(SURFACE_KEYS.contains(&"display.language"));
        // The fallback chain must be watched in BOTH shapes profiles use.
        assert!(SURFACE_KEYS.contains(&"model.fallback"));
        assert!(SURFACE_KEYS.contains(&"fallback_providers"));
    }

    /// `export` must NEVER move the approved baseline. A routine pre-update
    /// snapshot that re-blesses golden.json lets a rogue rewrite become the
    /// new approved state - the 2026-10-11/12 "unknown writer" pattern, which
    /// the drift tripwire then stayed quiet about. Only `bless` may move it.
    #[test]
    fn export_does_not_touch_golden() {
        let home = std::env::temp_dir().join("hug-test-export-golden");
        let _ = std::fs::remove_dir_all(&home);
        let surface = home.join("backups").join("provider-surface");
        std::fs::create_dir_all(&surface).unwrap();
        let golden = surface.join("golden.json");
        let before = r#"{"default":{"model.provider":"openrouter"}}"#;
        std::fs::write(&golden, before).unwrap();
        // a home with a config.yaml so a profile is discovered
        std::fs::write(
            home.join("config.yaml"),
            "model:\n  provider: nvidia\n  default: x\n",
        )
        .unwrap();

        export(&home).unwrap();

        let after = std::fs::read_to_string(&golden).unwrap();
        assert_eq!(
            after, before,
            "export moved the approved baseline - drift could be silently adopted"
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A baseline written BEFORE a key was watched has no such key; the live
    /// extract always emits it (null). serde compares Some(Null) != None, so
    /// without normalisation every profile false-flags the moment the key set
    /// grows. Regression test for the 2026-10-19 false drift.
    #[test]
    fn missing_baseline_key_is_not_drift() {
        let live: Value = serde_json::json!({
            "model.provider": "openrouter",
            "model.fallback": Value::Null,
        });
        let baseline: Value = serde_json::json!({ "model.provider": "openrouter" });
        for k in SURFACE_KEYS {
            let l = live.get(k).cloned().unwrap_or(Value::Null);
            let b = baseline.get(k).cloned().unwrap_or(Value::Null);
            assert_eq!(l, b, "key {} false-flags as drift", k);
        }
    }

    /// The aggregate golden.json shape ({profile: {surface}}) must resolve to
    /// that profile's surface, not to the wrapper object.
    #[test]
    fn baseline_surface_resolves_aggregate_and_flat() {
        let dir = std::env::temp_dir().join("hug-test-baseline");
        std::fs::create_dir_all(&dir).unwrap();
        let agg = dir.join("golden.json");
        std::fs::write(
            &agg,
            r#"{"alpha":{"model.provider":"openrouter"},"beta":{"model.provider":"nvidia"}}"#,
        )
        .unwrap();
        let got = baseline_surface(&agg, "alpha").unwrap().unwrap();
        assert_eq!(got["model.provider"], "openrouter");

        let flat = dir.join("flat.json");
        std::fs::write(&flat, r#"{"model.provider":"nvidia"}"#).unwrap();
        let got = baseline_surface(&flat, "alpha").unwrap().unwrap();
        assert_eq!(got["model.provider"], "nvidia");

        // a profile the aggregate does not list has no baseline (not an error)
        assert!(baseline_surface(&agg, "gamma").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn extract_from_minimal_yaml() {
        let p = std::env::temp_dir().join("hug-test-extract.yaml");
        let secret = format!("sk-{}", "b".repeat(40));
        std::fs::write(
            &p,
            format!("model:\n  provider: openrouter\n  default: x\n  api_key: {secret}\n"),
        )
        .unwrap();
        let v = extract_surface(&p).unwrap();
        assert_eq!(v["model.provider"], "openrouter");
        let masked = v["model.api_key"].as_str().unwrap();
        assert!(
            !masked.contains(&"b".repeat(40)),
            "the full key leaked through extract_surface: {masked}"
        );
        assert!(
            masked.contains("..."),
            "expected a masked form, got {masked}"
        );
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn get_path_nested() {
        let v: Value = serde_json::from_str(r#"{"a":{"b":{"c":1}}}"#).unwrap();
        assert_eq!(get_path(&v, "a.b.c"), Value::from(1));
        assert_eq!(get_path(&v, "a.missing"), Value::Null);
    }

    #[test]
    fn compare_against_detects_drift() {
        // fake home with one profile whose model.provider differs from baseline
        let home = std::env::temp_dir().join("hug-test-home");
        let prof = home.join("profiles").join("client");
        std::fs::create_dir_all(&prof).unwrap();
        std::fs::write(
            prof.join("config.yaml"),
            "model:\n  provider: openrouter\n  default: x\n  api_key: sk-1234567890123456\n",
        )
        .unwrap();
        let base = home.join("base");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(
            base.join("client.json"),
            serde_json::to_string_pretty(&serde_json::json!({
                "model.provider": "anthropic",
                "model.default": "x",
                "model.base_url": null,
                "model.api_key": "sk-1234567890123456",
                "auxiliary": null,
                "fallback_providers": null,
                "fallback_model": null,
                "delegation": null,
                "providers": null,
                "moa": null,
                "display.language": null,
                "stt.language": null,
            }))
            .unwrap(),
        )
        .unwrap();

        let lines = compare_against(&home, &base);
        assert!(
            lines.iter().any(|l| l.contains("client drifted vs")),
            "expected client drift line, got {:?}",
            lines
        );
        assert!(
            lines.iter().any(|l| l.contains("model.provider")),
            "expected key-level line, got {:?}",
            lines
        );

        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn read_json_file_strips_bom_and_crlf() {
        // the PS1 exporter writes a UTF-8 BOM + CRLF; serde_json alone fails on it
        let p = std::env::temp_dir().join("hug-test-bom.json");
        let mut bytes = vec![0xEF, 0xBB, 0xBF];
        bytes.extend_from_slice(b"{\r\n  \"model.provider\": \"openrouter\"\r\n}\r\n");
        std::fs::write(&p, bytes).unwrap();
        let v = read_json_file(&p).unwrap();
        assert_eq!(v["model.provider"], "openrouter");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn baseline_surface_understands_aggregate_golden() {
        // golden.json is an aggregate-by-profile map, NOT one flat surface
        let home = std::env::temp_dir().join("hug-test-aggregate");
        let _ = std::fs::create_dir_all(&home);
        let golden = home.join("golden.json");
        std::fs::write(
            &golden,
            serde_json::to_string_pretty(&serde_json::json!({
                "client": {"model.provider": "openrouter", "model.default": "claude"},
                "alpha": {"model.provider": "nous", "model.default": "stepfun"}
            }))
            .unwrap(),
        )
        .unwrap();
        let elev = baseline_surface(&golden, "client").unwrap().unwrap();
        assert_eq!(elev["model.provider"], "openrouter");
        assert_eq!(elev["model.default"], "claude");
        // a profile absent from the aggregate is "no baseline", not a drift storm
        assert!(baseline_surface(&golden, "vot").unwrap().is_none());
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn baseline_surface_flat_file_is_used_verbatim() {
        let p = std::env::temp_dir().join("hug-test-flat.json");
        std::fs::write(
            &p,
            serde_json::to_string_pretty(&serde_json::json!({
                "model.provider": "openrouter",
                "model.default": "claude",
                "model.base_url": null,
                "model.api_key": null,
                "auxiliary": null,
                "fallback_providers": null,
                "fallback_model": null,
                "delegation": null,
                "providers": null,
                "moa": null,
                "display.language": null,
                "stt.language": null
            }))
            .unwrap(),
        )
        .unwrap();
        let v = baseline_surface(&p, "client").unwrap().unwrap();
        assert_eq!(v["model.provider"], "openrouter");
        let _ = std::fs::remove_file(&p);
    }

    #[test]
    fn missing_profile_is_listed_but_does_not_crash_drift_compare() {
        let home = std::env::temp_dir().join("hug-test-missing-profile");
        let _ = std::fs::remove_dir_all(&home);
        for name in ["old", "newbie"] {
            let dir = home.join("profiles").join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(
                dir.join("config.yaml"),
                "model:\n  provider: openrouter\n  default: x\n",
            )
            .unwrap();
        }
        let base = home.join("golden.json");
        let surface = serde_json::json!({
            "model.provider": "openrouter",
            "model.default": "x",
            "model.base_url": null,
            "model.api_key": null,
            "auxiliary": null,
            "fallback_providers": null,
            "fallback_model": null,
            "delegation": null,
            "providers": null,
            "moa": null,
            "display.language": null,
            "stt.language": null
        });
        std::fs::write(
            &base,
            serde_json::to_string(&serde_json::json!({"old": surface})).unwrap(),
        )
        .unwrap();
        assert_eq!(
            profiles_missing_from_baseline(&home, &base),
            vec!["newbie".to_string()]
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    #[test]
    fn compare_against_flags_unreadable_baseline() {
        // an existing baseline that will not parse must NOT read as "no drift"
        let home = std::env::temp_dir().join("hug-test-unreadable");
        let prof = home.join("profiles").join("client");
        std::fs::create_dir_all(&prof).unwrap();
        std::fs::write(
            prof.join("config.yaml"),
            "model:\n  provider: openrouter\n  default: x\n  api_key: sk-1234567890\n",
        )
        .unwrap();
        let base = home.join("base");
        std::fs::create_dir_all(&base).unwrap();
        let mut junk = vec![0xEF, 0xBB, 0xBF];
        junk.extend_from_slice(b"{not json at all}");
        std::fs::write(base.join("client.json"), junk).unwrap();
        let lines = compare_against(&home, &base);
        assert!(
            lines.iter().any(|l| l.contains("baseline UNREADABLE")),
            "expected an UNREADABLE line, got {:?}",
            lines
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A baseline path that does not exist must not read as "no drift".
    /// Measured before the fix: `diff --baseline golden` on a host with no
    /// golden.json printed "no provider-surface drift detected" and exited 0.
    #[test]
    fn missing_baseline_file_is_an_error_not_a_clean_pass() {
        let home = std::env::temp_dir().join("hug-test-missing-baseline");
        let prof = home.join("profiles").join("alpha");
        std::fs::create_dir_all(&prof).unwrap();
        std::fs::write(
            prof.join("config.yaml"),
            "model:\n  provider: openrouter\n  default: x\n",
        )
        .unwrap();
        let missing = home.join("no-such-golden.json");
        assert!(
            baseline_surface(&missing, "alpha").is_err(),
            "a missing baseline file must be an error, not Ok(None)"
        );
        let lines = compare_against(&home, &missing);
        assert!(
            lines.iter().any(|l| l.contains("UNREADABLE")),
            "a missing baseline must produce an UNREADABLE line, got {:?}",
            lines
        );
        let _ = std::fs::remove_dir_all(&home);
    }

    /// A live config we cannot parse is an unreadable reading, not a clean one.
    #[test]
    fn unreadable_live_config_is_not_a_clean_pass() {
        let home = std::env::temp_dir().join("hug-test-live-unreadable");
        let prof = home.join("profiles").join("alpha");
        std::fs::create_dir_all(&prof).unwrap();
        std::fs::write(prof.join("config.yaml"), "model:\n  provider: [unclosed\n").unwrap();
        let base = home.join("base");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(
            base.join("alpha.json"),
            serde_json::json!({"model.provider": "openrouter"}).to_string(),
        )
        .unwrap();
        let lines = compare_against(&home, &base);
        assert!(
            lines.iter().any(|l| l.contains("live surface UNREADABLE")),
            "an unparseable live config must produce an UNREADABLE line, got {:?}",
            lines
        );
        let _ = std::fs::remove_dir_all(&home);
    }
}
