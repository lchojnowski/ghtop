use std::collections::HashMap;
use std::path::PathBuf;

use crate::collector::profile::{Profile, ProviderKind};
use crate::collector::CollectorConfig;

#[derive(Clone, Copy)]
pub struct PanelVisibility {
    pub quota: bool,
    pub runs: bool,
}

impl Default for PanelVisibility {
    fn default() -> Self {
        Self {
            quota: true,
            runs: true,
        }
    }
}

pub struct AppConfig {
    pub theme: String,
    pub panels: PanelVisibility,
    /// UI language override. Empty string means auto-detect from `LANG`.
    /// Recognized values: "en", "zh" (anything starting with "zh" maps to Simplified Chinese).
    pub language: String,
    /// Per-org Actions-minute caps the user knows about (the billing
    /// API doesn't expose them). Parsed from
    /// `org_limits = "PhishSpot:3000,NovaBPM:50000"`.
    pub org_limits: HashMap<String, u64>,
    /// Polling cadence + scope + backoff thresholds for the collector.
    /// Defaults are the "balanced" profile; every field is overridable via
    /// `poll_*_secs`, `stale_push_days`, `max_repos`, `runs_per_repo`,
    /// `conserve_pct`, `critical_pct` keys (and a few env vars in `main`).
    pub collector: CollectorConfig,
    /// Monitored accounts, built from the `accounts` / `account.<name>.*`
    /// keys. Without an `accounts` key this is the single implicit legacy
    /// profile (gh's active account on github.com) so single-account users
    /// see zero change.
    pub profiles: Vec<Profile>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            theme: "btop".to_string(),
            panels: PanelVisibility::default(),
            language: String::new(),
            org_limits: HashMap::new(),
            collector: CollectorConfig::default(),
            profiles: vec![Profile::legacy_github()],
        }
    }
}

fn config_path() -> Option<PathBuf> {
    dirs::config_dir().map(|d| d.join("ghtop").join("config.toml"))
}

pub fn load_config() -> AppConfig {
    let path = match config_path() {
        Some(p) => p,
        None => return AppConfig::default(),
    };

    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(_) => return AppConfig::default(),
    };

    parse_config(&content)
}

/// Parse a config body into an `AppConfig`. Split out from `load_config` so
/// it can be unit-tested without touching the filesystem.
fn parse_config(content: &str) -> AppConfig {
    let mut config = AppConfig::default();
    let mut account_names: Option<Vec<String>> = None;
    // (name, field, value) for every `account.<name>.<field>` line.
    let mut account_keys: Vec<(String, String, String)> = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.starts_with('#') || line.is_empty() {
            continue;
        }
        if let Some((key, val)) = line.split_once('=') {
            let key = key.trim();
            let val = val.trim();
            let val = if let Some(comment_pos) = val.find('#') {
                val[..comment_pos].trim()
            } else {
                val
            };
            let val = val.trim_matches('"').trim_matches('\'');
            match key {
                "theme" => config.theme = val.to_string(),
                "language" => config.language = val.to_string(),
                "show_quota" => config.panels.quota = parse_bool(val).unwrap_or(true),
                "show_runs" => config.panels.runs = parse_bool(val).unwrap_or(true),
                "org_limits" => config.org_limits = parse_org_limits(val),
                // Collector cadence / scope / backoff knobs. Malformed
                // values are ignored, leaving the balanced default.
                "poll_repos_secs" => {
                    if let Ok(v) = val.parse() {
                        config.collector.interval_repos = v;
                    }
                }
                "poll_billing_secs" => {
                    if let Ok(v) = val.parse() {
                        config.collector.interval_billing = v;
                    }
                }
                "poll_runs_secs" => {
                    if let Ok(v) = val.parse() {
                        config.collector.interval_runlist = v;
                    }
                }
                "poll_hot_secs" => {
                    if let Ok(v) = val.parse() {
                        config.collector.interval_hot = v;
                    }
                }
                "poll_selected_secs" => {
                    if let Ok(v) = val.parse() {
                        config.collector.interval_selected = v;
                    }
                }
                "stale_push_days" => {
                    if let Ok(v) = val.parse::<u64>() {
                        config.collector.stale_push_secs = v * 24 * 3600;
                    }
                }
                "max_repos" => {
                    if let Ok(v) = val.parse() {
                        config.collector.max_repos = v;
                    }
                }
                "runs_per_repo" => {
                    if let Ok(v) = val.parse() {
                        config.collector.runs_per_repo = v;
                    }
                }
                "conserve_pct" => {
                    if let Ok(v) = val.parse() {
                        config.collector.conserve_pct = v;
                    }
                }
                "critical_pct" => {
                    if let Ok(v) = val.parse() {
                        config.collector.critical_pct = v;
                    }
                }
                "accounts" => account_names = Some(parse_account_names(val)),
                _ => {
                    // `account.<name>.<field>` keys are collected verbatim
                    // and resolved into profiles after the loop.
                    if let Some((name, field)) = key
                        .strip_prefix("account.")
                        .and_then(|rest| rest.split_once('.'))
                    {
                        account_keys.push((
                            name.trim().to_string(),
                            field.trim().to_string(),
                            val.to_string(),
                        ));
                    }
                }
            }
        }
    }
    config.profiles = build_profiles(account_names.as_deref(), &account_keys);
    config
}

/// Parse `"work, codeberg"` into trimmed, non-empty account names (order
/// preserved, case kept as written).
fn parse_account_names(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .map(|s| s.to_string())
        .collect()
}

/// Build the profile list from the `accounts` name list and the collected
/// `account.<name>.*` keys. Invalid entries are skipped with a stderr
/// warning (never fatal); with no `accounts` key — or when every entry is
/// invalid — the result is the single implicit legacy profile.
fn build_profiles(names: Option<&[String]>, keys: &[(String, String, String)]) -> Vec<Profile> {
    let Some(names) = names else {
        return vec![Profile::legacy_github()];
    };
    let lookup = |name: &str, field: &str| -> Option<&str> {
        keys.iter()
            .find(|(n, f, _)| n == name && f == field)
            .map(|(_, _, v)| v.as_str())
    };
    let mut profiles = Vec::new();
    for name in names {
        let kind = match lookup(name, "kind") {
            Some("github") => ProviderKind::GitHub,
            Some("forgejo") => ProviderKind::Forgejo,
            Some(other) => {
                eprintln!(
                    "ghtop: warning: account '{name}': unknown kind '{other}' \
                     (expected github or forgejo); skipping"
                );
                continue;
            }
            None => {
                eprintln!(
                    "ghtop: warning: account '{name}' is listed in 'accounts' \
                     but has no account.{name}.kind; skipping"
                );
                continue;
            }
        };
        match kind {
            ProviderKind::GitHub => profiles.push(Profile {
                name: name.clone(),
                kind,
                host_or_url: lookup(name, "host").unwrap_or("github.com").to_string(),
                gh_user: lookup(name, "user").map(|s| s.to_string()),
                token: None,
            }),
            ProviderKind::Forgejo => {
                let url = lookup(name, "url").filter(|s| !s.is_empty());
                let token = lookup(name, "token").filter(|s| !s.is_empty());
                match (url, token) {
                    (Some(url), Some(token)) => profiles.push(Profile {
                        name: name.clone(),
                        kind,
                        host_or_url: url.to_string(),
                        gh_user: None,
                        token: Some(token.to_string()),
                    }),
                    _ => {
                        eprintln!(
                            "ghtop: warning: account '{name}': forgejo accounts require \
                             account.{name}.url and account.{name}.token; skipping"
                        );
                        continue;
                    }
                }
            }
        }
    }
    if profiles.is_empty() {
        eprintln!(
            "ghtop: warning: no usable accounts in config; falling back to gh's active account"
        );
        profiles.push(Profile::legacy_github());
    }
    profiles
}

fn parse_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Some(true),
        "false" => Some(false),
        _ => None,
    }
}

/// Parse `"PhishSpot:3000,NovaBPM:50000"` into a `HashMap`. Malformed
/// entries are skipped silently; the config is best-effort.
fn parse_org_limits(raw: &str) -> HashMap<String, u64> {
    raw.split(',')
        .filter_map(|pair| {
            let (k, v) = pair.split_once(':')?;
            let k = k.trim();
            let v = v.trim().parse::<u64>().ok()?;
            if k.is_empty() {
                None
            } else {
                Some((k.to_string(), v))
            }
        })
        .collect()
}

pub fn save_theme(name: &str) -> Result<(), String> {
    write_with_updates(&[("theme", format!("\"{}\"", name))])
}

pub fn save_panel_visibility(panels: &PanelVisibility) -> Result<(), String> {
    write_with_updates(&[
        ("show_quota", panels.quota.to_string()),
        ("show_runs", panels.runs.to_string()),
    ])
}

/// Read the config, replace or append each (key, value) pair, write it back.
/// Lines that don't match any key are preserved verbatim so unknown keys and
/// comments survive saves driven by unrelated parts of the UI.
fn write_with_updates(updates: &[(&str, String)]) -> Result<(), String> {
    let path = config_path().ok_or("no config directory")?;
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
    }
    let content = match std::fs::read_to_string(&path) {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(e.to_string()),
    };
    let new_content = rewrite_kv_lines(&content, updates);
    std::fs::write(&path, new_content).map_err(|e| e.to_string())
}

/// Rewrite (or append) the listed `key = value` lines in a config body.
/// Every other line is preserved verbatim so keys set by the user or by a
/// different save_* helper survive.
fn rewrite_kv_lines(content: &str, updates: &[(&str, String)]) -> String {
    let mut found = vec![false; updates.len()];
    let mut out: Vec<String> = Vec::new();
    for line in content.lines() {
        let line_key = line.split_once('=').map(|(k, _)| k.trim().to_string());
        let mut replaced = false;
        if let Some(key) = line_key {
            if let Some(idx) = updates.iter().position(|(k, _)| *k == key) {
                out.push(format!("{} = {}", updates[idx].0, updates[idx].1));
                found[idx] = true;
                replaced = true;
            }
        }
        if !replaced {
            out.push(line.to_string());
        }
    }
    for (idx, (k, v)) in updates.iter().enumerate() {
        if !found[idx] {
            out.push(format!("{} = {}", k, v));
        }
    }
    out.join("\n") + "\n"
}

#[cfg(test)]
mod tests {
    use super::*;

    fn theme_update(name: &str) -> Vec<(&'static str, String)> {
        vec![("theme", format!("\"{}\"", name))]
    }

    #[test]
    fn rewrite_theme_preserves_unknown_keys() {
        let before = "# user comment\nfuture_key = 42\ntheme = \"btop\"\n";
        let after = rewrite_kv_lines(before, &theme_update("nord"));
        assert!(after.contains("# user comment"));
        assert!(after.contains("future_key = 42"));
        assert!(after.contains("theme = \"nord\""));
    }

    #[test]
    fn rewrite_theme_appends_when_missing() {
        let before = "language = \"en\"\n";
        let after = rewrite_kv_lines(before, &theme_update("gruvbox"));
        assert!(after.contains("language = \"en\""));
        assert!(after.contains("theme = \"gruvbox\""));
    }

    #[test]
    fn rewrite_panels_replaces_existing_and_appends_missing() {
        let before = "theme = \"btop\"\nshow_quota = true\n";
        let updates: Vec<(&str, String)> = vec![
            ("show_quota", "false".to_string()),
            ("show_projects", "false".to_string()),
        ];
        let after = rewrite_kv_lines(before, &updates);
        assert!(after.contains("show_quota = false"));
        assert!(!after.contains("show_quota = true"));
        assert!(after.contains("show_projects = false"));
        assert!(after.contains("theme = \"btop\""));
    }

    #[test]
    fn parse_bool_round_trips_visibility_keys() {
        assert_eq!(parse_bool("true"), Some(true));
        assert_eq!(parse_bool("False"), Some(false));
        assert_eq!(parse_bool("nope"), None);
    }

    #[test]
    fn parse_config_reads_collector_knobs_and_ignores_malformed() {
        let body = "\
poll_runs_secs = 60
poll_repos_secs = 600
stale_push_days = 3
max_repos = 10
runs_per_repo = 8
conserve_pct = 0.15
critical_pct = not_a_number
";
        let cfg = parse_config(body);
        assert_eq!(cfg.collector.interval_runlist, 60);
        assert_eq!(cfg.collector.interval_repos, 600);
        assert_eq!(cfg.collector.stale_push_secs, 3 * 24 * 3600);
        assert_eq!(cfg.collector.max_repos, 10);
        assert_eq!(cfg.collector.runs_per_repo, 8);
        assert!((cfg.collector.conserve_pct - 0.15).abs() < 1e-9);
        // Malformed value left at the default.
        let default = crate::collector::CollectorConfig::default();
        assert!((cfg.collector.critical_pct - default.critical_pct).abs() < 1e-9);
        // Untouched keys keep their defaults.
        assert_eq!(cfg.collector.interval_hot, default.interval_hot);
    }

    #[test]
    fn parse_config_empty_is_default() {
        let cfg = parse_config("");
        let default = crate::collector::CollectorConfig::default();
        assert_eq!(cfg.collector.interval_runlist, default.interval_runlist);
        assert_eq!(cfg.collector.max_repos, default.max_repos);
    }

    #[test]
    fn parse_config_multi_account_profiles() {
        let body = "\
accounts = work, codeberg
account.work.kind = github
account.work.host = ghe.example.com
account.work.user = octocat
account.codeberg.kind = forgejo
account.codeberg.url = https://codeberg.org
account.codeberg.token = sekrit
";
        let cfg = parse_config(body);
        assert_eq!(cfg.profiles.len(), 2);
        let work = &cfg.profiles[0];
        assert_eq!(work.name, "work");
        assert_eq!(work.kind, ProviderKind::GitHub);
        assert_eq!(work.host_or_url, "ghe.example.com");
        assert_eq!(work.gh_user.as_deref(), Some("octocat"));
        assert!(work.token.is_none());
        let codeberg = &cfg.profiles[1];
        assert_eq!(codeberg.name, "codeberg");
        assert_eq!(codeberg.kind, ProviderKind::Forgejo);
        assert_eq!(codeberg.host_or_url, "https://codeberg.org");
        assert_eq!(codeberg.token.as_deref(), Some("sekrit"));
    }

    #[test]
    fn parse_config_without_accounts_is_legacy_single_profile() {
        let cfg = parse_config("theme = \"nord\"\n");
        assert_eq!(cfg.profiles.len(), 1);
        let legacy = &cfg.profiles[0];
        assert_eq!(legacy.name, "github");
        assert_eq!(legacy.kind, ProviderKind::GitHub);
        assert_eq!(legacy.host_or_url, "github.com");
        assert!(legacy.gh_user.is_none());
        assert!(legacy.token.is_none());
    }

    #[test]
    fn parse_config_skips_invalid_profiles_and_falls_back_when_all_bad() {
        // Unknown kind, forgejo missing token, and a name with no kind at
        // all — everything is skipped, so the legacy profile takes over.
        let body = "\
accounts = weird, broken, ghost
account.weird.kind = gitlab
account.broken.kind = forgejo
account.broken.url = https://forgejo.example.com
";
        let cfg = parse_config(body);
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.profiles[0].name, "github");
    }

    #[test]
    fn parse_config_keeps_valid_profiles_when_some_are_invalid() {
        let body = "\
accounts = work, broken
account.work.kind = github
account.broken.kind = forgejo
";
        let cfg = parse_config(body);
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.profiles[0].name, "work");
        // GitHub profiles default the host and leave the login unset
        // (gh's active account).
        assert_eq!(cfg.profiles[0].host_or_url, "github.com");
        assert!(cfg.profiles[0].gh_user.is_none());
    }

    #[test]
    fn parse_config_ignores_account_keys_not_in_accounts() {
        let body = "\
accounts = work
account.work.kind = github
account.other.kind = forgejo
account.other.url = https://codeberg.org
account.other.token = sekrit
";
        let cfg = parse_config(body);
        assert_eq!(cfg.profiles.len(), 1);
        assert_eq!(cfg.profiles[0].name, "work");
    }

    #[test]
    fn rewrite_theme_preserves_account_lines() {
        let before = "\
accounts = work, codeberg
account.work.kind = github
account.work.user = octocat
account.codeberg.kind = forgejo
account.codeberg.token = sekrit
theme = \"btop\"
";
        let after = rewrite_kv_lines(before, &theme_update("nord"));
        for line in before.lines() {
            if line.starts_with("account") {
                assert!(after.contains(line), "lost line: {line}");
            }
        }
        assert!(after.contains("theme = \"nord\""));
    }

    #[test]
    fn parse_org_limits_basic() {
        let m = parse_org_limits("PhishSpot:3000,NovaBPM:50000");
        assert_eq!(m.get("PhishSpot"), Some(&3000));
        assert_eq!(m.get("NovaBPM"), Some(&50000));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn parse_org_limits_skips_malformed_entries() {
        let m = parse_org_limits("good:100,malformed,empty:,:200,space org : 7 , bad:not-num");
        // Only the valid `good:100` and `space org:7` survive.
        assert_eq!(m.get("good"), Some(&100));
        assert_eq!(m.get("space org"), Some(&7));
        assert_eq!(m.len(), 2);
    }

    #[test]
    fn rewrite_language_replaces_existing() {
        let before = "theme = \"btop\"\nlanguage = \"en\"\n";
        let updates: Vec<(&str, String)> = vec![("language", "\"zh\"".to_string())];
        let after = rewrite_kv_lines(before, &updates);
        assert!(after.contains("language = \"zh\""));
        assert!(!after.contains("language = \"en\""));
        assert!(after.contains("theme = \"btop\""));
    }
}
