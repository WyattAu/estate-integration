#!/usr/bin/env python3
"""rustsec-train wave report writer (ADR-0056 section 7).

Consumes the scope state.json plus per-repo result JSONs emitted by
fix-repo.sh and renders rustsec-train/<date>/report.md: the advisory
set, the scope table (repo | matched range | action taken | skip
reason), the fix tally, decision-queue items, and — when the
affected-repo count crosses 25 — a ready-to-paste mk_incidents.py
entry (filing into estate-registries stays operator-gated: EP-8, the
machine proposes, the operator extracts).
"""
from __future__ import annotations

import argparse
import json
import pathlib
from datetime import datetime, timedelta, timezone


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__)
    ap.add_argument("--state", required=True)
    ap.add_argument("--results-dir", required=True)
    ap.add_argument("--out-dir", required=True,
                    help="wave dir, e.g. .../rustsec-train/2026-12-31")
    ap.add_argument("--mode", default="dry-run")
    ap.add_argument("--delivered", default="")  # comma-separated repo=status
    args = ap.parse_args()

    state = json.loads(pathlib.Path(args.state).read_text())
    results = {}
    rd = pathlib.Path(args.results_dir)
    for f in sorted(rd.glob("*.json")):
        rec = json.loads(f.read_text())
        results[rec["repo"]] = rec
    delivered = dict(kv.split("=", 1) for kv in args.delivered.split(",") if kv)

    scoped = {e["repo"]: e for e in state["scoped"]}
    affected_total = len(state["scoped"]) + len(state["overflow"])
    fixed = [r for r in results.values() if r["status"] == "fixed"]
    parked = [r for r in results.values() if r["status"] == "parked"]
    noop = [r for r in results.values() if r["status"] == "noop"]

    lines: list[str] = []
    w = lines.append
    w(f"# rustsec-train wave report — {state['generated'][:10]}")
    w("")
    w(f"- Mode: **{args.mode}**; wave mode: "
      f"{'YES' if state['wave'] else 'no'} (ADR-0056 §1 escalation)")
    w(f"- Advisory db: `{state['advisory_db']}`")
    w(f"- Universe: {len(state['universe'])} repos · affected: "
      f"{affected_total} · scoped this run: {len(state['scoped'])} "
      f"(cap) · overflow: {len(state['overflow'])}")
    w("")

    advisory_ids = sorted({h["id"] for e in state["scoped"] for h in e["advisories"]})
    w("## Advisory set")
    w("")
    if advisory_ids:
        w("| id | class | repos matched |")
        w("|---|---|---|")
        for aid in advisory_ids:
            repos = sorted(r for r, e in scoped.items()
                           if any(h["id"] == aid for h in e["advisories"]))
            cls = next((h["class"] for e in state["scoped"]
                        for h in e["advisories"] if h["id"] == aid), "?")
            w(f"| {aid} | {cls} | {', '.join(repos)} |")
    else:
        w("No live advisory matched any committed estate lock this run.")
    w("")

    w("## Scope table")
    w("")
    w("| repo | matched range | action taken | skip reason |")
    w("|---|---|---|---|")
    for repo in sorted(set(scoped) | set(results)):
        e = scoped.get(repo, {})
        r = results.get(repo, {})
        ranges = ", ".join(f"{h['crate']}@{h['version']}" for h in e.get("advisories", []))
        action = r.get("status", "scoped")
        dv = delivered.get(repo)
        if dv:
            action = f"{action} ({dv})"
        w(f"| {repo} | {ranges or '—'} | {action} | {'; '.join(r.get('decisions', [])) or '—'} |")
    for s in state["skips"]:
        w(f"| {s['repo']} | — | skipped (gate {s['gate']}) | {s['reason']} ({s.get('evidence', '')}) |")
    for repo in state["clean"]:
        w(f"| {repo} | — | no-op | already fixed / no live match |")
    w("")

    w("## Fix tally")
    w("")
    w(f"- fixed: {len(fixed)} repo(s), {sum(r['fixes'] for r in fixed)} in-range "
      f"update(s), {sum(r['ignores'] for r in fixed)} dev-only ignore(s)")
    w(f"- parked (verify/delivery): {len(parked)} · no-op: {len(noop)} · "
      f"continuation: {len(state['overflow'])} repo(s) (next slot consumes the "
      f"overflow list)")
    w("")

    queue: list[str] = [q["reason"] + " — " + q["repo"]
                        for q in state["decision_queue"]]
    for r in results.values():
        queue.extend(r.get("decisions", []))
    w("## Decision queue (stays manual per ADR-0056 §6)")
    w("")
    if queue:
        for q in sorted(set(queue)):
            w(f"- {q}")
    else:
        w("- empty this run")
    w("")

    w("## Delivery")
    w("")
    if delivered:
        w("| repo | delivery |")
        w("|---|---|")
        for repo, how in sorted(delivered.items()):
            w(f"| {repo} | {how} |")
    else:
        w("- none this run (dry-run or parked)")
    w("")

    if affected_total > 25 and state["wave"]:
        payload_dir = pathlib.Path(args.out_dir)
        payload_dir.mkdir(parents=True, exist_ok=True)
        entry = payload_dir / "incident-entry.txt"
        expiry = (datetime.now(timezone.utc) + timedelta(days=90)).date().isoformat()
        ids = ", ".join(advisory_ids) or "n/a"
        entry.write_text(
            "Paste into estate-registries tools/mk_incidents.py INCIDENTS\n"
            "(operator-gated: EP-8 — the machine proposes, operator extracts):\n\n"
            f'    dict(id="inc-rustsec-train-{state["generated"][:10]}",\n'
            f'         date="{state["generated"][:10]}",\n'
            f'         klass="tooling-reality", invariant="inv-tooling-reality",\n'
            f'         detection="rustsec-train wave scope: {affected_total} affected repos '
            f'(cap 25, overflow {len(state["overflow"])}), advisories {ids}",\n'
            f'         rule="Advisory waves above 25 affected repos are incident records '
            f'(EP-5), not prose; wave-mode runs continue from the overflow list on '
            f'subsequent slots.",\n'
            f'         evidence=["estate-integration rustsec-train/{state["generated"][:10]}/report.md"]),\n'
            f"\n    # expiry: {expiry} (review the ignore set after the wave lands)\n")
        w("## Incident record")
        w("")
        w(f"- affected repos ({affected_total}) crossed 25: incident entry generated at "
          f"`{entry}` — filing into `estate-registries` is operator-gated (EP-8).")
        w("")
    else:
        w("## Incident record")
        w("")
        w("- not required (affected repos at or below 25)")
        w("")

    out_dir = pathlib.Path(args.out_dir)
    out_dir.mkdir(parents=True, exist_ok=True)
    out = out_dir / "report.md"
    out.write_text("\n".join(lines))
    print(f"report: {out}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
