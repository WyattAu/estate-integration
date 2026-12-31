#!/usr/bin/env bash
# rustsec-train delivery gate (ADR-0056 section 4): per-repo history decides
# PR vs direct; the repo-lease machinery is never bypassed.
#
#   delivery.sh <repo-name> <worktree-path> <hint: pr|direct>
#
# pr:     push HEAD to rustsec-train/<date>/<repo>, then `gh pr create`
#         (branch still lands if gh is unauthenticated: reported as
#         pr-branch so the operator opens the PR).
# direct: ONLY with a live repo-lease (acquired via `repo-lease exec`, the
#         same exclusive-write gate push-verified.sh uses). When the lease
#         store is unreachable or the tool is absent (CI), direct delivery
#         PARKS with evidence instead of contending — a coordination outage
#         must not produce a blind push. Forgejo-first: push-verified.sh is
#         used when present and origin is a Forgejo remote.
# Output: "pr:<detail>" | "direct:<detail>" | "parked:<reason>" on stdout.
set -euo pipefail

REPO_NAME="${1:?repo name}"; WT="${2:?worktree path}"; HINT="${3:-pr}"
DATE="$(date -u +%F)"
BRANCH="rustsec-train/$DATE/$REPO_NAME"

remote_kind() {
  local url; url="$(git -C "$WT" remote get-url origin 2>/dev/null || echo '')"
  case "$url" in *forgejo*) echo forgejo ;; *) echo github ;; esac
}

if [ "$HINT" = "direct" ]; then
  # Never bypass the lease: no tool / unreachable store / non-FREE -> park.
  if ! command -v repo-lease >/dev/null 2>&1; then
    echo "parked:direct delivery needs repo-lease (absent, e.g. CI) — run locally"; exit 0
  fi
  st="$(repo-lease status "$REPO_NAME" || true)"
  case "$st" in
    *FREE*|*STALE*) : ;;
    *) echo "parked:repo-lease not FREE ($st) — not contended"; exit 0 ;;
  esac
  if [ "$(remote_kind)" = "forgejo" ] && [ -x "$HOME/.local/share/chezmoi/ops/hosting/push-verified.sh" ]; then
    if repo-lease exec "$REPO_NAME" 30 -- \
         git -C "$WT" push origin "HEAD:main" >/dev/null 2>&1; then
      echo "direct:pushed-via-lease"
    else
      echo "parked:push rejected (diverged or protected) — evidence kept"
    fi
    exit 0
  fi
  if repo-lease exec "$REPO_NAME" 30 -- \
       git -C "$WT" push origin "HEAD:main" >/dev/null 2>&1; then
    echo "direct:pushed-under-lease"
  else
    echo "parked:push rejected (diverged or protected) — evidence kept"
  fi
  exit 0
fi

# ---- PR culture
if git -C "$WT" push origin "HEAD:refs/heads/$BRANCH" >/dev/null 2>&1; then
  if command -v gh >/dev/null 2>&1 && \
       gh pr create --repo "WyattAu/$REPO_NAME" --head "$BRANCH" \
         --title "rustsec-train: advisory-wave fixes ($DATE)" \
         --body "Automated advisory-wave response per ADR-0056 (estate-integration rustsec-train). One commit: targeted in-range \`cargo update -p\` only, vet resync in the same commit, verified before landing. Revertable independently." \
         >/dev/null 2>&1; then
    echo "pr:opened $BRANCH"
  else
    echo "pr:branch pushed, PR not opened (gh unavailable/unauthenticated) — open manually"
  fi
else
  echo "parked:branch push rejected — evidence kept"
fi
