//! GitHub Actions collector — shells out to the `gh` CLI (or, for Forgejo
//! accounts, talks HTTPS directly — see `collector::transport`).
//!
//! All JSON exchanged with the API is parsed via private `Raw*` Deserialize
//! structs, then converted into the public `model::workflow` types so the
//! UI never sees raw API shapes. Failures are non-fatal: any invocation
//! that errors leaves the previous state in place and bumps `auth_failed`.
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
use std::sync::mpsc;
use std::thread;
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::{DateTime, Datelike};
use serde::{Deserialize, Serialize};

use super::profile::{Profile, ProviderKind};
use super::transport::{CondResult, Transport};
use crate::model::workflow::{
    AccountQuota, ApiQuota, Conclusion, JobInfo, OrgBilling, RunStatus, StepInfo, WorkflowRun,
};

// --- Public types -----------------------------------------------------------

/// Output of a single collector tick (or, for the worker, the merge of
/// every account's tick). The UI layer reads from this struct, so adding
/// a new metric means adding a field here and rendering it.
///
/// `Clone` is required because the worker thread sends a snapshot of the
/// state back to the main thread on every tick. All fields are owned
/// (Vec / HashMap / primitives) so the clone is shallow-and-deep.
#[derive(Debug, Default, Clone)]
pub struct GhState {
    pub runs: Vec<WorkflowRun>,
    /// One entry per account. A single collector's own snapshot always
    /// carries exactly one; the worker concatenates across accounts.
    pub quotas: Vec<AccountQuota>,
    /// Names of accounts whose auth last failed. The UI shows a banner.
    pub auth_failed: Vec<String>,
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
    // `#[serde(default)]` everywhere: Forgejo `/user/repos` items lack some
    // of the GitHub fields, and missing data must not kill discovery.
    #[serde(rename = "full_name", default)]
    name_with_owner: String,
    #[serde(rename = "pushed_at", default)]
    pushed_at: Option<String>,
    // Forgejo `/user/repos` items have no `pushed_at` at all — only
    // `created_at`/`updated_at`. Used as the staleness fallback.
    #[serde(rename = "updated_at", default)]
    updated_at: Option<String>,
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

/// Shape of Forgejo/Gitea `GET /api/v1/repos/{owner}/{repo}/actions/runs`.
/// The envelope matches GitHub (`workflow_runs` + `total_count`) but the
/// run objects are Gitea-shaped, so they need their own parser.
#[derive(Debug, Deserialize)]
struct RawRunsResponseForgejo {
    #[serde(default)]
    workflow_runs: Vec<RawRunForgejo>,
}

/// One run from the Forgejo/Gitea actions API. Field names verified against
/// a live Forgejo instance: no `run_number`/`head_branch`/`conclusion` —
/// the equivalents are `index_in_repo`/`prettyref` and a combined `status`
/// string in Gitea vocabulary (see `gitea_status`).
#[derive(Debug, Deserialize)]
struct RawRunForgejo {
    #[serde(default)]
    id: u64,
    /// Run counter within the repo (GitHub's `run_number`).
    #[serde(default)]
    index_in_repo: u64,
    /// Workflow file name, e.g. "ports.yml" — there is no display name.
    #[serde(default)]
    workflow_id: String,
    /// Branch/tag the run fired on.
    #[serde(default)]
    prettyref: String,
    #[serde(default)]
    event: String,
    /// Gitea status vocabulary — see `gitea_status`.
    #[serde(default)]
    status: String,
    /// Commit message subject (GitHub's `display_title`).
    #[serde(default)]
    title: String,
    #[serde(default)]
    commit_sha: String,
    #[serde(default)]
    created: String,
    #[serde(default)]
    updated: String,
    #[serde(default)]
    html_url: String,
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

/// One job from Forgejo/Gitea `GET /api/v1/repos/{o}/{r}/actions/runs/{id}/jobs`.
/// The endpoint returns a **bare JSON array** (no `{jobs:[]}` envelope) and
/// the objects carry no timestamps, no conclusion, and no steps — just
/// id/name plus a Gitea-vocabulary `status`.
#[derive(Debug, Deserialize)]
struct RawJobForgejo {
    #[serde(default)]
    id: u64,
    #[serde(default)]
    name: String,
    #[serde(default)]
    status: String,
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

/// The collector for one account's Actions data. Replaces the
/// `MultiCollector { Claude, Codex, OpenCode }` family.
pub struct GhCollector {
    /// The account this collector polls. Namespaces every cache key so a
    /// future multi-account merge can't collide across accounts.
    profile: Profile,
    /// Network transport derived from the profile (gh CLI or Forgejo HTTP).
    transport: Transport,
    scope: RepoScope,
    cfg: CollectorConfig,
    state: GhState,
    repos: Vec<DiscoveredRepo>,
    /// "owner/name"s (account-namespaced) with an in-progress run on the
    /// previous tick. Polled on the fast (hot) cadence for snappy updates.
    hot_repos: HashSet<String>,
    /// Latest parsed run rows per (account-namespaced) repo. Rebuilt into
    /// `state.runs` every tick. A 304 (NotModified) on a repo's run-list
    /// leaves its entry untouched — that's the whole point: unchanged
    /// repos cost no quota.
    runs_by_repo: HashMap<String, Vec<WorkflowRun>>,
    /// Last ETag seen per `"{account} {path}"` (run-lists, repo discovery,
    /// job trees). Sent back as `If-None-Match`; GitHub answers 304 (free)
    /// when the resource is unchanged. Evicted when a repo leaves the
    /// active set.
    etags: HashMap<String, String>,
    /// Epoch seconds of the last job-tree fetch per (namespaced repo,
    /// run_id), used to throttle per-run job polling (and stop navigation
    /// spam re-firing it).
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
    /// Per-(namespaced repo, run_id) cached job/step trees for completed
    /// runs. Completed runs' job trees are immutable, so once we've seen
    /// them we never need to re-fetch.
    ///
    /// Persisted to `~/.cache/ghtop/jobs_v3.json` when dirty so the cache
    /// survives process restarts.
    jobs_cache: HashMap<(String, u64), Vec<JobInfo>>,
    jobs_cache_dirty: bool,
    /// Per-org cached `(included_minutes, extra_minutes)`. Plans + budgets
    /// rarely change inside a session, so we fetch once and reuse for the
    /// process lifetime.
    org_caps_cache: HashMap<String, (Option<u64>, u64)>,
}

impl GhCollector {
    /// Legacy single-account constructor (github.com via `gh`'s active
    /// account). Equivalent to `with_profile(scope, cfg,
    /// Profile::legacy_github())`.
    pub fn new(scope: RepoScope, cfg: CollectorConfig) -> Self {
        Self::with_profile(scope, cfg, Profile::legacy_github())
    }

    /// Build a collector bound to one account profile.
    pub fn with_profile(scope: RepoScope, cfg: CollectorConfig, profile: Profile) -> Self {
        let transport = profile.transport();
        let state = GhState {
            // A lone collector's snapshot always carries exactly its own
            // quota entry; the worker concatenates across collectors.
            quotas: vec![AccountQuota {
                account: profile.name.clone(),
                kind: profile.kind,
                quota: ApiQuota::default(),
            }],
            ..GhState::default()
        };
        Self {
            profile,
            transport,
            scope,
            cfg,
            state,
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

    /// The account profile this collector is bound to.
    pub fn profile(&self) -> &Profile {
        &self.profile
    }

    /// ETag map key: `"{account} {path}"`.
    fn etag_key(&self, path: &str) -> String {
        format!("{} {}", self.profile.name, path)
    }

    /// Repo-scoped cache key: `"{account}:{owner}/{repo}"`. Applied at the
    /// map boundaries so `WorkflowRun.repo` stays plain `owner/name`.
    fn ns_repo(&self, repo: &str) -> String {
        format!("{}:{}", self.profile.name, repo)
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

    /// This collector's own quota entry (`state.quotas[0]` — seeded by
    /// the constructor).
    fn quota(&self) -> &ApiQuota {
        &self.state.quotas[0].quota
    }

    fn quota_mut(&mut self) -> &mut ApiQuota {
        &mut self.state.quotas[0].quota
    }

    /// Mark/clear this collector's account in `state.auth_failed`.
    fn set_auth_failed(&mut self, failed: bool) {
        if failed {
            if !self.state.auth_failed.contains(&self.profile.name) {
                self.state.auth_failed.push(self.profile.name.clone());
            }
        } else {
            self.state.auth_failed.retain(|a| a != &self.profile.name);
        }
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
    /// per-org billing rows already in `state.quotas`.
    fn refresh_rate_limit(&mut self, now: u64) {
        // Forgejo has no `/rate_limit` endpoint — leave the quota fields
        // at their defaults so the panel can render "unknown".
        if self.profile.kind != ProviderKind::GitHub {
            return;
        }
        if let Some(q) = gh_rate_limit(&self.transport) {
            let quota = self.quota_mut();
            quota.core_used = q.core_used;
            quota.core_limit = q.core_limit;
            quota.core_resets_at = q.core_resets_at;
            quota.updated_at = now;
        }
    }

    /// Current quota pressure from the last-known rate-limit numbers.
    fn pressure(&self) -> Pressure {
        let limit = self.quota().core_limit;
        if limit == 0 {
            return Pressure::Normal; // unknown yet — don't throttle blind
        }
        let remaining = limit.saturating_sub(self.quota().core_used);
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
            let reset = self.quota().core_resets_at.max(now + 60);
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
        let account = self.profile.name.clone();

        // Step 1: re-hydrate completed runs from the persistent cache (free).
        for run in &mut self.state.runs {
            if run.jobs.is_empty() {
                let key = (format!("{account}:{}", run.repo), run.run_id);
                if let Some(cached) = self.jobs_cache.get(&key) {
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
            let ns_repo = format!("{account}:{repo}");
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
            if let Some(&last) = self.last_job_fetch.get(&(ns_repo.clone(), run_id)) {
                if now.saturating_sub(last) < spacing {
                    continue;
                }
            }

            // Conditional fetch on the ETag-capable jobs endpoint: a 304
            // (unchanged in-progress run) costs no quota.
            let path = jobs_path(&repo, run_id);
            let etag = self.etags.get(&self.etag_key(&path)).cloned();
            match self.transport.api_conditional(&path, etag.as_deref()) {
                CondResult::Modified { body, etag } => {
                    self.paid_requests += 1;
                    self.last_job_fetch.insert((ns_repo.clone(), run_id), now);
                    if let Some(e) = etag {
                        self.etags.insert(self.etag_key(&path), e);
                    }
                    let parsed = if self.profile.kind == ProviderKind::Forgejo {
                        // Bare JSON array (no `{jobs:[]}` envelope).
                        serde_json::from_slice::<Vec<RawJobForgejo>>(&body)
                            .map(parse_jobs_forgejo)
                            .ok()
                    } else {
                        serde_json::from_slice::<RawJobsResponse>(&body)
                            .map(|resp| parse_jobs(resp.jobs))
                            .ok()
                    };
                    if let Some(jobs) = parsed {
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
                            self.jobs_cache.insert((ns_repo.clone(), run_id), jobs);
                            self.jobs_cache_dirty = true;
                        }
                    }
                }
                CondResult::NotModified => {
                    self.free_requests += 1;
                    self.last_job_fetch.insert((ns_repo.clone(), run_id), now);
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
        // Check-run annotations are a GitHub-only concept; on Forgejo the
        // endpoint would 404 for every selected run.
        if self.profile.kind != ProviderKind::GitHub {
            return;
        }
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
            .map(|id| (id, gh_check_run_annotations(&self.transport, repo, id)))
            .collect();

        let ns_repo = self.ns_repo(repo);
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
            self.jobs_cache.insert((ns_repo, run_id), run.jobs.clone());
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
                self.set_auth_failed(false);
            }
            RepoScope::Auto => {
                let etag = self.etags.get(&self.etag_key(REPO_LIST_PATH)).cloned();
                match self.transport.api_conditional(REPO_LIST_PATH, etag.as_deref()) {
                    CondResult::Modified { body, etag } => {
                        self.paid_requests += 1;
                        if let Some(e) = etag {
                            self.etags.insert(self.etag_key(REPO_LIST_PATH), e);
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
                        self.set_auth_failed(false);
                    }
                    CondResult::NotModified => {
                        self.free_requests += 1;
                        self.set_auth_failed(false);
                    }
                    // A 403 here is quota pressure, not an auth problem —
                    // keep the prior repo set and let backoff handle it.
                    CondResult::RateLimited => {}
                    CondResult::Err => {
                        self.set_auth_failed(true);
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
        // Hot entries are account-namespaced; strip the prefix to recover
        // the plain "owner/name" the API paths are built from.
        let prefix = format!("{}:", self.profile.name);
        let repos: Vec<String> = self
            .hot_repos
            .iter()
            .map(|r| r.strip_prefix(&prefix).unwrap_or(r).to_string())
            .collect();
        for repo in repos {
            self.refresh_runs_for_repo(&repo);
        }
    }

    /// Conditionally refresh one repo's run rows via the ETag-capable REST
    /// endpoint. A 304 leaves `runs_by_repo[repo]` untouched (free); a 200
    /// replaces it and stores the new ETag.
    fn refresh_runs_for_repo(&mut self, repo: &str) {
        let path = run_list_path(repo, self.cfg.runs_per_repo);
        let etag = self.etags.get(&self.etag_key(&path)).cloned();
        match self.transport.api_conditional(&path, etag.as_deref()) {
            CondResult::Modified { body, etag } => {
                self.paid_requests += 1;
                if let Some(e) = etag {
                    self.etags.insert(self.etag_key(&path), e);
                }
                let parsed = if self.profile.kind == ProviderKind::Forgejo {
                    // Same envelope, Gitea-shaped run objects.
                    serde_json::from_slice::<RawRunsResponseForgejo>(&body)
                        .map(|resp| parse_runs_forgejo(repo, resp.workflow_runs))
                        .ok()
                } else {
                    serde_json::from_slice::<RawRunsResponse>(&body)
                        .map(|resp| parse_runs_rest(repo, resp.workflow_runs))
                        .ok()
                };
                if let Some(runs) = parsed {
                    self.runs_by_repo.insert(self.ns_repo(repo), runs);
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
                run.account = self.profile.name.clone();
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
        let active_ns: HashSet<String> = self.repos.iter().map(|r| self.ns_repo(&r.name)).collect();
        self.runs_by_repo.retain(|repo, _| active_ns.contains(repo));
        self.last_job_fetch
            .retain(|(repo, _), _| active_ns.contains(repo));
        self.etags.retain(|key, _| {
            // Strip the "{account} " prefix to recover the request path.
            let path = key.split_once(' ').map(|(_, p)| p).unwrap_or(key);
            if !path.starts_with("/repos/") {
                return true;
            }
            active
                .iter()
                .any(|repo| path.starts_with(&format!("/repos/{}/", repo)))
        });
    }

    /// Refresh the quota's `orgs` (per-org Actions usage for the current
    /// month) and the matching `orgs_period` label.
    ///
    /// Usage data is always re-fetched (it changes minute-to-minute).
    /// Plan tier + extra-budget data is cached per-process — they barely
    /// change in a session and the extra API calls would otherwise blow
    /// our REST quota with many orgs.
    fn refresh_org_billing(&mut self) {
        // Actions billing/minutes are GitHub-only concepts — Forgejo
        // accounts leave `quota.orgs` empty.
        if self.profile.kind != ProviderKind::GitHub {
            return;
        }
        let Some(orgs) = gh_list_orgs(&self.transport) else {
            return;
        };
        let (year, month) = current_year_month();
        let period = format_period(year, month);
        let mut rows: Vec<OrgBilling> = Vec::new();
        for org in orgs {
            let Some(minutes) = gh_org_actions_minutes(&self.transport, &org, year, month) else {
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
        self.quota_mut().orgs = rows;
        self.quota_mut().orgs_period = period;
    }

    /// Per-org `(included_minutes, extra_minutes)`. Cached after first hit.
    fn org_caps(&mut self, org: &str) -> (Option<u64>, u64) {
        if self.profile.kind != ProviderKind::GitHub {
            return (None, 0);
        }
        if let Some(cached) = self.org_caps_cache.get(org) {
            return *cached;
        }
        let included = gh_org_plan(&self.transport, org);
        let extra = gh_org_actions_extra_budget(&self.transport, org);
        self.org_caps_cache.insert(org.to_string(), (included, extra));
        (included, extra)
    }

    fn recompute_hot_repos(&mut self) {
        let account = self.profile.name.clone();
        self.hot_repos = self
            .state
            .runs
            .iter()
            .filter(|r| r.status.is_active())
            .map(|r| format!("{account}:{}", r.repo))
            .collect();
    }

}

// --- gh shell helpers -------------------------------------------------------

/// True iff `gh auth status` succeeds. Legacy startup gate; the multi-account
/// path calls `Transport::auth_status()` per profile instead.
pub fn gh_auth_status() -> bool {
    Profile::legacy_github().transport().auth_status()
}

/// `/user/repos` returns every repo the token can see across personal,
/// collaborator, and org-member affiliations. `gh repo list` (no owner)
/// only returns the authenticated user's own repos, which silently hides
/// org-owned repos like `PhishSpot/phishspot-platform`. (Forgejo accepts
/// the same path; unknown query params are ignored there.)
const REPO_LIST_PATH: &str =
    "/user/repos?per_page=100&affiliation=owner,collaborator,organization_member&sort=pushed&direction=desc";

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
        .filter(|r| !r.archived && !r.name_with_owner.is_empty())
        .map(|r| DiscoveredRepo {
            name: r.name_with_owner,
            default_branch: r.default_branch.unwrap_or_default(),
            pushed_at: r
                .pushed_at
                .as_deref()
                .or(r.updated_at.as_deref())
                .map(iso_to_epoch)
                .unwrap_or(0),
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
                account: String::new(),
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
                account: String::new(),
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

/// Map Forgejo/Gitea's single `status` string to our `(RunStatus, conclusion)`
/// pair. Gitea folds the conclusion into the status (`success`, `failure`,
/// …) instead of using GitHub's separate `status` + `conclusion` fields.
/// Unknown values fall back to `Queued` — same safe-default philosophy as
/// `RunStatus::parse`.
fn gitea_status(raw: &str) -> (RunStatus, Option<Conclusion>) {
    match raw {
        "waiting" | "blocked" | "pending" | "queued" => (RunStatus::Queued, None),
        "running" => (RunStatus::InProgress, None),
        "success" => (RunStatus::Completed, Some(Conclusion::Success)),
        "failure" => (RunStatus::Completed, Some(Conclusion::Failure)),
        "cancelled" => (RunStatus::Completed, Some(Conclusion::Cancelled)),
        "skipped" => (RunStatus::Completed, Some(Conclusion::Skipped)),
        _ => (RunStatus::Queued, None),
    }
}

/// Map the Forgejo/Gitea `/actions/runs` payload into our `WorkflowRun`
/// model. `WorkflowRun` has no started-at field, so `started`/`stopped`
/// are ignored — `created`/`updated` bound the run closely enough for the
/// duration display.
fn parse_runs_forgejo(repo: &str, raw: Vec<RawRunForgejo>) -> Vec<WorkflowRun> {
    raw.into_iter()
        .map(|r| {
            let (status, conclusion) = gitea_status(&r.status);
            WorkflowRun {
                run_id: r.id,
                run_number: r.index_in_repo,
                account: String::new(),
                repo: repo.to_string(),
                workflow_name: r.workflow_id,
                branch: r.prettyref,
                event: r.event,
                status,
                conclusion,
                actor: String::new(),
                commit_sha: r.commit_sha,
                commit_message: r.title,
                created_at: iso_to_epoch(&r.created),
                updated_at: iso_to_epoch(&r.updated),
                html_url: r.html_url,
                jobs: Vec::new(),
            }
        })
        .collect()
}

/// Map Forgejo/Gitea job objects into `JobInfo`. The API exposes no
/// timestamps, conclusion, or steps — only the Gitea-vocabulary status —
/// so everything else stays defaulted and `steps` is left empty.
fn parse_jobs_forgejo(raw: Vec<RawJobForgejo>) -> Vec<JobInfo> {
    raw.into_iter()
        .map(|j| {
            let (status, conclusion) = gitea_status(&j.status);
            JobInfo {
                id: j.id,
                name: j.name,
                status: Some(status),
                conclusion,
                ..Default::default()
            }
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
fn gh_check_run_annotations(
    transport: &Transport,
    repo: &str,
    check_run_id: u64,
) -> Vec<crate::model::workflow::Annotation> {
    let path = format!("/repos/{}/check-runs/{}/annotations", repo, check_run_id);
    let Some(value) = transport.api(&path) else {
        return Vec::new();
    };
    let raw: Vec<RawAnnotation> = serde_json::from_value(value).unwrap_or_default();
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

fn gh_rate_limit(transport: &Transport) -> Option<ApiQuota> {
    let value = transport.api("/rate_limit")?;
    let raw: RawRateLimit = serde_json::from_value(value).ok()?;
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

fn gh_list_orgs(transport: &Transport) -> Option<Vec<String>> {
    let value = transport.api("/user/orgs")?;
    let raw: Vec<RawOrg> = serde_json::from_value(value).ok()?;
    Some(raw.into_iter().map(|o| o.login).collect())
}

/// Total Actions minutes the org consumed during `(year, month)`. The
/// caller picks the period; we always scope explicitly so the panel can
/// label what the user is looking at. `None` when the org has no
/// billing visibility for this token.
fn gh_org_actions_minutes(
    transport: &Transport,
    org: &str,
    year: i32,
    month: u32,
) -> Option<u64> {
    let path = format!(
        "/organizations/{}/settings/billing/usage?year={}&month={}",
        org, year, month
    );
    let value = transport.api(&path)?;
    let raw: RawOrgBilling = serde_json::from_value(value).ok()?;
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
fn gh_org_plan(transport: &Transport, org: &str) -> Option<u64> {
    let path = format!("/orgs/{}", org);
    let v = transport.api(&path)?;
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
fn gh_org_actions_extra_budget(transport: &Transport, org: &str) -> u64 {
    let path = format!("/organizations/{}/settings/billing/budgets", org);
    let Some(v) = transport.api(&path) else {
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
/// the currently-selected run as `(account, repo, run_id)` so the worker
/// can route the jobs/steps refresh to the collector that owns the run.
#[derive(Debug, Clone)]
pub struct TickRequest {
    pub selected: Option<(String, String, u64)>,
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
    pub fn request_tick(&self, selected: Option<(String, String, u64)>) -> bool {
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

/// Merge one collector's snapshot into the multi-account state. Runs are
/// concatenated and re-sorted newest-first across all accounts (each
/// collector sorts its own runs, but the merged list must interleave by
/// recency, not group by account); quotas are concatenated in collector
/// order; `auth_failed` is deduped; the timestamps take the max so
/// "no data yet"/paused banners survive.
fn merge_state(into: &mut GhState, from: &GhState) {
    into.runs.extend(from.runs.iter().cloned());
    // Stable sort: runs with equal timestamps keep collector order.
    into.runs.sort_by(|a, b| b.created_at.cmp(&a.created_at));
    into.quotas.extend(from.quotas.iter().cloned());
    for account in &from.auth_failed {
        if !into.auth_failed.contains(account) {
            into.auth_failed.push(account.clone());
        }
    }
    into.last_refresh_at = into.last_refresh_at.max(from.last_refresh_at);
    into.paused_until = into.paused_until.max(from.paused_until);
}

/// Spawn the worker thread with one collector per account profile and
/// return the handle. The worker owns the collectors for its lifetime;
/// on each `TickRequest` it runs every collector's `collect()` in
/// sequence and ships the merged snapshot back over the result channel.
///
/// The thread exits cleanly when the main thread drops the handle (the
/// request channel returns `Err` from `recv`).
pub fn spawn_worker_multi(
    profiles: Vec<Profile>,
    scope: RepoScope,
    cfg: CollectorConfig,
) -> GhHandle {
    let (tick_tx, tick_rx) = mpsc::channel::<TickRequest>();
    let (state_tx, state_rx) = mpsc::channel::<GhState>();

    thread::Builder::new()
        .name("ghtop-collector".into())
        .spawn(move || {
            let mut collectors: Vec<GhCollector> = profiles
                .into_iter()
                .map(|p| GhCollector::with_profile(scope.clone(), cfg.clone(), p))
                .collect();
            while let Ok(mut req) = tick_rx.recv() {
                // Coalesce the backlog: a burst of navigation ticks collapses
                // to a single collect() with the freshest selection, so
                // scrolling can't fan out into a flood of API calls.
                while let Ok(newer) = tick_rx.try_recv() {
                    req = newer;
                }
                let mut merged = GhState::default();
                for collector in &mut collectors {
                    // Route the selected-jobs refresh only to the collector
                    // whose account owns the selected run.
                    let selected = req.selected.as_ref().and_then(
                        |(account, repo, run_id)| {
                            if *account == collector.profile.name {
                                Some((repo.clone(), *run_id))
                            } else {
                                None
                            }
                        },
                    );
                    collector.collect(TickScope::Fast, selected);
                    merge_state(&mut merged, collector.state());
                }
                if state_tx.send(merged).is_err() {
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

/// Legacy single-account entry point: one collector bound to `gh`'s
/// active account on github.com.
pub fn spawn_worker(scope: RepoScope, cfg: CollectorConfig) -> GhHandle {
    spawn_worker_multi(vec![Profile::legacy_github()], scope, cfg)
}

/// Synchronous multi-account collection for `--once`: one collector per
/// profile, two ticks each (the second picks up the first run's job detail
/// and warms the cache), merged into a single snapshot. No worker thread —
/// the caller prints and exits.
pub fn collect_once_multi(
    profiles: Vec<Profile>,
    scope: RepoScope,
    cfg: CollectorConfig,
) -> GhState {
    let mut merged = GhState::default();
    for profile in profiles {
        let mut collector = GhCollector::with_profile(scope.clone(), cfg.clone(), profile);
        collector.collect(TickScope::Fast, None);
        let selected = collector
            .state()
            .runs
            .first()
            .map(|r| (r.repo.clone(), r.run_id));
        collector.collect(TickScope::Fast, selected);
        merge_state(&mut merged, collector.state());
    }
    merged
}

// --- jobs cache (persistent) ------------------------------------------------

/// On-disk shape: a flat list so the (account, repo, run_id) triple
/// round-trips cleanly through JSON (HashMap with tuple keys can't
/// serialize as a map). In memory the key is `("{account}:{repo}", run_id)`.
#[derive(Debug, Serialize, Deserialize, Default)]
struct JobsCacheFile {
    entries: Vec<JobsCacheEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct JobsCacheEntry {
    account: String,
    repo: String,
    run_id: u64,
    jobs: Vec<JobInfo>,
}

fn jobs_cache_path() -> Option<PathBuf> {
    // v3: cache keys gained the account namespace for multi-account.
    // Legacy `jobs_v2.json` is left on disk untouched and simply
    // cold-starts (a one-time re-fetch on upgrade).
    dirs::cache_dir().map(|d| d.join("ghtop").join("jobs_v3.json"))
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
        .map(|e| ((format!("{}:{}", e.account, e.repo), e.run_id), e.jobs))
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
        .map(|((ns_repo, run_id), jobs)| {
            // Split "{account}:{owner}/{repo}" back into its parts.
            let (account, repo) = ns_repo
                .split_once(':')
                .map(|(a, r)| (a.to_string(), r.to_string()))
                .unwrap_or_else(|| (String::new(), ns_repo.clone()));
            JobsCacheEntry {
                account,
                repo,
                run_id: *run_id,
                jobs: jobs.clone(),
            }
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
            account: "github".into(),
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
            ("github:owner/repo".into(), 42),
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
            .map(|((ns_repo, run_id), jobs)| {
                let (account, repo) = ns_repo
                    .split_once(':')
                    .map(|(a, r)| (a.to_string(), r.to_string()))
                    .unwrap_or_else(|| (String::new(), ns_repo.clone()));
                JobsCacheEntry {
                    account,
                    repo,
                    run_id: *run_id,
                    jobs: jobs.clone(),
                }
            })
            .collect();
        let bytes = serde_json::to_vec(&JobsCacheFile { entries }).unwrap();
        let file: JobsCacheFile = serde_json::from_slice(&bytes).unwrap();
        let restored: HashMap<(String, u64), Vec<JobInfo>> = file
            .entries
            .into_iter()
            .map(|e| ((format!("{}:{}", e.account, e.repo), e.run_id), e.jobs))
            .collect();

        let key = ("github:owner/repo".to_string(), 42u64);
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
            ("github:o/r".into(), 1),
            vec![JobInfo {
                name: "cached-job".into(),
                ..Default::default()
            }],
        );
        c.state.runs = vec![WorkflowRun {
            run_id: 1,
            run_number: 1,
            account: "github".into(),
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
        assert!(c.hot_repos.contains("github:o/r"));
    }

    #[test]
    fn rebuild_runs_stamps_account_and_seeds_quota() {
        let raw: Vec<RawRun> = serde_json::from_str(RUN_LIST_FIXTURE).unwrap();
        let mut c = GhCollector::new(RepoScope::Single("o/r".into()), CollectorConfig::default());
        c.runs_by_repo
            .insert("github:o/r".into(), parse_runs("o/r", raw));
        c.rebuild_runs();
        assert_eq!(c.state.runs.len(), 2);
        assert!(c.state.runs.iter().all(|r| r.account == "github"));
        // A lone collector's snapshot carries exactly its own quota entry.
        assert_eq!(c.state.quotas.len(), 1);
        assert_eq!(c.state.quotas[0].account, "github");
        assert_eq!(c.state.quotas[0].kind, ProviderKind::GitHub);
    }

    #[test]
    fn merge_state_combines_accounts() {
        let forgejo = Profile {
            name: "codeberg".into(),
            kind: ProviderKind::Forgejo,
            host_or_url: "https://codeberg.org".into(),
            gh_user: None,
            token: Some("pat".into()),
        };
        let mut gh = GhCollector::new(RepoScope::Single("o/r".into()), CollectorConfig::default());
        let mut fj = GhCollector::with_profile(
            RepoScope::Single("o/r".into()),
            CollectorConfig::default(),
            forgejo,
        );

        let mk_run = |account: &str, run_id: u64, created_at: u64| WorkflowRun {
            run_id,
            run_number: run_id,
            account: account.into(),
            repo: "o/r".into(),
            workflow_name: "CI".into(),
            branch: "main".into(),
            event: "push".into(),
            status: RunStatus::Completed,
            conclusion: Some(Conclusion::Success),
            actor: String::new(),
            commit_sha: String::new(),
            commit_message: String::new(),
            created_at,
            updated_at: created_at,
            html_url: String::new(),
            jobs: Vec::new(),
        };

        gh.state_mut().runs = vec![mk_run("github", 1, 100), mk_run("github", 3, 300)];
        gh.state_mut().auth_failed.push("github".into());
        gh.state_mut().last_refresh_at = 100;
        fj.state_mut().runs = vec![mk_run("codeberg", 2, 200)];
        fj.state_mut().last_refresh_at = 200;
        fj.state_mut().paused_until = 500;

        let mut merged = GhState::default();
        merge_state(&mut merged, gh.state());
        merge_state(&mut merged, fj.state());

        // Runs interleave newest-first across accounts, not grouped by account.
        assert_eq!(merged.runs.len(), 3);
        assert_eq!(merged.runs[0].account, "github");
        assert_eq!(merged.runs[0].run_id, 3);
        assert_eq!(merged.runs[1].account, "codeberg");
        assert_eq!(merged.runs[2].run_id, 1);
        // One quota entry per account, kind preserved.
        assert_eq!(merged.quotas.len(), 2);
        assert_eq!(merged.quotas[0].account, "github");
        assert_eq!(merged.quotas[1].account, "codeberg");
        assert_eq!(merged.quotas[1].kind, ProviderKind::Forgejo);
        // Auth failures name the account; timestamps take the max.
        assert_eq!(merged.auth_failed, vec!["github".to_string()]);
        assert_eq!(merged.last_refresh_at, 200);
        assert_eq!(merged.paused_until, 500);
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
            let quota = &state.quotas[0].quota;
            (
                repos,
                state.runs.len(),
                quota.core_used,
                quota.core_limit,
                quota.orgs.len(),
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

    /// Real Forgejo/Gitea `GET /api/v1/repos/{o}/{r}/actions/runs` payload,
    /// captured live from a Forgejo instance. The envelope mirrors GitHub
    /// (`workflow_runs` + `total_count`) but run objects are Gitea-shaped:
    /// `workflow_id`/`prettyref`/`index_in_repo`/`commit_sha` and a combined
    /// Gitea-vocabulary `status` instead of `status` + `conclusion`.
    const RUNS_FORGEJO_FIXTURE: &str = r#"{
        "total_count": 4,
        "workflow_runs": [
            {"id": 575, "title": "test: checkout v4 vs v6", "workflow_id": "ports.yml",
             "index_in_repo": 2, "trigger_user": {"login": "lukasz"},
             "prettyref": "main", "is_ref_deleted": false,
             "commit_sha": "9e8ab2c14dc0a5a0827018e49774b7ae4d64879b",
             "event": "push", "trigger_event": "push", "status": "success",
             "started": "2026-07-30T22:38:24Z", "stopped": "2026-07-30T22:38:26Z",
             "created": "2026-07-30T22:38:23Z", "updated": "2026-07-30T22:38:26Z",
             "duration": 2000000000,
             "html_url": "https://git.tylko.vip/sandbox/ci-bench/actions/runs/2",
             "need_approval": false},
            {"id": 576, "title": "fix: broken build", "workflow_id": "ci.yml",
             "index_in_repo": 3, "prettyref": "feat/x",
             "commit_sha": "abc123", "event": "pull_request", "status": "failure",
             "created": "2026-07-30T23:00:00Z", "updated": "2026-07-30T23:05:00Z",
             "html_url": "https://git.tylko.vip/sandbox/ci-bench/actions/runs/3"},
            {"id": 577, "title": "wip", "workflow_id": "ci.yml",
             "index_in_repo": 4, "prettyref": "feat/x",
             "commit_sha": "def456", "event": "push", "status": "running",
             "created": "2026-07-30T23:10:00Z", "updated": "2026-07-30T23:10:30Z",
             "html_url": "https://git.tylko.vip/sandbox/ci-bench/actions/runs/4"},
            {"id": 578, "title": "queued run", "workflow_id": "ci.yml",
             "index_in_repo": 5, "prettyref": "main",
             "commit_sha": "012345", "event": "push", "status": "waiting",
             "created": "2026-07-30T23:12:00Z", "updated": "2026-07-30T23:12:00Z",
             "html_url": "https://git.tylko.vip/sandbox/ci-bench/actions/runs/5"}
        ]
    }"#;

    #[test]
    fn parse_runs_forgejo_maps_gitea_shape() {
        let resp: RawRunsResponseForgejo = serde_json::from_str(RUNS_FORGEJO_FIXTURE).unwrap();
        let runs = parse_runs_forgejo("sandbox/ci-bench", resp.workflow_runs);
        assert_eq!(runs.len(), 4);

        let done = &runs[0];
        assert_eq!(done.run_id, 575);
        assert_eq!(done.run_number, 2); // index_in_repo
        assert_eq!(done.repo, "sandbox/ci-bench");
        assert_eq!(done.workflow_name, "ports.yml"); // workflow_id
        assert_eq!(done.branch, "main"); // prettyref
        assert_eq!(done.event, "push");
        assert_eq!(done.commit_sha, "9e8ab2c14dc0a5a0827018e49774b7ae4d64879b");
        assert_eq!(done.commit_message, "test: checkout v4 vs v6"); // title
        assert_eq!(done.status, RunStatus::Completed);
        assert_eq!(done.conclusion, Some(Conclusion::Success));
        assert_eq!(
            done.html_url,
            "https://git.tylko.vip/sandbox/ci-bench/actions/runs/2"
        );
        // created/updated → created_at/updated_at.
        assert_eq!(done.created_at, iso_to_epoch("2026-07-30T22:38:23Z"));
        assert_eq!(done.updated_at, iso_to_epoch("2026-07-30T22:38:26Z"));
        assert!(done.created_at > 0);

        assert_eq!(runs[1].status, RunStatus::Completed);
        assert_eq!(runs[1].conclusion, Some(Conclusion::Failure));

        assert_eq!(runs[2].status, RunStatus::InProgress);
        assert!(runs[2].conclusion.is_none());

        assert_eq!(runs[3].status, RunStatus::Queued);
        assert!(runs[3].conclusion.is_none());
    }

    #[test]
    fn gitea_status_covers_the_vocabulary() {
        for s in ["waiting", "blocked", "pending", "queued"] {
            assert_eq!(gitea_status(s), (RunStatus::Queued, None));
        }
        assert_eq!(gitea_status("running"), (RunStatus::InProgress, None));
        assert_eq!(
            gitea_status("success"),
            (RunStatus::Completed, Some(Conclusion::Success))
        );
        assert_eq!(
            gitea_status("failure"),
            (RunStatus::Completed, Some(Conclusion::Failure))
        );
        assert_eq!(
            gitea_status("cancelled"),
            (RunStatus::Completed, Some(Conclusion::Cancelled))
        );
        assert_eq!(
            gitea_status("skipped"),
            (RunStatus::Completed, Some(Conclusion::Skipped))
        );
        // Unknown values degrade to Queued, never a false conclusion.
        assert_eq!(gitea_status("unknown-thing"), (RunStatus::Queued, None));
        assert_eq!(gitea_status(""), (RunStatus::Queued, None));
    }

    /// Real Forgejo/Gitea `GET /api/v1/repos/{o}/{r}/actions/runs/{id}/jobs`
    /// payload: a bare JSON array with no envelope, no timestamps, no
    /// conclusion, no steps.
    const JOBS_FORGEJO_FIXTURE: &str = r#"[
        {"id": 6211, "run_id": 575, "attempt": 1, "name": "v4", "needs": null,
         "runs_on": ["docker"], "task_id": 1363, "status": "success"},
        {"id": 6212, "run_id": 575, "attempt": 1, "name": "v6", "needs": null,
         "runs_on": ["docker"], "task_id": 1364, "status": "running"}
    ]"#;

    #[test]
    fn parse_jobs_forgejo_maps_bare_array() {
        let raw: Vec<RawJobForgejo> = serde_json::from_str(JOBS_FORGEJO_FIXTURE).unwrap();
        let jobs = parse_jobs_forgejo(raw);
        assert_eq!(jobs.len(), 2);

        assert_eq!(jobs[0].id, 6211);
        assert_eq!(jobs[0].name, "v4");
        assert_eq!(jobs[0].status, Some(RunStatus::Completed));
        assert_eq!(jobs[0].conclusion, Some(Conclusion::Success));
        assert!(jobs[0].steps.is_empty());
        assert_eq!(jobs[0].started_at, 0);
        assert!(jobs[0].completed_at.is_none());

        assert_eq!(jobs[1].status, Some(RunStatus::InProgress));
        assert!(jobs[1].conclusion.is_none());
    }

    #[test]
    fn parse_repos_falls_back_to_updated_at_without_pushed_at() {
        // Forgejo `/user/repos` items have no `pushed_at` at all; without
        // the `updated_at` fallback the stale-push filter would drop every
        // Forgejo repo (pushed_at would be 0).
        let raw: Vec<RawRepo> = serde_json::from_str(
            r#"[{"full_name": "sandbox/ci-bench", "archived": false,
                 "default_branch": "main",
                 "created_at": "2026-07-01T10:00:00Z",
                 "updated_at": "2026-07-30T22:38:26Z"}]"#,
        )
        .unwrap();
        let repos = parse_repos(raw);
        assert_eq!(repos.len(), 1);
        assert_eq!(repos[0].name, "sandbox/ci-bench");
        assert_eq!(
            repos[0].pushed_at,
            iso_to_epoch("2026-07-30T22:38:26Z"),
            "updated_at must stand in for the missing pushed_at"
        );
        assert!(repos[0].pushed_at > 0, "repo must survive the stale filter");
    }

    #[test]
    fn pressure_thresholds() {
        let mut c = GhCollector::new(RepoScope::Auto, CollectorConfig::default());
        c.quota_mut().core_limit = 5000;
        // Unknown (limit 0) never throttles.
        c.quota_mut().core_limit = 0;
        assert_eq!(c.pressure(), Pressure::Normal);

        c.quota_mut().core_limit = 5000;
        c.quota_mut().core_used = 0; // 100% remaining
        assert_eq!(c.pressure(), Pressure::Normal);
        c.quota_mut().core_used = 4_100; // 18% remaining → Conserve (<20%)
        assert_eq!(c.pressure(), Pressure::Conserve);
        c.quota_mut().core_used = 4_800; // 4% remaining → Critical (<5%)
        assert_eq!(c.pressure(), Pressure::Critical);
        c.quota_mut().core_used = 5_000; // 0 remaining → Exhausted
        assert_eq!(c.pressure(), Pressure::Exhausted);
    }

    #[test]
    fn backoff_pauses_on_exhaustion_and_resumes_after_reset() {
        let mut c = GhCollector::new(RepoScope::Auto, CollectorConfig::default());
        let now = 1_000_000u64;
        // Exhausted with a reset 100s out → paused until at least the reset.
        c.quota_mut().core_limit = 5000;
        c.quota_mut().core_used = 5000;
        c.quota_mut().core_resets_at = now + 100;
        c.update_backoff(now);
        assert!(c.state.paused_until >= now + 100, "should pause until reset");

        // Quota recovers and the pause window elapses → clear + re-arm.
        c.quota_mut().core_used = 10;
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
        c.runs_by_repo.insert("github:a/keep".into(), Vec::new());
        c.runs_by_repo.insert("github:a/gone".into(), Vec::new());
        c.last_job_fetch.insert(("github:a/keep".into(), 1), 0);
        c.last_job_fetch.insert(("github:a/gone".into(), 2), 0);
        c.etags.insert(
            format!("github {}", run_list_path("a/keep", 5)),
            "etag-keep".into(),
        );
        c.etags.insert(
            format!("github {}", run_list_path("a/gone", 5)),
            "etag-gone".into(),
        );
        c.etags
            .insert(format!("github {}", REPO_LIST_PATH), "etag-repos".into());

        c.evict_stale_caches();

        assert!(c.runs_by_repo.contains_key("github:a/keep"));
        assert!(!c.runs_by_repo.contains_key("github:a/gone"));
        assert!(c
            .last_job_fetch
            .contains_key(&("github:a/keep".to_string(), 1)));
        assert!(!c
            .last_job_fetch
            .contains_key(&("github:a/gone".to_string(), 2)));
        assert!(c
            .etags
            .contains_key(&format!("github {}", run_list_path("a/keep", 5))));
        assert!(!c
            .etags
            .contains_key(&format!("github {}", run_list_path("a/gone", 5))));
        // The non-repo discovery ETag must survive eviction.
        assert!(c.etags.contains_key(&format!("github {}", REPO_LIST_PATH)));
    }
}
