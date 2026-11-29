# AGENTS.md

The agent guide for this repository is **[`CLAUDE.md`](CLAUDE.md)**. Read it before changing anything: commands,
hard constraints, architecture, the five pools, and the config ⇄ memory rules all live there, and only there.

This file only points at it. It used to be a copy of CLAUDE.md with "Claude Code" replaced by "Codex"; the copy drifted
for two months and described code that no longer existed (2026-11-29 docs audit). Do not grow it back into a copy —
change CLAUDE.md instead.

What a Codex session needs on top of CLAUDE.md:

- Run Codex through the pool with `teamcodex …` (`teamcodex run -- exec …` for a one-shot run). A bare `codex`/`codex exec`
  does not go through the proxy, and `teamclaude codex …` would write Codex accounts into the Claude config.
- Tests: `env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE npm test`, lint: `npm run lint`,
  footer/launcher: `npm run test:hud`.
- This is the owner's fork (`cineraria01/teamproxy`). Never open PRs, issues or pushes against the upstream repositories.
