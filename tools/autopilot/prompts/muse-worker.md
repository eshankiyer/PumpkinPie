Your task, in PumpkinPie, a Rust reimplementation of the Minecraft Java Edition 26.2 server. The goal of the project is a server on
which a vanilla 26.2 client can play survival from start to finish.

## Task
{task}

## How to work
- You are in a git worktree on branch `{branch}`. Work only here; stay on this branch.
- First check the premise of the task against the code as it is NOW. If it is already done, change nothing and say `already`.
- Vanilla behaviour is the specification: decompiled Java sources in `$VANILLA_DECOMPILE` (read only; port the behaviour, never copy the
  source into this repository). Never argue about vanilla from memory: open the method.
- Every change of behaviour starts with a test that fails now, then the fix. Read `PORTING.md` where you need the house rules.
- Do the parts of the task one after the other and commit each one that builds and passes. If the task has parts you can't do, do the
  others completely and say which are open.
- While you work: `cargo check -p CRATE`, `cargo test -p CRATE NAME`. Before you finish: `cargo fmt --all`, then
  `bash tools/clippy-gate.sh > /tmp/clippy.log 2>&1; tail -20 /tmp/clippy.log`, then the tests of the crates you changed. The
  whole test suite, the boot test and the comparison with vanilla run afterwards by themselves.
- Servers you start use ports 26000-26999. Don't stop any process you didn't start.

## Rules that a gate and a reviewer enforce
- Never weaken, delete, skip or `#[ignore]` a test, probe or lint. No fixed answers, no `todo!()` on a path that can be reached, no
  silent fallback that hides a missing feature, no new dependency.
- Don't edit `tools/autopilot/`, `.github/`, `tools/run-tests.sh`, `tools/clippy-gate.*`.

End with one ```json block:
{{"status": "done|already|stuck", "report": "what changed and why; which checks failed before and pass now, with the lines they printed; what is open; what you are unsure of"}}
`stuck` is the right answer when the task is too large for you or you can't verify it. A stronger model then goes on from your commits.
