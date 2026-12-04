#!/usr/bin/env bash
# teamproxy landing check — `hc-lane land main` and the merger run it after the rebase and push only when it passes.
# The whole suite, every time (a test picked by the changed file's name missed most of what a core file breaks):
#   1. npm run lint (pinned eslint over the whole repo)
#   2. npm test (every test/*.test.js)
#   3. npm run test:hud (footer/status line Python and shell tests)
# Tests run without the variables a teamclaude session hands down (run-env/run-recovery fail under them) and without
# the landing tool's own HERDR_* control variables.
set -euo pipefail
# Toolchain key mode (herdr-tools docs/hc-lane/merger-spec-verify.md):
# Prints the verifier's Node/Python/OS/arch key as one whitespace-free line and exits 0 (no git/subdirs).
if [ -n "${HERDR_VERIFY_KEY-}" ]; then
  n_=$(node -v) || exit 1
  p_=$(python3 -c 'import platform; print(platform.python_version())') || exit 1
  u_=$(uname -s)/$(uname -m) || exit 1
  printf 'node%s/py%s/%s\n' "$n_" "$p_" "$u_"
  exit 0
fi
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
clean=(env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TEAMAGY_AGY_BIN -u TMUX -u TMUX_PANE
  -u HERDR_VERIFIED_TREE -u HERDR_VERIFY_GATE -u HERDR_SPEC_VERIFY -u HERDR_VERIFY_PARTS)
# …and any other HERDR_VERIFY_* / HERDR_SPEC_* control variable: the tests (child processes) never see one (same spec).
while IFS= read -r v_; do clean+=(-u "$v_"); done < <(compgen -e | grep -E '^HERDR_(VERIFY|SPEC)_' || true)

echo "[herdr-verify] npm run lint"
"${clean[@]}" npm run --silent lint
echo "[herdr-verify] npm test"
"${clean[@]}" npm test
echo "[herdr-verify] npm run test:hud"
"${clean[@]}" npm run --silent test:hud
echo "[herdr-verify] ok"
