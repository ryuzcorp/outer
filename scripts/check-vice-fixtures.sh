#!/bin/sh
# Drift gate: the apply-engine fixture copies must match the VICE source.
#
# The Rust engine (`crates/outer/tests/fixtures/apply`) and the TypeScript
# engine (`vice/scripts/apply-fixtures`) stay byte-identical by contract, so
# this fetches ryuzcorp/vice at TEMPLATES_SHA (from crates/outer/src/templates.rs)
# and fails when its scripts/apply-fixtures differs from the vendored copy.
#
# Override the source for local proofs (never persisted, never credentials):
#   VICE_URL=file:///path/to/vice VICE_SHA=<sha> scripts/check-vice-fixtures.sh
set -eu

PIN_SHA=$(sed -n 's/^pub const TEMPLATES_SHA: &str = "\(.*\)";$/\1/p' crates/outer/src/templates.rs)
if [ -z "$PIN_SHA" ]; then
  echo "check-vice-fixtures: cannot read TEMPLATES_SHA from crates/outer/src/templates.rs" >&2
  exit 1
fi
URL=${VICE_URL:-https://github.com/ryuzcorp/vice}
SHA=${VICE_SHA:-$PIN_SHA}

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT INT TERM
git init -q "$tmp/vice"
git -C "$tmp/vice" remote add origin "$URL"
git -C "$tmp/vice" fetch --depth 1 --quiet origin "$SHA"
git -C "$tmp/vice" archive FETCH_HEAD scripts/apply-fixtures | tar -x -C "$tmp"

if diff -r "$tmp/scripts/apply-fixtures" crates/outer/tests/fixtures/apply >"$tmp/diff.out"; then
  echo "check-vice-fixtures: fixtures match vice at $SHA"
else
  cat "$tmp/diff.out"
  echo "check-vice-fixtures: VICE fixtures drifted at $SHA." >&2
  echo "To fix: copy that commit's scripts/apply-fixtures over" >&2
  echo "crates/outer/tests/fixtures/apply (or bump TEMPLATES_SHA to a VICE" >&2
  echo "commit carrying the new fixtures and re-vendor), then rerun this script." >&2
  exit 1
fi
