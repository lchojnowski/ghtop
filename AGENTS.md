# ghtop

GitHub Actions monitor for your terminal. Like btop++, but for workflow runs.

`ghtop` pulls recent runs across every repo the user can see — one or more
GitHub accounts via the `gh` CLI, plus Forgejo instances (e.g. Codeberg)
over direct HTTPS — then renders them in a ratatui-based TUI: in-progress
runs at the top, recent failures called out separately, plus API-quota and
per-repo health rollups. Multi-account is opt-in via config; a single
`gh`-authenticated account works with zero configuration.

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
├── main.rs                   # Entry, CLI parsing, event loop, per-account auth gate
├── app.rs                    # App state, tick, key handling, narrow-tab mgmt
├── config.rs                 # ~/.config/ghtop/config.toml load + save
├── locale.rs                 # i18n strings (currently unused; kept for future)
├── theme.rs                  # 12 built-in themes
├── demo.rs                   # Synthetic state for --demo + render tests
├── collector/
│   ├── mod.rs                # Re-exports (GhCollector, Profile, Transport, …)
│   ├── gh.rs                 # Per-account collector: provider invocations,
│   │                         # JSON parsing, tick/cadence logic, cache merging
│   ├── transport.rs          # Transport::Gh (gh CLI) / Transport::Forgejo
│   │                         # (ureq HTTPS) — shared CondResult vocabulary
│   └── profile.rs            # Profile (one monitored account) + ProviderKind
├── model/
│   ├── mod.rs
│   └── workflow.rs           # WorkflowRun, RunStatus, Conclusion, JobInfo,
│                             # StepInfo, ApiQuota, OrgBilling, AccountQuota,
│                             # ProviderKind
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
│ github   API   ■■■■■■  67%  1640/5000  in 38m                               │
│                                                                             │
│ ACTIONS minutes (per org)                                                   │
│  PhishSpot                  1889 min                                        │
│  NovaBPM                     421 min                                        │
│                                                                             │
│ codeberg API   —  (no rate-limit endpoint)                                  │
├─ ⁶runs ─────────────────────────────────────────────────────────────────────┤
│  S ACCOUNT   REPO                 WORKFLOW          BRANCH    EVENT  AGE    │
│► ● github    owner/repo           CI                main      push   30s ago│
│  ●                              ├─ build                                    │
│  ⏸                              └─ lint                                     │
│  ✓ github    owner/api-server     Release           main      push   3m ago │
│  ✗ codeberg  owner/ml-pipeline    CI                feat/x    pr     10m ago│
└─ ↑↓ select  r refresh  v view  c config  ? help  q quit                    ─┘
```

Layout is a simple vertical stack:
1. **header** — 1 row, always present.
2. **quota** — computed-height panel (`quota_height(app)` in `ui/mod.rs`:
   one API row per account plus org rows, capped at half the terminal);
   toggle off with `1`.
3. **runs** — fills the rest of the screen; toggle off with `2`.
4. **footer** — 1 row, always present.

The ACCOUNT column appears only when runs span more than one account
(width = longest account name, capped at 12); single-account setups render
exactly as before.

No narrow-tab / split-mid-row complexity anymore — the panels stack the
same way at every terminal width.

## Data sources

GitHub traffic comes from the `gh` CLI — no direct HTTP, no token reading;
`gh` owns auth. Forgejo traffic is direct HTTPS via `ureq` against
`{base_url}/api/v1` with an `Authorization: token …` header (the token
comes from config.toml), because no ETag-capable CLI exists for Forgejo.
Both paths are unified behind `collector/transport.rs::Transport`, which
returns the same `CondResult` vocabulary for either provider.

Almost every fetch is a **conditional GET** carrying
`If-None-Match: <last-etag>` — via `gh api -i` for GitHub, via a plain
header for Forgejo (see `Transport::api_conditional` in
`collector/transport.rs`). A `304 Not Modified` reply costs **no** REST
quota, so polling an unchanged resource is effectively free. ETags are
kept per request path in `GhCollector.etags` (namespaced per account); a
`200` updates the stored ETag, a `304` reuses the cached parse. Cadence is
per-class and clock-driven (see the Cadence section), tunable via
`CollectorConfig`.

### 1. Repo discovery

```bash
gh api -i /user/repos?per_page=100&affiliation=owner,collaborator,organization_member&sort=pushed&direction=desc
```

`/user/repos` (not `gh repo list`) so org-owned repos are included.
Refreshed every `interval_repos` (default 5 min), conditional. Archived
repos and repos with no push in `stale_push_secs` (default 7 days) are
dropped; the remainder is sorted by push recency and truncated to
`max_repos` (default 20) — a hard ceiling on run-list fan-out.
`--repo owner/name` overrides discovery and pins to a single repo.

### 2. Workflow runs

```bash
gh api -i /repos/{owner}/{repo}/actions/runs?per_page={runs_per_repo}
```

The ETag-capable REST endpoint (the `gh run list` CLI can't surface an
ETag). Full active set every `interval_runlist` (default 15 s); "hot"
repos with an in-progress run every `interval_hot` (default 5 s). Parsed
rows live in `GhCollector.runs_by_repo` keyed by repo and flattened into
`state.runs` each tick; a 304 leaves a repo's entry untouched. Job/step
detail uses the matching `…/actions/runs/{id}/jobs` endpoint (also
conditional), throttled per run; completed runs are cached to disk.

### 3. API rate limit

```bash
gh api /rate_limit
```

Core bucket only — feeds the top row of the quota panel. This endpoint is
free (never counts against quota), so it's polled every ~15 s and also
drives backoff: below `conserve_pct` remaining ghtop sheds billing +
widens the run-list interval, below `critical_pct` it keeps only active
runs, and when exhausted it pauses all paid calls until the reset (shown
as a banner). State lives in `GhState.paused_until`.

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
gh auth status [--hostname <host>]   # per GitHub account
curl {base_url}/api/v1/user          # per Forgejo account (via ureq)
```

Run once per configured profile before entering the TUI. Every failure is
printed with an actionable hint and ghtop exits 1 — the TUI never opens in
a broken state. `--demo` skips the gate entirely.

## Accounts and profiles

Each monitored account is a `Profile` (`collector/profile.rs`): `{ name,
kind, host_or_url, gh_user, token }` where `kind` is
`ProviderKind::GitHub | Forgejo`. Profiles come from the flat config
parser in `config.rs`:

```toml
accounts = work, codeberg            # absent → single implicit gh account (legacy)

account.work.kind = github           # host (default github.com) + user optional
account.work.host = ghe.example.com  # GHES: passed to gh as GH_HOST
account.work.user = octocat          # pin a specific gh login

account.codeberg.kind = forgejo      # url + token required
account.codeberg.url = https://codeberg.org
account.codeberg.token = <pat>
```

- **Legacy fallback.** With no `accounts` key — or when every listed
  account is invalid — the profile list is the single implicit
  `Profile::legacy_github()` (gh's active account on github.com), so
  single-account users see zero change. Invalid entries are skipped with
  a stderr warning, never fatal.
- **`account.*` keys survive config rewrites** (theme/panel saves) — the
  parser collects them verbatim and the writer round-trips unknown lines.
- **GitHub token resolution.** When `account.<name>.user` is set, main.rs
  resolves a token via `gh auth token --user <u> [--hostname <h>]` and the
  transport injects it as `GH_TOKEN` on every `gh` invocation (a
  non-github.com host also sets `GH_HOST`). Resolution failure is a
  warning and the profile falls back to gh's active account.
- **`--account <name>`** scopes the whole run (TUI or `--once`) to one
  configured account; an unknown name prints the configured names and
  exits 2.
- **Merging.** `spawn_worker_multi` / `collect_once_multi`
  (`collector/gh.rs`) run one `GhCollector` per profile and merge their
  states into a single `GhState` — runs tagged with their account name,
  one `AccountQuota` per profile, failing accounts listed in
  `auth_failed`. All caches (etags, `runs_by_repo`, `hot_repos`,
  `jobs_cache`) are namespaced by account name.

## Model types

`src/model/workflow.rs` is the single source of truth:

- **`WorkflowRun`** — denormalised row (`account`, repo, workflow, branch,
  status, conclusion, commit, timestamps, url, jobs). `account` is the
  profile name the run was collected from ("" when unknown).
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
- **`AccountQuota`** — `{ account, kind, quota }`. One per profile in
  `GhState.quotas`; Forgejo entries carry a zeroed quota and render `—`.
- **`ProviderKind`** — `GitHub | Forgejo`. Lives in the model so
  `AccountQuota` can carry it without a model → collector dependency.

`GhState` is the merged multi-account snapshot: `runs` (all accounts,
each tagged via `WorkflowRun.account`), `quotas: Vec<AccountQuota>`,
`auth_failed: Vec<String>` (account names whose last auth check failed),
plus the singleton fields (`paused_until`, request counters).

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

`main.rs::run_app` is a dumb ~2 s heartbeat that queues a tick on the
background worker; navigation keys queue ticks too. The worker **coalesces**
its request backlog (drains to the freshest before each `collect()`), so a
burst of keystrokes collapses to one refresh.

All cadence lives inside `GhCollector::collect()` and is clock-driven: each
class has its own next-due timestamp (`next_repos`, `next_runlist`,
`next_hot`, `next_billing`, `next_rate`) compared against `now_secs()`, so
ticking more often than a class is due is a cheap no-op. Cadence state is
**per account** — every profile gets its own `GhCollector` with its own
next-due timestamps and ETag cache, and the worker ticks each collector in
turn. Defaults (`CollectorConfig`, all overridable via config.toml / env):

```
repo discovery   interval_repos     300 s
run-list sweep   interval_runlist    15 s   (ETag-guarded → usually free)
hot/active runs  interval_hot         5 s
org billing      interval_billing   300 s
rate limit       (const)             15 s   (free endpoint)
selected jobs    interval_selected    3 s   (min spacing per run)
```

Backoff widens/drops classes under quota pressure and pauses everything
when exhausted (see "API rate limit" above).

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
ghtop                          # Launch TUI (requires every configured account to authenticate)
ghtop --once                   # Print one-shot run table and exit
ghtop --repo owner/name        # Scope to a single repo, skip discovery
ghtop --account work           # Scope to one configured account (exit 2 if unknown)
ghtop --theme dracula          # Override theme
ghtop --demo                   # Populate fake data (skips the auth gate)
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
- **ureq** (rustls, blocking) for direct Forgejo HTTPS — no ETag-capable
  CLI exists for Forgejo, so `gh` can't carry that traffic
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
- Direct GitHub REST/GraphQL calls — for GitHub, `gh` is the only egress.
  (Forgejo accounts intentionally use direct HTTPS via `ureq`; no
  ETag-capable CLI exists for them.)
- Mutating actions from the TUI (cancel / re-run / approve). Anything
  beyond read-only viewing belongs in a follow-up that adds explicit
  confirmation prompts.

## Privacy

ghtop reads workflow metadata only — repo name, workflow name, branch,
commit subject, conclusion, timestamps, URLs. No log contents, no
artifacts. GitHub egress goes through `gh`, which uses the user's stored
token; ghtop never reads that token from disk (a resolved `GH_TOKEN` for
a pinned `account.<name>.user` is fetched from `gh auth token` and held
in memory only). Forgejo accounts open direct HTTPS connections to the
configured `account.<name>.url` host, and their tokens live in
`~/.config/ghtop/config.toml` — keep that file's permissions restrictive
(`chmod 600`). Nothing is persisted outside config.toml and the
`~/.cache/ghtop/` jobs cache.

## Gotchas

- **First tick is expensive, the rest are cheap.** Cold start has no ETags,
  so the first sweep pays one request per repo (a `200` each). After that
  every unchanged repo returns `304` and costs nothing — the live smoke test
  asserts the second sweep makes strictly fewer paid requests than the
  first.
- **API budget.** Steady state with idle CI is near-zero paid requests/hr
  (all 304s); a busy account stays in the low hundreds/hr, far under the
  5 000/hr quota. Backoff guarantees ghtop never drives the quota to 0:
  watch `paid_requests`/`free_requests` (via `request_counts()`) when
  reasoning about cost.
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
- **macOS config path.** `dirs` resolves the config to
  `~/Library/Application Support/ghtop/config.toml` on macOS (it ignores
  `XDG_CONFIG_HOME`); Linux/BSD use `~/.config/ghtop/config.toml`.
- **Forgejo API quirks.** Forgejo ignores `per_page` (it paginates with
  `page`/`limit`) and has no `/rate_limit` or Actions-billing endpoints,
  so the quota panel shows `—` for Forgejo accounts and backoff is driven
  by 403/429 responses instead.
- **Jobs cache v3.** Completed-run job detail is cached in
  `~/.cache/ghtop/jobs_v3.json` with entries namespaced by account. The
  pre-multi-account `jobs_v2.json` is abandoned in place (no migration —
  a one-time re-fetch on upgrade).
