# Documentation index

Everything under `docs/` is written for whoever operates this proxy next. Start
with the runbook that matches your symptom; read the spec only when you need to
know why the code behaves that way.

Some documents are in Korean, some in English. Each entry below is in the
language of its file.

## What lives where

| Directory | Contents |
|---|---|
| [`specs/`](specs/) | One file per behavior change: goal, non-goals, acceptance criteria, the verified upstream contract it depends on, and the evidence that closed it. Named `YYYY-MM-DD-<topic>.md` |
| [`plans/`](plans/) | The implementation plan paired with a spec of the same date and topic: scope, explicit non-scope, task checklist |
| [`runbooks/`](runbooks/) | Symptom-first operational procedures. Read-only diagnosis first, recovery second, prevention last |
| [`evidence/`](evidence/) | Frozen excerpts with source SHA-256 hashes, so an independent reviewer can check a claim without pulling whole files into a review bundle |
| [`assets/`](assets/) | Images referenced by the READMEs (hero, dashboard screenshot, footer preview) |
| [`reference/`](reference/) | `upstream-README.md`: the upstream (sangrokjung/teamclaude) English README, kept as a detailed reference. Moved here 2026-10-10 when the root README was rewritten for teamproxy |
| [`install/`](install/) | Install guides for all five pools, the footers and the Claude status line (Korean, listed under [Install guides](#install-guides) below). Moved here 2026-10-10 from the former `cineraria01/teamcodex` repo |

Operational context for the upstream production deployment is summarized in the
[upstream README copy's Operations section](reference/upstream-README.md#operations);
do not follow that copy's install or command sections in this fork.
Day-to-day operation of this fork's five pools is in the
[root README](../README.md#서버-운영) (Korean).

## Install guides

| Guide | Open this when… |
|---|---|
| [INSTALL-ALL](install/INSTALL-ALL.md) | 새 macOS·Linux 머신에 다섯 풀(teamclaude·teamcodex·teamagy·teamgrok·teamcursor), 래퍼, launchd·systemd 상시 실행, 상태줄을 처음부터 설치할 때 |
| [INSTALL-WINDOWS](install/INSTALL-WINDOWS.md) | Windows PC에 같은 풀을 설치기 한 명령(`scripts/install-win.mjs`)으로 깔거나 `update`·`restart`·`stop`을 맞출 때 |
| [APP-INSTALL](install/APP-INSTALL.md) | 셀비 같은 앱이 사용자 동의를 받은 뒤 프록시를 비대화형(`install-app.mjs`)으로 설치·확인·제거할 때 |
| [HUD](install/HUD.md) | CLI 아래 하단 줄(다섯 풀)의 표시·키 조작·실행기 동작을 알아야 하거나, 에이전트·스크립트에서 `teamcodex run -- exec`를 쓸 때 |
| [SETUP](install/SETUP.md) | `teamcodex status`가 아직 안 되는 머신에서 Codex 프록시와 실행기를 먼저 준비할 때 |

## Runbooks

| Runbook | Open this when… |
|---|---|
| [codex-pool-exhaustion](runbooks/codex-pool-exhaustion.md) | Every Codex turn dies with `exceeded retry limit, last status: 429 Too Many Requests`, or `usableCount` is `0` on the status endpoint |
| [teamcodex-runtime-deployment](runbooks/teamcodex-runtime-deployment.md) | You need to know which commit the running proxy serves (`x-teamcodex-source-hash`, `.teamproxy-commit`) or are updating it (`teamcodex update`); the old artifact/deployer paths below its header are a record (tools deleted 2026-11-29) |
| [teamcodex-launchd-bootout-recovery](runbooks/teamcodex-launchd-bootout-recovery.md) | Nothing answers on port 3457 and clients report `Connection failed: error sending request`; the launchd job (`com.local.teamcodex` today) is missing from the domain and needs `bootstrap`, while a plain restart is `hc kill teamcodex-proxy` |
| [ambiguous-dispatch-502](runbooks/ambiguous-dispatch-502.md) | Claude Code가 `502 Upstream connection failed after dispatch. Request was not replayed.`를 보이고, 요청이 upstream에 닿았는지와 자동 safe-reopen이 어떻게 도는지 알아야 할 때 |
| [claude-subscription-disabled](runbooks/claude-subscription-disabled.md) | Claude Code가 403과 `oauth_not_allowed_for_organization`으로 끝나고, 조직 차단을 쿼터 문제와 가려야 할 때 |
| [subscription-and-agent-session-recovery](runbooks/subscription-and-agent-session-recovery.md) | 계정이 `usable:false`로 보여 구독 연체로 단정하기 전에 확인할 때(§1). qjc-agent 세션 상한 절은 Herdr 운영에서는 쓰지 않는 기록 |
| [claude-setup-token-accounts](runbooks/claude-setup-token-accounts.md) | Claude 풀을 장기 토큰(`claude setup-token`) 계정으로 운영하면서, 프록시가 refresh 없는 계정을 어떻게 다루는지·교체를 어떻게 반영하는지 알아야 할 때 |
| [claude-wrapper-permission-denied](runbooks/claude-wrapper-permission-denied.md) | 손으로 만든 `~/.local/bin/claude` 래퍼가 설치본의 `src/index.js`를 직접 `exec`하다 `permission denied`로 Claude가 뜨지 않을 때 |
| [codex-provider-session-recovery](runbooks/codex-provider-session-recovery.md) | A running Codex TUI did not pick up the proxy provider, or a TeamCodex-launched Codex process exited and the exact session has to be resumed (today only `teamcodex resume <ID>`; the cmux binding and 502 watchdog parts are a record) |
| [main-worker-codex-session-recovery](runbooks/main-worker-codex-session-recovery.md) | 기록만: 2026-08-11 cmux·qjc-agent 시절 메인과 worker Codex 사이 SSH `Broken pipe` 사고의 복구 절차. Herdr 운영에서는 쓰지 않는다 |

## Conventions

- A spec and its plan share a date and topic
  (`specs/2026-08-30-account-reauthentication.md` pairs with
  `plans/2026-08-30-account-reauthentication.md`).
- Specs record evidence as the exact command that produced it, with pass/fail
  counts, not a summary claim.
- Runbooks lead with the symptom string an operator will actually see, and
  separate read-only diagnosis from anything that mutates state.
- Nothing in this directory contains account addresses, tokens, or proxy API
  keys. Use placeholders such as `account-a@example.com` when adding examples.
- The same rule covers anything that identifies whoever runs the proxy: how many
  accounts are in a pool, customer or project names, other machines' hostnames
  and home directories, private branch names, and session UUIDs. Runbooks that
  grew out of a real incident keep the procedure and drop the identifiers.
