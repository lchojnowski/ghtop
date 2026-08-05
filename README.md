# ghtop

**Like [btop](https://github.com/aristocratos/btop), but for your GitHub Actions runs.**

See every workflow run across your repos at a glance — what's in progress,
what just failed, API quota and Actions minutes used, per-repo success
rate. GitHub is driven by the `gh` CLI, so auth is handled for you;
Forgejo instances (e.g. Codeberg) work too, via a token in the config.

## Why

- Running CI across 10+ repos? Watch them all in one screen.
- Want to know which workflow just broke without leaving the terminal?
- Burning through Actions minutes across multiple orgs? See per-org usage
  at a glance.
- More than one GitHub account, or a Forgejo instance (e.g. Codeberg)?
  Monitor them side by side.

## Requirements

- The [`gh` CLI](https://cli.github.com/), installed and authenticated
  (`gh auth login`). ghtop checks this on startup and exits with a
  pointer if it isn't. (Not needed when every configured account is
  Forgejo.)
- A terminal at least 80×24 (60×18 with degraded layout). 120×40 or
  larger is recommended.

## Install

### Cargo

```bash
cargo install ghtop
```

### From source

```bash
git clone https://github.com/lchojnowski/ghtop
cd ghtop
cargo install --path .
```

## Usage

```bash
ghtop                          # Launch TUI
ghtop --once                   # Print a one-shot run table and exit
ghtop --repo owner/name        # Scope to a single repo, skip discovery
ghtop --account work           # Scope to one configured account
ghtop --theme dracula          # Launch with a specific theme
ghtop --demo                   # Populate synthetic data (no gh required)
```

## What you see

```
┌─ ghtop v0.5.0   runs 20   in-progress 1   failures/24h 3                 14:22 ─┐
├─ ²quota ────────────────────────────────────────────────────────────────────────┤
│ API   ■■■■■■  67%  1640/5000  in 38m                                            │
│                                                                                 │
│ ACTIONS minutes (per org)                                                       │
│   PhishSpot                  1889 min                                           │
│   NovaBPM                     421 min                                           │
│   anyrobotcom                   0 min                                           │
├─ ⁶runs ─────────────────────────────────────────────────────────────────────────┤
│  S REPO                 WORKFLOW          BRANCH    EVENT  AGE       DUR        │
│► ● owner/webshop        CI                main      push   30s ago   30s        │
│  ●                      ├─ build                                     30s        │
│  ⏸                      └─ lint                                                 │
│  ✓ owner/api-server     Release           main      push   3m ago    2m25s      │
│  ✗ owner/ml-pipeline    CI                feat/x    pr     10m ago   3m35s      │
│  ⏱ owner/infra          Deploy            main      push   2h ago    7m01s      │
│─────────────────────────────────────────────────────────────────────────────────│
│● owner/webshop  #412  workflow CI  event push  branch main                      │
│commit 0abc2bf  feat(checkout): retry stripe webhooks on 5xx                     │
└─ ↑↓ select  r refresh  v view  c config  ? help  q quit ───────────────────────┘
```

### Panels

- **quota** — REST API rate limit (with reset countdown) plus an
  Actions-minutes row per organisation the token has billing visibility
  into. Orgs without access are silently omitted.
- **runs** — Scrollable run table across every active repo, sorted newest
  first. The selected (or in-progress) row expands to show its jobs.

## Key bindings

| Key                | Action                                          |
|--------------------|-------------------------------------------------|
| `↑`/`↓` or `k`/`j` | Select run                                      |
| `r`                | Force refresh                                   |
| `t`                | Cycle theme                                     |
| `1` / `2`          | Toggle quota / runs panel                       |
| `c`                | Open config overlay                             |
| `v`                | Open view leader overlay                        |
| `?`                | Open help overlay                               |
| `q`                | Quit                                            |

## Configuration

`~/.config/ghtop/config.toml`:

```toml
theme = "btop"
show_quota = true
show_runs = true

# Override the auto-detected cap for specific orgs. ghtop normally reads
# `gh api /orgs/{org}` to pick the plan's included minutes (2000 Free /
# 3000 Team / 50000 Enterprise) and `…/settings/billing/budgets` to add
# any extra spend authorisation. Use this only when you know better
# (custom plan, runner mix that breaks the $0.008/min Linux assumption).
# org_limits = "PhishSpot:3000,NovaBPM:50000"

# Optional: pin UI language. Omit to auto-detect from LANG.
# language = "en"

# Polling cadence + scope (defaults shown). ghtop is frugal with the
# REST quota — see "How it works" — but these let you tune it further.
# poll_runs_secs    = 15    # all-repo run-list sweep (ETag-guarded)
# poll_hot_secs     = 5     # repos with an in-progress run
# poll_repos_secs   = 300   # repo discovery
# poll_billing_secs = 300   # per-org Actions minutes
# poll_selected_secs = 3    # min gap between selected-run job fetches
# stale_push_days   = 7     # ignore repos with no push in this window
# max_repos         = 20    # cap on repos polled (top-K by most recent push)
# runs_per_repo     = 5     # run rows fetched per repo
# conserve_pct      = 0.20  # start shedding work below this much quota left
# critical_pct      = 0.05  # drop to active-runs-only below this

# Multiple accounts (GitHub + Forgejo). Omit `accounts` entirely and
# ghtop uses gh's active account on github.com, exactly as before.
# accounts = work, codeberg
#
# account.work.kind = github        # gh CLI account; host/user optional
# account.work.host = ghe.example.com  # GitHub Enterprise hostname
# account.work.user = octocat          # pin a specific `gh auth login`
#
# account.codeberg.kind = forgejo   # direct HTTPS; url + token required
# account.codeberg.url = https://codeberg.org
# account.codeberg.token = <personal-access-token>
```

With several accounts configured, the runs table gains an ACCOUNT column
and the quota panel shows one API row per account (Forgejo has no
rate-limit endpoint, so it shows `—`). `ghtop --account work` scopes a
run to a single account.

The config is rewritten in place whenever you cycle a theme (`t`) or
toggle a panel (`1` / `2`). Unknown keys and comments are preserved.
A few knobs also take env overrides (highest precedence):
`GHTOP_POLL_RUNS_SECS`, `GHTOP_MAX_REPOS`, `GHTOP_STALE_PUSH_DAYS`.

## How it works

ghtop polls GitHub through `gh` (no token reading) and Forgejo over
direct HTTPS, and is built to sip the REST quota rather than gulp it. Two
ideas do most of the work:

- **Conditional requests (ETags).** Run-lists, repo discovery and job trees
  are fetched with `gh api -i` carrying an `If-None-Match` header. When
  nothing changed GitHub answers `304 Not Modified`, which **does not count
  against the rate limit** — so polling an idle repo is effectively free.
- **Per-class cadence.** Each data class refreshes on its own clock, and a
  burst of navigation keystrokes is coalesced into a single refresh.

The classes:

1. **Repo discovery** (every `poll_repos_secs`, default 5 min) — conditional
   `GET /user/repos`. Drops archived repos and repos with no push in the last
   `stale_push_days` (default 7), then keeps the `max_repos` (default 20)
   most-recently-pushed — a hard ceiling on fan-out.
2. **Run polling** — conditional `GET /repos/{owner}/{repo}/actions/runs`.
   The full active set every `poll_runs_secs` (default 15 s); "hot" repos
   with an in-progress run every `poll_hot_secs` (default 5 s). Unchanged
   repos cost nothing (304).
3. **Job/step detail** — conditional `GET …/actions/runs/{id}/jobs` for the
   selected and any in-progress run, throttled per run; completed runs are
   cached to disk (immutable).
4. **API quota** (every 15 s) — `gh api /rate_limit`. This endpoint is itself
   free. When the remaining core quota drops below `conserve_pct` ghtop sheds
   the least-urgent polling; below `critical_pct` it keeps only active runs;
   when exhausted it pauses paid calls entirely and shows a banner until the
   window resets.
5. **Per-org Actions billing** (every `poll_billing_secs`, default 5 min) —
   `gh api /user/orgs` then per-org `…/settings/billing/usage`. Plan caps
   (`/orgs/{org}` + `…/budgets`) are read once per org per session.

## Privacy

ghtop reads workflow *metadata* only — repo names, workflow names,
branches, commit subjects, conclusions, timestamps, URLs. It never reads
job logs and never downloads artifacts. GitHub traffic goes through `gh`;
the only direct sockets are HTTPS connections to configured Forgejo
hosts, authenticated with the token stored in
`~/.config/ghtop/config.toml` (keep it `chmod 600`). Nothing is persisted
outside that file and the `~/.cache/ghtop/` jobs cache.

## Acknowledgements

ghtop began as a pivot of [abtop](https://github.com/graykode/abtop), the
AI-coding-agent monitor. The ratatui chassis, theme system, layout
engine, and snapshot mode all started life there.

## License

MIT
