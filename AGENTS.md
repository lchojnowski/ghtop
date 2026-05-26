# ghtop

GitHub Actions monitor for your terminal. Like btop++, but for workflow runs.

`ghtop` shells out to the `gh` CLI to pull recent runs across every repo the
authenticated user has access to, then renders them in a ratatui-based TUI:
in-progress runs at the top, recent failures called out separately, plus
API-quota and per-repo health rollups.

## Language policy

English is mandatory for all project-facing work and communication.

- Source code, comments, tests, fixtures, documentation, examples,
  configuration text, scripts, and user-facing strings: English only.
- GitHub artifacts (issues, PRs, reviews, commits, branches, releases,
  CI messages): English only. Reply in English even when an upstream
  thread is in another language.
- Non-English text is allowed only for exact external identifiers or
  required protocol values; quote the source and add an English gloss.

## Architecture

```
src/
├── main.rs                   # Entry, CLI parsing, event loop, gh auth gate
├── app.rs                    # App state, tick, key handling, narrow-tab mgmt
├── config.rs                 # ~/.config/ghtop/config.toml load + save
├── locale.rs                 # i18n strings (currently unused; kept for future)
├── theme.rs                  # 12 built-in themes
├── demo.rs                   # Synthetic state for --demo + render tests
├── collector/
│   ├── mod.rs                # Re-export of the single GhCollector
│   └── gh.rs                 # gh CLI invocations + JSON parsing + tick logic
├── model/
│   ├── mod.rs
│   └── workflow.rs           # WorkflowRun, RunStatus, Conclusion, JobInfo,
│                             # StepInfo, ApiQuota, OrgBilling
└── ui/
    ├── mod.rs                # Stacked layout, helpers, draw entry
    ├── header.rs             # Top status line (counts + clock)
    ├── footer.rs             # Bottom key hints + transient status
    ├── runs.rs               # Workflow-run table with auto-expanded jobs
    ├── quota.rs              # API rate limit + per-org Actions minutes
    ├── config.rs             # Config overlay (`c`)
    ├── help.rs               # Help overlay (`?`)
    └── view_menu.rs          # View leader overlay (`v`)
```

## Layout

```
┌─ header: ghtop v0.5.0  runs N  in-progress M  failures/24h F           HH:MM ─┐
├─ ²quota ────────────────────────────────────────────────────────────────────┤
│ API   ■■■■■■  67%  1640/5000  in 38m                                        │
│                                                                             │
│ ACTIONS minutes (per org)                                                   │
│  PhishSpot                  1889 min                                        │
│  NovaBPM                     421 min                                        │
│  anyrobotcom                   0 min                                        │
├─ ⁶runs ─────────────────────────────────────────────────────────────────────┤
│  S REPO                 WORKFLOW          BRANCH    EVENT  AGE       DUR    │
│► ● owner/repo           CI                main      push   30s ago   30s    │
│  ●                      ├─ build                                            │
│  ⏸                      └─ lint                                             │
│  ✓ owner/api-server     Release           main      push   3m ago    2m25s  │
│  ✗ owner/ml-pipeline    CI                feat/x    pr     10m ago   3m35s  │
└─ ↑↓ select  r refresh  v view  c config  ? help  q quit                    ─┘
```

Layout is a simple vertical stack:
1. **header** — 1 row, always present.
2. **quota** — small fixed-height panel; toggle off with `1`.
3. **runs** — fills the rest of the screen; toggle off with `2`.
4. **footer** — 1 row, always present.

No narrow-tab / split-mid-row complexity anymore — the panels stack the
same way at every terminal width.

## Data sources

Every byte of data comes from the `gh` CLI. No direct HTTP, no token
handling — `gh` owns auth.

### 1. Repo discovery

```bash
gh repo list --limit 100 --json nameWithOwner,pushedAt,isArchived,defaultBranchRef
```

Refreshed on the slow tick (every 5th poll ≈ 10 s). Archived repos and repos
with no push in the last 30 days are dropped from the active set.
`--repo owner/name` overrides discovery and pins to a single repo.

### 2. Workflow runs

```bash
gh run list --repo {owner}/{repo} --limit 10 \
  --json databaseId,number,headBranch,event,status,conclusion,\
         displayTitle,workflowName,createdAt,updatedAt,url,headSha
```

Slow tick: poll every active repo. Fast tick (every ~2 s): only re-poll
repos that had an in-progress run last cycle — the "hot" set. Typical
steady-state spend is 1 call/tick × ~5 hot repos ≈ 150 calls/hr, well
under the 5 000/hr REST quota.

### 3. API rate limit

```bash
gh api /rate_limit
```

Core bucket only — feeds the top row of the quota panel.

### 4. Per-org Actions billing

```bash
gh api /user/orgs
gh api /organizations/{org}/settings/billing/usage
```

For each org the authenticated user belongs to, sum `quantity` from
`usageItems` where `product == "actions"` and `unitType == "Minutes"`.
Orgs that return 4xx (not an org owner / not on the enhanced billing
platform / endpoint moved) are silently dropped. Sorted by minutes
descending so the biggest spenders surface first.

### 5. Auth check (startup)

```bash
gh auth status
```

Run once before entering the TUI. On failure ghtop exits with an
actionable message; the TUI never opens in a broken state.

## Model types

`src/model/workflow.rs` is the single source of truth:

- **`WorkflowRun`** — denormalised row (repo, workflow, branch, status,
  conclusion, commit, timestamps, url, jobs).
- **`RunStatus`** — `Queued | InProgress | Completed`.
- **`Conclusion`** — `Success | Failure | Cancelled | Skipped | TimedOut |
  ActionRequired | Neutral | StartupFailure`. `is_failure()` covers the
  "treat as broken" set.
- **`JobInfo`** — populated on-demand for selected/in-progress runs; the
  runs panel renders them as a one-level tree under the run row.
- **`StepInfo`** — per-step status; collected and cached but not currently
  rendered in the tree (one level deep, jobs only).
- **`ApiQuota`** — REST core (used / limit / reset) plus
  `orgs: Vec<OrgBilling>`.
- **`OrgBilling`** — `{ org, minutes_used }`. One row per org with a
  successful billing API response.

## Run status detection

```
queued      = gh status == "queued" / requested / waiting / pending
in_progress = gh status == "in_progress"      → ● glyph, animated duration
completed   = gh status == "completed"        → glyph from conclusion
  success         → ✓
  failure | startup_failure → ✗
  timed_out       → ⏱
  cancelled       → ⊘
  skipped         → ⤼
  action_required → !
  neutral         → ◌
```

Timestamps are ISO 8601 from `gh`; parsed via `chrono::DateTime::parse_from_rfc3339`.

## Polling cadence

```
SLOW_POLL_INTERVAL = 5 ticks  (≈ 10 s)
fast tick (every ~2 s)        → re-poll hot repos
slow tick (every 5th call)    → re-poll every active repo + quota + billing
```

The 2 s fast tick is driven by `main.rs::run_app`'s event loop, the same
shape used in the original `abtop`.

## Key bindings

| Key            | Action                                         |
|----------------|------------------------------------------------|
| `↑`/`↓` `j`/`k`| Select run                                     |
| `r`            | Force refresh (queues a background tick)       |
| `t`            | Cycle theme                                    |
| `1` / `2`      | Toggle quota / runs panel                      |
| `c`            | Open config overlay                            |
| `v`            | Open view leader overlay                       |
| `?`            | Open help overlay                              |
| `q`            | Quit                                           |

## CLI flags

```bash
ghtop                          # Launch TUI (requires `gh auth status` to succeed)
ghtop --once                   # Print one-shot run table and exit
ghtop --repo owner/name        # Scope to a single repo, skip discovery
ghtop --theme dracula          # Override theme
ghtop --demo                   # Populate fake data (skips gh auth gate)
ghtop --update                 # Run the latest release installer
ghtop --version                # Print version and exit
```

## Tech stack

- **Rust** (2021 edition, MSRV 1.88)
- **ratatui** + **crossterm** for TUI
- **serde** + **serde_json** for `gh --json` parsing
- **chrono** for timestamp parsing
- **dirs** for config path resolution
- **tempfile** for the `--update` installer download
- **`gh` CLI** at runtime (not a build dep; checked at startup)

## Commands

```bash
cargo build                    # Build
cargo run                      # Run TUI
cargo run -- --once            # Print snapshot and exit
cargo run -- --demo            # Run with synthetic data (no gh required)
cargo test                     # Tests
cargo test -- --ignored gh_live_smoke
                               # Live-fire collector smoke (needs gh auth)
cargo clippy -- -D warnings    # Lint
```

## Release process

1. Bump `Cargo.toml` + `Cargo.lock` to the target semver.
2. Verify locally:
   ```bash
   cargo test
   cargo clippy -- -D warnings
   cargo build --release
   cargo publish --dry-run
   ```
3. Merge the bump to `main` (do not tag yet).
4. From a clean `main`, create and push the annotated tag:
   ```bash
   git tag -a vX.Y.Z -m "vX.Y.Z"
   git push origin vX.Y.Z
   ```
5. Watch the tag-triggered workflows:
   ```bash
   gh run list --workflow Release --limit 5
   gh run list --workflow "Publish to crates.io" --limit 5
   ```

`release.yml` builds platform binaries + GH release + Homebrew bump;
`publish.yml` runs `cargo publish` automatically. Don't run those manually.
Don't reuse a tag after a failed publish — bump the patch.

## Commit convention

```
<type>: <description>
```
Types: `feat`, `fix`, `refactor`, `docs`, `chore`.

## Non-goals (v0.5)

- Webhook-driven push updates (would need a server / persistent process).
- Cross-organisation analytics — scope is "what this user can see".
- Direct GitHub REST/GraphQL calls — `gh` is the only egress.
- Mutating actions from the TUI (cancel / re-run / approve). Anything
  beyond read-only viewing belongs in a follow-up that adds explicit
  confirmation prompts.

## Privacy

ghtop reads workflow metadata only — repo name, workflow name, branch,
commit subject, conclusion, timestamps, URLs. No log contents, no
artifacts. All network egress goes through `gh`, which uses the user's
stored token; ghtop itself never reads the token, never opens sockets,
never persists data outside `~/.config/ghtop/config.toml`.

## Gotchas

- **First tick is slow.** Cold start enumerates every active repo (~500
  ms × N repos). Steady state is fast because only "hot" repos re-poll.
- **API budget.** Worst case is ~N repos / 10 s during slow ticks. With
  ~30 active repos that's still well under the 5 000/hr REST quota.
- **Actions billing requires `user` scope.** Tokens minted by `gh auth
  login` default to `repo,read:org` — the column is `None` until the
  user runs `gh auth refresh -s user`.
- **`--demo` skips the auth gate.** Useful for screenshots / tests
  without a populated `gh` config.
- **Run ID vs run number.** GitHub exposes both; `databaseId` is the
  stable URL key, `number` is the human-friendly counter shown in the UI.
- **Cached run list survives auth failure.** When `gh auth status` flips
  to failing mid-session, the panel shows the auth-failed banner but
  keeps the last known runs until a successful refresh.
