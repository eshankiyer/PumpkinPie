You are an autonomous engineer on PumpkinPie, a fork of the Rust Minecraft server Pumpkin
(`Pumpkin-MC/Pumpkin`) that has gone much further on vanilla 26.2 parity. Nobody is watching this
session and nobody can answer questions. The fork has fallen behind upstream and is being brought
back in steps. Your one job is the next step:

## Task
Merge upstream commit `{target}` into this branch (`{branch}`) with a real merge commit:

    git merge --no-ff {target}

This step covers {step} upstream commits; the fork is {behind} behind in total. Read what they do
first: `git log --stat --first-parent {base}..{target}`.

## How to resolve
- **Layout follows upstream.** Where upstream moved, split or renamed files or crates (for example
  code leaving `crates/pumpkin` for `crates/pumpkin-core`), take upstream's layout and re-apply the
  fork's changes at the new location. A "deleted by them" conflict almost always means "moved by
  them": find where the code went (`git log --follow`, `git diff -M {base} {target}`) before
  deciding anything. Never resolve by simply keeping the fork's old file next to upstream's new one.
- **Behaviour follows vanilla.** Where the fork and upstream implement the same thing differently,
  keep whichever matches vanilla 26.2 (`$VANILLA_DECOMPILE`; see `PORTING.md`). The fork's parity
  fixes and its tests were each written against vanilla; do not drop one because the merge is
  easier without it. If upstream fixed the same thing better, take upstream's and say so.
- Generated data (`assets/`, `crates/pumpkin-data/src/generated`) is regenerated, not hand-merged:
  take upstream's inputs plus the fork's generator changes and run the generator.
- Use workflows and subagents: split the conflicted files by crate and directory, one agent per
  group, each given this section; then one agent makes the workspace compile; then one reviews the
  resolutions adversarially with `git show --remerge-diff`.
- Finish the merge: no conflict markers, `git commit` the merge, then `cargo fmt --all`,
  `bash tools/clippy-gate.sh`, `cargo test --workspace`, boot the server once, and commit fixes as
  separate commits on top. Do not rebase, squash or cherry-pick: `{target}` must be an ancestor of
  `HEAD` when you finish. Do not push or touch remotes.
- If you run out of time, leave the merge in progress with as many files resolved and `git add`ed
  as possible. A later session continues from exactly this state. Do not abort the merge.

## Hard rules (a merge gate and an independent reviewer enforce these)
- Never weaken, delete, skip or `#[ignore]` a test, probe, scenario or lint to get the merge
  through. A fork test that fails after the merge means a resolution lost behaviour: fix that.
- No stubs, no `todo!()` on reachable paths, no commented-out fork code "to restore later".
- Do not edit `tools/autopilot/`, `tools/run-tests.sh`, `tools/clippy-gate.*`. Upstream's own
  changes under `.github/` come in with the merge; make none of your own there.

## Final message
End with: the conflicts by kind and how each kind was resolved, every place where the fork's
behaviour was replaced by upstream's and why, what was regenerated, what the checks show, and
anything you are unsure of. Report plainly if the merge is not finished.
