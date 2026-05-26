# ghtop

**Like [btop](https://github.com/aristocratos/btop), but for your GitHub Actions runs.**

See every workflow run across your repos at a glance — what's in progress,
what just failed, API quota and Actions minutes used, per-repo success
rate. All driven by the `gh` CLI, so auth is handled for you.

## Why

- Running CI across 10+ repos? Watch them all in one screen.
- Want to know which workflow just broke without leaving the terminal?
- Burning through Actions minutes across multiple orgs? See per-org usage
  at a glance.

## Requirements

- The [`gh` CLI](https://cli.github.com/), installed and authenticated
  (`gh auth login`). ghtop checks this on startup and exits with a
  pointer if it isn't.
- A terminal at least 80×24 (60×18 with degraded layout). 120×40 or
  larger is recommended.

## Install

### Cargo

```bash
cargo install ghtop
```

### From source

```bash
git clone https://github.com/graykode/ghtop
cd ghtop
cargo install --path .
```

## Usage

```bash
ghtop                          # Launch TUI
ghtop --once                   # Print a one-shot run table and exit
ghtop --repo owner/name        # Scope to a single repo, skip discovery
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
```

The config is rewritten in place whenever you cycle a theme (`t`) or
toggle a panel (`1` / `2`). Unknown keys and comments are preserved.

## How it works

ghtop runs four classes of `gh` calls:

1. **Repo discovery** (every 10 s) — `gh repo list --limit 100 --json
   nameWithOwner,pushedAt,isArchived,defaultBranchRef`. Drops archived
   repos and repos with no push in the last 30 days.
2. **Run polling** — `gh run list --repo {owner}/{name} --limit 10
   --json …`. Every 10 s for the full active set; every 2 s for "hot"
   repos with an in-progress run.
3. **API quota** (every 10 s) — `gh api /rate_limit` for the REST core
   bucket.
4. **Per-org Actions billing** (every 10 s) — `gh api /user/orgs` then
   `gh api /organizations/{org}/settings/billing/usage?year=…&month=…`
   for each org, summing Actions Minutes line items.
5. **Per-org plan cap** (once per org per session) — `gh api /orgs/{org}`
   reads `plan.name`; `gh api /organizations/{org}/settings/billing/budgets`
   reads the `actions` budget. Together they give the auto-detected
   "available" number rendered as `used / total min  pct%`. Orgs ghtop
   can't read billing for are silently skipped; orgs with unknown plans
   render as `used min` with no ratio.

No direct HTTP, no token reading. Everything goes through `gh`.

## Privacy

ghtop reads workflow *metadata* only — repo names, workflow names,
branches, commit subjects, conclusions, timestamps, URLs. It never reads
job logs, never downloads artifacts, never opens sockets directly, and
never persists data outside `~/.config/ghtop/config.toml`.

## Acknowledgements

ghtop began as a pivot of [abtop](https://github.com/graykode/abtop), the
AI-coding-agent monitor. The ratatui chassis, theme system, layout
engine, and snapshot mode all started life there.

## License

MIT
