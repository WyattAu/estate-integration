#!/usr/bin/env python3
"""rustsec-train scope computation (ADR-0056 sections 1-2).

Computes the ONE explicit, sorted repo list for an advisory wave:

  universe = estate.yml repos with at least one published crate
  filtered, in order:
    a. committed Cargo.lock matches a live RUSTSEC advisory range
       (or a yanked-release advisory intersects the lock);
       zero matches -> "clean" bucket (already fixed / no-op)
    b. working tree clean and local main == origin/main
    c. repo-lease FREE (LIVE -> skipped with evidence; STALE -> free)
    d. Cargo.lock committed (untracked lock -> decision queue)

Output: a state.json consumed by fix-repo.sh and report.py. The list is
computed ONCE here; consumers never re-derive scope (the RS4 lesson).

Subcommands:
  match      advisories matching one lockfile (JSON)
  plan       full estate scope computation -> state.json
  recheck    exit 0 iff none of --ids still match the lock (post-fix gate)
  candidates crates.io releases >= floor, non-yanked, newest first (JSON)
  ignore-block  deny.toml ignore entry (sieve-kit wording, 90d expiry)

Pure stdlib. Version logic mirrors engineering-standards/scripts/
dep-health-fix.py (the per-repo fixer this executor extends).
"""
from __future__ import annotations

import argparse
import json
import pathlib
import re
import subprocess
import sys
import tomllib
import urllib.request
from datetime import datetime, timedelta, timezone

OWNER = "WyattAu estate ops"
CRATES_IO = "https://crates.io/api/v1/crates/{}/versions"
USER_AGENT = "rustsec-train (estate-integration; ops@wyattau.com)"
HARD_CAP = 25  # ADR-0056 section 5: maximum 25 repos per run
MAX_ADVISORIES_PER_COMMIT = 5


# ---------------------------------------------------------------- versions
def version_key(v: str) -> tuple:
    """Semver triple plus prerelease rank: 1.2.3-rc < 1.2.3."""
    core, _, pre = v.partition("-")
    parts = []
    for piece in core.split(".")[:3]:
        try:
            parts.append(int(piece))
        except ValueError:
            parts.append(0)
    while len(parts) < 3:
        parts.append(0)
    # prerelease sorts BEFORE the release of the same triple
    return (parts[0], parts[1], parts[2], 0 if pre else 1, pre)


def req_satisfies(version: str, op: str, ref: str) -> bool:
    """One comparator clause: op in >=, >, <=, <, =, ^, ~ (or bare =)."""
    vk, rk = version_key(version), version_key(ref)
    if op == ">=":
        return vk >= rk
    if op == ">":
        return vk > rk
    if op == "<":
        return vk < rk
    if op == "<=":
        return vk <= rk
    if op == "^":  # semver-compatible: same major, >= ref
        return vk >= rk and vk[0] == rk[0]
    if op == "~":  # patch-compatible: same major.minor, >= ref
        return vk >= rk and vk[:2] == rk[:2]
    return vk == rk  # "=" and bare requirements


def reqs_satisfied(version: str, reqs: list[tuple[str, str]]) -> bool:
    return all(req_satisfies(version, op, ref) for op, ref in reqs)


def parse_reqs(req: str) -> list[tuple[str, str]]:
    out = []
    for clause in req.split(","):
        clause = clause.strip()
        m = re.match(r"^(>=|<=|>|<|=|\^|~)?\s*([0-9][0-9A-Za-z.\-]*)$", clause)
        if m:
            out.append((m.group(1) or "=", m.group(2)))
    return out


def is_affected(version: str, adv: dict) -> bool:
    """Advisory-db semantics: affected unless a `patched` or `unaffected`
    requirement set in [versions] admits the version."""
    for req in adv["patched"]:
        if reqs_satisfied(version, parse_reqs(req)):
            return False
    for req in adv["unaffected"]:
        if reqs_satisfied(version, parse_reqs(req)):
            return False
    return True


def floor_of(adv: dict) -> str | None:
    """Minimal patched lower bound: the in-range target floor for --precise."""
    floors: list[str] = []
    for req in adv["patched"]:
        for op, ref in parse_reqs(req):
            if op in (">=", ">", "^", "~", "="):
                floors.append(ref)
                break
    return min(floors, key=version_key) if floors else None


# ------------------------------------------------------------- advisory-db
def load_advisories(db_dir: pathlib.Path) -> dict[str, dict]:
    """id -> {package, class, dev_only, ranges, title} for live advisories."""
    out: dict[str, dict] = {}
    crates_dir = db_dir / "crates"
    if not crates_dir.is_dir():
        sys.exit(f"scope.py: no crates/ under advisory-db {db_dir}")
    for md in sorted(crates_dir.glob("*/*.md")):
        text = md.read_text(encoding="utf-8", errors="replace")
        if "```toml" not in text:
            continue
        block = text.split("```toml", 1)[1].split("```", 1)[0]
        try:
            doc = tomllib.loads(block)
        except tomllib.TOMLDecodeError:
            continue
        adv = doc.get("advisory", {})
        if not adv.get("id") or adv.get("withdrawn"):
            continue
        info = adv.get("informational")
        if info and info != "yanked":
            continue  # unmaintained/notice: deps-health's weekly lane, not the train
        yanked = info == "yanked" or adv.get("yanked") is True
        versions = doc.get("versions", {})
        affected = doc.get("affected", {})
        entry = {
            "package": adv.get("package", md.parent.name),
            "class": "yanked" if yanked else ("info" if info else "vuln"),
            "dev_only": bool(affected.get("dev")),
            "patched": [r for r in versions.get("patched", []) if isinstance(r, str)],
            "unaffected": [r for r in versions.get("unaffected", []) if isinstance(r, str)],
            "title": (adv.get("title") or adv.get("id"))[:160],
        }
        entry["floor"] = floor_of(entry)
        out[adv["id"]] = entry
    return out


def match_lock(lock: pathlib.Path, advisories: dict[str, dict]) -> list[dict]:
    """Advisories whose affected package/version appears in the lock."""
    try:
        doc = tomllib.loads(lock.read_text(encoding="utf-8", errors="replace"))
    except (OSError, tomllib.TOMLDecodeError):
        return []
    locked = {p["name"]: p["version"] for p in doc.get("package", [])}
    hits = []
    for aid, a in sorted(advisories.items()):
        ver = locked.get(a["package"])
        if ver and is_affected(ver, a):
            hits.append({"id": aid, "crate": a["package"], "version": ver,
                         "class": a["class"], "floor": a["floor"],
                         "dev_only": a["dev_only"], "title": a["title"]})
    return hits


# --------------------------------------------------------------- estate.yml
def estate_universe(estate_yml: pathlib.Path) -> list[str]:
    """Repo names declaring at least one published crate."""
    repos: dict[str, list[str] | None] = {}
    current = None
    block = False
    for line in estate_yml.read_text(encoding="utf-8", errors="replace").splitlines():
        m = re.match(r"^  ([A-Za-z0-9_.-]+):\s*$", line)
        if m:
            current, block = m.group(1), False
            repos.setdefault(current, None)
            continue
        if current is None:
            continue
        m = re.match(r"^    crates:\s*(.*)$", line)
        if m:
            rest = m.group(1).strip()
            if rest == "[]":
                repos[current] = []
                block = False
            elif rest:
                items = rest.strip("[]")
                repos[current] = [x.strip() for x in items.split(",") if x.strip()]
                block = False
            else:
                repos[current] = []
                block = True
            continue
        if block:
            m = re.match(r"^      - (.+)$", line)
            if m and repos[current] == []:
                repos[current].append(m.group(1).strip())
            elif m:
                repos[current].append(m.group(1).strip())
            elif line.strip() and not line.startswith("      "):
                block = False
    return sorted(name for name, crates in repos.items() if crates)


# ------------------------------------------------------------- repo probes
def git(repo: pathlib.Path, *args: str) -> subprocess.CompletedProcess:
    return subprocess.run(["git", "-C", str(repo), *args],
                          capture_output=True, text=True, timeout=60)


def lease_status(repo: str) -> str:
    """FREE / STALE / LIVE / unknown (repo-lease tool absent, e.g. CI)."""
    if not subprocess.run(["bash", "-c", "command -v repo-lease"],
                          capture_output=True).returncode == 0:
        return "unknown"
    p = subprocess.run(["repo-lease", "status", repo],
                       capture_output=True, text=True, timeout=30)
    for state in ("FREE", "STALE", "LIVE"):
        if state in p.stdout:
            return state
    return "unknown"


def delivery_of(repo: pathlib.Path) -> str:
    """PR- vs direct-push culture from recorded lock-file history (ADR s4).

    Merge commits touching Cargo.lock -> PR-landed culture; direct
    commits dominating -> direct push. No history -> PR (safe default).
    """
    merges = git(repo, "log", "--merges", "--oneline", "-n", "200",
                 "--", "Cargo.lock").stdout.count("\n")
    directs = git(repo, "log", "--no-merges", "--oneline", "-n", "200",
                  "--", "Cargo.lock").stdout.count("\n")
    if directs > merges:
        return "direct"
    return "pr"


# --------------------------------------------------------------------- plan
def cmd_plan(args: argparse.Namespace) -> int:
    estate_root = pathlib.Path(args.estate_root).expanduser()
    estate_yml = pathlib.Path(args.estate_yml) if args.estate_yml \
        else estate_root / "engineering-standards" / "estate.yml"
    if not estate_yml.is_file():
        sys.exit(f"scope.py: estate.yml not found at {estate_yml}")
    advisories = load_advisories(pathlib.Path(args.advisory_db))
    universe = estate_universe(estate_yml)
    if args.repos:
        want = {r.strip() for r in args.repos.split(",") if r.strip()}
        universe = [r for r in universe if r in want]

    state = {"generated": datetime.now(timezone.utc).isoformat(timespec="seconds"),
             "advisory_db": str(args.advisory_db),
             "universe": universe, "scoped": [], "overflow": [],
             "clean": [], "skips": [], "decision_queue": [], "wave": False}
    repo_hits: dict[str, set[str]] = {}

    for name in universe:
        path = estate_root / name
        if not path.is_dir():
            if args.clone_missing:
                path = pathlib.Path(args.clone_missing) / name
                path.mkdir(parents=True, exist_ok=True)
                subprocess.run(["git", "clone", "--quiet", "--depth", "50",
                                f"https://github.com/WyattAu/{name}.git", str(path)],
                               capture_output=True, text=True, timeout=300)
            else:
                state["skips"].append({"repo": name, "gate": "a",
                                       "reason": "no local checkout",
                                       "evidence": str(estate_root / name)})
                continue
        entry = {"repo": name, "path": str(path), "advisories": [],
                 "delivery": "pr", "lease": "unknown"}
        tracked = git(path, "ls-files", "--error-unmatch", "Cargo.lock")
        if tracked.returncode != 0:
            if git(path, "ls-files", "Cargo.toml").stdout.strip():
                state["decision_queue"].append(
                    {"repo": name, "reason": "Cargo.lock not committed (d)",
                     "evidence": tracked.stderr.strip()[:120]})
            else:
                state["skips"].append({"repo": name, "gate": "a",
                                       "reason": "no rust manifest"})
            continue
        hits = match_lock(path / "Cargo.lock", advisories)
        if not hits:
            state["clean"].append(name)
            continue
        entry["advisories"] = hits[:MAX_ADVISORIES_PER_COMMIT]
        for h in hits:
            repo_hits.setdefault(h["id"], set()).add(name)

        dirty = git(path, "status", "--porcelain")
        if dirty.stdout.strip():
            state["skips"].append({"repo": name, "gate": "b",
                                   "reason": "dirty working tree",
                                   "evidence": f"{len(dirty_lines(dirty.stdout))} modified files"})
            continue
        local_main = git(path, "rev-parse", "main")
        origin_main = git(path, "rev-parse", "origin/main")
        if local_main.returncode != 0 or origin_main.returncode != 0:
            state["skips"].append({"repo": name, "gate": "b",
                                   "reason": "missing main or origin/main ref",
                                   "evidence": (local_main.stderr or
                                                origin_main.stderr).strip()[:80]})
            continue
        if local_main.stdout.strip() != origin_main.stdout.strip():
            state["skips"].append({"repo": name, "gate": "b",
                                   "reason": "main diverged from origin/main",
                                   "evidence": local_main.stdout.strip()[:12]})
            continue
        lease = lease_status(name)
        entry["lease"] = lease
        if lease == "LIVE":
            state["skips"].append({"repo": name, "gate": "c",
                                   "reason": "repo-lease LIVE (foreign)",
                                   "evidence": lease})
            continue  # STALE is gc-able: not contended
        entry["delivery"] = delivery_of(path)
        state["scoped"].append(entry)

    # wave escalation (ADR s1): >=2 repos on one advisory, or any yanked hit
    for hits in repo_hits.values():
        if len(hits) >= 2:
            state["wave"] = True
    if any(h["class"] == "yanked"
           for e in state["scoped"] for h in e["advisories"]):
        state["wave"] = True

    # deterministic order + batch cap (ADR s2, s5)
    state["scoped"].sort(key=lambda e: e["repo"])
    if len(state["scoped"]) > args.limit:
        state["overflow"] = [e["repo"] for e in state["scoped"][args.limit:]]
        state["scoped"] = state["scoped"][:args.limit]
    affected_total = len(state["scoped"]) + len(state["overflow"])

    out = pathlib.Path(args.out)
    out.parent.mkdir(parents=True, exist_ok=True)
    out.write_text(json.dumps(state, indent=2, sort_keys=True) + "\n")
    print(f"universe={len(universe)} scoped={len(state['scoped'])} "
          f"clean={len(state['clean'])} skips={len(state['skips'])} "
          f"queue={len(state['decision_queue'])} overflow={len(state['overflow'])} "
          f"wave={state['wave']} affected_total={affected_total} cap={args.limit}")
    for e in state["scoped"]:
        ids = ",".join(h["id"] for h in e["advisories"])
        print(f"  FIX {e['repo']} [{e['delivery']}, lease={e['lease']}] {ids}")
    for r in state["clean"]:
        print(f"  CLEAN {r} (already fixed / no-op)")
    for r in state["overflow"]:
        print(f"  CONTINUE {r} (next slot, cap)")
    for s in state["skips"]:
        print(f"  SKIP {s['repo']} gate {s['gate']}: {s['reason']}")
    for q in state["decision_queue"]:
        print(f"  QUEUE {q['repo']}: {q['reason']}")
    return 0


def dirty_lines(stdout: str) -> list[str]:
    return [l for l in stdout.splitlines() if l.strip()]


# ------------------------------------------------------------- other modes
def cmd_match(args: argparse.Namespace) -> int:
    advisories = load_advisories(pathlib.Path(args.advisory_db))
    hits = match_lock(pathlib.Path(args.lock), advisories)
    print(json.dumps(hits, indent=2))
    return 0


def cmd_recheck(args: argparse.Namespace) -> int:
    advisories = load_advisories(pathlib.Path(args.advisory_db))
    hits = match_lock(pathlib.Path(args.lock), advisories)
    remaining = [h for h in hits if h["id"] in set(args.ids.split(","))]
    if remaining:
        for h in remaining:
            print(f"  STILL-MATCHED {h['id']} {h['crate']}@{h['version']}")
        return 1
    print("recheck: clean")
    return 0


def cmd_candidates(args: argparse.Namespace) -> int:
    req = urllib.request.Request(CRATES_IO.format(args.crate),
                                 headers={"User-Agent": USER_AGENT})
    with urllib.request.urlopen(req, timeout=30) as r:
        versions = json.load(r).get("versions", [])
    cands = []
    for e in versions:
        num = e.get("num") or ""
        if e.get("yanked") or "-" in num or num == args.current:
            continue
        if version_key(num) < version_key(args.floor):
            continue
        cands.append(num)
    cands.sort(key=version_key, reverse=True)
    print(json.dumps(cands[:8]))
    return 0


def cmd_ignore_block(args: argparse.Namespace) -> int:
    expiry = (datetime.now(timezone.utc) + timedelta(days=90)).date().isoformat()
    reason = " ".join(args.title.split())[:117]
    block = "\n".join([
        f"  # {args.id}: {reason}",
        f"  # Owner: {OWNER}. Expiry: {expiry}.",
        f'  "{args.id}",',
    ])
    print(block)
    return 0


def cmd_ignore_insert(args: argparse.Namespace) -> int:
    """Section-aware deny.toml insert (sieve-kit wording). Exit 3 when the
    file has no [advisories] section: the executor never invents config."""
    path = pathlib.Path(args.file)
    text = path.read_text(encoding="utf-8")
    if re.search(r'["\']' + re.escape(args.id) + r'["\']', text):
        print("present")
        return 0
    expiry = (datetime.now(timezone.utc) + timedelta(days=90)).date().isoformat()
    reason = " ".join(args.title.split())[:117]
    block = [f'  # {args.id}: {reason}',
             f'  # Owner: {OWNER}. Expiry: {expiry}.',
             f'  "{args.id}",']
    lines = text.splitlines()
    out: list[str] = []
    inserted = False
    for idx, line in enumerate(lines):
        if re.match(r"^\s*\[advisories\]\s*(#.*)?$", line):
            out.append(line)
            # find this section's ignore array
            j = idx + 1
            while j < len(lines) and not re.match(r"^\s*\[", lines[j]):
                out.append(lines[j])
                m = re.match(r"^(\s*)ignore\s*=\s*\[\s*$", lines[j])
                if m:
                    indent = m.group(1) or "  "
                    k = j + 1
                    while k < len(lines) and "]" not in lines[k]:
                        out.append(lines[k])
                        k += 1
                    closing = lines[k]
                    lead = re.match(r"^(\s*)\]", closing)
                    pad = lead.group(1) if lead else indent
                    out.extend(pad + b for b in block)
                    out.append(closing)
                    j = k
                    inserted = True
                j += 1
            out.extend(lines[j:])
            break
        out.append(line)
    else:
        sys.exit("scope.py: no [advisories] section in deny.toml")
    if not inserted:
        sys.exit("scope.py: no ignore array under [advisories] in deny.toml")
    path.write_text("\n".join(out).rstrip("\n") + "\n")
    print("inserted")
    return 0


def main() -> int:
    ap = argparse.ArgumentParser(description=__doc__,
                                 formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = ap.add_subparsers(dest="cmd", required=True)

    m = sub.add_parser("match", help="advisories matching one lockfile")
    m.add_argument("--lock", required=True)
    m.add_argument("--advisory-db", required=True)
    m.set_defaults(fn=cmd_match)

    p = sub.add_parser("plan", help="estate scope -> state.json")
    p.add_argument("--estate-root", default="~/dev/src/github.com/WyattAu")
    p.add_argument("--estate-yml", default=None)
    p.add_argument("--advisory-db", required=True)
    p.add_argument("--out", required=True)
    p.add_argument("--limit", type=int, default=HARD_CAP)
    p.add_argument("--repos", default=None, help="restrict universe")
    p.add_argument("--clone-missing", default=None,
                   help="CI mode: shallow-clone missing repos under DIR")
    p.set_defaults(fn=cmd_plan)

    r = sub.add_parser("recheck", help="post-fix verify: ids no longer match")
    r.add_argument("--lock", required=True)
    r.add_argument("--advisory-db", required=True)
    r.add_argument("--ids", required=True)
    r.set_defaults(fn=cmd_recheck)

    c = sub.add_parser("candidates", help="crates.io versions >= floor")
    c.add_argument("--crate", required=True)
    c.add_argument("--current", required=True)
    c.add_argument("--floor", required=True)
    c.set_defaults(fn=cmd_candidates)

    i = sub.add_parser("ignore-block", help="deny.toml ignore entry text")
    i.add_argument("--id", required=True)
    i.add_argument("--title", default="")
    i.set_defaults(fn=cmd_ignore_block)

    ins = sub.add_parser("ignore-insert", help="insert ignore into deny.toml [advisories]")
    ins.add_argument("--file", required=True)
    ins.add_argument("--id", required=True)
    ins.add_argument("--title", default="")
    ins.set_defaults(fn=cmd_ignore_insert)

    args = ap.parse_args()
    if args.cmd == "plan":
        if args.limit > HARD_CAP:
            sys.exit(f"scope.py: --limit {args.limit} exceeds the "
                     f"ADR-0056 hard cap of {HARD_CAP}")
        if not args.limit or args.limit < 1:
            args.limit = HARD_CAP
    return args.fn(args)


if __name__ == "__main__":
    sys.exit(main())
