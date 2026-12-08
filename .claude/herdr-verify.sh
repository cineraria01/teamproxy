#!/usr/bin/env bash
# teamproxy landing check — `hc-lane land main` and the merger run it after the rebase and push only when it passes.
# Cross-repo landing contract (herdr-tools docs/hc-lane/merger-spec-verify.md), the one shell file CLAUDE.md allows.
# Runs the CLAUDE.md verification commands in full every time.
set -euo pipefail
# rustup installs with --no-modify-path leave cargo off PATH in non-login shells.
[ -d "$HOME/.cargo/bin" ] && PATH="$HOME/.cargo/bin:$PATH"
# Toolchain key mode: print the verifier's rustc/OS/arch as one whitespace-free line and exit 0 (no git/subdirs).
if [ -n "${HERDR_VERIFY_KEY-}" ]; then
  r_=$(rustc --version | awk '{print $2}') || exit 1
  printf 'rustc%s/%s/%s\n' "$r_" "$(uname -s)" "$(uname -m)"
  exit 0
fi
command -v cargo >/dev/null || { echo "[herdr-verify] cargo not found — install Rust: rustup (https://rustup.rs) with --no-modify-path"; exit 1; }
sysroot_=$(rustc --print sysroot)
for t_ in x86_64-pc-windows-msvc x86_64-unknown-linux-gnu; do
  [ -d "$sysroot_/lib/rustlib/$t_" ] || { echo "[herdr-verify] missing target $t_ — run: rustup target add $t_"; exit 1; }
done
cargo clippy --version >/dev/null 2>&1 || { echo "[herdr-verify] clippy not found — run: rustup component add clippy"; exit 1; }
cd "$(git rev-parse --show-toplevel)"
# Skip only when this exact clean tree already passed (origin has refs/herdr/verified/<tree>).
if [ -n "${HERDR_VERIFIED_TREE-}" ]; then
  vt_=$(git rev-parse -q --verify 'HEAD^{tree}' 2>/dev/null) || vt_=
  if [ "$vt_" = "$HERDR_VERIFIED_TREE" ] && vs_=$(git status --porcelain --untracked-files=no 2>/dev/null) && [ -z "$vs_" ] &&
    vr_=$(git ls-remote origin "refs/herdr/verified/$vt_" 2>/dev/null) && [ -n "$vr_" ]; then
    echo "건너뜀 검증 — tree $vt_ already passed (refs/herdr/verified)"
    exit 0
  fi
  echo "[herdr-verify] HERDR_VERIFIED_TREE does not match this tree, the work tree or the remote record — verifying"
fi
unset HERDR_VERIFIED_TREE
# Tests never see the landing tool's own control variables.
while IFS= read -r v_; do unset "$v_"; done < <(compgen -e | grep -E '^HERDR_(VERIFY|SPEC)_' || true)

run() { echo "[herdr-verify] cargo $*"; cargo "$@"; }
run test --workspace
run clippy --workspace --all-targets -- -D warnings
run check --workspace
run check --workspace --target x86_64-pc-windows-msvc
run check --workspace --target x86_64-unknown-linux-gnu
run build --bin teamproxy --bin teamproxy-gui
echo "[herdr-verify] ok"
