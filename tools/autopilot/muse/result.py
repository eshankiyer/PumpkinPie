"""Turns OpenCode's event stream into the result shape of `claude -p --output-format json`."""
import json, sys
ev, out, rc, secs = sys.argv[1], sys.argv[2], int(sys.argv[3]), int(sys.argv[4])
text, steps, tools, tok, err = [], 0, 0, {"input": 0, "output": 0}, ""
last = []
for line in open(ev, errors="replace"):
    try:
        e = json.loads(line)
    except Exception:
        continue
    p = e.get("part") or {}
    t = e.get("type")
    if t == "step_start":
        steps += 1
        last = []
    elif t == "text" and p.get("text"):
        last.append(p["text"])
        text = list(last)
    elif t == "tool_use":
        tools += 1
    elif t == "step_finish":
        k = p.get("tokens") or {}
        tok["input"] += int(k.get("input") or 0)
        tok["output"] += int(k.get("output") or 0) + int(k.get("reasoning") or 0)
    elif t == "error":
        err = json.dumps(e.get("error") or e)[:800]
r = {"type": "result", "backend": "muse", "result": "\n".join(text), "num_turns": steps, "tool_calls": tools, "usage": tok,
     "total_cost_usd": 0.0, "duration_s": secs, "timed_out": rc in (124, 137), "is_error": bool(err and not text) or (rc not in (0, 124, 137))}
if r["is_error"]:
    r["result"] = "muse: " + (err or f"exit {rc}") + ("\n" + r["result"] if r["result"] else "")
json.dump(r, open(out, "w"), indent=1)
