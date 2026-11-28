#!/usr/bin/env bash
# teamproxy landing check — `hc-lane land main` runs it after the rebase and pushes only when it passes.
# The full `npm test` is not the gate: 41~48 environment-bound failures exist on origin/main too. So:
#   1. npx eslint@10.15.0 src/
#   2. node --test on what changed since `git merge-base HEAD origin/main`: changed test/*.test.js, plus
#      test/<name>.test.js and test/<name>-*.test.js for each changed src/<name>.js (src/index.js, which has none:
#      run-env, run-recovery, remote, config)
#   3. python3 test/hud/test_*.py when src/hud/ or test/hud/ changed; statusline/test_statusline.py when statusline/ did
# Tests run without the variables a teamclaude session hands down (run-env/run-recovery fail under them).
set -euo pipefail
cd "$(git rev-parse --show-toplevel)"
# Speculative-verify record (herdr-tools docs/hc-lane/merger-spec-verify.md): `hc-lane land` hands down
# HERDR_VERIFIED_TREE=<tree> only when origin has refs/herdr/verified/<tree> for this same script blob.
# Skip only when HEAD^{tree} is that tree, tracked files are clean and the remote record still exists;
# anything else (or a failed lookup) verifies as usual. The merger Mac is often 4x oversubscribed, and
# re-running timing-bound tests there bounced a change an idle verifier had already passed (2026-11-29).
if [ -n "${HERDR_VERIFIED_TREE-}" ]; then
  vt_=$(git rev-parse -q --verify 'HEAD^{tree}' 2>/dev/null) || vt_=
  if [ "$vt_" = "$HERDR_VERIFIED_TREE" ] && vs_=$(git status --porcelain --untracked-files=no 2>/dev/null) && [ -z "$vs_" ] &&
    vr_=$(git ls-remote origin "refs/herdr/verified/$vt_" 2>/dev/null) && [ -n "$vr_" ]; then
    echo "[herdr-verify] skipped — tree $vt_ already passed (refs/herdr/verified)"
    exit 0
  fi
  echo "[herdr-verify] HERDR_VERIFIED_TREE does not match this tree, the work tree or the remote record — verifying"
fi
unset HERDR_VERIFIED_TREE
base=$(git merge-base HEAD origin/main)
clean=(env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE
  -u HERDR_VERIFIED_TREE -u HERDR_VERIFY_GATE -u HERDR_SPEC_VERIFY -u HERDR_VERIFY_PARTS)

echo "[herdr-verify] eslint src/"
# Pinned: eslint is no devDependency, and an unpinned npx would follow every new major (and need the network).
npx --yes eslint@10.15.0 src/

tests=()
hud=0
statusline=0
while IFS= read -r f; do
  case $f in
    test/hud/*|src/hud/*) hud=1 ;;
    statusline/*) statusline=1 ;;
    test/*.test.js) [ -f "$f" ] && tests+=("$f") ;;
    # No test/index*.test.js: the CLI dispatcher's own suites.
    src/index.js) tests+=(test/run-env.test.js test/run-recovery.test.js test/remote.test.js test/config.test.js) ;;
    src/*.js)
      name=$(basename "$f" .js)
      for t in "test/$name.test.js" test/"$name"-*.test.js; do [ -f "$t" ] && tests+=("$t"); done ;;
  esac
done < <(git diff --name-only "$base" HEAD)

if [ "${#tests[@]}" -gt 0 ]; then
  # Unique, in a stable order (bash 3.2: no mapfile).
  list=$(printf '%s\n' "${tests[@]}" | sort -u)
  tests=()
  while IFS= read -r t; do tests+=("$t"); done <<< "$list"
  echo "[herdr-verify] node --test ${tests[*]}"
  "${clean[@]}" node --test --test-concurrency=1 "${tests[@]}"
else
  echo "[herdr-verify] no changed node tests since $(git rev-parse --short "$base")"
fi

if [ "$hud" = 1 ]; then
  for t in test/hud/test_*.py; do
    echo "[herdr-verify] python3 $t"
    "${clean[@]}" python3 "$t"
  done
fi
if [ "$statusline" = 1 ]; then
  echo "[herdr-verify] python3 statusline/test_statusline.py"
  "${clean[@]}" python3 statusline/test_statusline.py
fi
echo "[herdr-verify] ok"
