//! Synthetic data for `--demo` mode and rendering tests.
//!
//! Seeds `app.gh` with a representative mix of in-progress / passing /
//! failing / timed-out workflow runs and matching per-repo summaries.
//! Used both by the `--demo` CLI flag and the `ui::tests` rendering
//! assertions so neither needs a live `gh` invocation.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::app::App;
use crate::model::workflow::{
    AccountQuota, Annotation, ApiQuota, Conclusion, JobInfo, OrgBilling, ProviderKind, RunStatus,
    StepInfo, WorkflowRun,
};

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn step(number: u32, name: &str, status: RunStatus, conclusion: Option<Conclusion>) -> StepInfo {
    StepInfo {
        number,
        name: name.into(),
        status: Some(status),
        conclusion,
    }
}

pub fn populate_demo(app: &mut App) {
    let secs = now_secs();
    let mk = |repo: &str,
              wf: &str,
              branch: &str,
              n: u64,
              age_s: u64,
              dur_s: u64,
              status: RunStatus,
              conclusion: Option<Conclusion>,
              msg: &str|
     -> WorkflowRun {
        WorkflowRun {
            run_id: 1_000_000 + n,
            run_number: n,
            account: "github".into(),
            repo: repo.to_string(),
            workflow_name: wf.to_string(),
            branch: branch.to_string(),
            event: if branch == "main" {
                "push".into()
            } else {
                "pull_request".into()
            },
            status,
            conclusion,
            actor: "demo".into(),
            commit_sha: format!("{:07x}", 0xabc123 + n),
            commit_message: msg.to_string(),
            created_at: secs.saturating_sub(age_s),
            updated_at: secs.saturating_sub(age_s.saturating_sub(dur_s)),
            html_url: format!("https://github.com/{}/actions/runs/{}", repo, 1_000_000 + n),
            jobs: Vec::new(),
        }
    };

    let mut webshop_run = mk(
        "demo/webshop",
        "CI",
        "main",
        412,
        30,
        30,
        RunStatus::InProgress,
        None,
        "feat(checkout): retry stripe webhooks on 5xx",
    );
    webshop_run.jobs = vec![
        JobInfo {
            id: 0,
            name: "build".into(),
            status: Some(RunStatus::InProgress),
            conclusion: None,
            started_at: secs.saturating_sub(30),
            completed_at: None,
            steps: vec![
                step(1, "Set up job", RunStatus::Completed, Some(Conclusion::Success)),
                step(2, "Checkout", RunStatus::Completed, Some(Conclusion::Success)),
                step(3, "Setup Rust", RunStatus::Completed, Some(Conclusion::Success)),
                step(4, "Compile crate", RunStatus::InProgress, None),
                step(5, "Run tests", RunStatus::Queued, None),
            ],
            annotations: Vec::new(),
            annotations_fetched: false,
        },
        JobInfo {
            id: 0,
            name: "lint".into(),
            status: Some(RunStatus::Queued),
            conclusion: None,
            started_at: 0,
            completed_at: None,
            steps: vec![
                step(1, "Set up job", RunStatus::Queued, None),
                step(2, "cargo clippy", RunStatus::Queued, None),
            ],
            annotations: Vec::new(),
            annotations_fetched: false,
        },
    ];

    let mut ml_run = mk(
        "demo/ml-pipeline",
        "CI",
        "feat/batch-inference",
        233,
        600,
        215,
        RunStatus::Completed,
        Some(Conclusion::Failure),
        "wip: tweak warm-start params",
    );
    ml_run.jobs = vec![JobInfo {
        id: 7726619001,
        name: "lint".into(),
        status: Some(RunStatus::Completed),
        conclusion: Some(Conclusion::Failure),
        started_at: secs.saturating_sub(600),
        completed_at: Some(secs.saturating_sub(385)),
        steps: vec![
            step(1, "Set up job", RunStatus::Completed, Some(Conclusion::Success)),
            step(2, "Checkout", RunStatus::Completed, Some(Conclusion::Success)),
            step(3, "Setup Python", RunStatus::Completed, Some(Conclusion::Success)),
            step(4, "pytest", RunStatus::Completed, Some(Conclusion::Failure)),
            step(5, "Upload artifacts", RunStatus::Completed, Some(Conclusion::Skipped)),
        ],
        annotations: vec![
            Annotation {
                level: "failure".into(),
                path: "app/helpers/tender_registry_helper.rb".into(),
                start_line: 674,
                title: String::new(),
                message: "Layout/HashAlignment: Align the keys of a hash literal if they span more than one line.".into(),
            },
            Annotation {
                level: "failure".into(),
                path: "app/models/tender_registry/column_schema.rb".into(),
                start_line: 276,
                title: String::new(),
                message: "Layout/EndAlignment: `end` at 276, 19 is not aligned with `h[:filter] = if` at 273, 6.".into(),
            },
        ],
        annotations_fetched: true,
    }];

    // A second (Forgejo) account so the merged multi-account view is
    // exercisable without real credentials.
    let mut dataviz_run = mk(
        "demo/data-viz",
        "Lint",
        "feat/heatmap",
        18,
        1200,
        12,
        RunStatus::Completed,
        Some(Conclusion::Success),
        "style: rustfmt sweep",
    );
    dataviz_run.account = "codeberg".into();
    dataviz_run.html_url = format!(
        "https://codeberg.org/{}/actions/runs/{}",
        dataviz_run.repo, dataviz_run.run_id
    );
    let mut infra_run = mk(
        "demo/infra",
        "Deploy",
        "main",
        902,
        7200,
        421,
        RunStatus::Completed,
        Some(Conclusion::TimedOut),
        "deploy: rotate prod secrets",
    );
    infra_run.account = "codeberg".into();
    infra_run.html_url = format!(
        "https://codeberg.org/{}/actions/runs/{}",
        infra_run.repo, infra_run.run_id
    );

    app.gh_state.runs = vec![
        webshop_run,
        mk(
            "demo/api-server",
            "Release",
            "main",
            89,
            180,
            145,
            RunStatus::Completed,
            Some(Conclusion::Success),
            "chore: bump version to 1.4.0",
        ),
        ml_run,
        dataviz_run,
        infra_run,
    ];

    app.gh_state.quotas = vec![
        AccountQuota {
            account: "github".into(),
            kind: ProviderKind::GitHub,
            quota: ApiQuota {
                core_used: 1_640,
                core_limit: 5_000,
                core_resets_at: secs + 38 * 60,
                orgs: vec![
                    OrgBilling {
                        org: "PhishSpot".into(),
                        minutes_used: 1_889,
                        included_minutes: Some(2_000),
                        extra_minutes: 0,
                    },
                    OrgBilling {
                        org: "NovaBPM".into(),
                        minutes_used: 421,
                        included_minutes: Some(3_000),
                        extra_minutes: 0,
                    },
                    OrgBilling {
                        org: "anyrobotcom".into(),
                        minutes_used: 0,
                        included_minutes: None,
                        extra_minutes: 0,
                    },
                ],
                orgs_period: "May 2026".into(),
                updated_at: secs,
            },
        },
        // Forgejo has no rate-limit endpoint or Actions billing — zeros
        // let the UI render "—" for this account.
        AccountQuota {
            account: "codeberg".into(),
            kind: ProviderKind::Forgejo,
            quota: ApiQuota::default(),
        },
    ];

    app.gh_state.last_refresh_at = secs;
}
