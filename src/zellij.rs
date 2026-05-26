//! Zellij integration: from inside a Zellij session, jump to the tab whose
//! current layout maps to the GitHub repo of the selected workflow run.
//!
//! Discovery uses `zellij action dump-layout` (available since 0.43) — it
//! emits the live layout in KDL, with `tab name="…"` blocks and per-pane
//! `cwd="…"` attributes resolved against the layout's top-level `cwd`.
//! For each unique cwd we shell out to `git -C <cwd> remote get-url origin`
//! and parse `owner/name` out of the URL. Matching is done case-insensitively
//! on `owner/name`.
//!
//! Zellij 0.43 does not expose a `focus-pane-id` action, so focus is at the
//! tab granularity via `zellij action go-to-tab-name <name>`. The user's
//! Zellaude-style layouts use one tab per project, so this is the natural
//! unit anyway.

use std::collections::{BTreeSet, HashMap};
use std::env;
use std::path::{Path, PathBuf};
use std::process::Command;

#[derive(Debug, Clone)]
pub struct RepoTab {
    pub tab_name: String,
    /// Zero-based position in the layout order, matching `dump-layout`.
    pub tab_index: usize,
    /// Distinct cwds in this tab that resolve to this repo. Usually one;
    /// can be several when the tab has multiple split panes rooted at the
    /// same project (or sub-paths within it).
    pub cwds: Vec<PathBuf>,
    /// Normalised lowercase `owner/name`.
    pub repo: String,
}

#[derive(Debug)]
pub enum ZellijError {
    NotInside,
    DumpFailed(String),
    FocusFailed(String),
}

impl std::fmt::Display for ZellijError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotInside => write!(f, "not inside zellij"),
            Self::DumpFailed(e) => write!(f, "zellij dump-layout failed: {e}"),
            Self::FocusFailed(e) => write!(f, "zellij focus failed: {e}"),
        }
    }
}

pub fn is_inside_zellij() -> bool {
    env::var("ZELLIJ_SESSION_NAME")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
}

pub fn discover_repo_tabs() -> Result<Vec<RepoTab>, ZellijError> {
    if !is_inside_zellij() {
        return Err(ZellijError::NotInside);
    }
    let dump = run_dump_layout()?;
    let tabs = parse_layout(&dump);

    // Cache cwd → repo across tabs so a project shared by several tabs
    // only costs one `git remote` call.
    let mut cwd_repo: HashMap<PathBuf, Option<String>> = HashMap::new();
    let mut out: Vec<RepoTab> = Vec::new();

    for tab in tabs {
        // Bucket cwds by the repo they resolve to.
        let mut by_repo: HashMap<String, Vec<PathBuf>> = HashMap::new();
        for cwd in &tab.cwds {
            let repo = cwd_repo
                .entry(cwd.clone())
                .or_insert_with(|| git_repo_at(cwd))
                .clone();
            if let Some(repo) = repo {
                by_repo
                    .entry(repo.to_lowercase())
                    .or_default()
                    .push(cwd.clone());
            }
        }
        for (repo, cwds) in by_repo {
            out.push(RepoTab {
                tab_name: tab.name.clone(),
                tab_index: tab.index,
                cwds,
                repo,
            });
        }
    }

    Ok(out)
}

pub fn focus_tab_by_name(name: &str) -> Result<(), ZellijError> {
    let out = Command::new("zellij")
        .args(["action", "go-to-tab-name", name])
        .output()
        .map_err(|e| ZellijError::FocusFailed(e.to_string()))?;
    if !out.status.success() {
        return Err(ZellijError::FocusFailed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    Ok(())
}

// ── internals ───────────────────────────────────────────────────────────────

fn run_dump_layout() -> Result<String, ZellijError> {
    let out = Command::new("zellij")
        .args(["action", "dump-layout"])
        .output()
        .map_err(|e| ZellijError::DumpFailed(e.to_string()))?;
    if !out.status.success() {
        return Err(ZellijError::DumpFailed(
            String::from_utf8_lossy(&out.stderr).trim().to_string(),
        ));
    }
    String::from_utf8(out.stdout).map_err(|e| ZellijError::DumpFailed(e.to_string()))
}

#[derive(Debug)]
struct RawTab {
    name: String,
    index: usize,
    /// Deduplicated, in insertion order.
    cwds: Vec<PathBuf>,
}

/// Parse `zellij action dump-layout` output into per-tab cwd lists.
///
/// The format is KDL but regular enough to scan line-wise without pulling
/// in a full parser: tab blocks are `tab name="…" … {`, pane cwds appear
/// as `cwd="…"` attributes on `pane` lines, and the layout-level base
/// directory is `cwd "/abs/path"` at the top of the `layout {…}` block.
fn parse_layout(text: &str) -> Vec<RawTab> {
    let mut tabs: Vec<RawTab> = Vec::new();
    let mut base_cwd: Option<PathBuf> = None;
    let mut current: Option<RawTab> = None;
    let mut tab_open_depth: Option<i32> = None;
    let mut depth: i32 = 0;

    for line in text.lines() {
        let trimmed = line.trim();

        // Top-level base cwd: `cwd "/abs/path"` at depth 1, before any tab.
        if depth == 1
            && current.is_none()
            && trimmed.starts_with("cwd ")
            && !trimmed.starts_with("cwd=")
        {
            if let Some(p) = extract_first_quoted(trimmed) {
                base_cwd = Some(PathBuf::from(p));
            }
        }

        // New tab: `tab name="…" … {`
        if trimmed.starts_with("tab ") {
            if let Some(name) = extract_attr(trimmed, "name") {
                tab_open_depth = Some(depth);
                current = Some(RawTab {
                    name,
                    index: tabs.len(),
                    cwds: Vec::new(),
                });
            }
        }

        // Pane cwd inside a tab.
        if current.is_some() {
            if let Some(raw) = extract_attr(trimmed, "cwd") {
                let p = PathBuf::from(&raw);
                let abs = if p.is_absolute() {
                    p
                } else if let Some(base) = &base_cwd {
                    base.join(&p)
                } else {
                    p
                };
                if let Some(t) = current.as_mut() {
                    if !t.cwds.contains(&abs) {
                        t.cwds.push(abs);
                    }
                }
            }
        }

        // Track brace depth after attribute extraction so `tab_open_depth`
        // captures the depth *before* the tab's `{` is consumed.
        for c in line.chars() {
            match c {
                '{' => depth += 1,
                '}' => {
                    depth -= 1;
                    if let (Some(open), Some(tab)) = (tab_open_depth, current.as_ref()) {
                        if depth <= open {
                            tabs.push(RawTab {
                                name: tab.name.clone(),
                                index: tab.index,
                                cwds: tab.cwds.clone(),
                            });
                            current = None;
                            tab_open_depth = None;
                        }
                    }
                }
                _ => {}
            }
        }
    }

    tabs
}

/// `name="value"` attribute extractor. Requires `key` to be preceded by a
/// space or be at the start of the trimmed line, to avoid matching a
/// substring of a larger identifier.
fn extract_attr(line: &str, key: &str) -> Option<String> {
    let needle = format!("{key}=\"");
    let mut search_start = 0;
    while let Some(rel) = line[search_start..].find(&needle) {
        let abs = search_start + rel;
        let preceded_ok = abs == 0 || matches!(line.as_bytes()[abs - 1], b' ' | b'\t');
        if preceded_ok {
            let after = &line[abs + needle.len()..];
            if let Some(end) = after.find('"') {
                return Some(after[..end].to_string());
            }
        }
        search_start = abs + needle.len();
    }
    None
}

/// First quoted substring on a line, e.g. `cwd "/abs"` → `Some("/abs")`.
fn extract_first_quoted(line: &str) -> Option<String> {
    let start = line.find('"')?;
    let after = &line[start + 1..];
    let end = after.find('"')?;
    Some(after[..end].to_string())
}

fn git_repo_at(cwd: &Path) -> Option<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["remote", "get-url", "origin"])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let url = String::from_utf8(out.stdout).ok()?.trim().to_string();
    parse_github_url(&url)
}

/// Extract `owner/name` from common GitHub remote URL forms:
///   https://github.com/owner/name(.git)?
///   git@github.com:owner/name(.git)?
///   ssh://git@github.com/owner/name(.git)?
fn parse_github_url(url: &str) -> Option<String> {
    let s = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let tail = if let Some(idx) = s.find("github.com/") {
        &s[idx + "github.com/".len()..]
    } else if let Some(idx) = s.find("github.com:") {
        &s[idx + "github.com:".len()..]
    } else {
        return None;
    };
    let mut parts = tail.splitn(3, '/');
    let owner = parts.next()?.trim();
    let name = parts.next()?.trim();
    if owner.is_empty() || name.is_empty() {
        return None;
    }
    Some(format!("{}/{}", owner, name))
}

/// Filter discovered tabs to those matching `target_repo` (case-insensitive),
/// dedup by `tab_index`.
pub fn filter_for_repo(tabs: &[RepoTab], target_repo: &str) -> Vec<RepoTab> {
    let needle = target_repo.to_lowercase();
    let mut seen: BTreeSet<usize> = BTreeSet::new();
    let mut out: Vec<RepoTab> = Vec::new();
    for t in tabs {
        if t.repo == needle && seen.insert(t.tab_index) {
            out.push(t.clone());
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    const SAMPLE: &str = r#"layout {
    cwd "/Users/vibestation"
    tab name="btm" hide_floating_panes=true {
        pane size=1 borderless=true {
            plugin location="file:/path/zellaude.wasm"
        }
        pane command="btm" {
            start_suspended true
        }
    }
    tab name="ghtop" hide_floating_panes=true {
        pane split_direction="vertical" {
            pane command="claude" cwd="Code/ghtop" size="50%" {
                args "--dangerously-skip-permissions"
            }
            pane cwd="Code/ghtop" size="50%"
        }
    }
    tab name="belfort-crm" hide_floating_panes=true {
        pane split_direction="vertical" {
            pane cwd="Code/belfort-crm" size="50%"
            pane size="50%" {
                pane cwd="Code/belfort-crm" size="50%"
                pane cwd="/absolute/elsewhere" size="50%"
            }
        }
    }
}
"#;

    #[test]
    fn parses_tabs_and_cwds() {
        let tabs = parse_layout(SAMPLE);
        let names: Vec<_> = tabs.iter().map(|t| t.name.as_str()).collect();
        assert_eq!(names, vec!["btm", "ghtop", "belfort-crm"]);

        // btm tab has no per-pane cwd.
        assert!(tabs[0].cwds.is_empty());

        // ghtop tab: two panes share cwd, deduped to one entry.
        assert_eq!(
            tabs[1].cwds,
            vec![PathBuf::from("/Users/vibestation/Code/ghtop")]
        );

        // belfort-crm tab: relative cwd resolved against base, absolute kept.
        assert_eq!(
            tabs[2].cwds,
            vec![
                PathBuf::from("/Users/vibestation/Code/belfort-crm"),
                PathBuf::from("/absolute/elsewhere"),
            ]
        );
    }

    #[test]
    fn tab_indices_match_order() {
        let tabs = parse_layout(SAMPLE);
        for (i, tab) in tabs.iter().enumerate() {
            assert_eq!(tab.index, i);
        }
    }

    #[test]
    fn parses_https_remote() {
        assert_eq!(
            parse_github_url("https://github.com/lchojnowski/belfort-crm-jumpstart.git"),
            Some("lchojnowski/belfort-crm-jumpstart".to_string())
        );
        assert_eq!(
            parse_github_url("https://github.com/lchojnowski/belfort-crm-jumpstart"),
            Some("lchojnowski/belfort-crm-jumpstart".to_string())
        );
    }

    #[test]
    fn parses_ssh_remote() {
        assert_eq!(
            parse_github_url("git@github.com:owner/name.git"),
            Some("owner/name".to_string())
        );
        assert_eq!(
            parse_github_url("ssh://git@github.com/owner/name.git"),
            Some("owner/name".to_string())
        );
    }

    #[test]
    fn rejects_non_github_remote() {
        assert_eq!(parse_github_url("https://gitlab.com/owner/name.git"), None);
        assert_eq!(parse_github_url(""), None);
    }

    #[test]
    fn filter_dedupes_by_tab_index() {
        // Two RepoTab rows for the same tab_index (shouldn't happen via
        // discover, but filter must still dedupe).
        let tabs = vec![
            RepoTab {
                tab_name: "x".into(),
                tab_index: 4,
                cwds: vec![PathBuf::from("/a")],
                repo: "owner/repo".into(),
            },
            RepoTab {
                tab_name: "x".into(),
                tab_index: 4,
                cwds: vec![PathBuf::from("/b")],
                repo: "owner/repo".into(),
            },
        ];
        assert_eq!(filter_for_repo(&tabs, "Owner/Repo").len(), 1);
    }

    #[test]
    fn extract_attr_requires_word_boundary() {
        // Must not match `xcwd="…"` as `cwd="…"`.
        assert_eq!(extract_attr(r#"pane xcwd="trap""#, "cwd"), None);
        assert_eq!(
            extract_attr(r#"pane cwd="hit""#, "cwd"),
            Some("hit".to_string())
        );
    }

    /// Live smoke test — only runs when explicitly invoked from inside a
    /// real Zellij session via `cargo test -- --ignored zellij_live_smoke
    /// --nocapture`. Verifies that `dump-layout` parses and at least one
    /// of the discovered cwds resolves to a GitHub repo.
    #[test]
    #[ignore]
    fn zellij_live_smoke() {
        assert!(is_inside_zellij(), "run me inside a zellij session");
        let tabs = discover_repo_tabs().expect("discover");
        for t in &tabs {
            println!(
                "tab {} '{}' -> {} ({} cwds)",
                t.tab_index,
                t.tab_name,
                t.repo,
                t.cwds.len()
            );
        }
        assert!(!tabs.is_empty(), "expected at least one repo-bearing tab");
    }
}
