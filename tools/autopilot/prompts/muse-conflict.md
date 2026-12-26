Settle the merge conflicts in ONE file. This worktree is in the middle of merging upstream `{target}` into PumpkinPie, a Rust Minecraft
Java 26.2 server that is a fork of `Pumpkin` and had gone further on vanilla behaviour. Other files may still have conflicts: leave
them alone. The code can't be built before all are settled, so don't try.

File: `{file}` ({n} conflicts, diff3 style: `<<<<<<<` ours = the fork, `|||||||` the common ancestor, `=======`, `>>>>>>>` theirs = upstream)
- What the fork had changed here since the common ancestor: `git diff {ancestor} {base} -- {file}`
- What upstream changed here: `git diff {ancestor} {target} -- {file}`

Rules:
1. Both sides' intentions survive. For each conflict say to yourself what the fork wanted (ancestor -> ours) and what upstream wanted
   (ancestor -> theirs), then write code that does both. Taking one side whole is right only if the other side changed nothing
   that matters there, or both did the same thing.
2. Layout, names and signatures follow upstream: look a function up in the tree as it is now (`rg -n 'fn NAME'`) before you call it,
   because upstream may have moved or changed it. Behaviour follows vanilla (`$VANILLA_DECOMPILE`, Java sources): where the two
   sides behave differently, open the Java method and keep the one that matches; the fork's fixes were each written against vanilla.
3. Never drop a fork check, test or safety guard because it is in the way. Never invent an API.
4. Imports: keep what is used, from both sides; no duplicates.
5. Edit only this file. Don't run `git add`, `git commit` or `git checkout`. No marker line may be left:
   `rg -n '^(<<<<<<<|=======|>>>>>>>|\|\|\|\|\|\|\|)' {file}` must print nothing.

Most files need five to ten commands. The diffs of both sides are the first; read only what the conflicts touch.

If you can't tell what is right in one of the conflicts, give the file back: say `"resolved": false`. A stronger model takes it then; a
guess costs more than an honest no.

End with one ```json block: {{"resolved": true, "note": "per conflict in a few words: what you kept from which side; what the next reader should double-check"}}
