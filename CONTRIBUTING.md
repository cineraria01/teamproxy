# Contributing

Thanks for taking a look. This is a small project with a small surface, so contributing is simple.

## Before you start

There are three hard constraints. A change that breaks any of them will not be merged, no matter how
good it otherwise is.

1. **Zero runtime dependencies.** Node built-in modules only. Nothing goes into `dependencies`.
   This is an advertised property of the project: the proxy handles your credentials, so the supply
   chain surface is kept at zero on purpose.
2. **ES modules, Node 26+** (`engines` in package.json; proxy server and installers require Node 26, CI runs Node 26). The package is `"type": "module"`.
3. **ESLint globals are explicitly enumerated** in `eslint.config.js`. If you use a global that is not
   listed there (a timer, `crypto`, `TextEncoder`, …), add it to the `globals` map or `no-undef` fails.

## Running it

There is no build step.

```bash
node src/index.js <command>   # run any CLI command from source
npm test                      # node --test test/*.test.js
npm run test:hud              # footer launcher (Python, fake hc/herdr-app) + statusline/test_install.sh
npm run lint                  # pinned eslint@10.15.0 via npx (no devDependency)
```

Inside a session that runs through teamclaude (`TEAMCLAUDE_SESSION_SUPERVISED=1` is inherited) a few
`run-env`/`run-recovery` tests fail; run the suite as
`env -u TEAMCLAUDE_SESSION_SUPERVISED -u TEAMCLAUDE_HUD -u TMUX -u TMUX_PANE npm test`.

To exercise the proxy end to end, start `node src/index.js server` in one terminal and
`node src/index.js run` in another. Use `TEAMCLAUDE_CONFIG=./config.json` to keep a throwaway config
instead of touching `~/.config/teamclaude.json`.

## What makes a good PR

- **Tests.** Every behavior change needs a test. The suite runs on Node's built-in runner and needs
  no setup (a full run takes about a minute on a fast machine and a few on a loaded one — it starts real
  child processes and sockets), so there is no
  excuse to skip it.
- **Lint and tests green before you open the PR.** `npm run lint && npm test`, plus `npm run test:hud`
  when you touched Python or shell (the same three steps `.claude/herdr-verify.sh` runs before a merge).
- **One concern per PR.** A rotation fix and a TUI tweak are two PRs.
- **Explain the failure mode.** "Fixes X" is less useful than "when account A is throttled mid-stream
  and B has no measured quota, the request used to hang because …".

## Things that need care

Some parts of this codebase look simple and are not. If you are touching one of these, say so in the
PR description so it gets a closer read.

- **Config synchronization.** Three writers touch the config file concurrently (the running server
  persisting refreshed tokens, the TUI, and external CLI invocations). Always re-read from disk before
  writing (`atomicConfigUpdate`), match accounts by `accountUuid` first and `name` second, and never
  overwrite a fresher token with a staler one.
- **`expiresAt` units.** OAuth endpoints return seconds, Claude Code credentials use milliseconds.
  Everything goes through `normalizeExpiresAt`. Assuming one unit has been a recurring bug.
- **`POST /v1/oauth/token` is relayed untouched.** The client manages its own token lifecycle. Do not
  intercept or rewrite it.
- **Internal names that look stale but are not.** The HTTP endpoint `/teamclaude/status` and the config
  filename `teamclaude.json` keep their original names even though the package is published as
  `teamcodex`. Renaming them breaks running servers and existing user configs.

## Reporting a bug

Include the command you ran, what you expected, what happened, the proxy version
(`node <install>/src/index.js --version`, or `.teamproxy-commit` in the install folder; the pool wrappers pass
`--version` to the CLI they launch), and the output of `<pool> status` (`teamclaude`, `teamcodex`, `teamagy`,
`teamgrok` or `teambuild`, the Cursor pool, formerly `teamcursor`) with account names redacted. Never paste tokens, refresh tokens, or the contents of your config file.

## Scope

This project routes **your own** accounts from **one machine**. Features that help several people share
a single subscription seat are out of scope and will be declined.
