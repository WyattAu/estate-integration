#!/usr/bin/env bash
# rustsec-train per-repo runbook (ADR-0056 section 3), executed mechanically.
#
# In a detached worktree on origin/main, per scoped repo:
#   1. in-range fix only:  cargo update -p <crate>@<current> --precise <v>
#      (never a full cargo update; dry-run resolution is the oracle;
#      candidate list from scope.py candidates, mirroring dep-health-fix.py)
#   2. range-widen exception: at most ONE same-semver-class requirement
#      floor widening in Cargo.toml per repo per run; a class change
#      (major) goes to the decision queue instead
#   3. vet resync in the SAME commit: resync-vet-exemptions.py --write,
#      gated by cargo vet --locked (when the repo has a vet store)
#   4. no-fix dev-only ignore: deny.toml entry in sieve-kit wording
#      (dated, Owner: WyattAu estate ops, Expiry 90 days); runtime
#      no-fix advisories are NEVER auto-ignored -> decision queue
#   5. verify before landing: scope.py recheck + cargo deny check
#      advisories (when deny.toml exists) + cargo vet --locked + cargo
#      check --workspace; failure parks the repo with evidence
#   6. commit hygiene: exact-path staging only (Cargo.lock, the single
#      widened line, deny.toml, changed supply-chain/ files); the fix
#      lands ALONE, one commit, independently revertable
#
# --dry-run (default): prints the plan per repo, touches nothing.
# --execute: performs the recipe. Delivery (push/PR) is run.sh's job.
# Results are appended to $WORKDIR/results/<repo>.json.
set -euo pipefail

MODE="dry-run"
REPO_NAME="" REPO_PATH="" ADVISORY_DB="" STATE="" WORKDIR=""
NO_CARGO_CHECK=0
ES_STANDARDS="${ES_STANDARDS:-$HOME/dev/src/github.com/WyattAu/engineering-standards}"

usage() { grep '^#' "$0" | head -40; exit "${1:-0}"; }
while [ $# -gt 0 ]; do
  case "$1" in
    --mode) MODE="$2"; shift 2 ;;
    --execute) MODE="--execute"; shift ;;
    --dry-run) MODE="dry-run"; shift ;;
    --repo-name) REPO_NAME="$2"; shift 2 ;;
    --repo-path) REPO_PATH="$2"; shift 2 ;;
    --advisory-db) ADVISORY_DB="$2"; shift 2 ;;
    --state) STATE="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    --no-cargo-check) NO_CARGO_CHECK=1; shift ;;
    --es-standards) ES_STANDARDS="$2"; shift 2 ;;
    -h|--help) usage 0 ;;
    *) echo "fix-repo.sh: unknown arg $1" >&2; exit 2 ;;
  esac
done
[ -n "$REPO_NAME" ] && [ -n "$REPO_PATH" ] && [ -n "$ADVISORY_DB" ] \
  && [ -n "$STATE" ] && [ -n "$WORKDIR" ] || usage 2
SCOPE="$(cd "$(dirname "$0")" && pwd)/scope.py"
RESULTS="$WORKDIR/results"; mkdir -p "$RESULTS"

# ---- extract this repo's advisory plan from state.json (read-only)
mapfile -t ADVS < <(python3 - "$STATE" "$REPO_NAME" <<'PY'
import json, sys
state = json.load(open(sys.argv[1]))
entry = next((e for e in state["scoped"] if e["repo"] == sys.argv[2]), None)
if entry:
    for h in entry["advisories"]:
        print(f'{h["id"]}\t{h["crate"]}\t{h["version"]}\t{h["class"]}\t{h["floor"] or "-"}\t{int(h["dev_only"])}')
PY
)

plan_lines=(); decisions=(); files_touched=()
wt="$WORKDIR/worktrees/$REPO_NAME"
status="planned"

if [ "$MODE" != "--execute" ] && [ "$MODE" != "execute" ]; then
  MODE="dry-run"
else
  MODE="--execute"
fi

if [ "$MODE" = "--execute" ]; then
  git -C "$REPO_PATH" fetch --quiet origin main
  git -C "$REPO_PATH" worktree add --quiet --detach "$wt" origin/main 2>/dev/null || {
    git -C "$REPO_PATH" worktree remove --force "$wt" 2>/dev/null || true
    git -C "$REPO_PATH" worktree add --quiet --detach "$wt" origin/main
  }
  trap 'git -C "$REPO_PATH" worktree remove --force "$wt" >/dev/null 2>&1 || true' EXIT
  cd "$wt"
fi

# ---- 1. in-range targeted updates (dry-run resolution is the oracle)
fixable=0; ignored_ct=0
for row in "${ADVS[@]}"; do
  IFS=$'\t' read -r id crate cur class floor dev_flag <<<"$row"
  if [ "$class" != "vuln" ] && [ "$class" != "yanked" ]; then
    # ---- 4. no-fix: dev-only -> deny.toml ignore; runtime -> queue
    if [ "$dev_flag" = "1" ] && [ -f deny.toml ]; then
      if [ "$MODE" = "--execute" ]; then
        if python3 "$SCOPE" ignore-insert --file deny.toml --id "$id" \
             --title "$class advisory $id" >/dev/null; then
          files_touched+=("deny.toml"); ignored_ct=$((ignored_ct+1))
          plan_lines+=("ignore $id (dev-only) -> deny.toml [advisories]")
        else
          decisions+=("no-fix dev-only advisory $id but deny.toml lacks [advisories].ignore -> queue")
          plan_lines+=("queue $id (deny.toml shape)")
        fi
      else
        plan_lines+=("plan ignore $id (dev-only) -> deny.toml [advisories]")
        ignored_ct=$((ignored_ct+1))
      fi
    else
      decisions+=("no-fix advisory $id ($class) with runtime surface -> reachability doc (Playbook 3)")
      plan_lines+=("queue $id (runtime no-fix, $class)")
    fi
    continue
  fi
  [ "$floor" = "-" ] && floor=""   # placeholder: bash read collapses empty tabs
  [ -n "$floor" ] || { decisions+=("advisory $id: no patched release"); continue; }
  cands="$(python3 "$SCOPE" candidates --crate "$crate" --current "$cur" --floor "$floor")"
  target="$(python3 -c 'import json,sys; l=json.loads(sys.argv[1]); print(l[0] if l else "")' "$cands")"
  if [ -z "$target" ]; then
    decisions+=("advisory $id: no non-yanked release >= $floor accepted by graph")
    plan_lines+=("queue $id ($crate@$cur floor=$floor: no candidate)")
    continue
  fi
  if [ "$MODE" = "--execute" ]; then
    if cargo update -p "$crate@$cur" --precise "$target" --dry-run >/dev/null 2>&1; then
      cargo update -p "$crate@$cur" --precise "$target" >/dev/null
      files_touched+=("Cargo.lock"); fixable=$((fixable+1))
      plan_lines+=("update $crate $cur -> $target ($id)")
    else
      # ---- 2. range-widen exception: ONE same-class floor widening max
      req_line="$(grep -rln "^$crate = \"" --include=Cargo.toml . 2>/dev/null | head -1 || true)"
      if [ -n "$req_line" ]; then
        req_ver="$(grep -m1 "^$crate = \"" "$req_line" | sed 's/.*= *"\([^"]*\)".*/\1/')"
        req_major="${req_ver%%.*}"; tgt_major="${target%%.*}"
        # same semver class: same major; for 0.x crates, same minor too
        # (0.9 -> 0.10 is a class change, never an incident action)
        if [ "$req_major" = "$tgt_major" ]; then
          if [ "$req_major" = "0" ]; then
            same_class=false
            [ "${req_ver#*.}" = "${target#*.}" ] && same_class=true
          else
            same_class=true
          fi
        else
          same_class=false
        fi
        if $same_class && [ "$(grep -c "^$crate = \"" "$req_line")" = "1" ]; then
          sed -i "s|^$crate = \"[^\"]*\"|$crate = \"$target\"|" "$req_line"
          if cargo update -p "$crate@$cur" --precise "$target" >/dev/null 2>&1; then
            files_touched+=("Cargo.lock" "$req_line"); fixable=$((fixable+1))
            plan_lines+=("widen $crate req $req_ver -> $target in $req_line ($id)")
          else
            git checkout -- "$req_line" 2>/dev/null || true
            decisions+=("advisory $id: widen to $target still unresolved -> queue")
          fi
        else
          decisions+=("advisory $id: $crate needs requirement-class change ($req_ver -> $target) -> queue")
        fi
      else
        decisions+=("advisory $id: no candidate resolves and no direct requirement found -> queue")
      fi
    fi
  else
    plan_lines+=("plan $crate $cur -> $target ($id, floor $floor)")
    fixable=$((fixable+1))
  fi
done

# ---- 3. vet resync (same commit; gate below)
if [ "$MODE" = "--execute" ] && [ -d supply-chain ] && [ "$fixable" -gt 0 ]; then
  if [ -f "$ES_STANDARDS/scripts/resync-vet-exemptions.py" ]; then
    if python3 "$ES_STANDARDS/scripts/resync-vet-exemptions.py" --write \
         --config "$wt/supply-chain/config.toml" >/dev/null 2>&1; then
      while IFS= read -r f; do files_touched+=("$f"); done < <(git status --porcelain supply-chain | awk '{print $2}')
      plan_lines+=("vet resync: applied")
    else
      decisions+=("vet resync failed -> parked (lock without vet resync is a guaranteed second red run)")
      status="parked"
    fi
  else
    decisions+=("resync-vet-exemptions.py not found; run cargo vet import mozilla + certify manually -> parked")
    status="parked"
  fi
fi

# ---- 5. verify before landing
if [ "$MODE" = "--execute" ] && [ "$status" != "parked" ]; then
  ids="$(printf '%s\n' "${ADVS[@]}" | cut -f1 | paste -sd, -)"
  verify_fail=""
  python3 "$SCOPE" recheck --lock Cargo.lock --advisory-db "$ADVISORY_DB" --ids "$ids" >/dev/null \
    || verify_fail="advisory recheck still red"
  if [ -f deny.toml ] && command -v cargo >/dev/null 2>&1; then
    cargo deny check advisories >/dev/null 2>&1 || verify_fail="cargo deny advisories red"
  fi
  if [ -d supply-chain ] && command -v cargo >/dev/null 2>&1; then
    cargo vet --locked >/dev/null 2>&1 || verify_fail="cargo vet --locked red"
  fi
  if [ "$NO_CARGO_CHECK" = "0" ] && command -v cargo >/dev/null 2>&1; then
    cargo check --workspace --quiet >/dev/null 2>&1 || verify_fail="cargo check --workspace red"
  fi
  if [ -n "$verify_fail" ]; then
    decisions+=("verification failed: $verify_fail -> parked with evidence")
    status="parked"
  fi
fi

# ---- 6. exact-path staging + alone-commit
commit_sha=""
if [ "$MODE" = "--execute" ] && [ "$status" != "parked" ]; then
  staged=0
  if [ "$fixable" -gt 0 ] || [ "$ignored_ct" -gt 0 ]; then
    for f in Cargo.lock deny.toml; do
      [ -f "$f" ] && git add -- "$f" && staged=1
    done
    for f in "${files_touched[@]}"; do
      case "$f" in
        Cargo.lock|deny.toml) ;;
        supply-chain/*) git add -- "$f" && staged=1 ;;
        *) git add -- "$f" && staged=1 ;;  # the single widened Cargo.toml
      esac
    done
    # gate: staged set must be within the sanctioned exact paths
    bad="$(git diff --cached --name-only | grep -v -E '^(Cargo\.lock|deny\.toml|Cargo\.toml|supply-chain/)' || true)"
    if [ -n "$bad" ]; then
      decisions+=("staging gate: unexpected paths staged ($bad) -> parked")
      git reset --quiet; status="parked"; staged=0
    fi
  fi
  if [ "$staged" = "1" ]; then
    ids="$(printf '%s\n' "${ADVS[@]}" | cut -f1 | paste -sd, -)"
    git commit --quiet -m "rustsec-train: $fixable in-range fix(es) ($ids)" \
      -m "Advisory-wave response per ADR-0056. Targeted \`cargo update -p\` only; vet resync in the same commit; verified (recheck$( [ -f deny.toml ] && echo '+cargo deny')$( [ -d supply-chain ] && echo '+cargo vet --locked'))."
    commit_sha="$(git rev-parse --short HEAD)"
    status="fixed"
    plan_lines+=("commit $commit_sha")
  else
    [ "$status" = "planned" ] && status="noop"
  fi
fi

# ---- result record
ids_j="$(printf '%s\n' "${ADVS[@]}" | cut -f1 | paste -sd, -)"
python3 - "$RESULTS/$REPO_NAME.json" <<PY
import json, sys
rec = {"repo": "$REPO_NAME", "status": "$status",
       "advisories": "$ids_j", "fixes": $fixable, "ignores": $ignored_ct,
       "commit": "$commit_sha",
       "plan": $(printf '%s\n' "${plan_lines[@]:-}" | python3 -c 'import sys,json; print(json.dumps([l for l in sys.stdin.read().splitlines() if l]))'),
       "decisions": $(printf '%s\n' "${decisions[@]:-}" | python3 -c 'import sys,json; print(json.dumps([l for l in sys.stdin.read().splitlines() if l]))')}
open(sys.argv[1], "w").write(json.dumps(rec, indent=2) + "\n")
PY
echo "fix-repo: $REPO_NAME status=$status fixes=$fixable ignores=$ignored_ct commit=${commit_sha:-none}"
for l in "${plan_lines[@]:-}"; do [ -n "$l" ] && echo "  $l"; done
for d in "${decisions[@]:-}"; do [ -n "$d" ] && echo "  QUEUE $d"; done
# parked-with-evidence is a valid outcome, not a script failure (the train
# continues); nonzero is reserved for preflight/arg errors (exit 2).
exit 0
