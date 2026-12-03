#!/usr/bin/env bash
# Behaviour checks for the packaged index-codebase launcher, run by the
# indexer-wrapper flake check (and by hand) as:
#   bash nix/check-indexer-wrapper.sh <indexer-store-path> <grammars-store-path>
# Needs bun on PATH. Every check prints PASS or exits non-zero with FAIL.
set -euo pipefail

indexer=$1
grammars=$2
wrapper="$indexer/bin/index-codebase"
app="$indexer/lib/ariadne-indexer"
work=$(mktemp -d)
export HOME="$work/home"
mkdir -p "$HOME"
unset XDG_DATA_HOME ARIADNE_DB_PATH ARIADNE_TABLE ARIADNE_GRAMMARS_DIR ARIADNE_OLLAMA_URL BUN_RUNTIME_TRANSPILER_CACHE_PATH

fail() {
  echo "FAIL: $*" >&2
  exit 1
}

pass() {
  echo "PASS: $*"
}

# run <cwd> <args...>: runs the launcher in <cwd>; sets code, output in $work/last.log.
run() {
  local dir=$1
  shift
  set +e
  (cd "$dir" && "$wrapper" "$@") >"$work/last.log" 2>&1
  code=$?
  set -e
  cat "$work/last.log"
}

# 1. Basename and executable bit (ariadne's refresh checks key on the basename).
[ "$(basename "$wrapper")" = "index-codebase" ] || fail "launcher basename"
[ -x "$wrapper" ] || fail "launcher is not executable"
pass "basename index-codebase"

# 2. A single exec on the last line (keeps the pid and fd 0); no placeholders left.
[ "$(grep -c '^exec ' "$wrapper")" = 1 ] || fail "launcher must exec exactly once"
[ "$(tail -n 1 "$wrapper" | cut -c1-5)" = "exec " ] || fail "exec is not the last line"
if grep -Eq '@[a-z]+@' "$wrapper"; then fail "unsubstituted placeholder"; fi
pass "exec on the last line"

# 3. Grammars: all six present; the default is the grammars store path; env overrides it.
for lang in typescript javascript rust c cpp python; do
  [ -s "$grammars/tree-sitter-$lang.wasm" ] || fail "grammar $lang missing from $grammars"
done
grep -qF "$grammars" "$wrapper" || fail "launcher does not reference $grammars"
default_trace=$(env -u ARIADNE_GRAMMARS_DIR PS4='+ ' bash -x "$wrapper" --help 2>&1 || true)
grep -qF "ARIADNE_GRAMMARS_DIR=$grammars" <<<"$default_trace" || fail "default grammars dir"
empty_trace=$(ARIADNE_GRAMMARS_DIR="" PS4='+ ' bash -x "$wrapper" --help 2>&1 || true)
grep -qF "ARIADNE_GRAMMARS_DIR=$grammars" <<<"$empty_trace" || fail "empty value must use the default"
custom_trace=$(ARIADNE_GRAMMARS_DIR=/custom/grammars PS4='+ ' bash -x "$wrapper" --help 2>&1 || true)
grep -qF "ARIADNE_GRAMMARS_DIR=/custom/grammars" <<<"$custom_trace" || fail "env override"
grep -qF "BUN_RUNTIME_TRANSPILER_CACHE_PATH=0" <<<"$default_trace" || fail "transpiler cache default"
pass "grammars default, override and cache env"

# 4. git is first on PATH.
git_dir=$(sed -n "s/^+ export '\{0,1\}PATH=\([^:']*\).*$/\1/p" <<<"$default_trace" | head -n 1)
[ -x "$git_dir/git" ] || fail "first PATH entry $git_dir has no git"
pass "git on PATH"

# 5. Strict arguments: unknown option and two positionals are usage errors (exit 2).
run "$work" --help
[ "$code" = 2 ] || fail "--help exit $code, want 2"
grep -q 'unknown option --help' "$work/last.log" || fail "--help message"
run "$work" one two
[ "$code" = 2 ] || fail "two positionals exit $code, want 2"
pass "strict arguments"

# 6. A hostile bunfig.toml and .env in the caller's cwd are ignored.
hostile="$work/hostile"
mkdir -p "$hostile"
printf 'preload = ["./boom.ts"]\n' >"$hostile/bunfig.toml"
printf 'process.exit(99);\n' >"$hostile/boom.ts"
printf 'ARIADNE_DB_PATH=%s\n' "$HOME/.local/share/ai-coding/codebase.lance" >"$hostile/.env"
run "$hostile" --help
[ "$code" = 2 ] || fail "hostile cwd --help exit $code, want 2 (99 = cwd bunfig preload ran)"
run "$hostile" --purge-only
[ "$code" != 3 ] || fail "cwd .env was loaded (legacy store refused, exit 3)"
[ "$code" != 99 ] || fail "cwd bunfig preload ran"
pass "cwd bunfig.toml and .env ignored"

# 7. The cwd is kept: a relative --purge-repo resolves against it.
repo="$work/repo"
mkdir -p "$repo"
run "$repo" --purge-repo . --db-path "$work/purge-store/codebase.lance"
grep -qF "Purging repo: $(cd "$repo" && pwd -P)" "$work/last.log" || fail "relative repo not resolved against cwd"
pass "cwd preserved"

# 8. Refresh lock: busy on a new open (exit 75); re-locked when fd 0 is the locked description.
lockdb="$work/lock-store/codebase.lance"
mkdir -p "$work/lock-store"
exec 9<>"$lockdb.refresh.lock"
LOCK_TS="$app/src/indexer/lock.ts" BUN_RUNTIME_TRANSPILER_CACHE_PATH=0 bun --eval 'import(String(process.env.LOCK_TS)).then((lock) => { const flock = lock.loadFlock(); if (!flock.ok) { console.error(flock.error.message); process.exit(1); } process.exit(flock.value(9, 6) === 0 ? 0 : 1); }).catch((err) => { console.error(err); process.exit(1); });' || fail "could not take the test lock on fd 9"
set +e
"$wrapper" --purge-only --db-path "$lockdb" </dev/null >"$work/busy.log" 2>&1
code=$?
set -e
cat "$work/busy.log"
[ "$code" = 75 ] || fail "held lock: exit $code, want 75"
grep -q 'held by another index run' "$work/busy.log" || fail "busy message"
set +e
"$wrapper" --purge-only --db-path "$lockdb" <&9 >"$work/inherited.log" 2>&1
code=$?
set -e
cat "$work/inherited.log"
[ "$code" != 75 ] || fail "inherited lock on fd 0 was reported busy"
if grep -q 'held by another index run' "$work/inherited.log"; then fail "inherited lock busy message"; fi
exec 9>&-
pass "refresh lock busy 75 and fd 0 re-lock (exit $code; 1 is expected: the empty store has no table)"

# 9. No test sources are shipped; the runtime entry points are.
shipped_tests=$(find "$app" -path "$app/node_modules" -prune -o -name '*.test.ts' -print)
[ -z "$shipped_tests" ] || fail "test files shipped: $shipped_tests"
[ ! -e "$app/test" ] || fail "test/ directory shipped"
[ -f "$app/scripts/check-tree-sitter-runtime.ts" ] || fail "smoke script missing"
[ -f "$app/src/indexer/cli.ts" ] || fail "cli entry missing"
pass "no test sources shipped"

echo "all launcher checks passed"
