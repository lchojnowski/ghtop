//! GitHub Actions collector — shells out to the `gh` CLI.
//!
//! All JSON exchanged with `gh` is parsed via private `Raw*` Deserialize
//! structs, then converted into the public `model::workflow` types so the
//! UI never sees raw `gh` shapes. Failures are non-fatal: any `gh`
//! invocation that errors leaves the previous state in place and bumps
//! `auth_failed`.
//!
//! Tick budget:
//! - Slow tick (every 5th call ≈ 10 s): refresh repo list, all repos'
//!   runs, API rate limit, billing.
//! - Fast tick (every call ≈ 2 s): re-poll only the repos that had an
//!   in-progress run in the previous tick.

// Wired into `App::tick` in Step 2; UI consumes it in Step 3+.
#![allow(dead_code)]

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::process::Command;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike};
use serde::{Deserialize, Serialize};

use crate::model::workflow::{
    ApiQuota, Conclusion, JobInfo, OrgBilling, RunStatus, StepInfo, WorkflowRun,
};

// --- Public types -----------------------------------------------------------

/// Output of a single collector tick. The UI layer reads from this struct,
/// so adding a new metric means adding a field here and rendering it.
///
/// `Clone` is required because the worker thread sends a snapshot of the
/// state back to the main thread on every tick. All fields are owned
/// (Vec / HashMap / primitives) so the clone is shallow-and-deep.
#[derive(Debug, Default, Clone)]
pub struct GhState {
    pub runs: Vec<WorkflowRun>,
    pub quota: ApiQuota,
    /// Set to true when `gh auth status` last failed. The UI shows a banner.
    pub auth_failed: bool,
    /// Epoch seconds of the last successful run-list refresh; 0 means
    /// "no data yet" (used to draw "loading…" instead of "no runs").
    pub last_refresh_at: u64,
}

/// Tick scope hint passed in from `App::tick`. Distinguishes fast (2 s)
/// from slow (10 s) polls so we don't hammer `gh` on every tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TickScope {
    Fast,
    Slow,
}

/// Scope of repos to monitor.
#[derive(Debug, Clone, Default)]
pub enum RepoScope {
    /// Auto-discover via `gh repo list` (default).
    #[default]
    Auto,
    /// `--repo owner/name` forces a single repo and skips discovery.
    Single(String),
}

// --- Internal Deserialize structs ------------------------------------------

#[derive(Debug, Deserialize)]
struct RawRepo {
    #[serde(rename = "full_name")]
    name_with_owner: String,
    #[serde(rename = "pushed_at", default)]
    pushed_at: Option<String>,
    #[serde(default)]
    archived: bool,
    #[serde(default)]
    default_branch: Option<String>,
}

#[derive(Debug, Deserialize)]
struct RawRun {
    #[serde(rename = "databaseId")]
    database_id: u64,
    #[serde(default)]
    number: u64,
    #[serde(rename = "headBranch", default)]
    head_branch: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(rename = "displayTitle", default)]
    display_title: String,
    #[serde(rename = "workflowName", default)]
    workflow_name: String,
    #[serde(rename = "createdAt", default)]
    created_at: String,
    #[serde(rename = "updatedAt", default)]
    updated_at: String,
    #[serde(default)]
    url: String,
    #[serde(rename = "headSha", default)]
    head_sha: String,
}

#[derive(Debug, Deserialize)]
struct RawRateLimit {
    resources: RawResources,
}

#[derive(Debug, Deserialize)]
struct RawResources {
    core: RawBucket,
}

#[derive(Debug, Deserialize)]
struct RawBucket {
    limit: u64,
    used: u64,
    reset: u64,
}

#[derive(Debug, Deserialize)]
struct RawOrg {
    login: String,
}

#[derive(Debug, Deserialize)]
struct RawOrgBilling {
    #[serde(rename = "usageItems", default)]
    usage_items: Vec<RawUsageItem>,
}

#[derive(Debug, Deserialize)]
struct RawUsageItem {
    #[serde(default)]
    product: String,
    #[serde(rename = "unitType", default)]
    unit_type: String,
    #[serde(default)]
    quantity: f64,
}

#[derive(Debug, Deserialize)]
struct RawJobsResponse {
    #[serde(default)]
    jobs: Vec<RawJob>,
}

#[derive(Debug, Deserialize)]
struct RawJob {
    #[serde(rename = "databaseId", default)]
    database_id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(rename = "startedAt", default)]
    started_at: String,
    #[serde(rename = "completedAt", default)]
    completed_at: Option<String>,
    #[serde(default)]
    steps: Vec<RawStep>,
}

#[derive(Debug, Deserialize)]
struct RawStep {
    #[serde(default)]
    number: u32,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
}

// --- Collector --------------------------------------------------------------

/// Internal record kept per discovered repo; carries the pushedAt hint so
/// we can rank "hot" vs "warm" without re-asking GitHub.
#[derive(Debug, Clone)]
struct DiscoveredRepo {
    name: String,         // "owner/name"
    default_branch: String,
    pushed_at: u64,       // epoch seconds; 0 when unknown
}

const SLOW_POLL_INTERVAL: u32 = 5;
/// Per-repo cap on rows pulled from `gh run list`.
const RUNS_PER_REPO: u32 = 10;
/// Repos with no push in this window are dropped from the active set.
const STALE_PUSH_SECONDS: u64 = 30 * 24 * 3600;

/// The single collector for GitHub Actions. Replaces the
/// `MultiCollector { Claude, Codex, OpenCode }` family.
pub struct GhCollector {
    scope: RepoScope,
    state: GhState,
    tick_count: u32,
    repos: Vec<DiscoveredRepo>,
    /// "owner/name"s with an in-progress run on the previous tick.
    /// Polled on fast ticks for snappy updates.
    hot_repos: HashSet<String>,
    /// Per-(repo, run_id) cached job/step trees for completed runs.
    /// Completed runs' job trees are immutable, so once we've seen them
    /// we never need to re-fetch.
    ///
    /// Persisted to `~/.cache/ghtop/jobs_v2.json` on each slow tick when
    /// dirty so the cache survives process restarts.
    jobs_cache: HashMap<(String, u64), Vec<JobInfo>>,
    jobs_cache_dirty: bool,
    /// Per-org cached `(included_minutes, extra_minutes)`. Plans + budgets
    /// rarely change inside a session, so we fetch once and reuse for the
    /// process lifetime. Avoids ~2× N orgs of extra `gh` calls per slow
    /// tick, which would otherwise push us past the REST quota with many
    /// orgs.
    org_caps_cache: HashMap<String, (Option<u64>, u64)>,
}

impl GhCollector {
    pub fn new(scope: RepoScope) -> Self {
        Self {
            scope,
            state: GhState::default(),
            tick_count: SLOW_POLL_INTERVAL, // force a slow tick on first call
            repos: Vec::new(),
            hot_repos: HashSet::new(),
            jobs_cache: load_jobs_cache(),
            jobs_cache_dirty: false,
            org_caps_cache: HashMap::new(),
        }
    }

    pub fn scope(&self) -> &RepoScope {
        &self.scope
    }

    pub fn state(&self) -> &GhState {
        &self.state
    }

    /// Mutable accessor used by `--demo` / unit tests to seed fake runs
    /// without invoking `gh`. Not intended for production paths.
    pub fn state_mut(&mut self) -> &mut GhState {
        &mut self.state
    }

    /// One collection tick.
    ///
    /// Behaviour:
    /// - Slow tick (every 5th call, or first call after construction):
    ///   refresh repo list + every active repo's runs + API quota.
    /// - Fast tick: re-poll only repos in `hot_repos`.
    ///
    /// `selected` is the `(repo, run_id)` the user has highlighted in the
    /// UI; its job/step detail is refreshed every tick so the tree under
    /// the cursor stays live.
    pub fn collect(
        &mut self,
        _scope: TickScope,
        selected: Option<(String, u64)>,
    ) -> &GhState {
        let is_slow = self.tick_count >= SLOW_POLL_INTERVAL;
        self.tick_count = if is_slow { 1 } else { self.tick_count + 1 };

        if is_slow {
            self.refresh_repos();
            self.refresh_all_runs();
            self.state.quota = gh_rate_limit().unwrap_or(self.state.quota.clone());
            self.refresh_org_billing();
            self.state.quota.updated_at = now_secs();
        } else {
            self.refresh_hot_runs();
        }

        self.recompute_hot_repos();
        self.refresh_jobs_for_active_and_selected(selected);

        // Flush the cache whenever it grew this tick. Steady state is a
        // no-op (most ticks make no new completed-run discoveries); cold
        // start writes a few times then stabilises. We deliberately do
        // not gate this on the slow tick: `--once` only ticks at most a
        // couple of times and we still want the cache persisted.
        if self.jobs_cache_dirty {
            save_jobs_cache(&self.jobs_cache);
            self.jobs_cache_dirty = false;
        }

        self.state.last_refresh_at = now_secs();
        &self.state
    }

    /// Populate `WorkflowRun.jobs` for every in-progress run and (if
    /// supplied) the currently-selected run.
    ///
    /// Step 1 — restore from the persistent `jobs_cache` so completed
    /// runs we've already seen get their tree back without hitting the
    /// network. The run list is rebuilt from `gh run list` every slow
    /// tick, which wipes `WorkflowRun.jobs`; the cache survives that.
    ///
    /// Step 2 — fetch only the runs whose jobs we still don't have, or
    /// that are in-progress (their tree is mutating). New completed-run
    /// results get inserted into the cache and the dirty flag is set so
    /// the next slow tick flushes to disk.
    fn refresh_jobs_for_active_and_selected(&mut self, selected: Option<(String, u64)>) {
        // Step 1: re-hydrate from cache.
        for run in &mut self.state.runs {
            if !run.jobs.is_empty() {
                continue;
            }
            if let Some(cached) = self.jobs_cache.get(&(run.repo.clone(), run.run_id)) {
                run.jobs = cached.clone();
            }
        }

        // Step 2: collect fetch targets.
        let mut targets: Vec<(String, u64)> = self
            .state
            .runs
            .iter()
            .filter(|r| r.status.is_active())
            .map(|r| (r.repo.clone(), r.run_id))
            .collect();
        if let Some(sel) = selected.clone() {
            if !targets.iter().any(|(repo, id)| repo == &sel.0 && *id == sel.1) {
                targets.push(sel);
            }
        }

        for (repo, run_id) in targets {
            let needs_fetch = self
                .state
                .runs
                .iter()
                .find(|r| r.repo == repo && r.run_id == run_id)
                .map(|r| r.jobs.is_empty() || r.status.is_active())
                .unwrap_or(false);
            if !needs_fetch {
                continue;
            }
            let Some(jobs) = gh_run_view_jobs(&repo, run_id) else {
                continue;
            };
            // Mirror the fetch into both the live state and (for completed
            // runs only) the persistent cache.
            let mut completed = false;
            if let Some(run) = self
                .state
                .runs
                .iter_mut()
                .find(|r| r.repo == repo && r.run_id == run_id)
            {
                run.jobs = jobs.clone();
                completed = run.status == RunStatus::Completed;
            }
            if completed {
                self.jobs_cache.insert((repo, run_id), jobs);
                self.jobs_cache_dirty = true;
            }
        }

        // Step 3: fetch annotations for failed jobs in the selected run.
        // Scoped narrowly because the detail pane is the only place
        // annotations are shown — fetching them for every run would burn
        // quota for data nobody sees.
        if let Some((repo, run_id)) = selected {
            self.refresh_annotations_for_selected(&repo, run_id);
        }
    }

    fn refresh_annotations_for_selected(&mut self, repo: &str, run_id: u64) {
        let Some(run_idx) = self
            .state
            .runs
            .iter()
            .position(|r| r.repo == repo && r.run_id == run_id)
        else {
            return;
        };

        // Snapshot the (job_id, needs_fetch) list so we don't hold a
        // mutable borrow across the gh_check_run_annotations call.
        let targets: Vec<u64> = self.state.runs[run_idx]
            .jobs
            .iter()
            .filter(|j| {
                j.id != 0
                    && !j.annotations_fetched
                    && matches!(
                        j.conclusion,
                        Some(Conclusion::Failure)
                            | Some(Conclusion::StartupFailure)
                            | Some(Conclusion::TimedOut)
                    )
            })
            .map(|j| j.id)
            .collect();
        if targets.is_empty() {
            return;
        }

        let fetched: Vec<(u64, Vec<crate::model::workflow::Annotation>)> = targets
            .into_iter()
            .map(|id| (id, gh_check_run_annotations(repo, id)))
            .collect();

        let run = &mut self.state.runs[run_idx];
        let completed = run.status == RunStatus::Completed;
        for (id, anns) in fetched {
            if let Some(job) = run.jobs.iter_mut().find(|j| j.id == id) {
                job.annotations = anns;
                // Always mark fetched, even on empty result, so the UI
                // stops showing the loading placeholder.
                job.annotations_fetched = true;
            }
        }
        if completed {
            self.jobs_cache
                .insert((repo.to_string(), run_id), run.jobs.clone());
            self.jobs_cache_dirty = true;
        }
    }

    // --- per-tick helpers --------------------------------------------------

    fn refresh_repos(&mut self) {
        match &self.scope {
            RepoScope::Single(name) => {
                if self.repos.iter().all(|r| r.name != *name) {
                    self.repos = vec![DiscoveredRepo {
                        name: name.clone(),
                        default_branch: String::new(),
                        pushed_at: 0,
                    }];
                }
                self.state.auth_failed = false;
            }
            RepoScope::Auto => match gh_repo_list() {
                Some(repos) => {
                    let cutoff = now_secs().saturating_sub(STALE_PUSH_SECONDS);
                    self.repos = repos
                        .into_iter()
                        .filter(|r| r.pushed_at >= cutoff)
                        .collect();
                    self.state.auth_failed = false;
                }
                None => {
                    self.state.auth_failed = true;
                }
            },
        }
    }

    fn refresh_all_runs(&mut self) {
        let mut all_runs: Vec<WorkflowRun> = Vec::new();
        for repo in &self.repos {
            if let Some(mut runs) = gh_run_list_for_repo(&repo.name) {
                all_runs.append(&mut runs);
            }
        }
        all_runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        self.state.runs = all_runs;
    }

    fn refresh_hot_runs(&mut self) {
        if self.hot_repos.is_empty() {
            return;
        }
        // Replace each hot repo's rows in `state.runs`.
        let mut updated_runs: Vec<WorkflowRun> = self
            .state
            .runs
            .iter()
            .filter(|r| !self.hot_repos.contains(&r.repo))
            .cloned()
            .collect();

        for repo in &self.hot_repos {
            if let Some(mut runs) = gh_run_list_for_repo(repo) {
                updated_runs.append(&mut runs);
            }
        }
        updated_runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        self.state.runs = updated_runs;
    }

    /// Refresh `state.quota.orgs` (per-org Actions usage for the current
    /// month) and the matching `orgs_period` label.
    ///
    /// Usage data is always re-fetched (it changes minute-to-minute).
    /// Plan tier + extra-budget data is cached per-process — they barely
    /// change in a session and the extra API calls would otherwise blow
    /// our REST quota with many orgs.
    fn refresh_org_billing(&mut self) {
        let Some(orgs) = gh_list_orgs() else {
            return;
        };
        let (year, month) = current_year_month();
        let period = format_period(year, month);
        let mut rows: Vec<OrgBilling> = Vec::new();
        for org in orgs {
            let Some(minutes) = gh_org_actions_minutes(&org, year, month) else {
                continue;
            };
            let (included, extra) = self.org_caps(&org);
            rows.push(OrgBilling {
                org,
                minutes_used: minutes,
                included_minutes: included,
                extra_minutes: extra,
            });
        }
        rows.sort_by(|a, b| {
            b.minutes_used
                .cmp(&a.minutes_used)
                .then(a.org.cmp(&b.org))
        });
        self.state.quota.orgs = rows;
        self.state.quota.orgs_period = period;
    }

    /// Per-org `(included_minutes, extra_minutes)`. Cached after first hit.
    fn org_caps(&mut self, org: &str) -> (Option<u64>, u64) {
        if let Some(cached) = self.org_caps_cache.get(org) {
            return *cached;
        }
        let included = gh_org_plan(org);
        let extra = gh_org_actions_extra_budget(org);
        self.org_caps_cache.insert(org.to_string(), (included, extra));
        (included, extra)
    }

    fn recompute_hot_repos(&mut self) {
        self.hot_repos = self
            .state
            .runs
            .iter()
            .filter(|r| r.status.is_active())
            .map(|r| r.repo.clone())
            .collect();
    }

}

// --- gh shell helpers -------------------------------------------------------

/// Run `gh` with the given args. Returns stdout bytes on success, `None`
/// on any failure (non-zero exit, gh not installed, etc.). Stderr is
/// discarded to keep the TUI clean.
fn gh_cmd(args: &[&str]) -> Option<Vec<u8>> {
    let out = Command::new("gh").args(args).output().ok()?;
    if out.status.success() {
        Some(out.stdout)
    } else {
        None
    }
}

/// True iff `gh auth status` succeeds.
pub fn gh_auth_status() -> bool {
    gh_cmd(&["auth", "status"]).is_some()
}

fn gh_repo_list() -> Option<Vec<DiscoveredRepo>> {
    // `/user/repos` returns every repo the token can see across personal,
    // collaborator, and org-member affiliations. `gh repo list` (no owner)
    // only returns the authenticated user's own repos, which silently
    // hides org-owned repos like `PhishSpot/phishspot-platform`.
    let bytes = gh_cmd(&[
        "api",
        "/user/repos?per_page=100&affiliation=owner,collaborator,organization_member&sort=pushed&direction=desc",
    ])?;
    let raw: Vec<RawRepo> = serde_json::from_slice(&bytes).ok()?;
    Some(parse_repos(raw))
}

fn parse_repos(raw: Vec<RawRepo>) -> Vec<DiscoveredRepo> {
    raw.into_iter()
        .filter(|r| !r.archived)
        .map(|r| DiscoveredRepo {
            name: r.name_with_owner,
            default_branch: r.default_branch.unwrap_or_default(),
            pushed_at: r.pushed_at.as_deref().map(iso_to_epoch).unwrap_or(0),
        })
        .collect()
}

fn gh_run_list_for_repo(repo: &str) -> Option<Vec<WorkflowRun>> {
    let limit = format!("{}", RUNS_PER_REPO);
    let bytes = gh_cmd(&[
        "run",
        "list",
        "--repo",
        repo,
        "--limit",
        &limit,
        "--json",
        "databaseId,number,headBranch,event,status,conclusion,displayTitle,workflowName,createdAt,updatedAt,url,headSha",
    ])?;
    let raw: Vec<RawRun> = serde_json::from_slice(&bytes).ok()?;
    Some(parse_runs(repo, raw))
}

fn parse_runs(repo: &str, raw: Vec<RawRun>) -> Vec<WorkflowRun> {
    raw.into_iter()
        .map(|r| {
            let created_at = iso_to_epoch(&r.created_at);
            let updated_at = iso_to_epoch(&r.updated_at);
            WorkflowRun {
                run_id: r.database_id,
                run_number: r.number,
                repo: repo.to_string(),
                workflow_name: pick_workflow_name(&r.workflow_name, &r.display_title),
                branch: r.head_branch,
                event: r.event,
                status: RunStatus::parse(&r.status),
                conclusion: r.conclusion.as_deref().and_then(Conclusion::parse),
                actor: String::new(),
                commit_sha: r.head_sha,
                commit_message: r.display_title,
                created_at,
                updated_at,
                html_url: r.url,
                jobs: Vec::new(),
            }
        })
        .collect()
}

fn pick_workflow_name(workflow_name: &str, display_title: &str) -> String {
    if !workflow_name.is_empty() {
        workflow_name.to_string()
    } else {
        display_title.to_string()
    }
}

fn gh_run_view_jobs(repo: &str, run_id: u64) -> Option<Vec<JobInfo>> {
    let id = run_id.to_string();
    let bytes = gh_cmd(&["run", "view", &id, "--repo", repo, "--json", "jobs"])?;
    let raw: RawJobsResponse = serde_json::from_slice(&bytes).ok()?;
    Some(parse_jobs(raw.jobs))
}

fn parse_jobs(raw: Vec<RawJob>) -> Vec<JobInfo> {
    raw.into_iter()
        .map(|j| JobInfo {
            id: j.database_id,
            name: j.name,
            status: Some(RunStatus::parse(&j.status)),
            conclusion: j.conclusion.as_deref().and_then(Conclusion::parse),
            started_at: iso_to_epoch(&j.started_at),
            completed_at: j.completed_at.as_deref().map(iso_to_epoch).filter(|t| *t > 0),
            steps: j
                .steps
                .into_iter()
                .map(|s| StepInfo {
                    number: s.number,
                    name: s.name,
                    status: Some(RunStatus::parse(&s.status)),
                    conclusion: s.conclusion.as_deref().and_then(Conclusion::parse),
                })
                .collect(),
            annotations: Vec::new(),
            annotations_fetched: false,
        })
        .collect()
}

#[derive(Debug, Deserialize)]
struct RawAnnotation {
    #[serde(default)]
    annotation_level: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    start_line: u32,
    #[serde(default)]
    title: String,
    #[serde(default)]
    message: String,
}

/// Fetch check-run annotations for a job. Returns an empty vec on any
/// failure — annotations are decorative; we never want a fetch glitch to
/// hide the rest of the run detail.
fn gh_check_run_annotations(repo: &str, check_run_id: u64) -> Vec<crate::model::workflow::Annotation> {
    let path = format!("repos/{}/check-runs/{}/annotations", repo, check_run_id);
    let Some(bytes) = gh_cmd(&["api", &path]) else {
        return Vec::new();
    };
    let raw: Vec<RawAnnotation> = serde_json::from_slice(&bytes).unwrap_or_default();
    raw.into_iter()
        .map(|r| crate::model::workflow::Annotation {
            level: r.annotation_level,
            path: r.path,
            start_line: r.start_line,
            title: r.title,
            message: r.message,
        })
        .collect()
}

fn gh_rate_limit() -> Option<ApiQuota> {
    let bytes = gh_cmd(&["api", "/rate_limit"])?;
    let raw: RawRateLimit = serde_json::from_slice(&bytes).ok()?;
    Some(ApiQuota {
        core_used: raw.resources.core.used,
        core_limit: raw.resources.core.limit,
        core_resets_at: raw.resources.core.reset,
        orgs: Vec::new(),
        orgs_period: String::new(),
        updated_at: now_secs(),
    })
}

fn format_period(year: i32, month: u32) -> String {
    use chrono::NaiveDate;
    NaiveDate::from_ymd_opt(year, month, 1)
        .map(|d| d.format("%B %Y").to_string())
        .unwrap_or_else(|| format!("{year}-{month:02}"))
}

fn gh_list_orgs() -> Option<Vec<String>> {
    let bytes = gh_cmd(&["api", "/user/orgs"])?;
    let raw: Vec<RawOrg> = serde_json::from_slice(&bytes).ok()?;
    Some(raw.into_iter().map(|o| o.login).collect())
}

/// Total Actions minutes the org consumed during `(year, month)`. The
/// caller picks the period; we always scope explicitly so the panel can
/// label what the user is looking at. `None` when the org has no
/// billing visibility for this token.
fn gh_org_actions_minutes(org: &str, year: i32, month: u32) -> Option<u64> {
    let path = format!(
        "/organizations/{}/settings/billing/usage?year={}&month={}",
        org, year, month
    );
    let bytes = gh_cmd(&["api", &path])?;
    let raw: RawOrgBilling = serde_json::from_slice(&bytes).ok()?;
    let total: f64 = raw
        .usage_items
        .iter()
        .filter(|i| i.product.eq_ignore_ascii_case("actions") && i.unit_type == "Minutes")
        .map(|i| i.quantity)
        .sum();
    Some(total.round().max(0.0) as u64)
}

fn current_year_month() -> (i32, u32) {
    let now = chrono::Local::now();
    (now.year(), now.month())
}

/// Map an org's GitHub plan tier to monthly Actions minutes included
/// for private repos. Values from GitHub's published pricing matrix.
/// Returns `None` when the plan name is unknown or `/orgs/{org}` is
/// inaccessible.
fn gh_org_plan(org: &str) -> Option<u64> {
    let path = format!("/orgs/{}", org);
    let bytes = gh_cmd(&["api", &path])?;
    let v: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    let name = v
        .get("plan")
        .and_then(|p| p.get("name"))
        .and_then(|n| n.as_str())?;
    Some(match name {
        "free" => 2_000,
        "team" | "pro" => 3_000,
        "business" | "business_plus" | "enterprise" => 50_000,
        _ => return None,
    })
}

/// Read the org's Actions spending budget and convert it to extra
/// Linux-equivalent minutes ($0.008/min at the time of writing). Returns
/// 0 when no overage is authorised, no `actions` budget is configured,
/// or the budgets endpoint isn't reachable.
fn gh_org_actions_extra_budget(org: &str) -> u64 {
    let path = format!("/organizations/{}/settings/billing/budgets", org);
    let Some(bytes) = gh_cmd(&["api", &path]) else {
        return 0;
    };
    let Ok(v): Result<serde_json::Value, _> = serde_json::from_slice(&bytes) else {
        return 0;
    };
    let Some(arr) = v.get("budgets").and_then(|b| b.as_array()) else {
        return 0;
    };
    for b in arr {
        let sku = b
            .get("budget_product_sku")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        if sku != "actions" {
            continue;
        }
        let prevent = b
            .get("prevent_further_usage")
            .and_then(|v| v.as_bool())
            .unwrap_or(true);
        let amount = b
            .get("budget_amount")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        // When `prevent_further_usage` is true the budget is a hard
        // cap, not an authorisation to spend extra; treat as zero.
        if prevent || amount <= 0.0 {
            return 0;
        }
        const LINUX_PRICE_PER_MIN: f64 = 0.008;
        return (amount / LINUX_PRICE_PER_MIN).round() as u64;
    }
    0
}

// --- small utils ------------------------------------------------------------

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Parse an RFC 3339 / ISO 8601 string into epoch seconds. Returns 0 on
/// failure so callers can keep on going.
fn iso_to_epoch(s: &str) -> u64 {
    if s.is_empty() {
        return 0;
    }
    DateTime::parse_from_rfc3339(s)
        .map(|dt| {
            let secs = dt.timestamp();
            if secs < 0 {
                0
            } else {
                secs as u64
            }
        })
        .unwrap_or(0)
}

/// Convenience for sleeping a thread small amount during back-off
/// (unused for now — kept to keep the import set stable as tests grow).
#[allow(dead_code)]
fn _sleep_ms(ms: u64) {
    std::thread::sleep(Duration::from_millis(ms));
}

// --- worker thread ----------------------------------------------------------

/// What the main thread sends to the worker when it wants a tick. Carries
/// the currently-selected run so the worker fetches its jobs/steps.
#[derive(Debug, Clone)]
pub struct TickRequest {
    pub selected: Option<(String, u64)>,
}

/// Handle held by the main thread; the worker owns the actual collector.
/// Both send and receive sides are non-blocking — the UI never waits on
/// the worker.
pub struct GhHandle {
    tx: mpsc::Sender<TickRequest>,
    rx: mpsc::Receiver<GhState>,
}

impl GhHandle {
    /// Queue a tick. Non-blocking. Returns `false` only when the worker
    /// has died (rx side dropped); callers can treat that as "the
    /// background collector is gone" and stop requesting.
    pub fn request_tick(&self, selected: Option<(String, u64)>) -> bool {
        self.tx.send(TickRequest { selected }).is_ok()
    }

    /// Pop the most recent state delivered by the worker. Returns
    /// `None` when nothing has arrived since the last call.
    pub fn try_recv_state(&self) -> Option<GhState> {
        // Drain any backlog so we only keep the freshest snapshot.
        let mut latest: Option<GhState> = None;
        while let Ok(state) = self.rx.try_recv() {
            latest = Some(state);
        }
        latest
    }
}

/// Spawn the worker thread and return the handle. The worker owns the
/// `GhCollector` for its lifetime; on each `TickRequest` it runs
/// `collect()` and ships a snapshot back over the result channel.
///
/// The thread exits cleanly when the main thread drops the handle (the
/// request channel returns `Err` from `recv`).
pub fn spawn_worker(scope: RepoScope) -> GhHandle {
    let (tick_tx, tick_rx) = mpsc::channel::<TickRequest>();
    let (state_tx, state_rx) = mpsc::channel::<GhState>();

    thread::Builder::new()
        .name("ghtop-collector".into())
        .spawn(move || {
            let mut collector = GhCollector::new(scope);
            while let Ok(req) = tick_rx.recv() {
                collector.collect(TickScope::Fast, req.selected);
                if state_tx.send(collector.state().clone()).is_err() {
                    break; // main thread dropped the handle
                }
            }
        })
        .expect("spawn ghtop-collector worker");

    GhHandle {
        tx: tick_tx,
        rx: state_rx,
    }
}

// --- jobs cache (persistent) ------------------------------------------------

/// On-disk shape: a flat list so the (repo, run_id) tuple round-trips
/// cleanly through JSON (HashMap with tuple keys can't serialize as a
/// map).
#[derive(Debug, Serialize, Deserialize, Default)]
struct JobsCacheFile {
    entries: Vec<JobsCacheEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JobsCacheEntry {
    repo: String,
    run_id: u64,
    jobs: Vec<JobInfo>,
}

fn jobs_cache_path() -> Option<PathBuf> {
    // v2: schema added `JobInfo.id` (databaseId) + `annotations`. Legacy
    // `jobs.json` entries lacked the id so annotation fetches silently
    // skipped them; the rename forces a one-time re-fetch on upgrade.
    dirs::cache_dir().map(|d| d.join("ghtop").join("jobs_v2.json"))
}

fn load_jobs_cache() -> HashMap<(String, u64), Vec<JobInfo>> {
    let Some(path) = jobs_cache_path() else {
        return HashMap::new();
    };
    let Ok(bytes) = std::fs::read(&path) else {
        return HashMap::new();
    };
    let file: JobsCacheFile = match serde_json::from_slice(&bytes) {
        Ok(f) => f,
        Err(_) => return HashMap::new(),
    };
    file.entries
        .into_iter()
        .map(|e| ((e.repo, e.run_id), e.jobs))
        .collect()
}

fn save_jobs_cache(cache: &HashMap<(String, u64), Vec<JobInfo>>) {
    let Some(path) = jobs_cache_path() else {
        return;
    };
    if let Some(parent) = path.parent() {
        if std::fs::create_dir_all(parent).is_err() {
            return;
        }
    }
    let entries: Vec<JobsCacheEntry> = cache
        .iter()
        .map(|((repo, run_id), jobs)| JobsCacheEntry {
            repo: repo.clone(),
            run_id: *run_id,
            jobs: jobs.clone(),
        })
        .collect();
    let file = JobsCacheFile { entries };
    let Ok(bytes) = serde_json::to_vec(&file) else {
        return;
    };
    // Atomic write: tmp file + rename. Best-effort; swallow IO errors so
    // a read-only cache dir doesn't take down the collector.
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, bytes).is_ok() {
        let _ = std::fs::rename(tmp, path);
    }
}

// --- tests ------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;

    const RUN_LIST_FIXTURE: &str = r#"[
        {"conclusion":"success","createdAt":"2026-05-14T05:54:39Z","databaseId":25844407330,
         "displayTitle":"fix: cwd lookup (#121)","event":"push","headBranch":"main",
         "headSha":"d28dc30","name":"CI","number":352,"status":"completed",
         "updatedAt":"2026-05-14T05:55:09Z",
         "url":"https://github.com/o/r/actions/runs/25844407330","workflowName":"CI"},
        {"conclusion":null,"createdAt":"2026-05-14T06:00:00Z","databaseId":25844407331,
         "displayTitle":"WIP","event":"pull_request","headBranch":"feat/x",
         "headSha":"abc","name":"CI","number":353,"status":"in_progress",
         "updatedAt":"2026-05-14T06:00:30Z",
         "url":"https://github.com/o/r/actions/runs/25844407331","workflowName":"CI"}
    ]"#;

    #[test]
    fn parse_runs_handles_in_progress_and_completed() {
        let raw: Vec<RawRun> = serde_json::from_str(RUN_LIST_FIXTURE).unwrap();
        let runs = parse_runs("o/r", raw);
        assert_eq!(runs.len(), 2);

        let done = &runs[0];
        assert_eq!(done.run_id, 25844407330);
        assert_eq!(done.repo, "o/r");
        assert_eq!(done.status, RunStatus::Completed);
        assert_eq!(done.conclusion, Some(Conclusion::Success));
        assert_eq!(done.branch, "main");
        assert!(done.created_at > 0);
        assert_eq!(done.workflow_name, "CI");

        let live = &runs[1];
        assert_eq!(live.status, RunStatus::InProgress);
        assert!(live.conclusion.is_none());
    }

    const RATE_LIMIT_FIXTURE: &str = r#"{
        "resources": {
            "core": {"limit": 5000, "used": 42, "remaining": 4958, "reset": 1779521977}
        },
        "rate": {"limit": 5000, "used": 42, "remaining": 4958, "reset": 1779521977}
    }"#;

    #[test]
    fn parse_rate_limit_extracts_core_bucket() {
        let raw: RawRateLimit = serde_json::from_str(RATE_LIMIT_FIXTURE).unwrap();
        let q = ApiQuota {
            core_used: raw.resources.core.used,
            core_limit: raw.resources.core.limit,
            core_resets_at: raw.resources.core.reset,
            ..Default::default()
        };
        assert_eq!(q.core_limit, 5000);
        assert_eq!(q.core_used, 42);
        assert_eq!(q.core_resets_at, 1779521977);
        assert!((q.core_used_percent() - 0.84).abs() < 0.01);
    }

    const REPO_LIST_FIXTURE: &str = r#"[
        {"default_branch":"main","archived":false,
         "full_name":"a/active","pushed_at":"2026-05-22T00:00:00Z"},
        {"default_branch":"main","archived":true,
         "full_name":"a/archived","pushed_at":"2026-05-22T00:00:00Z"},
        {"default_branch":null,"archived":false,
         "full_name":"a/empty","pushed_at":null}
    ]"#;

    #[test]
    fn parse_repos_drops_archived_and_tolerates_missing_fields() {
        let raw: Vec<RawRepo> = serde_json::from_str(REPO_LIST_FIXTURE).unwrap();
        let repos = parse_repos(raw);
        assert_eq!(repos.len(), 2);
        assert_eq!(repos[0].name, "a/active");
        assert_eq!(repos[0].default_branch, "main");
        assert!(repos[0].pushed_at > 0);
        assert_eq!(repos[1].name, "a/empty");
        assert_eq!(repos[1].default_branch, "");
        assert_eq!(repos[1].pushed_at, 0);
    }

    const ORG_BILLING_FIXTURE: &str = r#"{
        "usageItems": [
            {"date":"2026-05-01T00:00:00Z","product":"actions","sku":"Actions Linux",
             "quantity":1889.0,"unitType":"Minutes","pricePerUnit":0.006,
             "grossAmount":11.334,"discountAmount":11.334,"netAmount":0.0,
             "organizationName":"PhishSpot","repositoryName":"phishspot-platform"},
            {"date":"2026-05-01T00:00:00Z","product":"actions","sku":"Actions storage",
             "quantity":13.79,"unitType":"GigabyteHours","pricePerUnit":0.0003,
             "grossAmount":0.004,"discountAmount":0.004,"netAmount":0.0,
             "organizationName":"PhishSpot","repositoryName":"phishspot-platform"},
            {"date":"2026-04-01T00:00:00Z","product":"actions","sku":"Actions macOS",
             "quantity":111.0,"unitType":"Minutes","pricePerUnit":0.08,
             "grossAmount":8.88,"discountAmount":8.88,"netAmount":0.0,
             "organizationName":"PhishSpot","repositoryName":"phishspot-platform"}
        ]
    }"#;

    #[test]
    fn parse_org_billing_sums_only_action_minutes() {
        let raw: RawOrgBilling = serde_json::from_str(ORG_BILLING_FIXTURE).unwrap();
        let total: f64 = raw
            .usage_items
            .iter()
            .filter(|i| i.product == "actions" && i.unit_type == "Minutes")
            .map(|i| i.quantity)
            .sum();
        // 1889 (Linux) + 111 (macOS) = 2000; storage row in GigabyteHours skipped.
        assert_eq!(total.round() as u64, 2000);
    }

    #[test]
    fn iso_to_epoch_handles_z_and_offset() {
        assert!(iso_to_epoch("2026-05-14T05:54:39Z") > 0);
        assert!(iso_to_epoch("2026-05-14T05:54:39+00:00") > 0);
        assert_eq!(iso_to_epoch(""), 0);
        assert_eq!(iso_to_epoch("garbage"), 0);
    }

    #[test]
    fn gh_state_clones() {
        let mut s = GhState::default();
        s.runs.push(WorkflowRun {
            run_id: 1,
            run_number: 1,
            repo: "o/r".into(),
            workflow_name: "CI".into(),
            branch: "main".into(),
            event: "push".into(),
            status: RunStatus::Completed,
            conclusion: Some(Conclusion::Success),
            actor: String::new(),
            commit_sha: String::new(),
            commit_message: String::new(),
            created_at: 0,
            updated_at: 0,
            html_url: String::new(),
            jobs: Vec::new(),
        });
        s.last_refresh_at = 42;
        let c = s.clone();
        assert_eq!(c.runs.len(), 1);
        assert_eq!(c.last_refresh_at, 42);
    }

    /// Exercise the channel plumbing of `GhHandle` without spawning the
    /// real worker (no `gh` invocations). We send a synthetic state from
    /// the "worker" side and confirm the main-thread side drains it.
    #[test]
    fn gh_handle_drains_freshest_snapshot_only() {
        let (tick_tx, _tick_rx) = mpsc::channel::<TickRequest>();
        let (state_tx, state_rx) = mpsc::channel::<GhState>();
        let handle = GhHandle {
            tx: tick_tx,
            rx: state_rx,
        };

        // Worker sends three snapshots; the latest one wins.
        let mut a = GhState::default();
        a.last_refresh_at = 1;
        let mut b = GhState::default();
        b.last_refresh_at = 2;
        let mut c = GhState::default();
        c.last_refresh_at = 3;
        state_tx.send(a).unwrap();
        state_tx.send(b).unwrap();
        state_tx.send(c).unwrap();

        let got = handle.try_recv_state().expect("expected fresh state");
        assert_eq!(got.last_refresh_at, 3);
        // Subsequent calls return None until the worker sends again.
        assert!(handle.try_recv_state().is_none());
    }

    #[test]
    fn jobs_cache_roundtrips_via_json() {
        let mut cache: HashMap<(String, u64), Vec<JobInfo>> = HashMap::new();
        cache.insert(
            ("owner/repo".into(), 42),
            vec![JobInfo {
                id: 99,
                name: "build".into(),
                status: Some(RunStatus::Completed),
                conclusion: Some(Conclusion::Success),
                started_at: 1_700_000_000,
                completed_at: Some(1_700_000_120),
                steps: vec![StepInfo {
                    number: 1,
                    name: "Checkout".into(),
                    status: Some(RunStatus::Completed),
                    conclusion: Some(Conclusion::Success),
                }],
                annotations: Vec::new(),
                annotations_fetched: false,
            }],
        );

        let entries: Vec<JobsCacheEntry> = cache
            .iter()
            .map(|((repo, run_id), jobs)| JobsCacheEntry {
                repo: repo.clone(),
                run_id: *run_id,
                jobs: jobs.clone(),
            })
            .collect();
        let bytes = serde_json::to_vec(&JobsCacheFile { entries }).unwrap();
        let file: JobsCacheFile = serde_json::from_slice(&bytes).unwrap();
        let restored: HashMap<(String, u64), Vec<JobInfo>> = file
            .entries
            .into_iter()
            .map(|e| ((e.repo, e.run_id), e.jobs))
            .collect();

        let key = ("owner/repo".to_string(), 42u64);
        assert_eq!(restored.get(&key).unwrap().len(), 1);
        assert_eq!(restored.get(&key).unwrap()[0].name, "build");
        assert_eq!(
            restored.get(&key).unwrap()[0].steps[0].name,
            "Checkout"
        );
    }

    #[test]
    fn cache_restore_skips_fetch_for_completed_runs() {
        // Seed the collector's in-memory cache with a completed run's
        // jobs. Construct a `state.runs` referencing that run with an
        // empty `jobs` (mirrors what `refresh_all_runs` leaves behind).
        // Calling `refresh_jobs_for_active_and_selected` must re-attach
        // the jobs without any network call — we assert by checking that
        // jobs were restored from the cache.
        let mut c = GhCollector::new(RepoScope::Single("o/r".into()));
        c.jobs_cache.insert(
            ("o/r".into(), 1),
            vec![JobInfo {
                name: "cached-job".into(),
                ..Default::default()
            }],
        );
        c.state.runs = vec![WorkflowRun {
            run_id: 1,
            run_number: 1,
            repo: "o/r".into(),
            workflow_name: "CI".into(),
            branch: "main".into(),
            event: "push".into(),
            status: RunStatus::Completed,
            conclusion: Some(Conclusion::Success),
            actor: String::new(),
            commit_sha: String::new(),
            commit_message: String::new(),
            created_at: 1,
            updated_at: 2,
            html_url: String::new(),
            jobs: Vec::new(),
        }];
        c.refresh_jobs_for_active_and_selected(Some(("o/r".into(), 1)));
        assert_eq!(c.state.runs[0].jobs.len(), 1);
        assert_eq!(c.state.runs[0].jobs[0].name, "cached-job");
    }

    #[test]
    fn run_list_recomputes_hot_repos() {
        let raw: Vec<RawRun> = serde_json::from_str(RUN_LIST_FIXTURE).unwrap();
        let runs = parse_runs("o/r", raw);
        let mut c = GhCollector::new(RepoScope::Single("o/r".into()));
        c.state.runs = runs;
        c.recompute_hot_repos();
        assert!(c.hot_repos.contains("o/r"));
    }

    /// Live-fire smoke test against the real `gh` CLI. Skipped by default
    /// (cargo test won't run #[ignore]'d tests). Run on demand with:
    ///     cargo test --color never -- --ignored gh_live_smoke
    #[test]
    #[ignore]
    fn gh_live_smoke() {
        assert!(gh_auth_status(), "gh must be authenticated for live smoke");
        let mut c = GhCollector::new(RepoScope::Auto);
        let state = c.collect(TickScope::Slow, None);
        let repo_count = state
            .runs
            .iter()
            .map(|r| r.repo.as_str())
            .collect::<std::collections::HashSet<_>>()
            .len();
        eprintln!(
            "smoke: {} repos, {} runs, core {}/{}, orgs {}",
            repo_count,
            state.runs.len(),
            state.quota.core_used,
            state.quota.core_limit,
            state.quota.orgs.len(),
        );
        assert!(state.quota.core_limit > 0, "rate limit should populate");
    }
}
