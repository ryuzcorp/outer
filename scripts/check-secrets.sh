#!/usr/bin/env bash
# Secret scan for live credentials. Two modes:
#
#   scripts/check-secrets.sh        scan added lines of the staged diff
#   scripts/check-secrets.sh --all  scan every tracked file (one-off audits)
#
# Generic live-credential patterns only. Test values (sk_test_, whsec_test)
# and bare prefixes never match: every pattern needs a long token tail.
# Reports locations, never the matched credential.
set -euo pipefail
cd "$(dirname "$0")/.."

PATTERNS="sk_live_[A-Za-z0-9]{10,}|rk_live_[A-Za-z0-9]{10,}|whsec_[A-Za-z0-9+/=_-]{16,}|promo_[A-Za-z0-9]{12,}|ghp_[A-Za-z0-9]{20,}|github_pat_[A-Za-z0-9_]{20,}|AKIA[0-9A-Z]{16}|-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----|(CLOUDFLARE_API_TOKEN|CF_API_TOKEN)[[:space:]]*=[[:space:]]*[\"']?[A-Za-z0-9_.-]{30,}"

# Parse the staged diff without ever printing its content.
scan_staged() {
  git diff --cached -U0 --no-color --no-ext-diff --no-textconv --diff-filter=ACMRT -- \
  | awk -v patterns="$PATTERNS" '
      /^diff --git / { in_hunk = 0; next }
      !in_hunk && /^\+\+\+ / {
        file = substr($0, 5)
        sub(/^b\//, "", file)
        next
      }
      /^@@ / {
        rest = substr($0, 5)
        rest = substr(rest, index(rest, "+") + 1)
        line = int(rest)
        in_hunk = 1
        next
      }
      in_hunk && /^\+/ {
        if (substr($0, 2) ~ patterns) print file ":" line
        line++
        next
      }
      in_hunk && /^ / { line++ }
    '
}

mode=${1---staged}
case "$mode" in
  --staged) hits=$(scan_staged) ;;
  --all)
    if hits=$(git grep -lE -I -e "$PATTERNS" -- .); then
      :
    else
      status=$?
      [ "$status" -eq 1 ] || exit "$status"
    fi
    ;;
  *) echo "usage: $0 [--staged|--all]" >&2; exit 2 ;;
esac

if [ -n "$hits" ]; then
  printf 'check-secrets: FAIL: possible live credential in %s scan:\n%s\n' "$mode" "$hits" >&2
  echo "check-secrets: remove the secret (never commit credentials)" >&2
  exit 1
fi
echo "check-secrets: OK ($mode)"
