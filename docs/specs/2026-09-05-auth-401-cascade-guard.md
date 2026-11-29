# Spec — 401 evidence rule (a 401 parks only on evidence, and a park is disprovable)

Status: implemented (rewritten 2026-11-29; the first version, the per-request
cascade guard, is kept under "Background")
Area: `src/account-manager.js` (`noteAuthAccepted`, `noteAuthUnaccepted`,
`clearAuthPark`, `clearAuthDoubt`, `endIfCancellationPassed`), `src/server.js` (`forwardRequest` 401/2xx, `handleCursorStream`,
`recheckSubscriptionDisabled` + `warmupAccount`)
Tests: `test/server-401-storm.test.js`, `test/server-401.test.js`,
`test/server-cursor.test.js`, `test/token-refresh.test.js`

## Rule

A 401 alone cannot tell a bad credential from a bad request or an upstream
flutter. So nobody is parked when a 401 arrives. The request itself is the
control experiment.

1. **Evidence.** A request R gets 401 from account A after A's refresh chance
   (one forced refresh + same-account retry for OAuth, unchanged). R records A
   with the time that attempt was dispatched (`ctx.auth401`, a Map; the cursor
   path's `authRefused`) and fails over. If another account later **accepts**
   R (a 2xx; for a stream the 2xx headers; on the cursor h2 path a readable
   first Connect frame that is no refusal), **every** account that refused R
   gets one piece of evidence. A request nobody accepts is never evidence
   (upstream-wide 401, a request-caused 401). An account that arrives already
   parked (its forced refresh just failed: the token endpoint's own verdict,
   `refresh-failed`) is no refuser.
2. **Suspect, then park.** The first piece marks the account suspect
   (`_authSuspectAt` = when R was accepted; it stays in rotation). Any
   acceptance of its credential clears the suspicion (`clearAuthDoubt`, one
   copy): its own next 2xx, a Codex usage-poll success or completed inference
   (`markAccountSuccess`), any probe 2xx, or new credentials
   (`updateAccountTokens`). A second piece parks it (`markAuthenticationError`,
   `auth-revoked`, same healing rules as before) only when that 401 attempt was
   **dispatched after** the suspicion — two requests in flight during one
   flutter are one piece, not two (the same "dispatched before" fence as the
   reset-credit ledger). A dispatch in the same millisecond does not count
   (conservative).
3. **Never the last account.** A park that would leave no available account
   (`hasOtherAvailableAccount`, the Codex usage watchdog's breaker) is held
   back; the suspicion stays and the next piece re-judges.
4. **A park is disprovable (Anthropic).** The organization-access recheck
   (`recheckSubscriptionDisabled`, paced by `subscriptionRecheckIntervalMs`,
   default 15 min, ticking at least once a minute) also probes Anthropic
   `auth-revoked` parks with the known probe shape (`probeTemplateFor`,
   skipping the OAuth usage report). A probe 2xx returns the account
   (`clearAuthPark`, log `Auth recheck succeeded … returning account to
   rotation`). A probe 401 leaves the park and is no evidence about anyone. A
   revoked credential cannot answer 2xx, so it never returns. A park made by
   the rule waits one interval before its first recheck.
5. **Visible.** `/teamclaude/status` carries `authSuspect` (ISO time or null)
   per account. Log lines: suspect (name + time), park, held back (last
   account), cleared, and one line per streak `401 from N account(s) … no
   account accepted it — not parking` (the streak ends at the next accepted
   request). Nothing else changes for the client: a request no account serves
   still ends in 401 (`… the accounts stay in rotation.` while any of them is
   un-parked).

Kept from before: the same-account forced refresh, the per-request exclusion
`ctx.auth401` and both "everyone failed auth" checks (a request nobody
authenticates surfaces its 401 at once instead of sitting out a continuity
wait; the HTTP/1.1 and cursor h2 paths share the predicate `failedAuthFor`),
refresh-failed parks, the Codex usage-poll watchdog, and the
`subscription-ended` inference. That inference rides `markAuthenticationError`:
with an operator-declared cancellation date that has **passed**, the first 401
that survives the refresh is evidence on its own (`endIfCancellationPassed`,
no acceptance elsewhere needed, a one-account pool included); with an unknown
date it happens at the park (the second piece), so a one-account Codex pool
never infers it from request 401s.

Forced refresh, once per dead credential: when a forced refresh produced a new
token and that token was refused too, the account gets no further forced
refresh on its 401s (`_refreshUnhelpful`) until its credential is accepted or
replaced (`clearAuthDoubt`). A one-account pool with a dead credential then
pays one token rotation for the whole streak and one upstream 401 per request.
A refresh that changed nothing (failed without parking) does not set it.

Removed: the park at the 401 moment, the `_authParkSeq` ownership stamp and
rollback, `ctx.authParked`, `ctx.authCascade`, `AUTH_401_CASCADE_THRESHOLD`,
and the relabel of a refresh-failed park to `auth-revoked` on a still-valid
token (it was a 401-moment park too, and it dropped `_errorFromUsagePoll` — the
MEDIUM follow-up below).

The cursor h2 path uses the same methods. It now walks every account on a
refusal (bounded by `tried`) instead of passing the second refusal through, so
a third account can accept and make the evidence; with none left the dead end
answers `unauthenticated` "every account failed authentication" only when every
account the stream tried refused it or is parked (one refusal and one lost
upstream says "could not reach").

## Measured (2026-11-29)

Upstream answering every account 401 after 20 ms, 6 accounts, 20 rounds each:

| concurrent requests | before: rounds with a park, worst | after |
|---|---|---|
| 2 | 0/20, 0/6 | 0/20, 0/6 |
| 4 | 0/20, 0/6 | 0/20, 0/6 |
| 8 | 16/20, 6/6 | 0/20, 0/6 |
| 16 | 20/20, 6/6 | 0/20, 0/6 |

Random 50% 401 whatever the account, 500 requests (10 at a time), 6 accounts:

| | requests 200 | worst parked | fewest usable | parked after it ends |
|---|---|---|---|---|
| before | 34/500 | 6/6 | 0 | 6 (until restart) |
| after, recheck 40 ms | 432/500 | 4/6 | 2 | 0 within 45 ms |
| after, recheck off | 312/500 | 5/6 | 1 | 5 (until restart) |

A genuinely refused account (401 every time, others 200) is parked after two
wasted round trips (plus, for OAuth, the forced refresh and retry on the first;
the second skips it when that refresh produced a token that was refused), also
with 8 concurrent requests (the first wave's attempts all left before the
suspicion: one piece).

## Reviewed sequences

Each was checked against the rule above; the first two broke the first draft
of this rewrite and shaped rules 1 (every refuser) and 3–4.

1. **Upstream-wide 401, any concurrency** (the 2026-09-05 incident, audit
   atp8laz): no request is accepted → no evidence → nobody parked. Closed.
2. **Flutter tail**: A refuses R1, B accepts → suspect. R2's A attempt left
   before that → not counted. A's next 2xx clears — or, on an account that
   carries little traffic, its next probe 2xx / Codex usage-poll success, so
   a suspicion does not wait days for an unrelated second flutter. Closed.
3. **Partial flutter** (a random share of requests 401s whatever the account,
   or accounts recover at different times): pieces pile up on healthy accounts
   and some are parked. Rule 3 keeps one account serving; rule 4 returns every
   wrongly parked Anthropic account within one recheck interval of the flutter
   ending. Closed for Anthropic; see limits for the other pools.
4. **Two refused-but-refreshable accounts ahead of a good one** (A401 → C401 →
   B200 on every request): with "only one refuser counts" no evidence ever
   formed and every request paid 4 wasted 401s and 2 refreshes. Rule 1 gives
   both a piece; both are parked on the second request. Closed.
5. **Genuine revocation of one account**, sequential or 8 concurrent: parked
   on the second independent piece; never dispatched again; the recheck probe
   keeps 401ing, so it stays parked. Closed.
6. **Request-caused 401** (a bad request every account refuses) mixed with
   good traffic: the bad request is never accepted → no evidence; good
   traffic's 2xx clears any suspicion. Closed.
7. **A shape only some accounts refuse** (e.g. a beta or model one org may not
   use): those accounts may be parked after two such requests with no own 2xx
   in between; the recheck's known probe returns them, so at worst two wasted
   round trips per recheck interval. Accepted.
8. **One-account pool**: nothing else can accept → never parked; the first
   request pays the forced refresh + retry, every later one a single upstream
   401 (no forced refresh until the credential is accepted or replaced); one
   log line per streak. A Codex account past its declared cancellation date is
   marked `subscription-ended` at its first 401. Accepted (parking it would
   only replace the 401 with "no account").
9. **Slow 401** arriving after another request was accepted: judged by its
   dispatch time, not its arrival. Closed.
10. **Codex serves from one account at a time** and stays on the account that
    served after a failover, so a refused Codex account gets its second request
    only when the primary moves back; until then it carries no traffic. No
    harm.
11. **Refresh-failed account visited first**: no refuser, so the account after
    it still gets its evidence. Closed.

## Remaining limits

- **Pools outside Anthropic** (codex, agy, grok, cursor) have no inference-shaped
  probe, so rule 4 does not apply: a sustained partial flutter can shrink a
  multi-account non-Anthropic pool to one account (rule 3), and a wrong park
  there heals as before (re-import, restart; Codex keeps its own poll rules).
  A suspicion carries no expiry: on agy, grok and cursor (no usage-poll
  success clears it, no probe) it lasts until the account's own next 2xx, so
  two unrelated flutters far apart can still park a rarely used account there.
- `subscriptionRecheckIntervalMs: 0` or `activeWarmup: false` turns rule 4 off
  for Anthropic too (the third row of the flutter table).
- Rule 4 needs a committed probe template (the first accepted request, or the
  one restored from the quota snapshot).

## Background — the first version (2026-09-05) and why it was replaced

2026-09-05, a production pool lost most of its usable accounts within seconds:
a SINGLE request walked the failover chain and every account it touched
answered 401, even right after a successful token refresh; each was parked
`auth-revoked` and stayed parked for ~1.5 h until a restart. A probe afterwards
returned 200 on every one.

The first fix kept parking at the first 401 and added a **per-request cascade
guard**: when a second distinct account refused the same request, that request
rolled back the park it had made (ownership stamp `_authParkSeq`, guarded by
the observable state, not by the credential generation) and parked nobody
else for it; only unexplained 401s counted. It never discarded independent
evidence (a refresh-failed park kept its label).

It saw one request at a time, but a park is fleet-wide state. With more
requests in flight than accounts, each treated another's first park as
"already explained" and skipped it, so nobody saw a second refusal and nothing
was rolled back: 8 concurrent requests on 6 accounts parked the whole pool in
16 of 20 runs (table above; audit atp8laz, 2026-11-29). A one-account pool had
no second account to roll anything back, so one transient 401 parked it until
restart. Fixing this a second time by adding windows or counters would have
patched the same structure; the rewrite changes what counts as evidence
instead.

Follow-ups the first version left, now closed: the relabel branch that dropped
`_errorFromUsagePoll` (MEDIUM) is gone; the stale `_authParkSeq` (LOW) no
longer exists.

## Rollback

Reverting the commit restores the cascade guard. Nothing is persisted
(`_authSuspectAt` and `auth-revoked` parks are in memory), so no migration.
