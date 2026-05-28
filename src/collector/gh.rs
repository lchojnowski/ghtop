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
use std::time::{SystemTime, UNIX_EPOCH};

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
    /// Epoch seconds until which paid network is paused because the REST
    /// quota was exhausted. 0 means "not paused". The UI shows a banner.
    pub paused_until: u64,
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

/// Shape of `GET /repos/{owner}/{repo}/actions/runs` — the ETag-capable REST
/// endpoint we poll instead of `gh run list` (the CLI can't surface an ETag).
/// Runs are nested under `workflow_runs` and use snake_case field names.
#[derive(Debug, Deserialize)]
struct RawRunsResponse {
    #[serde(default)]
    workflow_runs: Vec<RawRunRest>,
}

#[derive(Debug, Deserialize)]
struct RawRunRest {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    run_number: u64,
    #[serde(default)]
    head_branch: String,
    #[serde(default)]
    event: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    /// Commit title shown in the Actions UI.
    #[serde(default)]
    display_title: String,
    /// Run name — equals the workflow name in practice.
    #[serde(default)]
    name: String,
    #[serde(default)]
    created_at: String,
    #[serde(default)]
    updated_at: String,
    /// Human (browser) URL. The REST `url` field is the API URL — don't use it.
    #[serde(default)]
    html_url: String,
    #[serde(default)]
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

/// One job from `GET /repos/{owner}/{repo}/actions/runs/{run_id}/jobs`.
/// REST uses snake_case (`id`, `started_at`, `completed_at`), unlike the old
/// `gh run view --json jobs` camelCase shape.
#[derive(Debug, Deserialize)]
struct RawJob {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
    #[serde(default)]
    conclusion: Option<String>,
    #[serde(default)]
    started_at: String,
    #[serde(default)]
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

/// `/rate_limit` is free (never counts against quota), but each call still
/// spawns a `gh` process — poll it on this cadence rather than every tick.
const RATE_INTERVAL: u64 = 15;

/// Tunable polling cadence + scope. Defaults are the "balanced" profile:
/// responsive yet frugal. Every field is overridable from
/// `~/.config/ghtop/config.toml` (and a few via env) — see `config.rs`.
#[derive(Debug, Clone)]
pub struct CollectorConfig {
    /// Repo discovery (`/user/repos`) interval, seconds.
    pub interval_repos: u64,
    /// Org billing interval, seconds.
    pub interval_billing: u64,
    /// All-repo run-list sweep interval, seconds (ETag-guarded, usually free).
    pub interval_runlist: u64,
    /// Active/"hot" repo run-list interval, seconds.
    pub interval_hot: u64,
    /// Minimum spacing between job/annotation fetches for the selected run.
    pub interval_selected: u64,
    /// Repos with no push within this window are dropped from the active set.
    pub stale_push_secs: u64,
    /// Hard ceiling on repos polled, after the stale filter (top-K by push).
    pub max_repos: usize,
    /// Per-repo cap on workflow-run rows fetched.
    pub runs_per_repo: u32,
    /// Fraction of quota remaining below which we start conserving (skip
    /// billing, widen run-list interval).
    pub conserve_pct: f64,
    /// Fraction of quota remaining below which we go critical (drop the
    /// all-repo sweep + discovery, keep only active runs).
    pub critical_pct: f64,
}

impl Default for CollectorConfig {
    fn default() -> Self {
        Self {
            interval_repos: 300,
            interval_billing: 300,
            interval_runlist: 15,
            interval_hot: 5,
            interval_selected: 3,
            stale_push_secs: 7 * 24 * 3600,
            max_repos: 20,
            runs_per_repo: 5,
            conserve_pct: 0.20,
            critical_pct: 0.05,
        }
    }
}

/// Quota-pressure level derived from the (free) rate-limit data. Ordered so
/// `pressure < Pressure::Critical` reads naturally.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Pressure {
    Normal,
    Conserve,
    Critical,
    Exhausted,
}

/// The single collector for GitHub Actions. Replaces the
/// `MultiCollector { Claude, Codex, OpenCode }` family.
pub struct GhCollector {
    scope: RepoScope,
    cfg: CollectorConfig,
    state: GhState,
    repos: Vec<DiscoveredRepo>,
    /// "owner/name"s with an in-progress run on the previous tick.
    /// Polled on the fast (hot) cadence for snappy updates.
    hot_repos: HashSet<String>,
    /// Latest parsed run rows per repo. Rebuilt into `state.runs` every
    /// tick. A 304 (NotModified) on a repo's run-list leaves its entry
    /// untouched — that's the whole point: unchanged repos cost no quota.
    runs_by_repo: HashMap<String, Vec<WorkflowRun>>,
    /// Last ETag seen per request path (run-lists, repo discovery, job
    /// trees). Sent back as `If-None-Match`; GitHub answers 304 (free) when
    /// the resource is unchanged. Evicted when a repo leaves the active set.
    etags: HashMap<String, String>,
    /// Epoch seconds of the last job-tree fetch per (repo, run_id), used to
    /// throttle per-run job polling (and stop navigation spam re-firing it).
    last_job_fetch: HashMap<(String, u64), u64>,
    /// Per-class next-due timestamps (epoch seconds). 0 means "due now",
    /// which is the cold-start state so the first tick does a full sweep.
    next_repos: u64,
    next_billing: u64,
    next_runlist: u64,
    next_hot: u64,
    next_rate: u64,
    /// Lifetime counters: requests that consumed quota (200) vs. free
    /// (304). Used by the live smoke test and `--once` diagnostics.
    paid_requests: u64,
    free_requests: u64,
    /// Per-(repo, run_id) cached job/step trees for completed runs.
    /// Completed runs' job trees are immutable, so once we've seen them
    /// we never need to re-fetch.
    ///
    /// Persisted to `~/.cache/ghtop/jobs_v2.json` when dirty so the cache
    /// survives process restarts.
    jobs_cache: HashMap<(String, u64), Vec<JobInfo>>,
    jobs_cache_dirty: bool,
    /// Per-org cached `(included_minutes, extra_minutes)`. Plans + budgets
    /// rarely change inside a session, so we fetch once and reuse for the
    /// process lifetime.
    org_caps_cache: HashMap<String, (Option<u64>, u64)>,
}

impl GhCollector {
    pub fn new(scope: RepoScope, cfg: CollectorConfig) -> Self {
        Self {
            scope,
            cfg,
            state: GhState::default(),
            repos: Vec::new(),
            hot_repos: HashSet::new(),
            runs_by_repo: HashMap::new(),
            etags: HashMap::new(),
            last_job_fetch: HashMap::new(),
            next_repos: 0,
            next_billing: 0,
            next_runlist: 0,
            next_hot: 0,
            next_rate: 0,
            paid_requests: 0,
            free_requests: 0,
            jobs_cache: load_jobs_cache(),
            jobs_cache_dirty: false,
            org_caps_cache: HashMap::new(),
        }
    }

    /// Lifetime `(paid, free)` request counts. Free = 304 Not Modified
    /// (no quota cost). Used by the smoke test to prove ETags work.
    pub fn request_counts(&self) -> (u64, u64) {
        (self.paid_requests, self.free_requests)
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
    /// Cadence is fully internal and clock-driven (see `CollectorConfig`):
    /// each data class (repo discovery, run-lists, hot runs, billing) has
    /// its own next-due timestamp, so the main loop can tick as often as it
    /// likes — including a burst of navigation-driven ticks — without
    /// triggering extra fetches. `TickScope` is ignored (kept for `--once`).
    ///
    /// Most run-list/job fetches are conditional (ETag): a 304 costs no
    /// quota, so polling unchanged repos is effectively free. When the
    /// quota runs low we shed work by pressure level, and pause entirely
    /// once exhausted, resuming after the reset.
    ///
    /// `selected` is the `(repo, run_id)` the user has highlighted; its
    /// job/step detail is kept live (throttled to `interval_selected`).
    pub fn collect(
        &mut self,
        _scope: TickScope,
        selected: Option<(String, u64)>,
    ) -> &GhState {
        let now = now_secs();

        // The rate-limit endpoint is free, so keep it current on its own
        // cadence; while paused, check every tick so we notice the reset.
        let paused_before = now < self.state.paused_until;
        if paused_before || now >= self.next_rate {
            self.refresh_rate_limit(now);
            self.next_rate = now + RATE_INTERVAL;
        }

        self.update_backoff(now);
        let pressure = self.pressure();
        let paused = now < self.state.paused_until;

        if !paused {
            // Repo discovery — dropped under Critical/Exhausted pressure.
            if now >= self.next_repos && pressure < Pressure::Critical {
                self.refresh_repos();
                self.evict_stale_caches();
                self.next_repos = now + self.cfg.interval_repos;
            }

            // All-repo run-list sweep vs. hot-only refresh. The sweep is
            // ETag-guarded (cheap) but still dropped under Critical so we
            // keep quota for the runs the user is actively watching.
            if now >= self.next_runlist && pressure < Pressure::Critical {
                self.refresh_all_runs();
                let mult = if pressure >= Pressure::Conserve { 4 } else { 1 };
                self.next_runlist = now + self.cfg.interval_runlist * mult;
                self.next_hot = now + self.cfg.interval_hot;
            } else if now >= self.next_hot {
                self.refresh_hot_runs();
                self.next_hot = now + self.cfg.interval_hot;
            }

            // Org billing — slow-changing; dropped at the first sign of
            // pressure since it's the least time-sensitive panel.
            if now >= self.next_billing && pressure == Pressure::Normal {
                self.refresh_org_billing();
                self.next_billing = now + self.cfg.interval_billing;
            }
        }

        self.rebuild_runs();
        self.recompute_hot_repos();

        if !paused {
            self.refresh_jobs_for_active_and_selected(selected, now);
        }

        // Flush the cache whenever it grew this tick. Steady state is a
        // no-op; cold start writes a few times then stabilises.
        if self.jobs_cache_dirty {
            save_jobs_cache(&self.jobs_cache);
            self.jobs_cache_dirty = false;
        }

        self.state.last_refresh_at = now_secs();
        &self.state
    }

    /// Refresh the (free) core rate-limit numbers without disturbing the
    /// per-org billing rows already in `state.quota`.
    fn refresh_rate_limit(&mut self, now: u64) {
        if let Some(q) = gh_rate_limit() {
            self.state.quota.core_used = q.core_used;
            self.state.quota.core_limit = q.core_limit;
            self.state.quota.core_resets_at = q.core_resets_at;
            self.state.quota.updated_at = now;
        }
    }

    /// Current quota pressure from the last-known rate-limit numbers.
    fn pressure(&self) -> Pressure {
        let limit = self.state.quota.core_limit;
        if limit == 0 {
            return Pressure::Normal; // unknown yet — don't throttle blind
        }
        let remaining = limit.saturating_sub(self.state.quota.core_used);
        if remaining == 0 {
            return Pressure::Exhausted;
        }
        let frac = remaining as f64 / limit as f64;
        if frac < self.cfg.critical_pct {
            Pressure::Critical
        } else if frac < self.cfg.conserve_pct {
            Pressure::Conserve
        } else {
            Pressure::Normal
        }
    }

    /// Set or clear `state.paused_until` based on the freshest quota. When a
    /// pause expires, re-arm every class to fire immediately on resume.
    fn update_backoff(&mut self, now: u64) {
        if self.pressure() == Pressure::Exhausted {
            // Wait for the reset (plus tiny jitter so multiple ghtop
            // instances don't stampede the moment the window rolls over).
            let reset = self.state.quota.core_resets_at.max(now + 60);
            self.state.paused_until = reset + (now % 7);
        } else if self.state.paused_until != 0 && now >= self.state.paused_until {
            // Pause elapsed and quota is no longer zero — resume hard.
            self.state.paused_until = 0;
            self.next_repos = 0;
            self.next_runlist = 0;
            self.next_billing = 0;
            self.next_hot = 0;
        }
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
    fn refresh_jobs_for_active_and_selected(
        &mut self,
        selected: Option<(String, u64)>,
        now: u64,
    ) {
        // Step 1: re-hydrate completed runs from the persistent cache (free).
        for run in &mut self.state.runs {
            if run.jobs.is_empty() {
                if let Some(cached) = self.jobs_cache.get(&(run.repo.clone(), run.run_id)) {
                    run.jobs = cached.clone();
                }
            }
        }

        // Step 2: collect fetch targets — active runs plus the selected one.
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
            let (has_jobs, completed) = self
                .state
                .runs
                .iter()
                .find(|r| r.repo == repo && r.run_id == run_id)
                .map(|r| (!r.jobs.is_empty(), r.status == RunStatus::Completed))
                .unwrap_or((false, false));

            // Completed runs whose tree we already have are immutable —
            // never re-fetch them.
            if completed && has_jobs {
                continue;
            }

            // Throttle: the selected run gets the tighter spacing; other
            // active runs use the hot interval. This also absorbs the burst
            // of ticks navigation produces (each just sees "too soon").
            let is_selected = selected
                .as_ref()
                .map(|s| s.0 == repo && s.1 == run_id)
                .unwrap_or(false);
            let spacing = if is_selected {
                self.cfg.interval_selected
            } else {
                self.cfg.interval_hot
            };
            if let Some(&last) = self.last_job_fetch.get(&(repo.clone(), run_id)) {
                if now.saturating_sub(last) < spacing {
                    continue;
                }
            }

            // Conditional fetch on the ETag-capable jobs endpoint: a 304
            // (unchanged in-progress run) costs no quota.
            let path = jobs_path(&repo, run_id);
            let etag = self.etags.get(&path).cloned();
            match gh_api_conditional(&path, etag.as_deref()) {
                CondResult::Modified { body, etag } => {
                    self.paid_requests += 1;
                    self.last_job_fetch.insert((repo.clone(), run_id), now);
                    if let Some(e) = etag {
                        self.etags.insert(path.clone(), e);
                    }
                    if let Ok(resp) = serde_json::from_slice::<RawJobsResponse>(&body) {
                        let jobs = parse_jobs(resp.jobs);
                        let mut done = false;
                        if let Some(run) = self
                            .state
                            .runs
                            .iter_mut()
                            .find(|r| r.repo == repo && r.run_id == run_id)
                        {
                            run.jobs = jobs.clone();
                            done = run.status == RunStatus::Completed;
                        }
                        if done {
                            self.jobs_cache.insert((repo.clone(), run_id), jobs);
                            self.jobs_cache_dirty = true;
                        }
                    }
                }
                CondResult::NotModified => {
                    self.free_requests += 1;
                    self.last_job_fetch.insert((repo.clone(), run_id), now);
                }
                CondResult::RateLimited | CondResult::Err => { /* keep existing */ }
            }
        }

        // Step 3: fetch annotations for failed jobs in the selected run.
        // Scoped narrowly because the detail pane is the only place
        // annotations are shown — fetching them for every run would burn
        // quota for data nobody sees. The `annotations_fetched` flag makes
        // this one fetch per failed job, not per tick.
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
            RepoScope::Auto => {
                let etag = self.etags.get(REPO_LIST_PATH).cloned();
                match gh_api_conditional(REPO_LIST_PATH, etag.as_deref()) {
                    CondResult::Modified { body, etag } => {
                        self.paid_requests += 1;
                        if let Some(e) = etag {
                            self.etags.insert(REPO_LIST_PATH.to_string(), e);
                        }
                        if let Ok(raw) = serde_json::from_slice::<Vec<RawRepo>>(&body) {
                            let cutoff = now_secs().saturating_sub(self.cfg.stale_push_secs);
                            let mut repos: Vec<DiscoveredRepo> = parse_repos(raw)
                                .into_iter()
                                .filter(|r| r.pushed_at >= cutoff)
                                .collect();
                            // Top-K by most-recent push: a hard ceiling on
                            // run-list fan-out regardless of account size.
                            repos.sort_by(|a, b| b.pushed_at.cmp(&a.pushed_at));
                            repos.truncate(self.cfg.max_repos);
                            self.repos = repos;
                        }
                        self.state.auth_failed = false;
                    }
                    CondResult::NotModified => {
                        self.free_requests += 1;
                        self.state.auth_failed = false;
                    }
                    // A 403 here is quota pressure, not an auth problem —
                    // keep the prior repo set and let backoff handle it.
                    CondResult::RateLimited => {}
                    CondResult::Err => {
                        self.state.auth_failed = true;
                    }
                }
            }
        }
    }

    fn refresh_all_runs(&mut self) {
        let repos: Vec<String> = self.repos.iter().map(|r| r.name.clone()).collect();
        for repo in repos {
            self.refresh_runs_for_repo(&repo);
        }
    }

    fn refresh_hot_runs(&mut self) {
        if self.hot_repos.is_empty() {
            return;
        }
        let repos: Vec<String> = self.hot_repos.iter().cloned().collect();
        for repo in repos {
            self.refresh_runs_for_repo(&repo);
        }
    }

    /// Conditionally refresh one repo's run rows via the ETag-capable REST
    /// endpoint. A 304 leaves `runs_by_repo[repo]` untouched (free); a 200
    /// replaces it and stores the new ETag.
    fn refresh_runs_for_repo(&mut self, repo: &str) {
        let path = run_list_path(repo, self.cfg.runs_per_repo);
        let etag = self.etags.get(&path).cloned();
        match gh_api_conditional(&path, etag.as_deref()) {
            CondResult::Modified { body, etag } => {
                self.paid_requests += 1;
                if let Some(e) = etag {
                    self.etags.insert(path.clone(), e);
                }
                if let Ok(resp) = serde_json::from_slice::<RawRunsResponse>(&body) {
                    self.runs_by_repo
                        .insert(repo.to_string(), parse_runs_rest(repo, resp.workflow_runs));
                }
            }
            CondResult::NotModified => {
                self.free_requests += 1;
            }
            CondResult::RateLimited | CondResult::Err => { /* keep existing rows */ }
        }
    }

    /// Flatten `runs_by_repo` into `state.runs`, sorted newest-first,
    /// carrying over any already-fetched job trees so the detail pane
    /// doesn't flicker between ticks.
    fn rebuild_runs(&mut self) {
        let mut prior: HashMap<(String, u64), Vec<JobInfo>> = HashMap::new();
        for run in &self.state.runs {
            if !run.jobs.is_empty() {
                prior.insert((run.repo.clone(), run.run_id), run.jobs.clone());
            }
        }
        let mut all: Vec<WorkflowRun> = Vec::new();
        for runs in self.runs_by_repo.values() {
            for r in runs {
                let mut run = r.clone();
                if let Some(jobs) = prior.get(&(run.repo.clone(), run.run_id)) {
                    run.jobs = jobs.clone();
                }
                all.push(run);
            }
        }
        all.sort_by(|a, b| b.created_at.cmp(&a.created_at));
        self.state.runs = all;
    }

    /// Drop cached runs/ETags/job-fetch records for repos that left the
    /// active set, so the maps stay bounded. Non-repo ETags (e.g. the
    /// `/user/repos` discovery ETag) are preserved.
    fn evict_stale_caches(&mut self) {
        let active: HashSet<String> = self.repos.iter().map(|r| r.name.clone()).collect();
        self.runs_by_repo.retain(|repo, _| active.contains(repo));
        self.last_job_fetch
            .retain(|(repo, _), _| active.contains(repo));
        self.etags.retain(|path, _| {
            if !path.starts_with("/repos/") {
                return true;
            }
            active
                .iter()
                .any(|repo| path.starts_with(&format!("/repos/{}/", repo)))
        });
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

/// `/user/repos` returns every repo the token can see across personal,
/// collaborator, and org-member affiliations. `gh repo list` (no owner)
/// only returns the authenticated user's own repos, which silently hides
/// org-owned repos like `PhishSpot/phishspot-platform`.
const REPO_LIST_PATH: &str =
    "/user/repos?per_page=100&affiliation=owner,collaborator,organization_member&sort=pushed&direction=desc";

/// Outcome of a conditional (ETag) GET.
enum CondResult {
    /// 2xx — fresh body and (usually) a new ETag to remember.
    Modified { body: Vec<u8>, etag: Option<String> },
    /// 304 — resource unchanged. Costs **no** quota; reuse cached data.
    NotModified,
    /// 403/429 — rate-limited / secondary limit. Not an auth failure.
    RateLimited,
    /// Anything else (auth error, 404, network, malformed). Non-fatal.
    Err,
}

/// Conditional GET against the GitHub REST API via `gh api -i`.
///
/// Passing the last-seen ETag as `If-None-Match` lets GitHub answer `304 Not
/// Modified` when nothing changed — and a 304 does **not** count against the
/// REST quota, which is the whole point. `gh` exits non-zero on a 304/403 but
/// still emits the status line + headers (and any body) with `-i`; depending
/// on the `gh` version that payload lands on stdout or stderr, so we parse
/// whichever stream carries the `HTTP/…` status line.
fn gh_api_conditional(path: &str, etag: Option<&str>) -> CondResult {
    let inm;
    let mut args: Vec<&str> = vec!["api", "-i", path];
    if let Some(tag) = etag {
        inm = format!("If-None-Match: {}", tag);
        args.push("-H");
        args.push(&inm);
    }
    let out = match Command::new("gh").args(&args).output() {
        Ok(o) => o,
        Err(_) => return CondResult::Err,
    };
    if contains_http_status(&out.stdout) {
        parse_http_response(&out.stdout)
    } else if contains_http_status(&out.stderr) {
        parse_http_response(&out.stderr)
    } else {
        CondResult::Err
    }
}

/// True if `bytes` contains an HTTP status line (`HTTP/…`).
fn contains_http_status(bytes: &[u8]) -> bool {
    String::from_utf8_lossy(bytes)
        .lines()
        .any(|l| l.starts_with("HTTP/"))
}

/// Parse a `gh api -i` payload (status line + headers + optional body) into a
/// `CondResult`. The body is split off the raw bytes (not the lossy string)
/// so non-ASCII JSON round-trips intact.
fn parse_http_response(bytes: &[u8]) -> CondResult {
    let text = String::from_utf8_lossy(bytes);
    let status = text
        .lines()
        .find(|l| l.starts_with("HTTP/"))
        .and_then(|l| l.split_whitespace().nth(1))
        .and_then(|c| c.parse::<u16>().ok());
    let status = match status {
        Some(s) => s,
        None => return CondResult::Err,
    };
    match status {
        304 => return CondResult::NotModified,
        403 | 429 => return CondResult::RateLimited,
        s if !(200..300).contains(&s) => return CondResult::Err,
        _ => {}
    }
    let etag = text
        .lines()
        .find(|l| l.to_ascii_lowercase().starts_with("etag:"))
        .and_then(|l| l.split_once(':'))
        .map(|(_, v)| v.trim().to_string())
        .filter(|s| !s.is_empty());
    CondResult::Modified {
        body: split_body(bytes),
        etag,
    }
}

/// Return the bytes after the first blank line (the HTTP header/body
/// separator). Handles both CRLF and LF line endings.
fn split_body(bytes: &[u8]) -> Vec<u8> {
    if let Some(pos) = find_subslice(bytes, b"\r\n\r\n") {
        bytes[pos + 4..].to_vec()
    } else if let Some(pos) = find_subslice(bytes, b"\n\n") {
        bytes[pos + 2..].to_vec()
    } else {
        Vec::new()
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|w| w == needle)
}

/// `/repos/{owner}/{repo}/actions/runs?per_page=N` — the ETag-capable REST
/// endpoint we poll instead of `gh run list`.
fn run_list_path(repo: &str, per_page: u32) -> String {
    format!("/repos/{}/actions/runs?per_page={}", repo, per_page)
}

/// `/repos/{owner}/{repo}/actions/runs/{run_id}/jobs` — ETag-capable, so an
/// unchanged in-progress run's job tree re-poll is a free 304.
fn jobs_path(repo: &str, run_id: u64) -> String {
    format!("/repos/{}/actions/runs/{}/jobs?per_page=50", repo, run_id)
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

/// Map the REST `/actions/runs` payload into our `WorkflowRun` model. The
/// `gh run list` variant (`parse_runs`) is retained for its fixture test.
fn parse_runs_rest(repo: &str, raw: Vec<RawRunRest>) -> Vec<WorkflowRun> {
    raw.into_iter()
        .map(|r| {
            let created_at = iso_to_epoch(&r.created_at);
            let updated_at = iso_to_epoch(&r.updated_at);
            WorkflowRun {
                run_id: r.id,
                run_number: r.run_number,
                repo: repo.to_string(),
                workflow_name: pick_workflow_name(&r.name, &r.display_title),
                branch: r.head_branch,
                event: r.event,
                status: RunStatus::parse(&r.status),
                conclusion: r.conclusion.as_deref().and_then(Conclusion::parse),
                actor: String::new(),
                commit_sha: r.head_sha,
                commit_message: r.display_title,
                created_at,
                updated_at,
                html_url: r.html_url,
                jobs: Vec::new(),
            }
        })
        .collect()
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

fn parse_jobs(raw: Vec<RawJob>) -> Vec<JobInfo> {
    raw.into_iter()
        .map(|j| JobInfo {
            id: j.id,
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
pub fn spawn_worker(scope: RepoScope, cfg: CollectorConfig) -> GhHandle {
    let (tick_tx, tick_rx) = mpsc::channel::<TickRequest>();
    let (state_tx, state_rx) = mpsc::channel::<GhState>();

    thread::Builder::new()
        .name("ghtop-collector".into())
        .spawn(move || {
            let mut collector = GhCollector::new(scope, cfg);
            while let Ok(mut req) = tick_rx.recv() {
                // Coalesce the backlog: a burst of navigation ticks collapses
                // to a single collect() with the freshest selection, so
                // scrolling can't fan out into a flood of API calls.
                while let Ok(newer) = tick_rx.try_recv() {
                    req = newer;
                }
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
        let mut c = GhCollector::new(RepoScope::Single("o/r".into()), CollectorConfig::default());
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
        c.refresh_jobs_for_active_and_selected(Some(("o/r".into(), 1)), now_secs());
        assert_eq!(c.state.runs[0].jobs.len(), 1);
        assert_eq!(c.state.runs[0].jobs[0].name, "cached-job");
    }

    #[test]
    fn run_list_recomputes_hot_repos() {
        let raw: Vec<RawRun> = serde_json::from_str(RUN_LIST_FIXTURE).unwrap();
        let runs = parse_runs("o/r", raw);
        let mut c = GhCollector::new(RepoScope::Single("o/r".into()), CollectorConfig::default());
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
        let mut c = GhCollector::new(RepoScope::Auto, CollectorConfig::default());
        // First tick: cold cache, every run-list is a paid 200.
        c.collect(TickScope::Slow, None);
        let (paid_after_first, _) = c.request_counts();
        // Force a second full sweep immediately (bypass the cadence gate)
        // so unchanged repos answer 304 — those must be free.
        c.next_runlist = 0;
        c.next_repos = 0;
        // Snapshot what we need from the borrowed state before querying the
        // counters (which take a fresh immutable borrow of the collector).
        let (repo_count, run_count, core_used, core_limit, org_count) = {
            let state = c.collect(TickScope::Slow, None);
            let repos = state
                .runs
                .iter()
                .map(|r| r.repo.as_str())
                .collect::<std::collections::HashSet<_>>()
                .len();
            (
                repos,
                state.runs.len(),
                state.quota.core_used,
                state.quota.core_limit,
                state.quota.orgs.len(),
            )
        };
        let (paid_total, free_total) = c.request_counts();
        let paid_second = paid_total - paid_after_first;
        eprintln!(
            "smoke: {} repos, {} runs, core {}/{}, orgs {} | paid 1st={} paid 2nd={} free={}",
            repo_count, run_count, core_used, core_limit, org_count, paid_after_first, paid_second,
            free_total,
        );
        assert!(core_limit > 0, "rate limit should populate");
        // The ETag layer should turn the second sweep mostly free: it must
        // make strictly fewer paid requests than the cold first sweep.
        assert!(
            paid_second < paid_after_first,
            "second sweep ({paid_second} paid) should be cheaper than the first ({paid_after_first} paid) thanks to 304s",
        );
    }

    // --- conditional-request (ETag) layer ---------------------------------

    const RUNS_REST_FIXTURE: &str = r#"{
        "total_count": 2,
        "workflow_runs": [
            {"id": 25844407330, "name": "CI", "display_title": "fix: cwd lookup (#121)",
             "run_number": 352, "event": "push", "status": "completed",
             "conclusion": "success", "head_branch": "main", "head_sha": "d28dc30",
             "created_at": "2026-05-14T05:54:39Z", "updated_at": "2026-05-14T05:55:09Z",
             "html_url": "https://github.com/o/r/actions/runs/25844407330",
             "url": "https://api.github.com/repos/o/r/actions/runs/25844407330"},
            {"id": 25844407331, "name": "CI", "display_title": "WIP",
             "run_number": 353, "event": "pull_request", "status": "in_progress",
             "conclusion": null, "head_branch": "feat/x", "head_sha": "abc",
             "created_at": "2026-05-14T06:00:00Z", "updated_at": "2026-05-14T06:00:30Z",
             "html_url": "https://github.com/o/r/actions/runs/25844407331",
             "url": "https://api.github.com/repos/o/r/actions/runs/25844407331"}
        ]
    }"#;

    #[test]
    fn parse_runs_rest_maps_actions_runs_payload() {
        let resp: RawRunsResponse = serde_json::from_str(RUNS_REST_FIXTURE).unwrap();
        let runs = parse_runs_rest("o/r", resp.workflow_runs);
        assert_eq!(runs.len(), 2);

        let done = &runs[0];
        assert_eq!(done.run_id, 25844407330);
        assert_eq!(done.run_number, 352);
        assert_eq!(done.repo, "o/r");
        assert_eq!(done.workflow_name, "CI");
        assert_eq!(done.branch, "main");
        assert_eq!(done.commit_sha, "d28dc30");
        // Uses the human html_url, not the API url.
        assert_eq!(
            done.html_url,
            "https://github.com/o/r/actions/runs/25844407330"
        );
        assert_eq!(done.status, RunStatus::Completed);
        assert_eq!(done.conclusion, Some(Conclusion::Success));
        assert!(done.created_at > 0);

        let live = &runs[1];
        assert_eq!(live.status, RunStatus::InProgress);
        assert!(live.conclusion.is_none());
    }

    #[test]
    fn parse_http_response_200_extracts_etag_and_body() {
        let raw = b"HTTP/2.0 200 OK\r\nETag: W/\"abc123\"\r\nContent-Type: application/json\r\n\r\n{\"ok\":true}";
        match parse_http_response(raw) {
            CondResult::Modified { body, etag } => {
                assert_eq!(etag.as_deref(), Some("W/\"abc123\""));
                assert_eq!(body, b"{\"ok\":true}");
            }
            _ => panic!("expected Modified"),
        }
    }

    #[test]
    fn parse_http_response_304_is_not_modified() {
        let raw = b"HTTP/2.0 304 Not Modified\r\nETag: W/\"abc123\"\r\n\r\n";
        assert!(matches!(parse_http_response(raw), CondResult::NotModified));
    }

    #[test]
    fn parse_http_response_403_is_rate_limited() {
        let raw = b"HTTP/2.0 403 Forbidden\r\nX-RateLimit-Remaining: 0\r\n\r\n";
        assert!(matches!(parse_http_response(raw), CondResult::RateLimited));
    }

    #[test]
    fn parse_http_response_handles_lf_only_and_garbage() {
        // Bare LF separators (some environments) still split header/body.
        let raw = b"HTTP/1.1 200 OK\nETag: \"xyz\"\n\n[]";
        match parse_http_response(raw) {
            CondResult::Modified { body, etag } => {
                assert_eq!(etag.as_deref(), Some("\"xyz\""));
                assert_eq!(body, b"[]");
            }
            _ => panic!("expected Modified"),
        }
        // No status line at all → Err, never a false Modified.
        assert!(matches!(parse_http_response(b"junk"), CondResult::Err));
    }

    #[test]
    fn pressure_thresholds() {
        let mut c = GhCollector::new(RepoScope::Auto, CollectorConfig::default());
        c.state.quota.core_limit = 5000;
        // Unknown (limit 0) never throttles.
        let mut zero = c.state.quota.clone();
        zero.core_limit = 0;
        c.state.quota = zero;
        assert_eq!(c.pressure(), Pressure::Normal);

        c.state.quota.core_limit = 5000;
        c.state.quota.core_used = 0; // 100% remaining
        assert_eq!(c.pressure(), Pressure::Normal);
        c.state.quota.core_used = 4_100; // 18% remaining → Conserve (<20%)
        assert_eq!(c.pressure(), Pressure::Conserve);
        c.state.quota.core_used = 4_800; // 4% remaining → Critical (<5%)
        assert_eq!(c.pressure(), Pressure::Critical);
        c.state.quota.core_used = 5_000; // 0 remaining → Exhausted
        assert_eq!(c.pressure(), Pressure::Exhausted);
    }

    #[test]
    fn backoff_pauses_on_exhaustion_and_resumes_after_reset() {
        let mut c = GhCollector::new(RepoScope::Auto, CollectorConfig::default());
        let now = 1_000_000u64;
        // Exhausted with a reset 100s out → paused until at least the reset.
        c.state.quota.core_limit = 5000;
        c.state.quota.core_used = 5000;
        c.state.quota.core_resets_at = now + 100;
        c.update_backoff(now);
        assert!(c.state.paused_until >= now + 100, "should pause until reset");

        // Quota recovers and the pause window elapses → clear + re-arm.
        c.state.quota.core_used = 10;
        c.next_runlist = 999;
        c.next_repos = 999;
        let later = c.state.paused_until + 1;
        c.update_backoff(later);
        assert_eq!(c.state.paused_until, 0, "pause should clear");
        assert_eq!(c.next_runlist, 0, "resume should re-arm run-list");
        assert_eq!(c.next_repos, 0, "resume should re-arm discovery");
    }

    #[test]
    fn evict_stale_caches_drops_inactive_repos_only() {
        let mut c = GhCollector::new(RepoScope::Auto, CollectorConfig::default());
        c.repos = vec![DiscoveredRepo {
            name: "a/keep".into(),
            default_branch: "main".into(),
            pushed_at: 1,
        }];
        c.runs_by_repo.insert("a/keep".into(), Vec::new());
        c.runs_by_repo.insert("a/gone".into(), Vec::new());
        c.last_job_fetch.insert(("a/keep".into(), 1), 0);
        c.last_job_fetch.insert(("a/gone".into(), 2), 0);
        c.etags
            .insert(run_list_path("a/keep", 5), "etag-keep".into());
        c.etags
            .insert(run_list_path("a/gone", 5), "etag-gone".into());
        c.etags.insert(REPO_LIST_PATH.into(), "etag-repos".into());

        c.evict_stale_caches();

        assert!(c.runs_by_repo.contains_key("a/keep"));
        assert!(!c.runs_by_repo.contains_key("a/gone"));
        assert!(c.last_job_fetch.contains_key(&("a/keep".to_string(), 1)));
        assert!(!c.last_job_fetch.contains_key(&("a/gone".to_string(), 2)));
        assert!(c.etags.contains_key(&run_list_path("a/keep", 5)));
        assert!(!c.etags.contains_key(&run_list_path("a/gone", 5)));
        // The non-repo discovery ETag must survive eviction.
        assert!(c.etags.contains_key(REPO_LIST_PATH));
    }

    #[test]
    fn split_body_handles_crlf_and_lf() {
        assert_eq!(split_body(b"h\r\n\r\nbody"), b"body");
        assert_eq!(split_body(b"h\n\nbody"), b"body");
        assert_eq!(split_body(b"no separator"), b"");
    }
}
