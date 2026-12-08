# AGENTS.md

The agent guide for this repository is **[`CLAUDE.md`](CLAUDE.md)**. Read it before changing anything: workspace layout,
hard constraints (pure-Rust TLS, strict OS isolation, zero legacy scripts), the five pools, BYOK, GUI, and verification
commands all live there, and only there.

This file only points at it. Do not grow it back into a duplicate copy — edit `CLAUDE.md` instead.

What a Codex session needs on top of `CLAUDE.md`:

- Run Codex through the pool with `teamcodex …` (`teamcodex run -- exec …` for a one-shot run). A bare `codex`/`codex exec`
  does not go through the proxy, and `teamclaude codex …` would write Codex accounts into the Claude config.
- Verification: `cargo test --workspace`, `cargo clippy --workspace --all-targets -- -D warnings`, and 3-OS `cargo check`.
- This is the owner's fork (`cineraria01/teamproxy`). Never open PRs, issues, or pushes against upstream repositories.
