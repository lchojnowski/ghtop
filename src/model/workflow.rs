//! Data model for GitHub Actions workflow monitoring.
//!
//! Mirrors the shape of `gh run list --json` and `gh run view --json jobs`
//! output, plus our derived state. All collectors should produce values of
//! these types so the UI layer never sees raw `gh` JSON.

// Wired up incrementally during the abtop → ghtop pivot; remove once the
// UI consumes every public item.
#![allow(dead_code)]

use std::fmt;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

/// Provider family an account belongs to. Lives in the model (not the
/// collector) so `AccountQuota` can carry it without a model → collector
/// dependency; `collector::profile` re-exports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub enum ProviderKind {
    #[default]
    GitHub,
    Forgejo,
}

/// Top-level status of a workflow run, mirroring GitHub's `status` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Queued,
    InProgress,
    Completed,
}

impl RunStatus {
    pub fn is_active(&self) -> bool {
        matches!(self, RunStatus::Queued | RunStatus::InProgress)
    }

    /// Parse the string returned by `gh run list --json status`.
    /// Unknown values fall back to `Queued` so the row still renders.
    pub fn parse(raw: &str) -> Self {
        match raw {
            "completed" => RunStatus::Completed,
            "in_progress" => RunStatus::InProgress,
            // GitHub also emits intermediate states (queued, requested,
            // waiting, pending, action_required) — treat them all as
            // "queued" for display.
            _ => RunStatus::Queued,
        }
    }
}

impl fmt::Display for RunStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RunStatus::Queued => write!(f, "queued"),
            RunStatus::InProgress => write!(f, "in_progress"),
            RunStatus::Completed => write!(f, "completed"),
        }
    }
}

/// Terminal outcome of a completed run, mirroring GitHub's `conclusion` field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Conclusion {
    Success,
    Failure,
    Cancelled,
    Skipped,
    TimedOut,
    ActionRequired,
    Neutral,
    StartupFailure,
}

impl Conclusion {
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "success" => Some(Conclusion::Success),
            "failure" => Some(Conclusion::Failure),
            "cancelled" => Some(Conclusion::Cancelled),
            "skipped" => Some(Conclusion::Skipped),
            "timed_out" => Some(Conclusion::TimedOut),
            "action_required" => Some(Conclusion::ActionRequired),
            "neutral" => Some(Conclusion::Neutral),
            "startup_failure" => Some(Conclusion::StartupFailure),
            _ => None,
        }
    }

    pub fn is_failure(&self) -> bool {
        matches!(
            self,
            Conclusion::Failure | Conclusion::TimedOut | Conclusion::StartupFailure
        )
    }
}

impl fmt::Display for Conclusion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let s = match self {
            Conclusion::Success => "success",
            Conclusion::Failure => "failure",
            Conclusion::Cancelled => "cancelled",
            Conclusion::Skipped => "skipped",
            Conclusion::TimedOut => "timed_out",
            Conclusion::ActionRequired => "action_required",
            Conclusion::Neutral => "neutral",
            Conclusion::StartupFailure => "startup_failure",
        };
        f.write_str(s)
    }
}

/// One job within a workflow run. Populated on-demand for the selected
/// row and any in-progress run; empty otherwise.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct JobInfo {
    /// GitHub job id (same as the underlying check-run id, used for the
    /// `/repos/{repo}/check-runs/{id}/annotations` endpoint). 0 when
    /// unknown.
    #[serde(default)]
    pub id: u64,
    pub name: String,
    pub status: Option<RunStatus>,
    pub conclusion: Option<Conclusion>,
    /// Epoch seconds. 0 when unknown.
    pub started_at: u64,
    /// `None` while still running.
    pub completed_at: Option<u64>,
    /// Steps inside this job, in execution order. Populated when the run is
    /// in-progress or selected; empty otherwise.
    pub steps: Vec<StepInfo>,
    /// Check-run annotations (linter findings, `::error::` workflow
    /// commands, etc.) — fetched on demand only for failed jobs in the
    /// currently-selected run. Empty when not yet fetched or none exist.
    #[serde(default)]
    pub annotations: Vec<Annotation>,
    /// `true` once we've made at least one attempt to fetch annotations
    /// for this job. Lets the UI distinguish "no annotations exist" from
    /// "we haven't checked yet" so it can show a loading placeholder.
    #[serde(default)]
    pub annotations_fetched: bool,
}

impl JobInfo {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            ..Self::default()
        }
    }

    /// First not-yet-completed step name, or `None` once everything finished.
    pub fn current_step(&self) -> Option<&str> {
        self.steps
            .iter()
            .find(|s| s.status != Some(RunStatus::Completed))
            .map(|s| s.name.as_str())
    }

    pub fn steps_done(&self) -> u32 {
        self.steps
            .iter()
            .filter(|s| s.status == Some(RunStatus::Completed))
            .count() as u32
    }

    pub fn steps_total(&self) -> u32 {
        self.steps.len() as u32
    }
}

/// One step within a job. Mirrors `gh run view --json jobs[].steps[]`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StepInfo {
    pub number: u32,
    pub name: String,
    pub status: Option<RunStatus>,
    pub conclusion: Option<Conclusion>,
}

/// A single check-run annotation — the inline error/warning that GitHub
/// renders against a file/line in the run UI. Sourced from
/// `GET /repos/{repo}/check-runs/{id}/annotations`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Annotation {
    /// `"failure"` | `"warning"` | `"notice"`.
    pub level: String,
    /// Repo-relative file path.
    pub path: String,
    /// 1-based line number; 0 when unknown.
    pub start_line: u32,
    /// Short title; often empty for linter output (the message itself
    /// already carries the rule name).
    pub title: String,
    /// Free-text annotation body.
    pub message: String,
}

/// A single GitHub Actions workflow run.
///
/// Constructed from `gh run list --json …` output. The shape is denormalised
/// (repo + workflow name embedded) so the UI layer can render a single row
/// without cross-referencing.
#[derive(Debug, Clone)]
pub struct WorkflowRun {
    pub run_id: u64,
    pub run_number: u64,
    /// Account profile name this run was collected from ("" when unknown).
    pub account: String,
    /// `"owner/name"` — used as primary repo key everywhere.
    pub repo: String,
    pub workflow_name: String,
    pub branch: String,
    /// `push` | `pull_request` | `schedule` | `workflow_dispatch` | …
    pub event: String,
    pub status: RunStatus,
    pub conclusion: Option<Conclusion>,
    pub actor: String,
    pub commit_sha: String,
    /// First line of the commit message; truncated to ~80 chars before
    /// rendering. Stored full-length here so the detail pane can show more.
    pub commit_message: String,
    /// Epoch seconds.
    pub created_at: u64,
    /// Epoch seconds. For in-progress runs, this is the latest known update;
    /// for completed runs, the finish time.
    pub updated_at: u64,
    pub html_url: String,
    /// Empty until the selected/in-progress detail fetch populates it.
    pub jobs: Vec<JobInfo>,
}

impl WorkflowRun {
    /// Wall-clock duration of the run.
    ///
    /// For in-progress runs we lean on `SystemTime::now()` so the cell ticks
    /// up between data refreshes. Completed runs return `updated_at - created_at`.
    pub fn duration(&self) -> Duration {
        let end = if self.status == RunStatus::Completed {
            self.updated_at
        } else {
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(self.updated_at)
        };
        Duration::from_secs(end.saturating_sub(self.created_at))
    }
}

/// GitHub REST API rate limit + per-org Actions billing.
///
/// `orgs` is sourced from `/user/orgs` × `/organizations/{org}/settings/billing/usage`.
/// Orgs the user lacks billing access to are silently skipped (so the
/// list can be shorter than the user's total org membership).
#[derive(Debug, Clone, Default)]
pub struct ApiQuota {
    pub core_used: u64,
    pub core_limit: u64,
    /// Epoch seconds. 0 when unknown.
    pub core_resets_at: u64,
    /// One entry per org that returned a successful billing response,
    /// sorted by `minutes_used` descending.
    pub orgs: Vec<OrgBilling>,
    /// Human-readable period covered by `orgs` — e.g. "May 2026". Set
    /// by the collector at fetch time so the UI labels the row block
    /// consistently even if the local clock ticks past midnight
    /// between fetches.
    pub orgs_period: String,
    /// Epoch seconds of last successful refresh; 0 when never fetched.
    pub updated_at: u64,
}

impl ApiQuota {
    /// Core REST API usage as 0–100. Returns 0 when the limit is unknown.
    pub fn core_used_percent(&self) -> f64 {
        if self.core_limit == 0 {
            0.0
        } else {
            (self.core_used as f64 / self.core_limit as f64) * 100.0
        }
    }
}

/// One account's quota snapshot inside the merged `GhState`. `kind` lets
/// the UI degrade gracefully for providers without a rate-limit endpoint
/// (Forgejo renders `—`).
#[derive(Debug, Clone, Default)]
pub struct AccountQuota {
    /// Account profile name (matches `WorkflowRun.account`).
    pub account: String,
    pub kind: ProviderKind,
    pub quota: ApiQuota,
}

/// Per-organization Actions billing usage.
///
/// `minutes_used` is the sum of all `usageItems` rows where
/// `product == "actions"` and `unitType == "Minutes"` for the queried
/// month. `included_minutes` comes from the plan tier (Free 2000, Team
/// 3000, Enterprise 50000, etc.) when `GET /orgs/{org}.plan.name` is
/// available. `extra_minutes` is the Linux-equivalent of any actions
/// budget the org owner has authorised above the included tier.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct OrgBilling {
    pub org: String,
    pub minutes_used: u64,
    /// `None` when the plan tier is unknown / inaccessible.
    pub included_minutes: Option<u64>,
    /// 0 when no extra spend is authorised (or the cap is "no overage").
    pub extra_minutes: u64,
}

impl OrgBilling {
    /// Total minutes available this month, derived from the plan cap
    /// plus authorised overage. `None` when neither piece is known.
    pub fn available_minutes(&self) -> Option<u64> {
        match (self.included_minutes, self.extra_minutes) {
            (Some(included), extra) => Some(included.saturating_add(extra)),
            (None, 0) => None,
            (None, extra) => Some(extra),
        }
    }
}
