#!/usr/bin/env python3
"""PumpkinPie autopilot: plan -> parallel Claude Code workers -> gate -> review -> merge -> repeat.

The supervisor is deliberately dumb and deterministic. Claude decides what to build and builds
it; this file decides nothing about code. It only moves branches, runs the gate, compares the
result with the baseline, and refuses anything that regresses. See README.md beside this file.
"""
from __future__ import annotations

import argparse
import datetime as dt
import fnmatch
import json
import os
import re
import shutil
import subprocess
import sys
import threading
import time
import urllib.request
from pathlib import Path

INSTALL = Path(__file__).resolve().parent
CONF = Path(os.environ.get("PP_CONFIG", "/etc/pumpkinpie-autopilot/config.env"))

DEFAULTS = {
    "PP_ROOT": "/srv/pumpkinpie",
    "WORKER_USER": "ppwork",
    "INTEGRATION_BRANCH": "autopilot",
    "MODEL": "claude-opus-5-5",
    "EFFORT": "medium",
    "LANES": "2",
    "WORKER_JOBS": "6",
    "GATE_JOBS": "8",
    "SESSION_TIMEOUT": "10800",
    "MAX_REPAIRS": "2",
    "REVIEW": "1",
    "PUSH": "1",
    "PROMOTE": "1",
    "PROMOTE_HOUR": "4",
    "AUTH_MODE": "subscription",  # or "api"
    "DAILY_BUDGET_USD": "0",       # required (>0) in api mode; optional ceiling on the estimate otherwise
    "PER_RUN_BUDGET_USD": "0",
    # Daily cap measured on the plan's own weekly usage meter (subscription only): the autopilot may
    # raise the weekly meter by at most this many percentage points per local day. 0 = off.
    "DAILY_CAP_POINTS": "0",
    "USD_PER_POINT": "20",      # starting guess for API-price dollars per weekly point; learned as it runs
    "WEEKLY_STOP_AT": "0.95",   # never start a session once the weekly meter is this full
    "PROBE_MODEL": "claude-haiku-5-5",
    "LIMIT_SLEEP": "1800",
    "FRUITLESS_WAVES": "4",
    "FRUITLESS_SLEEP": "21600",
    "NTFY_URL": "",
    "NTFY_TOKEN_FILE": "/etc/pumpkinpie-autopilot/ntfy.token",
    "STUB": "0",
    # Catch the fork up with upstream in steps: lane 0 of every wave merges the next
    # UPSTREAM_STEP upstream commits until nothing is left. A rejected step is retried at half size.
    "UPSTREAM_SYNC": "0",
    "UPSTREAM_URL": "https://github.com/Pumpkin-MC/Pumpkin.git",
    "UPSTREAM_STEP": "40",
    "SYNC_MAX_REPAIRS": "4",
    "SYNC_SESSION_TIMEOUT": "21600",
    # Cargo never deletes what it built for older code. Between waves a build cache larger than CACHE_MAX_GB is
    # emptied, and while less than MIN_FREE_GB is free on the disk, so are the others, the largest first. 0 = off.
    "CACHE_MAX_GB": "80",
    "MIN_FREE_GB": "150",
}
PROTECTED = ["tools/autopilot/*", ".github/*", ".claude/*", "tools/run-tests.sh", "tools/clippy-gate.*"]
LIMIT_RE = re.compile(r"usage limit|session limit|weekly limit|rate.?limit|limit (reached|will reset|resets)|overloaded|credit balance", re.I)
AUTH_RE = re.compile(r"authentication|invalid api key|not logged in|oauth|401|please run /login", re.I)
TASK_SCHEMA = {"type": "object", "required": ["tasks"], "properties": {"tasks": {"type": "array", "items": {
    "type": "object", "required": ["id", "title", "subsystem", "detail", "acceptance"], "properties": {
        "id": {"type": "string"}, "title": {"type": "string"}, "subsystem": {"type": "string"},
        "detail": {"type": "string"}, "acceptance": {"type": "string"}}}}}}
VERDICT_SCHEMA = {"type": "object", "required": ["verdict", "reasons"], "properties": {
    "verdict": {"type": "string", "enum": ["approve", "reject"]},
    "reasons": {"type": "array", "items": {"type": "string"}},
    "notes": {"type": "array", "items": {"type": "string"}}}}


class LimitHit(Exception):
    pass


class NeedsHuman(Exception):
    pass


class BudgetExhausted(Exception):
    pass


def load_cfg() -> dict:
    cfg = dict(DEFAULTS)
    if CONF.exists():
        for line in CONF.read_text().splitlines():
            line = line.strip()
            if line and not line.startswith("#") and "=" in line:
                k, v = line.split("=", 1)
                cfg[k.strip()] = v.strip().strip('"').strip("'")
    return cfg


C = load_cfg()
ROOT = Path(C["PP_ROOT"])
REPO, WT, STATE = ROOT / "repo", ROOT / "wt", ROOT / "state"
INTEG = C["INTEGRATION_BRANCH"]
LOCK = threading.Lock()


def now() -> str:
    return dt.datetime.now().astimezone().isoformat(timespec="seconds")


def log(msg: str) -> None:
    line = f"{now()} {msg}"
    print(line, flush=True)
    with LOCK:
        (STATE / "logs").mkdir(parents=True, exist_ok=True)
        with open(STATE / "logs" / "autopilot.log", "a") as f:
            f.write(line + "\n")


def notify(title: str, body: str = "", priority: int = 3) -> None:
    log(f"NOTIFY[{priority}] {title} :: {body[:300]}")
    if not C["NTFY_URL"]:
        return
    try:
        hdr = {"Title": f"PumpkinPie autopilot: {title}", "Priority": str(priority)}
        tf = Path(C["NTFY_TOKEN_FILE"])
        if tf.is_file():
            hdr["Authorization"] = "Bearer " + tf.read_text().strip()
        req = urllib.request.Request(C["NTFY_URL"], data=body.encode() or b"-", headers=hdr)
        urllib.request.urlopen(req, timeout=10)
    except Exception as e:  # notification failure must never stop the loop
        log(f"notify failed: {e}")


def sh(cmd: list[str], cwd: Path | None = None, check: bool = True, timeout: int | None = None,
       env: dict | None = None) -> subprocess.CompletedProcess:
    p = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, timeout=timeout,
                       env={**os.environ, **(env or {})})
    if check and p.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} -> {p.returncode}\n{p.stdout[-2000:]}\n{p.stderr[-2000:]}")
    return p


def as_worker(cmd: list[str], cwd: Path | None = None, check: bool = True, timeout: int | None = None,
              env: dict | None = None) -> subprocess.CompletedProcess:
    """Everything that executes repository code or edits a worktree runs as the unprivileged worker."""
    envs = [f"{k}={v}" for k, v in {"PP_ROOT": str(ROOT), **(env or {})}.items()]
    return sh(["sudo", "-n", "-H", "-u", C["WORKER_USER"], "env", *envs, *cmd], cwd=cwd, check=check, timeout=timeout)


def git(*a: str, cwd: Path = REPO, check: bool = True) -> str:
    return sh(["git", *a], cwd=cwd, check=check).stdout.strip()


def wgit(wt: Path, *a: str, check: bool = True) -> subprocess.CompletedProcess:
    return as_worker(["git", "-C", str(wt), *a], check=check)


def jload(p: Path, default):
    try:
        return json.loads(p.read_text())
    except Exception:
        return default


def jdump(p: Path, obj) -> None:
    p.parent.mkdir(parents=True, exist_ok=True)
    tmp = p.with_suffix(p.suffix + ".tmp")
    tmp.write_text(json.dumps(obj, indent=1, sort_keys=True) + "\n")
    tmp.replace(p)


def ledger(**row) -> None:
    row["ts"] = now()
    with LOCK, open(STATE / "ledger.jsonl", "a") as f:
        f.write(json.dumps(row, sort_keys=True) + "\n")


def ledger_tail(n: int = 30) -> list[dict]:
    p = STATE / "ledger.jsonl"
    if not p.exists():
        return []
    return [json.loads(x) for x in p.read_text().splitlines()[-n:] if x.strip()]


# ---------------------------------------------------------------- spend

def spend_today() -> float:
    return float(jload(STATE / "spend.json", {}).get(dt.date.today().isoformat(), 0.0))


def add_spend(usd: float) -> None:
    with LOCK:
        s = jload(STATE / "spend.json", {})
        k = dt.date.today().isoformat()
        s[k] = round(float(s.get(k, 0.0)) + usd, 4)
        jdump(STATE / "spend.json", s)


def budget_left() -> bool:
    cap = float(C["DAILY_BUDGET_USD"] or 0)
    return cap <= 0 or spend_today() < cap


# ---------------------------------------------------------------- plan usage cap

USAGE_LOCK = threading.Lock()


def probe_usage() -> dict | None:
    """Read the plan's usage windows (fractions 0..1) from one tiny Claude call; None if unavailable."""
    p = as_worker([str(INSTALL / "usage-probe.sh")], check=False, timeout=180, env={"PROBE_MODEL": C["PROBE_MODEL"]})
    w: dict = {}
    for line in p.stdout.splitlines():
        try:
            m = json.loads(line)
        except Exception:
            continue
        if m.get("type") == "rate_limit_event":
            info = m.get("rate_limit_info") or {}
            for k, v in (info.get("unifiedWindows") or {}).items():
                if isinstance(v, dict) and v.get("utilization") is not None:
                    w[k] = float(v["utilization"])
            if info.get("rateLimitType") and info.get("utilization") is not None:
                w.setdefault(info["rateLimitType"], float(info["utilization"]))
        elif m.get("type") == "result":
            add_spend(float(m.get("total_cost_usd") or 0))
    return w or None


def usage_state(refresh: bool = False) -> dict:
    today = dt.date.today().isoformat()
    u = jload(STATE / "usage.json", {})
    if not (refresh or u.get("day") != today or time.time() - float(u.get("probed_at", 0)) > 900):
        return u
    w = probe_usage()
    with USAGE_LOCK:
        u = jload(STATE / "usage.json", {})
        if w and "seven_day" in w:
            cur = w["seven_day"]
            if u.get("day") != today or cur < float(u.get("start", cur)):  # new day, or the weekly window reset
                u.update(day=today, start=cur, notified=False)
            last = float(u.get("last", cur))
            delta = (cur - last) * 100
            spent = float(u.get("cost_since_probe", 0.0))
            if delta >= 1 and spent > 0:  # learn how many API-price dollars one weekly point is
                old = float(u.get("usd_per_point", C["USD_PER_POINT"]))
                u["usd_per_point"] = round(0.7 * old + 0.3 * (spent / delta), 2)
                u["cost_since_probe"] = 0.0
            elif delta < 0:
                u["cost_since_probe"] = 0.0
            u.update(last=cur, windows=w, probed_at=time.time(), probe_failed=False)
        else:
            u.update(probed_at=time.time(), probe_failed=True)
        jdump(STATE / "usage.json", u)
    return u


def cap_left() -> float | None:
    """Weekly-meter points the autopilot may still use today; None when no cap applies or it cannot be measured."""
    cap = float(C["DAILY_CAP_POINTS"] or 0)
    if cap <= 0 or C["AUTH_MODE"] != "subscription":
        return None
    u = usage_state()
    if "last" not in u:
        return None
    upp = float(u.get("usd_per_point", C["USD_PER_POINT"]))
    used = (float(u["last"]) - float(u.get("start", u["last"]))) * 100 + float(u.get("cost_since_probe", 0.0)) / upp
    left = cap - used
    if float(u["last"]) >= float(C["WEEKLY_STOP_AT"]):
        left = min(left, 0.0)
    return left


def note_cost(usd: float) -> None:
    if float(C["DAILY_CAP_POINTS"] or 0) <= 0:
        return
    with USAGE_LOCK:
        u = jload(STATE / "usage.json", {})
        u["cost_since_probe"] = round(float(u.get("cost_since_probe", 0.0)) + usd, 4)
        jdump(STATE / "usage.json", u)


# ---------------------------------------------------------------- claude sessions

def claude(cwd: Path, run: Path, name: str, prompt: str, extra: list[str] | None = None,
           timeout: str | None = None, budgeted: bool = True) -> dict:
    run.mkdir(parents=True, exist_ok=True)
    os.chmod(run, 0o2775)
    pf, rf = run / f"{name}.prompt.md", run / f"{name}.result.json"
    pf.write_text(prompt)
    args = ["--model", C["MODEL"], "--effort", C["EFFORT"], *(extra or [])]
    per_run = float(C["PER_RUN_BUDGET_USD"] or 0)
    left = cap_left() if budgeted else None
    if left is not None:
        if left < 0.5:
            raise BudgetExhausted(f"daily cap of {C['DAILY_CAP_POINTS']} weekly points reached")
        # Each session may spend its lane's share of what is left today; the plan meter is re-read after it.
        upp = float(jload(STATE / "usage.json", {}).get("usd_per_point", C["USD_PER_POINT"]))
        share = max(1.0, left * upp / max(1, int(C["LANES"])))
        per_run = min(per_run, share) if per_run > 0 else share
    if per_run > 0:
        args += ["--max-budget-usd", f"{per_run:.2f}"]
    t0 = time.time()
    p = as_worker([str(INSTALL / "run-claude.sh"), str(cwd), str(rf), str(pf), *args], check=False,
                  env={"WORKER_JOBS": C["WORKER_JOBS"], "SESSION_TIMEOUT": timeout or C["SESSION_TIMEOUT"]})
    res = jload(rf, None)
    if not isinstance(res, dict):
        err = (rf.with_suffix(".json.err").read_text()[-1500:] if rf.with_suffix(".json.err").exists() else "") + p.stderr[-500:]
        res = {"is_error": True, "result": f"no JSON result (exit {p.returncode}): {err}"}
    res["_seconds"] = int(time.time() - t0)
    cost = float(res.get("total_cost_usd") or 0)
    add_spend(cost)
    note_cost(cost)
    text = str(res.get("result") or "")
    u = usage_state(refresh=True) if left is not None else {}
    log(f"session {name}: exit={p.returncode} error={bool(res.get('is_error'))} turns={res.get('num_turns')} "
        f"cost~${cost:.2f} {res['_seconds']}s" + (f" weekly={float(u.get('last', 0)) * 100:.0f}%" if u.get("last") is not None else ""))
    if "budget" in str(res.get("subtype") or ""):
        raise BudgetExhausted(f"session {name} stopped at its share of today's cap")
    if res.get("is_error"):
        if LIMIT_RE.search(text):
            raise LimitHit(text[:300])
        if AUTH_RE.search(text):
            raise NeedsHuman(f"Claude sign-in failed: {text[:300]}")
    return res


# ---------------------------------------------------------------- git plumbing

def prep_wt(name: str, ref: str, branch: str | None = None) -> Path:
    wt = WT / name
    if not (wt / ".git").exists():
        as_worker(["git", "-C", str(REPO), "worktree", "prune"])
        as_worker(["git", "-C", str(REPO), "worktree", "add", "--detach", str(wt), ref])
    wgit(wt, "rebase", "--abort", check=False)
    wgit(wt, "merge", "--abort", check=False)
    wgit(wt, "reset", "--hard", "-q")
    wgit(wt, "clean", "-fdxq", "-e", "/target", "-e", "/tools/parity-bot/target")
    wgit(wt, "checkout", "-q", "--detach", ref)
    if branch:
        wgit(wt, "checkout", "-q", "-B", branch, ref)
    wgit(wt, "submodule", "update", "--init", "-q", check=False)
    # Build caches live outside the worktree and survive from wave to wave. A new lane starts from
    # a copy of the baseline cache so it does not recompile every dependency from nothing.
    tname = "lane-9" if name == "base" else name
    as_worker(["bash", "-c", f"""set -e; T={ROOT}/targets
      if [ ! -d $T/{tname} ] && [ -d $T/lane-9 ] && [ {tname} != lane-9 ]; then cp -a $T/lane-9 $T/{tname}; fi
      if [ ! -d $T/bot-{tname} ] && [ -d $T/bot-lane-9 ] && [ {tname} != lane-9 ]; then cp -a $T/bot-lane-9 $T/bot-{tname}; fi
      mkdir -p $T/{tname} $T/bot-{tname}
      # `target/` in .gitignore does not match a symlink, so `git add -A` would commit the links.
      X={REPO}/.git/info/exclude; mkdir -p {REPO}/.git/info
      grep -qx /target $X 2>/dev/null || printf '/target\n/tools/parity-bot/target\n' >> $X
      [ -e {wt}/target ] || ln -s $T/{tname} {wt}/target
      [ -e {wt}/tools/parity-bot/target ] || ln -s $T/bot-{tname} {wt}/tools/parity-bot/target"""], check=False)
    return wt


def too_big(sizes: dict[str, float], free: float, most: float, low: float) -> list[str]:
    """Which build caches to empty (sizes and free space in GB): the largest first, until enough is free."""
    out = []
    for name, size in sorted(sizes.items(), key=lambda x: -x[1]):
        if size >= 1 and ((most and size > most) or (low and free < low)):
            out.append(name)
            free += size
    return out


def tidy() -> None:
    """Empty build caches that have grown too large. Only called between waves, when no lane builds.

    The folder of a lane stays: `prep_wt` fills a missing one with a copy of lane-9. A cache is renamed first, so a
    build that starts meanwhile finds an empty one and not half of an old one."""
    most, low = float(C["CACHE_MAX_GB"] or 0), float(C["MIN_FREE_GB"] or 0)
    top, old = ROOT / "targets", ROOT / "targets" / ".old"
    if not top.is_dir() or not (most or low):
        return
    try:
        as_worker(["rm", "-rf", str(old)], check=False, timeout=3600)  # left by an interrupted round
        sizes = {}
        for d in sorted(top.iterdir()):
            if (d / "debug").is_dir() and not d.is_symlink():
                r = as_worker(["du", "-sxk", str(d / "debug")], check=False, timeout=1800)
                sizes[d.name] = int((r.stdout.split() or ["0"])[0]) / 1e6
        free = shutil.disk_usage(ROOT).free / 1e9
        names = too_big(sizes, free, most, low)
        if not names:
            return
        as_worker(["mkdir", "-p", str(old)])
        for n in names:
            as_worker(["mv", "-T", str(top / n / "debug"), str(old / n)])
        as_worker(["nice", "-n", "10", "rm", "-rf", str(old)], check=False, timeout=3600)
        log(f"build caches emptied: {', '.join(f'{n} ({sizes[n]:.0f} GB)' for n in names)}; free "
            f"{free:.0f} -> {shutil.disk_usage(ROOT).free / 1e9:.0f} GB")
    except Exception as e:  # tidying must never stop the loop
        log(f"tidying the build caches failed: {e}")


def push(refspec: str) -> bool:
    if C["PUSH"] != "1":
        return False
    p = sh(["git", "push", "origin", refspec], cwd=REPO, check=False, timeout=600)
    if p.returncode != 0:
        log(f"push {refspec} failed (will retry next wave): {p.stderr.strip()[-300:]}")
    return p.returncode == 0


def sync() -> str:
    """Bring in what humans pushed; return the integration head."""
    sh(["git", "fetch", "-q", "origin"], cwd=REPO, check=False, timeout=900)
    if C["UPSTREAM_SYNC"] == "1":
        if sh(["git", "remote", "get-url", "upstream"], cwd=REPO, check=False).returncode != 0:
            git("remote", "add", "upstream", C["UPSTREAM_URL"])
            git("config", "remote.upstream.fetch", "+refs/heads/master:refs/remotes/upstream/master")
            git("config", "remote.upstream.tagOpt", "--no-tags")
        sh(["git", "fetch", "-q", "--no-recurse-submodules", "upstream"], cwd=REPO, check=False, timeout=1800)
    have = lambda r: sh(["git", "rev-parse", "-q", "--verify", r], cwd=REPO, check=False).returncode == 0
    ancestor = lambda a, b: sh(["git", "merge-base", "--is-ancestor", a, b], cwd=REPO, check=False).returncode == 0
    if not have(f"refs/heads/{INTEG}"):
        git("update-ref", f"refs/heads/{INTEG}", f"origin/{INTEG}" if have(f"origin/{INTEG}") else "origin/master")
    if have(f"origin/{INTEG}") and not ancestor(f"origin/{INTEG}", INTEG):
        if ancestor(INTEG, f"origin/{INTEG}"):
            git("update-ref", f"refs/heads/{INTEG}", f"origin/{INTEG}")
        else:
            raise NeedsHuman(f"local {INTEG} and origin/{INTEG} have diverged; reconcile by hand")
    if have("origin/master") and not ancestor("origin/master", INTEG):
        wt = prep_wt("base", INTEG)
        m = wgit(wt, "merge", "--no-edit", "origin/master", check=False)
        if m.returncode == 0:
            tip = wgit(wt, "rev-parse", "HEAD").stdout.strip()
            git("update-ref", f"refs/heads/{INTEG}", tip)
            log(f"merged origin/master into {INTEG} -> {tip[:10]}")
        else:
            wgit(wt, "merge", "--abort", check=False)
            notify("master does not merge cleanly", f"origin/master conflicts with {INTEG}; continuing without it", 4)
    head = git("rev-parse", INTEG)
    if have(f"origin/{INTEG}") and git("rev-parse", f"origin/{INTEG}") != head or not have(f"origin/{INTEG}"):
        push(f"{INTEG}:{INTEG}")
    return head


# ---------------------------------------------------------------- gate

def run_gate(wt: Path, out: Path, lane: int, env: dict | None = None) -> dict:
    if C["STUB"] == "1" and C.get("STUB_GATE") == "1":  # self-test of the merge path only
        return {"stages": {"stub": "PASS"}, "sets": {}, "passing": {}, "notes": {"tests_passed": "1"}}
    out.parent.mkdir(parents=True, exist_ok=True)
    os.chmod(out.parent, 0o2775)
    p = as_worker([str(INSTALL / "gate.sh"), str(wt), str(out), str(lane)], check=False, timeout=6 * 3600,
                  env={"GATE_JOBS": C["GATE_JOBS"], **(env or {})})
    g = jload(out / "gate.json", None)
    if not isinstance(g, dict):
        return {"stages": {"gate": "FAIL"}, "sets": {}, "passing": {}, "notes": {"error": p.stderr[-500:]}}
    return g


def regressions(base: dict, cand: dict) -> list[str]:
    out = []
    for s, v in base.get("stages", {}).items():
        c = cand.get("stages", {}).get(s, "MISSING")
        if v == "PASS" and c != "PASS":
            out.append(f"stage `{s}` was PASS on the integration branch and is {c} on this branch")
    for s, v in cand.get("stages", {}).items():
        if s not in base.get("stages", {}) and v == "FAIL":
            out.append(f"new stage `{s}` is FAIL")
    for k, items in cand.get("sets", {}).items():
        new = sorted(set(items) - set(base.get("sets", {}).get(k, [])))
        if new:
            out.append(f"newly failing in `{k}`: {', '.join(new[:40])}")
    lost = sorted(set(base.get("passing", {}).get("playtest", [])) - set(cand.get("passing", {}).get("playtest", [])))
    if lost:
        out.append(f"playability scenarios that passed before and no longer pass or exist: {', '.join(lost[:40])}")
    bp, cp = int(base.get("notes", {}).get("tests_passed", 0) or 0), int(cand.get("notes", {}).get("tests_passed", 0) or 0)
    if cp < bp:
        out.append(f"passing test count dropped from {bp} to {cp} (tests removed or no longer running)")
    return out


def baseline(head: str) -> dict:
    b = jload(STATE / "baseline.json", {})
    if b.get("sha") == head:
        return b["gate"]
    log(f"measuring baseline at {head[:10]}")
    g = run_gate(prep_wt("base", head), STATE / "gates" / f"base-{head[:10]}", 9)
    jdump(STATE / "baseline.json", {"sha": head, "gate": g, "ts": now()})
    log(f"baseline: {json.dumps(g.get('stages'), sort_keys=True)}")
    return g


def gate_tail(out: Path, n: int = 60) -> str:
    chunks = []
    for name in ("fmt.log", "clippy.log", "test.log", "build.log", "run-tests.log", "playtest.log", "differential.log"):
        f = out / name
        if f.exists():
            lines = f.read_text(errors="replace").splitlines()
            chunks.append(f"--- {name} (last {min(n, len(lines))} lines; full file: {f})\n" + "\n".join(lines[-n:]))
    return "\n\n".join(chunks)[-12000:]


# ---------------------------------------------------------------- planning

def task_text(t: dict) -> str:
    return f"**{t['title']}** (subsystem: {t.get('subsystem', '?')})\n\n{t['detail']}\n\nAcceptance: {t['acceptance']}"


def plan(head: str, base: dict, run: Path, n: int) -> list[dict]:
    q = jload(STATE / "queue.json", [])
    if len(q) >= n:
        return q
    if C["STUB"] == "1":
        return q + [{"id": f"stub-{int(time.time())}-{i}", "title": "stub task", "subsystem": f"stub{i}",
                     "detail": "pipeline self-test", "acceptance": "none"} for i in range(n - len(q))]
    prompt = (INSTALL / "prompts" / "planner.md").read_text().format(
        n=max(n * 2, 4), gate=json.dumps(base, indent=1)[:6000],
        ledger="\n".join(json.dumps({k: r.get(k) for k in ("ts", "task", "outcome", "reason")})[:600] for r in ledger_tail(40)) or "(empty)")
    res = claude(prep_wt("plan", head), run, "planner", prompt,
                 ["--json-schema", json.dumps(TASK_SCHEMA), "--disallowedTools", "Edit", "Write"])
    tasks = (res.get("structured_output") or {}).get("tasks") or []
    seen = {t["id"] for t in q}
    q += [t for t in tasks if t.get("id") and t["id"] not in seen]
    jdump(STATE / "queue.json", q)
    log(f"planner queued {len(tasks)} tasks: " + "; ".join(t["title"] for t in tasks))
    return q


# ---------------------------------------------------------------- one lane

def is_sync(t: dict) -> bool:
    return t.get("kind") == "upstream-sync"


def sync_step(new: int | None = None) -> int:
    st = jload(STATE / "upstream.json", {})
    if new is not None:
        st["step"] = max(1, new)
        jdump(STATE / "upstream.json", st)
    return int(st.get("step") or C["UPSTREAM_STEP"])


def sync_task(head: str) -> dict | None:
    """The next slice of upstream history to merge, or None when the fork is level."""
    if C["UPSTREAM_SYNC"] != "1" or sh(["git", "rev-parse", "-q", "--verify", "upstream/master"], cwd=REPO, check=False).returncode != 0:
        return None
    base = git("merge-base", head, "upstream/master", check=False)
    todo = git("rev-list", "--first-parent", "--reverse", f"{head}..upstream/master").split()
    if not base or not todo:
        return None
    step = min(sync_step(), len(todo))
    target = todo[step - 1]
    return {"id": f"upstream-{target[:12]}", "kind": "upstream-sync", "subsystem": "upstream-sync", "target": target,
            "base": base, "step": step, "behind": len(todo),
            "title": f"Merge upstream Pumpkin up to {target[:10]} ({step} of {len(todo)} commits behind)",
            "detail": (f"Merge upstream commit {target} into the fork with a real merge commit, resolving conflicts so that "
                       "layout follows upstream and behaviour follows vanilla. Reviewer: this is an upstream merge; judge the "
                       "conflict resolutions (`git show --remerge-diff` on the merge commit) and the fix-up commits after it, "
                       "not upstream's own commits. Reject if fork behaviour or tests were dropped to make the merge easier."),
            "acceptance": f"`git merge-base --is-ancestor {target} HEAD` succeeds and the gate shows no regression."}


def merging(wt: Path) -> bool:
    return wgit(wt, "rev-parse", "-q", "--verify", "MERGE_HEAD", check=False).returncode == 0


def pend_load() -> list[dict]:
    return jload(STATE / "pending.json", [])


def pend_set(lane: int, **kw) -> None:
    with LOCK:
        p = pend_load()
        for it in p:
            if it["lane"] == lane:
                it.update(kw)
        jdump(STATE / "pending.json", p)


def pend_drop(lane: int) -> None:
    with LOCK:
        jdump(STATE / "pending.json", [it for it in pend_load() if it["lane"] != lane])


RESUME_REASON = ("Your previous session on this task stopped before it finished (today's usage cap, a usage limit or a "
                 "restart interrupted it). Continue from the current state of this worktree and branch: do not start over "
                 "and do not discard anything already committed or staged. Finish the task as it describes.")


def slug(s: str) -> str:
    return re.sub(r"[^a-z0-9]+", "-", s.lower()).strip("-")[:40] or "task"


def work(lane: int, task: dict, head: str, run: Path, out: dict, resume: dict | None = None) -> None:
    if resume and resume.get("branch") and sh(["git", "rev-parse", "-q", "--verify", f"refs/heads/{resume['branch']}"],
                                              cwd=REPO, check=False).returncode == 0:
        branch = resume["branch"]
        out.update(branch=branch, cost=0.0)
        try:
            wt = WT / f"lane-{lane}"
            if wgit(wt, "rev-parse", "--abbrev-ref", "HEAD", check=False).stdout.strip() != branch and not merging(wt):
                wgit(wt, "checkout", "-q", branch)
            if resume.get("stage") == "integrate":  # the worker had finished; only the gate and review remain
                return
            res = claude(wt, run, f"lane{lane}-resume", (INSTALL / "prompts" / "repair.md").read_text().format(
                branch=branch, task=task_text(task), reason=RESUME_REASON),
                timeout=C["SYNC_SESSION_TIMEOUT"] if is_sync(task) else None)
            out["cost"] = float(res.get("total_cost_usd") or 0)
            out["summary"] = str(res.get("result") or "")[-3000:]
            pend_set(lane, stage="integrate")
        except Exception as e:
            out["error"] = e
        return
    branch = f"auto/{dt.datetime.now():%Y%m%d-%H%M}-l{lane}-{slug(task['title'])}"
    out.update(branch=branch, cost=0.0)
    try:
        wt = prep_wt(f"lane-{lane}", head, branch)
        pend_set(lane, branch=branch)
        if C["STUB"] == "1":
            as_worker(["bash", "-c", f"cd {wt} && echo 'stub {branch}' >> docs/autopilot-selftest-{lane}.txt && git add -A && "
                       "git -c user.name=autopilot-selftest -c user.email=selftest@localhost commit -qm 'selftest: stub commit'"])
            return
        if is_sync(task):
            prompt = (INSTALL / "prompts" / "sync.md").read_text().format(
                target=task["target"], base=task["base"], step=task["step"], behind=task["behind"], branch=branch)
        else:
            prompt = (INSTALL / "prompts" / "worker.md").read_text().format(task=task_text(task), branch=branch)
        res = claude(wt, run, f"lane{lane}-worker", prompt, timeout=C["SYNC_SESSION_TIMEOUT"] if is_sync(task) else None)
        out["cost"] = float(res.get("total_cost_usd") or 0)
        out["summary"] = str(res.get("result") or "")[-3000:]
        pend_set(lane, stage="integrate")
    except Exception as e:  # surfaced by the caller; a thread must not die silently
        out["error"] = e


def protected_touched(wt: Path, head: str, sync: bool = False) -> list[str]:
    files = wgit(wt, "diff", "--name-only", f"{head}...HEAD").stdout.split()
    pats = [p for p in PROTECTED if not (sync and p == ".github/*")]  # upstream's own CI changes ride in with a merge
    return [f for f in files if any(fnmatch.fnmatch(f, pat) for pat in pats)]


def integrate(lane: int, task: dict, info: dict, run: Path) -> bool:
    wt, branch = WT / f"lane-{lane}", info["branch"]
    row = dict(wave=run.name, lane=lane, task=task["title"], task_id=task["id"], branch=branch, cost=info.get("cost", 0.0))
    sync = is_sync(task)
    repairs = int(C["SYNC_MAX_REPAIRS"] if sync else C["MAX_REPAIRS"])

    def settle(merged: bool) -> None:  # a merged slice restores the step size, a failed one halves it
        if not sync:
            return
        if merged:
            sync_step(int(C["UPSTREAM_STEP"]))
        else:
            if task["step"] == 1:
                notify("upstream sync is stuck", f"could not merge the single upstream commit {task['target'][:10]}", 4)
            wgit(wt, "merge", "--abort", check=False)
            sync_step(task["step"] // 2)

    reviewed = None
    for attempt in range(repairs + 1):
        head = git("rev-parse", INTEG)
        unfinished = merging(wt)
        if not unfinished and wgit(wt, "status", "--porcelain").stdout.strip():
            wgit(wt, "stash", "-u", "-q", check=False)  # uncommitted leftovers are not part of the candidate
        tip = wgit(wt, "rev-parse", "HEAD").stdout.strip()
        reason = None
        if unfinished:
            left = len(wgit(wt, "diff", "--name-only", "--diff-filter=U").stdout.split())
            reason = (f"The merge is still in progress ({left} files with unresolved conflicts). Continue it from the current "
                      "state: resolve what is left by the rules in the task, commit the merge, then make the workspace build "
                      "and the tests pass. Do not abort and do not start over.")
        elif tip == head or not wgit(wt, "rev-list", f"{head}..HEAD").stdout.strip():
            settle(False)
            ledger(**row, outcome="nochange", reason=info.get("summary", "")[-600:])
            log(f"lane {lane}: no commits")
            return False
        bad = [] if reason else protected_touched(wt, head, sync)
        if bad:
            settle(False)
            ledger(**row, outcome="rejected", reason=f"touched protected paths: {bad}")
            log(f"lane {lane}: REJECTED, touched protected paths {bad}")
            return False
        if not reason and sync and wgit(wt, "merge-base", "--is-ancestor", task["target"], "HEAD", check=False).returncode != 0:
            reason = (f"Upstream commit {task['target']} is not an ancestor of HEAD, so this is not a merge of upstream. "
                      f"Redo it with `git merge --no-ff {task['target']}`; do not rebase, squash or cherry-pick.")
        if not reason and wgit(wt, "merge-base", "--is-ancestor", head, "HEAD", check=False).returncode != 0:
            if sync:  # a rebase would flatten the merge commit; bring the integration branch in instead
                if wgit(wt, "merge", "--no-edit", head, check=False).returncode != 0:
                    reason = (f"The integration branch moved to {head} and `git merge {head}` has conflicts, now in "
                              "progress in the worktree. Resolve them and commit.")
            elif wgit(wt, "rebase", head, check=False).returncode != 0:
                wgit(wt, "rebase", "--abort", check=False)
                reason = (f"The integration branch moved to {head}. `git rebase {head}` hit conflicts. "
                          f"Run that rebase yourself, resolve every conflict correctly, and finish it.")
        if not reason:
            gout = STATE / "gates" / f"{run.name}-lane{lane}-a{attempt}"
            g = run_gate(wt, gout, lane)
            regs = regressions(baseline(head), g)
            log(f"lane {lane} attempt {attempt}: gate {json.dumps(g.get('stages'), sort_keys=True)} regressions={len(regs)}")
            if regs:
                reason = "The merge gate found regressions:\n- " + "\n- ".join(regs) + "\n\nLog tails:\n" + gate_tail(gout)
        tip = wgit(wt, "rev-parse", "HEAD").stdout.strip()
        if not reason and C["REVIEW"] == "1" and C["STUB"] != "1" and reviewed != tip:
            rv = claude(wt, run, f"lane{lane}-review{attempt}",
                        (INSTALL / "prompts" / "reviewer.md").read_text().format(base=head, task=task_text(task)),
                        ["--json-schema", json.dumps(VERDICT_SCHEMA), "--disallowedTools", "Edit", "Write"])
            row["cost"] += float(rv.get("total_cost_usd") or 0)
            v = rv.get("structured_output") or {}
            if v.get("verdict") == "approve":
                reviewed = tip
                row["review_notes"] = v.get("notes", [])[:10]
            else:  # no verdict counts as a rejection: fail closed
                reason = "An independent reviewer rejected the change:\n- " + "\n- ".join(v.get("reasons") or ["reviewer returned no verdict"])
        if not reason:
            git("update-ref", f"refs/heads/{INTEG}", tip, head)
            jdump(STATE / "baseline.json", {"sha": tip, "gate": g, "ts": now()})
            n = len(wgit(wt, "rev-list", f"{head}..HEAD").stdout.split())
            pushed = push(f"{INTEG}:{INTEG}")
            settle(True)
            ledger(**row, outcome="merged", commits=n, sha=tip, pushed=pushed, attempts=attempt + 1)
            log(f"lane {lane}: MERGED {n} commits -> {tip[:10]} ({task['title']})")
            return True
        if attempt == repairs or C["STUB"] == "1":
            settle(False)
            ledger(**row, outcome="rejected", reason=reason[:1500], attempts=attempt + 1)
            log(f"lane {lane}: REJECTED after {attempt + 1} attempts: {reason[:200]}")
            return False
        rp = claude(wt, run, f"lane{lane}-repair{attempt}", (INSTALL / "prompts" / "repair.md").read_text().format(
            branch=branch, task=task_text(task), reason=reason),
            timeout=C["SYNC_SESSION_TIMEOUT"] if sync else None)
        row["cost"] += float(rp.get("total_cost_usd") or 0)
    return False


# ---------------------------------------------------------------- waves

def wave() -> int:
    stamp = f"w{dt.datetime.now():%Y%m%d-%H%M%S}"
    run = STATE / "runs" / stamp
    head = sync()
    base = baseline(head)
    pend = sorted(pend_load(), key=lambda it: it["lane"])
    if pend:  # finish what an earlier wave started before planning anything new
        picked, lane_ids, resumes = [it["task"] for it in pend], [it["lane"] for it in pend], pend
        log(f"wave {stamp} at {head[:10]} resumes: " + " | ".join(f"lane {it['lane']} ({it['stage']}) {it['task']['title']}" for it in pend))
    else:
        lanes = int(C["LANES"])
        st = sync_task(head)
        q = plan(head, base, run, lanes - (1 if st else 0)) if lanes > (1 if st else 0) else jload(STATE / "queue.json", [])
        picked, used = ([st], {"upstream-sync"}) if st else ([], set())
        for t in q:  # one task per subsystem per wave, so lanes do not collide
            if t.get("subsystem") not in used and len(picked) < lanes:
                picked.append(t)
                used.add(t.get("subsystem"))
        jdump(STATE / "queue.json", [t for t in q if t not in picked and not is_sync(t)])
        if not picked:
            log("planner produced no tasks")
            return 0
        lane_ids, resumes = list(range(len(picked))), [None] * len(picked)
        jdump(STATE / "pending.json", [{"lane": i, "task": t, "branch": None, "stage": "work"} for i, t in enumerate(picked)])
        log(f"wave {stamp} at {head[:10]}: " + " | ".join(t["title"] for t in picked))
    infos = [dict() for _ in picked]
    threads = [threading.Thread(target=work, args=(lane_ids[k], t, head, run, infos[k], resumes[k]))
               for k, t in enumerate(picked)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    merged, deferred = 0, None
    for k, t in enumerate(picked):
        i = lane_ids[k]
        err = infos[k].get("error")
        if isinstance(err, (LimitHit, NeedsHuman, BudgetExhausted)):
            deferred = deferred or err  # still integrate whatever the other lanes finished; this one stays pending
            continue
        if err:
            ledger(wave=stamp, lane=i, task=t["title"], task_id=t["id"], outcome="error", reason=str(err)[:800])
            log(f"lane {i}: error {err}")
            pend_drop(i)
            continue
        try:
            merged += integrate(i, t, infos[k], run)
            pend_drop(i)
        except (LimitHit, NeedsHuman, BudgetExhausted) as e:
            deferred = deferred or e
            ledger(wave=stamp, lane=i, task=t["title"], task_id=t["id"], outcome="deferred", reason=str(e)[:300],
                   branch=infos[k].get("branch"))
    write_status()
    if deferred:
        raise deferred
    return merged


def promote() -> None:
    if C["PROMOTE"] != "1" or C["PUSH"] != "1" or dt.datetime.now().hour != int(C["PROMOTE_HOUR"]):
        return
    st = jload(STATE / "promote.json", {})
    head = git("rev-parse", INTEG)
    if st.get("date") == dt.date.today().isoformat() or git("rev-parse", "origin/master") == head:
        return
    log(f"nightly qualification of {head[:10]}")
    g = run_gate(prep_wt("base", head), STATE / "gates" / f"qualify-{head[:10]}", 9,
                 {"GATE_BOT_SECONDS": "300", "GATE_FUZZ_SECONDS": "120"})
    regs = regressions(baseline(head), g)
    must = [s for s in ("fmt", "clippy", "tests", "build", "rt:server-boot", "rt:parity-bot", "rt:fuzzer-run")
            if g.get("stages", {}).get(s) != "PASS"]
    ok = not regs and not must and push(f"{INTEG}:master")
    jdump(STATE / "promote.json", {"date": dt.date.today().isoformat(), "sha": head, "promoted": ok, "regressions": regs, "not_pass": must})
    ledger(outcome="promoted" if ok else "not-promoted", sha=head, reason="; ".join(regs + [f"{s} not PASS" for s in must])[:800])
    notify("master promoted" if ok else "master NOT promoted", f"{head[:10]} " + "; ".join(regs + must)[:300], 3 if ok else 4)


def write_status() -> dict:
    rows = ledger_tail(2000)
    day = dt.date.today().isoformat()
    today = [r for r in rows if r.get("ts", "").startswith(day)]
    base = jload(STATE / "baseline.json", {})
    s = {"ts": now(), "integration_head": base.get("sha"), "stages": base.get("gate", {}).get("stages"),
         "failing": {k: len(v) for k, v in base.get("gate", {}).get("sets", {}).items()},
         "playtest_passing": len(base.get("gate", {}).get("passing", {}).get("playtest", [])),
         "today": {o: sum(1 for r in today if r.get("outcome") == o) for o in ("merged", "rejected", "nochange", "error", "deferred")},
         "all_time_merged": sum(1 for r in rows if r.get("outcome") == "merged"),
         "spend_today_usd_estimate": spend_today(), "queue": [t["title"] for t in jload(STATE / "queue.json", [])],
         "plan_usage": {k: jload(STATE / "usage.json", {}).get(k) for k in ("day", "start", "last", "usd_per_point", "windows")},
         "daily_cap_points": float(C["DAILY_CAP_POINTS"] or 0), "cap_left_points": cap_left(),
         "pending": [f"lane {it['lane']} ({it['stage']}): {it['task']['title']}" for it in pend_load()],
         "stopped": (STATE / "STOP").exists(), "last": rows[-5:]}
    jdump(STATE / "status.json", s)
    return s


def loop() -> None:
    fruitless = 0
    if C["AUTH_MODE"] == "api" and float(C["DAILY_BUDGET_USD"] or 0) <= 0:
        sys.exit("AUTH_MODE=api needs DAILY_BUDGET_USD set to the most you are willing to spend per day")
    notify("started", f"lanes={C['LANES']} model={C['MODEL']} effort={C['EFFORT']}", 2)
    while True:
        if (STATE / "STOP").exists():
            log("STOP file present; idle")
            time.sleep(60)
            continue
        if not budget_left():
            log(f"daily budget reached (~${spend_today():.2f}); sleeping until tomorrow")
            time.sleep(900)
            continue
        left = cap_left()
        if left is not None and left < 0.5:
            u = jload(STATE / "usage.json", {})
            if not u.get("notified"):
                notify("daily cap reached", f"weekly meter {float(u.get('last', 0)) * 100:.0f}%; paused until tomorrow", 2)
                with USAGE_LOCK:
                    u = jload(STATE / "usage.json", {})
                    u["notified"] = True
                    jdump(STATE / "usage.json", u)
            write_status()
            time.sleep(1800)
            continue
        try:
            tidy()
            promote()
            merged = wave()
            fruitless = 0 if merged else fruitless + 1
            if fruitless >= int(C["FRUITLESS_WAVES"]):
                notify("no progress", f"{fruitless} waves in a row merged nothing; pausing {int(C['FRUITLESS_SLEEP']) // 3600} h", 4)
                fruitless = 0
                time.sleep(int(C["FRUITLESS_SLEEP"]))
        except BudgetExhausted as e:
            log(f"{e}; work in progress is kept and resumes when the cap allows")
            time.sleep(60)
        except LimitHit as e:
            log(f"usage limit: {e}; sleeping {C['LIMIT_SLEEP']} s")
            time.sleep(int(C["LIMIT_SLEEP"]))
        except NeedsHuman as e:
            notify("needs you", str(e), 5)
            (STATE / "STOP").write_text(f"{now()} {e}\n")
        except Exception as e:  # keep the service alive; repeated failures show in the log and status
            log(f"wave failed: {e!r}")
            ledger(outcome="error", reason=repr(e)[:800])
            time.sleep(300)


def doctor() -> int:
    ok = True
    def chk(name, cond, hint=""):
        nonlocal ok
        ok &= bool(cond)
        print(f"[{'ok' if cond else 'FAIL'}] {name}" + (f"  -> {hint}" if not cond and hint else ""))
    w = lambda c: as_worker(["bash", "-lc", c], check=False)
    chk("repo clone", (REPO / ".git").exists())
    chk("worker can run cargo", w("source ~/.cargo/env && cargo --version").returncode == 0)
    v = w("export PATH=$HOME/.local/bin:$PATH; claude --version")
    chk(f"claude CLI ({v.stdout.strip()})", v.returncode == 0, "run tools/autopilot/install.sh")
    chk("claude credential present", w("test -s /etc/pumpkinpie-autopilot/claude.env && grep -qE '^(CLAUDE_CODE_OAUTH_TOKEN|ANTHROPIC_API_KEY)=.+' /etc/pumpkinpie-autopilot/claude.env").returncode == 0,
        "pumpkinpie-autopilot login")
    chk("decompiled vanilla reference", (ROOT / "vanilla-src" / "decompiled").is_dir(), "tools/decompile-vanilla.sh as the worker")
    chk("vanilla oracle RCON", sh(["bash", "-c", "exec 3<>/dev/tcp/127.0.0.1/25576"], check=False).returncode == 0, "systemctl start pumpkinpie-oracle")
    p = sh(["git", "push", "--dry-run", "origin", "HEAD:refs/heads/autopilot-doctor-probe"], cwd=REPO, check=False, timeout=60)
    chk("push access to origin", p.returncode == 0, "add /etc/pumpkinpie-autopilot/deploy_key.pub as a write deploy key on GitHub")
    if "--live" in sys.argv:
        try:
            r = claude(prep_wt("plan", git("rev-parse", INTEG) if (REPO / ".git").exists() else "HEAD"), STATE / "runs" / "doctor", "doctor",
                       "Reply with exactly: ready", ["--max-turns", "2"], budgeted=False)
            chk(f"live Claude call ({str(r.get('result'))[:60]!r}, model usage: {list((r.get('modelUsage') or {}).keys())})", not r.get("is_error"))
        except Exception as e:
            chk(f"live Claude call: {e}", False)
    return 0 if ok else 1


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("cmd", choices=["run", "once", "status", "stop", "resume", "doctor", "baseline", "enqueue"])
    ap.add_argument("rest", nargs="*")
    a = ap.parse_args([x for x in sys.argv[1:] if x != "--live"])
    os.umask(0o002)
    STATE.mkdir(parents=True, exist_ok=True)
    if a.cmd == "run":
        loop()
    elif a.cmd == "once":
        print("merged:", wave())
    elif a.cmd == "status":
        print(json.dumps(write_status(), indent=1))
    elif a.cmd == "stop":
        (STATE / "STOP").write_text(f"{now()} stopped by hand\n")
        print("will stop before the next wave (running sessions finish first)")
    elif a.cmd == "resume":
        (STATE / "STOP").unlink(missing_ok=True)
    elif a.cmd == "doctor":
        return doctor()
    elif a.cmd == "baseline":
        (STATE / "baseline.json").unlink(missing_ok=True)
        print(json.dumps(baseline(sync()), indent=1))
    elif a.cmd == "enqueue":
        text = " ".join(a.rest)
        q = jload(STATE / "queue.json", [])
        q.insert(0, {"id": f"manual-{int(time.time())}", "title": text[:80], "subsystem": f"manual-{int(time.time())}",
                     "detail": text, "acceptance": "as described"})
        jdump(STATE / "queue.json", q)
    return 0


if __name__ == "__main__":
    sys.exit(main())
