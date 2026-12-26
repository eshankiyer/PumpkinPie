Fix ONE problem on branch `{branch}` of PumpkinPie, a Rust Minecraft Java 26.2 server. The branch was written for this task:

{task}

It was not accepted, for this reason:

{reason}

1. Open the lines it names and check that the problem is real in the code as it is NOW. If it is not (already fixed, or the claim is
   wrong), change nothing and answer `"fixed": false` with your evidence.
2. Find the cause. For behaviour, open the Java method in `$VANILLA_DECOMPILE`; for a failing test or lint, run just that one
   (`cargo test -p CRATE NAME`, `bash tools/clippy-gate.sh > /tmp/clippy.log 2>&1; tail -30 /tmp/clippy.log`).
3. Make the smallest right change. Add a test that fails without it where that is possible with a unit test.
4. Check it: `cargo fmt --all`, `cargo check -p CRATE`, the tests around it. Commit with a message that says what behaviour changed.

Never weaken, skip or delete a test or check. Don't edit `tools/autopilot/`, `.github/`, `tools/run-tests.sh`, `tools/clippy-gate.*`. Don't touch
anything that this problem doesn't need. If you can't fix it properly, leave the code as it was: a stronger model takes it then, and half
a fix is worse than none.

End with one ```json block: {{"fixed": true, "what": "what was wrong, what you changed, which command showed that it works now"}}
