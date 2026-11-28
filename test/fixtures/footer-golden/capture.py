#!/usr/bin/env python3
"""One-off: freeze what the Python footer (src/hud/statusline.py) and the Claude status line
(statusline/statusline-teamclaude.py) draw today, so the Node rewrite can be compared byte for byte.
Run: TZ=Asia/Seoul python3 test/fixtures/footer-golden/capture.py  (writes scenarios.json + golden.json here).
Goes away with the Python renderers (tp-footer-switch stage 1/2)."""

import contextlib
import copy
import datetime as dt
import importlib.util
import io
import json
import os
import sys
from pathlib import Path

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[2]
NOW = 1_800_000_000  # 2027-01-15 17:00 KST
H, D = 3600, 86400


def ms(offset):
    return (NOW + offset) * 1000


def acct(name, n, **kw):
    a = {"name": name, "accountUuid": f"uuid-{n}", "type": "oauth", "provider": "anthropic", "status": "active",
         "errorReason": None, "planType": None, "subscription": None, "usable": True, "quotaStale": False,
         "enabled": True, "priority": None, "order": n, "rank": None, "quota": {}, "inflight": 0,
         "maxConcurrent": 3, "rateLimitedUntil": None, "capacityCooling": {}, "capacityRecovered": {}}
    a.update(kw)
    return a


def claude_six():
    accts = [
        acct("lt-1", 1, order=2, quota={"unified5h": 0.26, "unified5hReset": ms(2 * H + 300), "unified7d": 0.16,
             "unified7dReset": ms(6 * D + 15 * H), "unified7dFable": 0.03, "unified7dFableReset": ms(6 * D + 15 * H)},
             profile={"rateLimitTier": "default_claude_max_20x", "subscriptionStatus": "active",
                      "subscriptionCreatedAt": "2026-03-20T03:00:00Z"}),
        acct("lt-2", 2, order=6, enabled=False, quota={"unified7d": 0.5, "unified7dReset": ms(3 * D)}),
        acct("lt-3", 3, order=4, usable=False, quota={"unified5h": 0.99, "unified5hReset": ms(40 * 60),
             "unified7d": 0.98, "unified7dReset": ms(2 * D + H), "unified7dFable": 0, "unified7dFableReset": ms(2 * D + H)},
             profile={"rateLimitTier": "default_claude_max_5x", "subscriptionStatus": "active",
                      "subscriptionCreatedAt": "2026-02-01T03:00:00Z"}),
        acct("lt-4", 4, order=5, status="error", errorReason="auth-revoked", usable=False, quota={}),
        acct("lt-5", 5, order=1, rank=1, priority=0, quota={"sessionWindowStated": False, "unified7d": 0.02,
             "unified7dReset": ms(6 * D + 20 * H), "unified7dFable": 0, "unified7dFableReset": ms(6 * D + 20 * H)},
             subscription={"endsAt": ms(20 * D)}),
        acct("lt-6-long-account-name", 6, order=3, quotaStale=True,
             quota={"unified5h": 0.75, "unified5hReset": ms(H), "unified7d": 0.92, "unified7dReset": ms(D + 11 * H),
                    "unified7dSonnet": 0.4, "unified7dSonnetReset": ms(D), "updatedAt": ms(-2 * H)}),
    ]
    return {"currentAccount": "lt-5", "currentAccountUuid": "uuid-5", "switchThreshold": 0.98,
            "usableCount": 3, "totalCount": 6, "accounts": accts}


def claude_throttled():
    s = claude_six()
    s["accounts"][0]["rateLimitedUntil"] = "2027-01-15T09:30:00.000Z"
    s["accounts"][0]["usable"] = False
    return s


def pool_six(provider):
    base = claude_six()
    for a in base["accounts"]:
        a["provider"] = provider
        a.pop("profile", None)
        a["quota"].pop("sessionWindowStated", None)
    accts = base["accounts"]
    accts[0]["planType"] = "pro"
    accts[0]["inflight"] = 1
    accts[2]["planType"] = "plus"
    accts[4]["planType"] = "team"
    accts[5]["capacityCooling"] = {"gpt-6-astra": ms(5 * 60)}
    accts[1]["capacityRecovered"] = {"m": ms(-60)}
    if provider == "codex":
        accts[0]["subscription"] = {"endsAt": ms(3 * D), "startsAt": ms(-27 * D)}
        accts[2]["subscription"] = {"endsAt": ms(-D), "source": "login"}
        accts[4]["subscription"] = {"endsAt": ms(10 * D), "state": "cancellation-scheduled"}
    if provider == "agy":
        accts[0]["quota"]["agyGroups"] = {"3p": {"fiveHour": {"utilization": 0.4, "reset": ms(3 * H)},
                                                 "weekly": {"utilization": 0.1, "reset": ms(5 * D)}}}
        accts[4]["quota"]["agyGroups"] = {"3p": {"weekly": {"utilization": 0.95, "reset": ms(2 * D)}}}
    return base


def one(provider):
    s = pool_six(provider) if provider != "claude" else claude_six()
    s["accounts"] = [s["accounts"][0]]
    s["accounts"][0]["order"] = 1
    s["currentAccount"], s["currentAccountUuid"] = "lt-1", "uuid-1"
    return s


def empty():
    return {"currentAccount": None, "currentAccountUuid": None, "switchThreshold": 0.98,
            "usableCount": 0, "totalCount": 0, "accounts": []}


def scenarios():
    out = {"now": NOW, "tz": "Asia/Seoul", "status": {}}
    for p in ("claude", "codex", "agy", "grok", "cursor"):
        out["status"][f"{p}/empty"] = empty()
        out["status"][f"{p}/one"] = one(p)
        out["status"][f"{p}/six"] = claude_six() if p == "claude" else pool_six(p)
    out["status"]["claude/throttled"] = claude_throttled()
    return out


def load(path, name, env):
    old = dict(os.environ)
    os.environ.clear()
    os.environ.update(env)
    try:
        spec = importlib.util.spec_from_file_location(name, path)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        return module
    finally:
        os.environ.clear()
        os.environ.update(old)


class FrozenDate(dt.date):
    @classmethod
    def today(cls):
        return dt.datetime.fromtimestamp(NOW).date()


def claude_render(status, color, model=None):
    env = {k: v for k, v in os.environ.items() if k not in ("NO_COLOR", "TEAMCLAUDE_HUD") and not k.startswith("TC_SL_")}
    if not color:
        env["NO_COLOR"] = "1"
    sl = load(ROOT / "statusline/statusline-teamclaude.py", "sl_color" if color else "sl_plain", env)
    sl.time.time = lambda: NOW
    sl.date = FrozenDate
    sl.load_status = lambda: (sl._normalize(copy.deepcopy(status)) if isinstance(status, dict) else status)
    session = {"model": {"display_name": model}} if model else {}
    buf = io.StringIO()
    old_stdin = sys.stdin
    sys.stdin = io.StringIO(json.dumps(session))
    try:
        with contextlib.redirect_stdout(buf):
            sl.main()
    finally:
        sys.stdin = old_stdin
    return buf.getvalue().rstrip("\n").split("\n")


def main():
    if os.environ.get("TZ") != "Asia/Seoul":
        sys.exit("run with TZ=Asia/Seoul")
    sc = scenarios()
    hud = load(ROOT / "src/hud/statusline.py", "hud", dict(os.environ))
    golden = {}
    for key, status in sc["status"].items():
        pool, _ = key.split("/")
        for color in (False, True):
            tone = "color" if color else "plain"
            if pool == "claude":
                golden[f"{key}/{tone}"] = claude_render(status, color)
                golden[f"{key}/{tone}/model"] = claude_render(status, color, "Opus 5.5")
                continue
            for width in (80, 120, 160):
                golden[f"{key}/{width}/{tone}"] = hud.render(copy.deepcopy(status), now=NOW, color=color, width=width,
                                                             agy=pool == "agy", grok=pool == "grok", cursor=pool == "cursor")
    for color in (False, True):
        tone = "color" if color else "plain"
        golden[f"claude/down/{tone}"] = claude_render(None, color)
        golden[f"claude/missing/{tone}"] = claude_render("missing", color)
    (HERE / "scenarios.json").write_text(json.dumps(sc, indent=1, ensure_ascii=False) + "\n")
    (HERE / "golden.json").write_text(json.dumps(golden, indent=1, ensure_ascii=False) + "\n")
    print(f"{len(sc['status'])} scenarios, {len(golden)} golden renders")


if __name__ == "__main__":
    main()
