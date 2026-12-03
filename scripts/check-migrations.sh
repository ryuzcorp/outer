#!/bin/sh
# CI guard for append-only SQLx migrations in crates/outer/migrations/:
# every file must be named NNNN_snake_case.sql and the numbers must form one
# contiguous 0001..N sequence (past collisions: two 0003s, 0005->0006, 0010,
# 0011->0012, 0014->0017). A migration already on origin/main must never be
# edited or renamed: ship a new migration instead.
set -eu
cd "$(dirname "$0")/.."
dir=crates/outer/migrations
case "${1:-}" in
  "") staged=0 ;;
  --staged) staged=1 ;;
  *) echo "usage: $0 [--staged]" >&2; exit 2 ;;
esac

status=0
fail() {
  echo "check-migrations: FAIL: $1" >&2
  status=1
}

if [ "$staged" -eq 1 ]; then
  paths=$(git ls-files --cached -- "$dir/")
elif [ -d "$dir" ]; then
  paths=$(for path in "$dir"/*; do
    if [ -e "$path" ]; then printf '%s\n' "$path"; fi
  done)
else
  paths=""
fi
if [ -z "$paths" ]; then
  fail "$dir: no migration files found"
fi

# entries holds one "NNNN file" line per well-named file; bad holds the rest.
entries=""
bad=""
count=0

while IFS= read -r path; do
  file=${path##*/}
  if printf '%s\n' "$file" | grep -Eq '^[0-9]{4}_[a-z][a-z0-9_]*\.sql$'; then
    num=${file%%_*}
    n=$(printf '%s' "$num" | sed 's/^0*//')
    if [ -z "$n" ]; then
      bad="$bad$file
"
    else
      entries="$entries$num $file
"
      count=$((count + 1))
    fi
  else
    bad="$bad$file
"
  fi
done <<EOF
$paths
EOF

suggestion=0001
if [ "$count" -gt 0 ]; then
  max=$(printf '%s' "$entries" | sort | tail -n 1 | cut -d' ' -f1)
  max_n=$(printf '%s' "$max" | sed 's/^0*//')
  if [ -z "$max_n" ]; then
    max_n=0
  fi
  suggestion=$(printf '%04d' $((max_n + 1)))

  dups=$(printf '%s' "$entries" | cut -d' ' -f1 | sort | uniq -d)
  while IFS= read -r dup; do
    if [ -n "$dup" ]; then
      same=$(printf '%s' "$entries" | grep "^$dup " | cut -d' ' -f2)
      keep=$(printf '%s\n' "$same" | head -n 1)
      others=$(printf '%s\n' "$same" | tail -n +2)
      seq=$((max_n + 1))
      plan=""
      while IFS= read -r f; do
        if [ -n "$f" ]; then
          stem=${f#*_}
          stem=${stem%.sql}
          plan="$plan$f -> $(printf '%04d' "$seq")_$stem.sql; "
          seq=$((seq + 1))
        fi
      done <<EOF
$others
EOF
      fail "duplicate migration number $dup: keep $keep, rename $plan"
    fi
  done <<EOF
$dups
EOF

  i=1
  while [ "$i" -le "$max_n" ]; do
    want=$(printf '%04d' "$i")
    if ! printf '%s' "$entries" | grep -q "^$want "; then
      after=$(printf '%s' "$entries" | sort | awk -v w="$want" '$1 > w { print $2; exit }')
      fail "gap: migration $want is missing; rename $dir/$after to $dir/${want}_<name>.sql and shift later files down by one"
    fi
    i=$((i + 1))
  done
fi

if [ -n "$bad" ]; then
  while IFS= read -r f; do
    if [ -n "$f" ]; then
      fail "$dir/$f: bad name (want NNNN_snake_case.sql like 0009_add_index.sql); rename to $dir/${suggestion}_<snake_case_description>.sql"
    fi
  done <<EOF
$bad
EOF
fi

# A migration already on main is shipped. CI supplies the base of its PR
# or the previous main tip (origin/main already points at HEAD on pushes).
# Local checks use the common ancestor with the most recently fetched main.
if base=$(git merge-base "${OUTER_MIGRATION_BASE:-origin/main}" HEAD 2>/dev/null); then
  if [ "$staged" -eq 1 ]; then
    rewritten=$(git diff --cached --name-only --no-renames --diff-filter=DMT "$base" -- "$dir")
  else
    rewritten=$(git diff --name-only --no-renames --diff-filter=DMT "$base" HEAD -- "$dir")
  fi
  while IFS= read -r path; do
    if [ -n "$path" ]; then
      fail "$path was already merged to origin/main; never edit or rename a shipped migration, add a new one instead"
    fi
  done <<EOF
$rewritten
EOF
else
  if [ -n "${OUTER_MIGRATION_BASE:-}" ]; then
    fail "could not resolve migration base $OUTER_MIGRATION_BASE"
  else
    echo "check-migrations: no merge base with origin/main; skipping shipped-migration check"
  fi
fi

if [ "$status" -eq 0 ]; then
  echo "check-migrations: OK: $count migration(s), contiguous 0001..$max"
fi
exit "$status"
