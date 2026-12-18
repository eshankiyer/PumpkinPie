You are continuing autonomous work on PumpkinPie (Rust Minecraft 26.2 server) in the worktree
on branch `{branch}`. Nobody is watching. The branch was written for this task:

{task}

It was not accepted. Reason:

{reason}

Fix the cause, not the symptom. The hard rules still hold: never weaken, skip or delete a check
to get through; never edit `tools/autopilot/`, `.github/`, `tools/run-tests.sh` or
`tools/clippy-gate.*`; do not push or switch branches. If the honest conclusion is that the
change is wrong, revert it with new commits and say so. Re-run `cargo fmt --all`,
`bash tools/clippy-gate.sh` and `cargo test --workspace` before finishing, commit, and end with a
plain account of what you did.
