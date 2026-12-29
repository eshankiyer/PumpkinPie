"""The free half of the autopilot: Muse, a 30B model on the home network, does the groundwork; Claude keeps the last word.

This file is the same in PumpkinPie and nextcloud-rs. The supervisor hands in how it runs things (`Host`); nothing here merges,
pushes or approves. What Muse writes passes the same gate and the same independent Claude review as everything else, and what
Muse can't do goes to Claude, so a wrong or missing Muse costs time and never quality.

Muse has a small memory (about 60,000 tokens), so every job is cut small: one file of a merge, one finding, one task.
"""
from __future__ import annotations

import json
import os
import re
import time
import urllib.request
from pathlib import Path
from typing import Callable, NamedTuple

JSON_BLOCK = re.compile(r"```json\s*(.*?)```", re.S)
MARKER = re.compile(r"^(<<<<<<<|=======|>>>>>>>|\|\|\|\|\|\|\|)( |$)", re.M)
CONFLICT = re.compile(r"^<<<<<<< .*?^>>>>>>> .*?$", re.S | re.M)


class Host(NamedTuple):
    cfg: dict
    as_worker: Callable      # as_worker(cmd, cwd=None, check=True, timeout=None, env=None) -> CompletedProcess
    log: Callable
    prompts: Path


class Muse:
    def __init__(self, host: Host):
        self.h, self.c = host, host.cfg

    # ------------------------------------------------------------ one session

    def on(self, role: str) -> bool:
        """Is Muse to do this kind of work, and is it there? Atlas training takes its card whenever it needs it."""
        return self.c.get("MUSE") == "1" and role in self.c["MUSE_ROLES"].split(",") and self.up()

    def up(self) -> bool:
        # straight to the address: the web proxy is for the internet, and Python can't read address ranges in no_proxy
        op = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            return op.open(self.c["MUSE_URL"] + "/health", timeout=10).status == 200
        except Exception:
            return False

    def run(self, cwd: Path, run: Path, name: str, prompt: str, write: bool = True, timeout: int | None = None) -> dict:
        """One session in the sandbox of muse-run. Never raises for what Muse does; `is_error` says it."""
        run.mkdir(parents=True, exist_ok=True)
        os.chmod(run, 0o2775)
        pf, rf = run / f"{name}.muse.prompt.md", run / f"{name}.muse.result.json"
        pf.write_text(prompt)
        t0 = time.time()
        keep = {k: self.c[k] for k in self.c["MUSE_PASS_ENV"].split() if k in self.c}
        p = self.h.as_worker([self.c["MUSE_RUN"], "rw" if write else "ro", str(cwd), str(rf), str(pf)], check=False, env={
            **keep, "MUSE_ENV": " ".join(keep), "MUSE_URL": self.c["MUSE_URL"], "MUSE_RW": self.c.get("MUSE_RW", ""),
            "WORKER_JOBS": self.c["WORKER_JOBS"], "SESSION_TIMEOUT": str(timeout or self.c["MUSE_SESSION_TIMEOUT"])})
        try:
            res = json.loads(rf.read_text())
        except Exception:
            res = {"is_error": True, "result": f"muse: no result (exit {p.returncode}) {p.stderr[-300:]}"}
        u = res.get("usage") or {}
        self.h.log(f"muse {name}: exit={p.returncode} error={bool(res.get('is_error'))} turns={res.get('num_turns')} "
                   f"tokens={u.get('input', 0)}+{u.get('output', 0)} {int(time.time() - t0)}s" + (" timed out" if res.get("timed_out") else ""))
        return res

    @staticmethod
    def answer(res: dict) -> dict | None:
        """The JSON a prompt asked for: the last ```json block, or the last {...} of the text."""
        text = str(res.get("result") or "")
        for raw in reversed(JSON_BLOCK.findall(text) or re.findall(r"\{.*\}", text, re.S)):
            try:
                v = json.loads(raw)
                if isinstance(v, dict):
                    return v
            except Exception:
                continue
        return None

    def prompt(self, name: str, **kw) -> str:
        return (self.h.prompts / f"muse-{name}.md").read_text().format(**kw)

    # ------------------------------------------------------------ git, as the worker

    def git(self, wt: Path, *a: str, check: bool = False):
        return self.h.as_worker(["git", "-C", str(wt), *a], check=check)

    def tip(self, wt: Path) -> str:
        return self.git(wt, "rev-parse", "HEAD").stdout.strip()

    def dirty(self, wt: Path) -> bool:
        return bool(self.git(wt, "status", "--porcelain").stdout.strip())

    # ------------------------------------------------------------ a task

    def work(self, wt: Path, run: Path, name: str, task: str, branch: str, again: bool = False) -> tuple[str, str]:
        """Works one ordinary task. Returns (done | already | stuck, report). Leftovers of a stuck one stay for Claude."""
        res = self.run(wt, run, name, self.prompt("continue", task=task, branch=branch, last="(it was interrupted)") if again
                       else self.prompt("worker", task=task, branch=branch))
        for i in range(int(self.c["MUSE_CONTINUE"])):  # out of time or steps, or stopped without a word: go on from what is there
            a = self.answer(res)
            if a and a.get("status") in ("done", "already", "stuck"):
                break
            if not self.up():
                return "stuck", "Muse went away in the middle"
            res = self.run(wt, run, f"{name}-more{i + 1}", self.prompt("continue", task=task, branch=branch, last=str(res.get("result") or "")[-1500:]))
        a = self.answer(res) or {}
        st = a.get("status") if a.get("status") in ("done", "already", "stuck") else "stuck"
        if self.dirty(wt):
            self.git(wt, "add", "-A")
            self.git(wt, "commit", "-qm", "WIP: left uncommitted by Muse")
            st = "stuck" if st == "already" else st
        return st, str(a.get("report") or res.get("result") or "")[-3000:]

    # ------------------------------------------------------------ repairs

    def fix(self, wt: Path, run: Path, name: str, task: str, branch: str, reasons: list[str]) -> list[str]:
        """One small session per reason. Returns the reasons that are still open (with what Muse found out about them)."""
        left = []
        for i, why in enumerate(reasons):
            if not self.up():
                return left + reasons[i:]
            before = self.tip(wt)
            res = self.run(wt, run, f"{name}-{i}", self.prompt("fix", task=task[:2500], branch=branch, reason=why[:9000]),
                           timeout=int(self.c["MUSE_FIX_TIMEOUT"]))
            a = self.answer(res) or {}
            if a.get("fixed") is True and self.dirty(wt):
                self.git(wt, "add", "-A")
                self.git(wt, "commit", "-qm", "fix: " + str(a.get("what") or "a finding of the review")[:70])
            if a.get("fixed") is True and self.tip(wt) != before:
                continue
            if a.get("fixed") is not True:  # half a fix is worse than none
                self.git(wt, "reset", "--hard", "-q", before)
                self.git(wt, "clean", "-fdq", "-e", "/target", "-e", "/tools/parity-bot/target")
            note = str(a.get("what") or "")[:600]
            left.append(why + (f"\n  (A small local model looked at this and did not fix it. Its note, unverified: {note})" if note else ""))
        return left

    # ------------------------------------------------------------ audit

    def audit(self, wt: Path, run: Path, name: str, files: list[str], base: str, extra: dict,
              keep: Callable = lambda file, found: None, stop: Callable = lambda: False) -> tuple[list[dict], list[str]]:
        """Reads a change file by file. Returns what looks broken, [{file, line, what, evidence, confidence}], and the files that it
        really finished: a session that crashed, ran out of time or gave no answer doesn't count as read. `keep` hears of each at once."""
        out, t0, n, read = [], time.time(), 0, []
        for f in files:
            if stop() or time.time() - t0 > int(self.c["MUSE_AUDIT_SECONDS"]) or not self.up():
                break
            d = self.git(wt, "diff", "-U4", base, "HEAD", "--", f).stdout
            d = f"The change in this file (complete):\n```diff\n{d}\n```" if len(d) < 24000 else f"The change is long ({d.count(chr(10))} lines): read it in parts."
            res = self.run(wt, run, f"{name}-{n}", self.prompt("audit-merge" if "target" in extra else "audit", file=f, base=base, diff=d, **extra),
                           write=False, timeout=int(self.c["MUSE_FILE_TIMEOUT"]))
            n += 1
            a = self.answer(res)
            if a is None or not isinstance(a.get("findings"), list):
                continue
            read.append(f)
            new = [{"file": f, **{k: x.get(k) for k in ("line", "what", "evidence", "confidence")}} for x in a["findings"][:5]
                   if isinstance(x, dict) and x.get("what") and x.get("confidence") in ("high", "medium")]
            out += new
            keep(f, new)
        self.h.log(f"muse audit {name}: {len(read)} of {len(files)} files read, {len(out)} findings, {int(time.time() - t0)}s")
        return out, read

    # ------------------------------------------------------------ an upstream merge

    def conflicts(self, wt: Path) -> list[str]:
        return [x for x in self.git(wt, "diff", "--name-only", "--diff-filter=U").stdout.splitlines() if x]

    def changed(self, wt: Path) -> set[str]:
        return set(self.git(wt, "diff", "--name-only").stdout.splitlines())

    def merge(self, wt: Path, run: Path, name: str, base: str, target: str) -> dict:
        """Starts the merge and settles the small conflicts, one file per session. Leaves the merge in progress.
        Returns {"resolved": {file: note}, "left": [file]}; what is left, generated files and moved files are Claude's."""
        if self.git(wt, "rev-parse", "-q", "--verify", "MERGE_HEAD").returncode != 0:
            self.git(wt, "-c", "merge.conflictStyle=diff3", "merge", "--no-ff", "--no-commit", target)
        done, t0 = {}, time.time()
        anc = self.git(wt, "merge-base", base, target).stdout.strip()[:12]
        for i, f in enumerate(self.conflicts(wt)):
            p = wt / f
            if time.time() - t0 > int(self.c["MUSE_MERGE_SECONDS"]) or not self.up():
                break
            try:
                s = p.read_text()
            except Exception:
                continue
            hunks = CONFLICT.findall(s)
            if not hunks or "/generated/" in f or f.startswith("assets/") or f.endswith((".lock", ".json")) or max(h.count("\n") for h in hunks) > int(self.c["MUSE_HUNK_LINES"]):
                continue
            others = self.changed(wt)
            res = self.run(wt, run, f"{name}-{i}", self.prompt("conflict", file=f, base=base, target=target, ancestor=anc, n=len(hunks)),
                           timeout=int(self.c["MUSE_FILE_TIMEOUT"]))
            a = self.answer(res) or {}
            now = p.read_text() if p.exists() else ""
            for other in self.changed(wt) - others - {f}:  # one file per session: anything else it touched goes back
                self.git(wt, "checkout", "--", other)
            if a.get("resolved") is True and now and not MARKER.search(now):
                self.git(wt, "add", "--", f)
                done[f] = str(a.get("note") or "")[:300]
            else:  # back to the untouched conflict
                self.git(wt, "checkout", "--conflict=diff3", "--", f)
        left = self.conflicts(wt)
        self.h.log(f"muse merge {name}: {len(done)} files settled, {len(left)} left, {int(time.time() - t0)}s")
        return {"resolved": done, "left": left}
