#!/usr/bin/env bash
# rustsec-train orchestrator (ADR-0056): advisory watch -> scope -> per-repo
# recipe -> report. SAFE BY CONSTRUCTION: dry-run is the default; --execute
# is opt-in and still never pushes unless --push is given, never contends a
# live repo-lease, and never exceeds the 25-repo batch cap.
#
# Usage:
#   run.sh                          # dry-run: scope + plan + report, no writes
#   run.sh --execute                # perform the recipe in per-repo worktrees
#   run.sh --execute --push         # + deliver (PR or direct per repo history;
#                                   #   direct requires repo-lease FREE and
#                                   #   refuses under CI when unverifiable)
#   run.sh --repos a,b --limit 10   # overrides (limit hard-capped at 25)
#   run.sh --advisory-db DIR        # reuse an advisory-db clone (else clones)
#
# Exit 0 on a completed run (dry or executed), 1 on parked-with-evidence
# only if --strict, 2 on preflight failure.
set -euo pipefail

MODE="dry-run"; PUSH=0; LIMIT=25; REPOS=""
ADVISORY_DB="${RUSTSEC_TRAIN_DB:-$HOME/.local/share/estate/rustsec-train/advisory-db}"
ESTATE_ROOT="${RUSTSEC_TRAIN_ESTATE:-$HOME/dev/src/github.com/WyattAu}"
ESTATE_YML="${RUSTSEC_TRAIN_YML:-}"
WORKDIR="${RUSTSEC_TRAIN_WORK:-/tmp/opencode/rustsec-train}"
STRICT=0
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
DATE="$(date -u +%F)"

usage() { grep '^#' "$0" | head -30; exit "${1:-0}"; }
while [ $# -gt 0 ]; do
  case "$1" in
    --execute) MODE="execute"; shift ;;
    --dry-run) MODE="dry-run"; shift ;;
    --push) PUSH=1; shift ;;
    --strict) STRICT=1; shift ;;
    --limit) LIMIT="$2"; shift 2 ;;
    --repos) REPOS="$2"; shift 2 ;;
    --advisory-db) ADVISORY_DB="$2"; shift 2 ;;
    --estate-root) ESTATE_ROOT="$2"; shift 2 ;;
    --estate-yml) ESTATE_YML="$2"; shift 2 ;;
    --workdir) WORKDIR="$2"; shift 2 ;;
    -h|--help) usage 0 ;;
    *) echo "run.sh: unknown arg $1" >&2; exit 2 ;;
  esac
done
[ "$LIMIT" -ge 1 ] && [ "$LIMIT" -le 25 ] || { echo "run.sh: --limit must be 1..25 (ADR-0056 cap)" >&2; exit 2; }

# ---- advisory-db fetch (the watch's DB refresh; shallow, read-only)
if [ ! -d "$ADVISORY_DB/crates" ]; then
  mkdir -p "$(dirname "$ADVISORY_DB")"
  echo "run.sh: cloning RustSec/advisory-db -> $ADVISORY_DB"
  git clone --quiet --depth 1 https://github.com/RustSec/advisory-db "$ADVISORY_DB"
else
  git -C "$ADVISORY_DB" pull --quiet --ff-only 2>/dev/null || true
fi

mkdir -p "$WORKDIR/results" "$WORKDIR/worktrees"
STATE="$WORKDIR/state.json"

# ---- scope computed ONCE (ADR-0056 section 2): one explicit sorted list
PLAN_ARGS=(--estate-root "$ESTATE_ROOT" --advisory-db "$ADVISORY_DB" \
           --out "$STATE" --limit "$LIMIT")
[ -n "$REPOS" ] && PLAN_ARGS+=(--repos "$REPOS")
[ -n "$ESTATE_YML" ] && PLAN_ARGS+=(--estate-yml "$ESTATE_YML")
if [ -n "${CI:-}" ]; then
  PLAN_ARGS+=(--clone-missing "$WORKDIR/clones")
fi
python3 "$SCRIPT_DIR/scope.py" plan "${PLAN_ARGS[@]}"

# ---- per-repo recipe
FIX_ARGS=(--advisory-db "$ADVISORY_DB" --state "$STATE" --workdir "$WORKDIR")
if [ "$MODE" = "execute" ]; then FIX_ARGS+=(--execute); fi
delivered=""
if [ "$MODE" = "execute" ]; then
  while IFS=$'\t' read -r name path delivery; do
    bash "$SCRIPT_DIR/fix-repo.sh" --execute --repo-name "$name" \
      --repo-path "$path" "${FIX_ARGS[@]}" || true
    res="$WORKDIR/results/$name.json"
    [ -f "$res" ] || continue
    st="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["status"])' "$res" 2>/dev/null || echo unknown)"
    if [ "$PUSH" = "1" ] && [ "$st" = "fixed" ]; then
      case "$(bash "$SCRIPT_DIR/delivery.sh" "$name" "$WORKDIR/worktrees/$name" "$delivery")" in
        pr:*)      delivered+=",${name}=pr" ;;
        direct:*)  delivered+=",${name}=direct" ;;
        parked:*)  delivered+=",${name}=parked" ;;
      esac
    fi
  done < <(python3 - "$STATE" <<'PY'
import json, sys
state = json.load(open(sys.argv[1]))
for e in state["scoped"]:
    print(f'{e["repo"]}\t{e["path"]}\t{e["delivery"]}')
PY
  )
else
  while IFS=$'\t' read -r name path delivery; do
    bash "$SCRIPT_DIR/fix-repo.sh" --repo-name "$name" --repo-path "$path" "${FIX_ARGS[@]}"
  done < <(python3 - "$STATE" <<'PY'
import json, sys
state = json.load(open(sys.argv[1]))
for e in state["scoped"]:
    print(f'{e["repo"]}\t{e["path"]}\t{e["delivery"]}')
PY
  )
fi

# ---- wave report artifact (ADR-0056 section 7)
OUT_DIR="${RUSTSEC_TRAIN_REPORTS:-$SCRIPT_DIR/../../rustsec-train/$DATE}"
delivered="${delivered#,}"
python3 "$SCRIPT_DIR/report.py" --state "$STATE" --results-dir "$WORKDIR/results" \
  --out-dir "$OUT_DIR" --mode "$MODE" --delivered "$delivered"
echo "run.sh: DONE mode=$MODE report=$OUT_DIR/report.md"
if [ "$STRICT" = "1" ]; then
  python3 -c '
import json, glob, sys
files = glob.glob(sys.argv[1] + "/results/*.json")
parked = [f for f in files if json.load(open(f))["status"] == "parked"]
for f in parked:
    print("PARKED:", f)
sys.exit(1 if parked else 0)' "$WORKDIR"
fi
exit 0
