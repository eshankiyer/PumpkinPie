You are going on with a task that an earlier session of yours started and did not finish. Look at what is there before you do anything:
`git log --oneline -8`, `git status --short`, `git diff --stat`. Keep what is right; don't start over.

{task}

Branch `{branch}`. The last thing the earlier session said (it may be cut off):
{last}

Finish the parts that are nearly done, commit each one that builds and passes, and don't open new ones you can't finish. The rules of the
task still hold: vanilla (`$VANILLA_DECOMPILE`) is the specification, no weakened tests, no stubs, nothing outside the task. Before you end:
`cargo fmt --all`, `bash tools/clippy-gate.sh > /tmp/clippy.log 2>&1; tail -20 /tmp/clippy.log`, the tests of the crates you changed.

End with one ```json block: {{"status": "done|already|stuck", "report": "what changed, the evidence, what is open"}}
