# PumpkinPie autopilot

A loop that keeps Claude Code working on PumpkinPie without anyone at the keyboard, and only
lets work through that provably did not make the server worse.

    plan -> N parallel worker sessions -> merge gate -> independent review -> merge -> repeat
                                              \-> repair session (max 2) -> discard

## What runs

| Piece | What it does |
| --- | --- |
| Planner session | Reads the latest gate report, the ledger, `PLAYABILITY.md`, the roadmap and measured conformance leads, and returns tasks on disjoint subsystems. Read-only. |
| Worker sessions (`LANES`, default 2) | One task each, in its own git worktree and branch. Claude Opus 5.5 at medium effort with ultracode on, so each session plans its own workflows and fans out subagents. |
| Merge gate (`gate.sh`) | fmt, the repo's clippy gate, `cargo test --workspace`, build, `tools/run-tests.sh` (boot, bot session, packet fuzz), `tools/playtest/` scenarios, and `tools/differential/run.py` against a real vanilla 26.2 server. |
| Ratchet | The gate result of a candidate is compared with the result of the integration branch. A stage that passed must still pass; no test, probe or scenario may newly fail; the count of passing tests may not drop; a scenario that passed may not disappear. |
| Reviewer session | A fresh session that did not write the change looks for what a gate cannot see: weakened checks, faked features, behaviour that contradicts vanilla. No verdict counts as a rejection. |
| Merge | Fast-forward of the `autopilot` branch, pushed to origin. Once a night a longer qualification run fast-forwards `master` (`PROMOTE=1`). |

With `UPSTREAM_SYNC=1`, lane 0 of every wave is reserved for catching up with upstream Pumpkin: it
merges the next `UPSTREAM_STEP` upstream commits as a real merge commit (layout follows upstream,
behaviour follows vanilla), through the same gate and review. A step that is rejected is retried at
half the size; an unfinished merge is continued by up to four follow-up sessions.

`PLAYABILITY.md` at the repo root is the definition of done. An item is ticked only by a
scenario that passes in the gate.

## Who does what (`MUSE=1`)

A free 30B model on the home network (Muse Glimmer 1.5, `muse.py`) does the groundwork; Claude does what it can't and always the
last review before a merge. What Muse writes passes the same gate and the same review as everything else.

| Work | First | Then |
| --- | --- | --- |
| Ordinary task | Muse, up to four sessions | Claude goes on from its commits when it says `stuck`; tasks the planner marks `strong` start with Claude |
| Upstream merge | Muse settles the conflicts of up to `MUSE_HUNK_LINES` lines, one file per session, without building | Claude settles the rest, makes it build, corrects |
| Audit before the gate | Muse reads every changed file (of a merge: the files both sides changed, most changed first, `MUSE_AUDIT_SECONDS` in all) against vanilla and repairs what it finds | open suspicions go to the reviewer |
| Repair after the gate or the review | Muse, one session per finding, `MUSE_REPAIRS` rounds | Claude, only for what is still open |
| Final review | never | Claude: alone when Muse has read at least 80 % of the files, otherwise with its own helpers as before |
| Planning | Claude (Muse with `planner` in `MUSE_ROLES`) | |

While Claude's share of the day is used up, Muse goes on alone and prepares up to `MUSE_BACKLOG` branches that wait for their review
(`muse_shift`). When Muse doesn't answer (Atlas training takes its card), everything goes to Claude as before. `MUSE=0` switches it off.

Muse runs in a sandbox (`muse/muse-run`, bubblewrap): the machine is read-only, only the worktree, its build cache and git's object store
can be written; the Claude sign-in, the push key, git's config and hooks and every branch but `auto/*` are out of its reach. One session at a
time on the whole machine, shared with other autopilots through `/opt/muse-coder/lock`.

## Why it is built this way

- **The judge is out of reach.** The supervisor, gate and prompts are installed root-owned under
  `/opt/pumpkinpie-autopilot` and run from there. A branch that touches `tools/autopilot/`,
  `.github/`, `.claude/`, `tools/run-tests.sh` or `tools/clippy-gate.*` is discarded unread.
- **Agents cannot publish.** Sessions and every build run as `ppwork`, which has no push key and
  no sudo. Only the supervisor (`ppbot`) holds the deploy key, and it pushes only gated commits.
- **Progress is measured, not claimed.** Every decision is in `state/ledger.jsonl` with the gate
  output that justified it under `state/gates/`.
- **It stops itself.** A usage limit makes it sleep; a sign-in failure or diverged branch stops it
  and alerts; four waves with nothing merged pause it for six hours; `DAILY_BUDGET_USD` caps spend
  (mandatory with an API key).

## Operating it

    pumpkinpie-autopilot doctor [--live]   # what is missing; --live makes one tiny Claude call
    pumpkinpie-autopilot login             # yours to run: stores your Claude token or API key
    pumpkinpie-autopilot key               # public deploy key to add on GitHub (write access)
    pumpkinpie-autopilot start             # enable and start the service
    pumpkinpie-autopilot status            # head, gate stages, today's merges, spend estimate, queue
    pumpkinpie-autopilot enqueue "text"    # put your own task at the front of the queue
    pumpkinpie-autopilot stop | resume     # pause before the next wave / continue
    pumpkinpie-autopilot logs [n]
    pumpkinpie-autopilot once              # run a single wave in the foreground

Settings are in `/etc/pumpkinpie-autopilot/config.env`. State is under `/srv/pumpkinpie/state`.
Changing the supervisor itself: edit `tools/autopilot/` by hand, commit, and re-run
`sudo bash tools/autopilot/install.sh`.

## Layout on the runner

    /opt/pumpkinpie-autopilot/      supervisor, gate, prompts, Claude settings   (root)
    /opt/muse-coder/                Muse's runner: sandbox, OpenCode, its settings    (root)
    /etc/pumpkinpie-autopilot/      config.env, claude.env (worker only), deploy_key (supervisor only)
    /srv/pumpkinpie/repo            clone; integration branch `autopilot`
    /srv/pumpkinpie/wt/{base,plan,lane-N}   worktrees
    /srv/pumpkinpie/targets/        per-lane cargo target dirs (incremental across waves; emptied between
                                    waves above CACHE_MAX_GB, or when less than MIN_FREE_GB is free)
    /srv/pumpkinpie/oracle/         vanilla 26.2 server (pumpkinpie-oracle.service, RCON 25576)
    /srv/pumpkinpie/vanilla-src/    decompiled reference (never committed)
    /srv/pumpkinpie/state/          ledger.jsonl, queue.json, baseline.json, status.json, gates/, runs/, logs/
