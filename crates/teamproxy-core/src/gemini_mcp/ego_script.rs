//! The one fixed browser script handed to `ego-browser nodejs` (stdin). It is a constant: the
//! request travels only as base64 JSON in [`INPUT_SLOT`], inside a double-quoted string literal
//! — base64 has no quote, backslash or newline, so request data can never become code.
//!
//! What the script does, and nothing else:
//! - lists EGO browser profiles (`op: "listProfiles"`) via `profiles()`;
//! - uses one Agent-owned TaskSpace per profile (`"TeamProxy Gemini"` for the default profile or
//!   `"TeamProxy Gemini · <profileId>"` for other profiles), checking `ownership` and `profileId`
//!   via `listTaskSpaces()` (a user-owned space is left alone and reported; a mismatched profile
//!   is never used and a newly created mismatched space is closed with `finish({ keep: false })`);
//! - closes only its own Agent-owned space (`op: "closeSpace"`) when `validSpace` and ownership
//!   match, and `profileId` too when the request names one (an account scan names none to replace
//!   its space left on the former default profile);
//! - keeps that space's managed Page on `https://gemini.google.com/agent` or `/app`, never
//!   silently switching an `/agent` request to `/app` (during `probePage` scans, only an actual
//!   browser redirect to `/app` sets `landedPath` to `/app`; a transient `/agent` fetch error fails
//!   explicitly as `fetchFailed`);
//! - runs one same-origin `page.fetch` (`cache: no-store`, `mode: same-origin`,
//!   `credentials: same-origin`, `redirect: error`) — optionally followed by an in-page read-only
//!   usage fetch (`afterUsage`: `UsagePageQuery` + `VxUbXb`, measuring `UsagePageQuery`'s
//!   signature live from public `gstatic.com` islands JS bundles with `credentials: omit` when not
//!   already present) — or standalone `op: "readUsage"`, or one fixed image upload (`op: "upload"`,
//!   `POST https://push.clients6.google.com/upload/`, `mode: cors`, `credentials: include`,
//!   `redirect: error`), and prints a single result line — the status, body, fixed landed page
//!   path and optional usage payload only (no headers, no URL, no cookie), or why it stopped, with
//!   `notSent: true` when the request had not gone out;
//! - on an interactive call that finds Gemini signed out, hands the space to the user so they
//!   sign in themselves in the visible EGO window.
//!
//! It never touches other tabs, cookies or storage (no `cdp`, `evaluate`, `claimTaskSpace`,
//! `saveAs`, `process.env`, `import`, `require`, `response.headers`, `response.url`).

/// Stand-in for the base64 JSON input (replaced exactly once).
pub(crate) const INPUT_SLOT: &str = "__TEAMPROXY_GEMINI_EGO_INPUT__";
/// Prefix of the one result line the script prints (followed by the per-run random nonce + `" "`).
pub(crate) const RESULT_MARK_PREFIX: &str = "TEAMPROXY_GEMINI_EGO_RESULT:";
/// Name of the Agent-owned TaskSpace used for the default Gemini profile.
pub const SPACE_NAME: &str = "TeamProxy Gemini";

pub(crate) const EGO_SCRIPT: &str = r#"const MARK_PREFIX = "TEAMPROXY_GEMINI_EGO_RESULT:";
const ORIGIN = "https://gemini.google.com";
const UPLOAD_URL = "https://push.clients6.google.com/upload/";
const ISLANDS_ASSET_PREFIX = "https://www.gstatic.com/bg3/boq-bard-web/islands/assets/";
const EXECUTE_QUERY_SUFFIX = "/graphql/schemas/GEMINI_WEB_GRAPHQL/executeQuery";
const SPACE = "TeamProxy Gemini";
const PAGES = ["/agent", "/app"];

// Set right before the input's own request goes out: a result without it says `notSent`.
let requested = false;
const request = (page, url, options) => {
  requested = true;
  return page.fetch(url, options);
};

const emit = (result, nonce) =>
  console.log("\n" + MARK_PREFIX + String(nonce || "") + " " + JSON.stringify(result));

const decode = (b64) =>
  typeof Buffer !== "undefined"
    ? Buffer.from(b64, "base64").toString("utf8")
    : new TextDecoder().decode(Uint8Array.from(atob(b64), (c) => c.charCodeAt(0)));

const codeOf = (e) => {
  const text = [e && e.code, e && e.name, e && e.message].map((v) => String(v || "")).join(" ");
  const m = text.match(/EGO_[A-Z0-9_]{1,64}/);
  return m ? m[0] : "";
};

const failure = (e) => {
  const code = codeOf(e);
  if (code === "EGO_TASK_SPACE_NAME_IN_USE") return { kind: "spaceInUse" };
  if (/CONTROL|DELEGATED|HANDED|HAND_OFF/.test(code)) return { kind: "handedOff" };
  if (/TIMED_OUT|TIMEOUT/.test(code)) return { kind: "timeout" };
  return { kind: "error", code };
};

const sameOrigin = (raw) => {
  try {
    return new URL(raw).origin === ORIGIN;
  } catch {
    return false;
  }
};

const pathOf = (raw) => {
  try {
    return new URL(raw).pathname;
  } catch {
    return "";
  }
};

const isAppPath = (p) => p === "/app" || /^\/u\/\d+\/app$/.test(p);

const validSpace = (name) =>
  typeof name === "string" &&
  name.length <= 160 &&
  !/[\x00-\x1f\x7f]/.test(name) &&
  (name === SPACE || (name.startsWith(SPACE + " · ") && name.length > (SPACE + " · ").length));

const cleanProfileId = (v) =>
  typeof v === "string" && v.trim().length > 0 && v.length <= 128 && !/[\x00-\x1f\x7f]/.test(v)
    ? v.trim()
    : null;

const isSafeJsAsset = (name) =>
  typeof name === "string" &&
  name.length <= 120 &&
  /^[A-Za-z0-9._-]{1,120}\.js$/.test(name) &&
  !name.includes("..");

const isValidIslandsUrl = (u) => {
  if (typeof u !== "string" || !u.startsWith(ISLANDS_ASSET_PREFIX)) return false;
  const name = u.slice(ISLANDS_ASSET_PREFIX.length);
  return name.startsWith("islands-") && name.length > "islands-.js".length && isSafeJsAsset(name);
};

const isValidRpcSuffix = (p, suffix) =>
  typeof p === "string" &&
  p.startsWith("/") &&
  !p.startsWith("//") &&
  !p.includes("..") &&
  !p.includes("?") &&
  !/#/.test(p) &&
  !/[\x00-\x1f\x7f]/.test(p) &&
  p.endsWith(suffix);

const isValidVxPath = (p) => {
  if (typeof p !== "string" || /#/.test(p) || /[\x00-\x1f\x7f]/.test(p)) return false;
  const qIdx = p.indexOf("?");
  if (qIdx <= 0) return false;
  const base = p.slice(0, qIdx);
  const query = p.slice(qIdx + 1);
  return (
    isValidRpcSuffix(base, "/data/batchexecute") &&
    query.length > 0 &&
    !query.includes("?") &&
    /(?:^|&)rpcids=VxUbXb(?:&|$)/.test(query)
  );
};

const isValidSig = (s) => typeof s === "string" && /^[A-Za-z0-9+/=_-]{24,80}$/.test(s);

function extractUsageSig(text) {
  if (typeof text !== "string" || text.length === 0) return null;
  const unesc = (s) =>
    s
      .replace(/\\u003d/gi, "=")
      .replace(/\\u002f/gi, "/")
      .replace(/\\u002b/gi, "+")
      .replace(/\\\//g, "/");
  const preloadPatterns = [
    /"id"\s*:\s*"usage:0"[^}{]{0,400}"querySignature"\s*:\s*"([A-Za-z0-9+/=_\\-]{24,140})"/,
    /"querySignature"\s*:\s*"([A-Za-z0-9+/=_\\-]{24,140})"[^}{]{0,400}"id"\s*:\s*"usage:0"/,
  ];
  for (const re of preloadPatterns) {
    const m = text.match(re);
    if (m) {
      const sig = unesc(m[1]);
      if (isValidSig(sig)) return sig;
    }
  }
  const paramsRe = /["'`]?params["'`]?\s*:\s*\{/g;
  let pm;
  while ((pm = paramsRe.exec(text)) !== null) {
    const start = pm.index + pm[0].length - 1;
    let depth = 0;
    let inStr = "";
    let esc = false;
    let end = -1;
    const limit = Math.min(text.length, start + 2048);
    for (let i = start; i < limit; i++) {
      const ch = text[i];
      if (inStr) {
        if (esc) {
          esc = false;
        } else if (ch === "\\") {
          esc = true;
        } else if (ch === inStr) {
          inStr = "";
        }
        continue;
      }
      if (ch === "\"" || ch === "'" || ch === "`") {
        inStr = ch;
        continue;
      }
      if (ch === "{") depth++;
      else if (ch === "}") {
        depth--;
        if (depth === 0) {
          end = i + 1;
          break;
        }
      }
    }
    if (end < 0) continue;
    const block = text.slice(start, end);
    if (!/(?:^|[{,\s])["'`]?name["'`]?\s*:\s*["'`]UsagePageQuery["'`]/.test(block)) continue;
    const idMatch = block.match(/(?:^|[{,\s])["'`]?id["'`]?\s*:\s*["'`]([A-Za-z0-9+/=_\\-]{24,140})["'`]/);
    if (idMatch) {
      const sig = unesc(idMatch[1]);
      if (isValidSig(sig)) return sig;
    }
  }
  return null;
}

async function fetchPublicAsset(page, fileName, timeoutMs) {
  if (!isSafeJsAsset(fileName)) return null;
  try {
    const r = await page.fetch(ISLANDS_ASSET_PREFIX + fileName, {
      method: "GET",
      mode: "cors",
      credentials: "omit",
      cache: "no-store",
      redirect: "error",
      timeout: timeoutMs,
    });
    const status = Number(r && r.status) || 0;
    const body = r && typeof r.body === "string" ? r.body : "";
    return status === 200 && body.length > 0 ? body : null;
  } catch (e) {
    if (failure(e).kind === "timeout") throw e;
    return null;
  }
}

async function resolveUsageSignature(page, spec, remainingMs) {
  if (isValidSig(spec.querySignature)) {
    return { sig: spec.querySignature };
  }
  if (!isValidIslandsUrl(spec.islandsUrl)) {
    return { err: "islands_url_missing" };
  }
  const islandsFile = spec.islandsUrl.slice(ISLANDS_ASSET_PREFIX.length);
  const remIslands = remainingMs();
  if (remIslands <= 200) {
    return { err: "timeout" };
  }
  const islandsBody = await fetchPublicAsset(page, islandsFile, remIslands);
  if (!islandsBody) {
    return { err: "bundle_fetch_failed" };
  }
  const usageMatch = islandsBody.match(/(?:^|[^A-Za-z0-9._-])(usage-[A-Za-z0-9_-]+\.js)/);
  if (!usageMatch || !isSafeJsAsset(usageMatch[1])) {
    return { err: "signature_missing" };
  }
  const remUsage = remainingMs();
  if (remUsage <= 200) {
    return { err: "timeout" };
  }
  const usageBody = await fetchPublicAsset(page, usageMatch[1], remUsage);
  if (!usageBody) {
    return { err: "bundle_fetch_failed" };
  }
  const direct = extractUsageSig(usageBody);
  if (direct) {
    return { sig: direct };
  }
  const seen = new Set();
  const candidates = [];
  for (const m of usageBody.matchAll(/(?:^|[^A-Za-z0-9._-])(UsagePageSurface-[A-Za-z0-9_-]+\.js)/g)) {
    const f = m[1];
    if (isSafeJsAsset(f) && !seen.has(f)) {
      seen.add(f);
      candidates.push(f);
    }
  }
  let sharedCount = 0;
  for (const m of usageBody.matchAll(/(?:^|[^A-Za-z0-9._-])(shared-[A-Za-z0-9_-]+\.js)/g)) {
    const f = m[1];
    if (isSafeJsAsset(f) && !seen.has(f)) {
      seen.add(f);
      candidates.push(f);
      sharedCount++;
      if (sharedCount >= 5) break;
    }
  }
  for (const file of candidates) {
    const remCand = remainingMs();
    if (remCand <= 200) {
      return { err: "timeout" };
    }
    const body = await fetchPublicAsset(page, file, remCand);
    if (!body) continue;
    const sig = extractUsageSig(body);
    if (sig) return { sig };
  }
  return { err: "signature_missing" };
}

async function fetchUsageInPage(page, spec) {
  const out = {
    queryStatus: null,
    queryBody: null,
    queryError: null,
    vxStatus: null,
    vxBody: null,
    vxError: null,
  };
  if (
    !spec ||
    typeof spec !== "object" ||
    !isValidRpcSuffix(spec.executeQueryPath, EXECUTE_QUERY_SUFFIX) ||
    !isValidRpcSuffix(spec.xsrfPath, "/graphql/xsrfToken") ||
    !isValidVxPath(spec.vxPath) ||
    typeof spec.vxBody !== "string" ||
    spec.vxBody.length === 0
  ) {
    out.queryError = "rejected";
    out.vxError = "rejected";
    return out;
  }
  const totalBudgetMs = Math.max(1000, Number(spec.timeoutMs) || 20000);
  const deadline = Date.now() + totalBudgetMs;
  const remainingMs = () => deadline - Date.now();
  try {
    const resolved = await resolveUsageSignature(page, spec, remainingMs);
    if (resolved.err) {
      out.queryError = resolved.err;
    } else {
      let xsrf =
        typeof spec.xsrfToken === "string" &&
        spec.xsrfToken.trim().length > 0 &&
        spec.xsrfToken.trim().length <= 512 &&
        !/[\x00-\x1f\x7f]/.test(spec.xsrfToken)
          ? spec.xsrfToken.trim()
          : "";
      if (!xsrf) {
        const remX = remainingMs();
        if (remX <= 200) {
          out.queryError = "timeout";
        } else {
          const xr = await page.fetch(spec.xsrfPath, {
            method: "GET",
            headers: { accept: "text/plain" },
            cache: "no-store",
            mode: "same-origin",
            credentials: "same-origin",
            redirect: "error",
            timeout: remX,
          });
          const xStatus = Number(xr && xr.status) || 0;
          const xBody = xr && typeof xr.body === "string" ? xr.body.trim() : "";
          if (xStatus !== 200 || !xBody || xBody.length > 512 || xBody.startsWith("<") || /[\x00-\x1f\x7f]/.test(xBody)) {
            out.queryError = "xsrf_failed";
          } else {
            xsrf = xBody;
          }
        }
      }
      if (!out.queryError) {
        const remQ = remainingMs();
        if (remQ <= 200) {
          out.queryError = "timeout";
        } else {
          const qr = await page.fetch(spec.executeQueryPath, {
            method: "POST",
            headers: {
              "content-type": "application/json",
              accept: "application/json",
              "x-framework-xsrf-token": xsrf,
            },
            body: JSON.stringify({
              querySignature: resolved.sig,
              variables: {
                includeUsageLimits: true,
                g1Request: { entrypoints: [] },
                workspaceRequest: { recommendationsForSurfaceRequests: [] },
              },
            }),
            cache: "no-store",
            mode: "same-origin",
            credentials: "same-origin",
            redirect: "error",
            timeout: remQ,
          });
          out.queryStatus = Number(qr && qr.status) || 0;
          out.queryBody = qr && typeof qr.body === "string" ? qr.body : "";
        }
      }
    }
  } catch (e) {
    out.queryError = failure(e).kind === "timeout" ? "timeout" : "query_fetch_failed";
  }
  try {
    const remV = remainingMs();
    if (remV <= 200) {
      out.vxError = "timeout";
    } else {
      const vr = await page.fetch(spec.vxPath, {
        method: "POST",
        headers: {
          "x-same-domain": "1",
          "content-type": "application/x-www-form-urlencoded;charset=UTF-8",
        },
        body: spec.vxBody,
        cache: "no-store",
        mode: "same-origin",
        credentials: "same-origin",
        redirect: "error",
        timeout: remV,
      });
      out.vxStatus = Number(vr && vr.status) || 0;
      out.vxBody = vr && typeof vr.body === "string" ? vr.body : "";
    }
  } catch (e) {
    out.vxError = failure(e).kind === "timeout" ? "timeout" : "vx_fetch_failed";
  }
  return out;
}

async function listSpaces() {
  const spaces = typeof listTaskSpaces === "function" ? await listTaskSpaces() : [];
  return Array.isArray(spaces) ? spaces : [];
}

async function openSpace(spaceName, profileId, interactive) {
  const spaces = await listSpaces();
  const entry = spaces.find((s) => s && s.name === spaceName);
  if (entry) {
    if (entry.ownership === "user") return { stop: { kind: "spaceInUse" } };
    if (profileId && entry.profileId !== profileId) return { stop: { kind: "profileMismatch" } };
    if (entry.ownership === "agentDelegatedToUser") {
      if (!interactive) return { stop: { kind: "handedOff" } };
      const task = await takeOverTaskSpace(entry.id);
      if (profileId) {
        const after = (await listSpaces()).find((s) => s && (s.id === entry.id || s.id === task.spaceId));
        if (!after || after.profileId !== profileId) return { stop: { kind: "profileMismatch" } };
      }
      return { task };
    }
    return { task: await taskSpace(entry.id) };
  }
  if (profileId) {
    const task = await taskSpace(spaceName, { profileId });
    const after = (await listSpaces()).find((s) => s && (s.id === task.spaceId || s.name === spaceName));
    if (!after || after.profileId !== profileId) {
      try {
        await task.finish({ keep: false });
      } catch {}
      return { stop: { kind: "profileMismatch" } };
    }
    return { task };
  }
  return { task: await taskSpace(spaceName) };
}

async function closeSpace(spaceName, profileId, interactive) {
  const entry = (await listSpaces()).find((s) => s && s.name === spaceName);
  if (!entry) return { kind: "closed" };
  if (entry.ownership === "user") return { kind: "spaceInUse" };
  if (profileId && entry.profileId !== profileId) return { kind: "profileMismatch" };
  let task;
  if (entry.ownership === "agentDelegatedToUser") {
    if (!interactive) return { kind: "handedOff" };
    task = await takeOverTaskSpace(entry.id);
    if (profileId) {
      const after = (await listSpaces()).find((s) => s && (s.id === entry.id || s.id === task.spaceId));
      if (!after || after.profileId !== profileId) return { kind: "profileMismatch" };
    }
  } else {
    task = await taskSpace(entry.id);
  }
  await task.finish({ keep: false });
  return { kind: "closed" };
}

async function managedPage(task, pagePath, navTimeout, forceGoto) {
  const pages = await task.pages();
  const page = pages.length > 0 ? pages[0] : await task.newPage();
  const url = await page.url();
  if (forceGoto || !sameOrigin(url) || pathOf(url) !== pagePath) {
    await page.goto(ORIGIN + pagePath, { timeout: navTimeout });
  }
  return page;
}

async function run(input) {
  if (!input || typeof input !== "object") return { kind: "rejected" };
  if (input.op === "listProfiles") {
    if (typeof profiles !== "function") return { kind: "profiles", profiles: [] };
    const list = await profiles();
    const out = (Array.isArray(list) ? list : [])
      .filter((p) => p && typeof p.id === "string" && p.id.trim().length > 0)
      .map((p) => ({
        id: p.id.trim(),
        name: typeof p.name === "string" && p.name.trim().length > 0 ? p.name.trim() : p.id.trim(),
        isDefault: p.isDefault === true || p.default === true,
      }));
    return { kind: "profiles", profiles: out };
  }
  const interactive = input.interactive === true;
  const hasSpaceArg = input.spaceName !== undefined && input.spaceName !== null && input.spaceName !== "";
  const spaceName = hasSpaceArg ? (typeof input.spaceName === "string" ? input.spaceName.trim() : "") : SPACE;
  if (!validSpace(spaceName)) return { kind: "rejected" };
  const hasProfileArg = input.profileId !== undefined && input.profileId !== null && input.profileId !== "";
  const profileId = hasProfileArg ? cleanProfileId(input.profileId) : null;
  if (hasProfileArg && !profileId) return { kind: "rejected" };

  if (input.op === "closeSpace") {
    return await closeSpace(spaceName, profileId, interactive);
  }

  const fetchOk =
    input.op === "fetch" &&
    typeof input.path === "string" &&
    input.path.startsWith("/") &&
    !input.path.startsWith("//");
  const uploadOk =
    input.op === "upload" &&
    input.path === UPLOAD_URL &&
    input.method === "POST" &&
    typeof input.body === "string";
  const readUsageOk =
    input.op === "readUsage" &&
    input.afterUsage &&
    typeof input.afterUsage === "object";
  if (!PAGES.includes(input.pagePath) || (input.op !== "handOff" && !fetchOk && !uploadOk && !readUsageOk)) {
    return { kind: "rejected" };
  }

  const opened = await openSpace(spaceName, profileId, interactive);
  if (opened.stop) return opened.stop;
  const task = opened.task;
  if (input.op === "handOff") {
    await task.handOff();
    return { kind: "released" };
  }

  if (input.op === "readUsage") {
    const page = await managedPage(task, input.pagePath, input.navTimeoutMs, false);
    const landed = await page.url();
    if (!sameOrigin(landed)) {
      if (interactive) await task.handOff();
      return { kind: "needsLogin" };
    }
    if (input.pagePath === "/agent" && isAppPath(pathOf(landed))) {
      return { kind: "agentUnavailable" };
    }
    const usage = await fetchUsageInPage(page, input.afterUsage);
    return { kind: "usage", usage };
  }

  if (input.op === "upload") {
    const page = await managedPage(task, input.pagePath, input.navTimeoutMs, false);
    const landed = await page.url();
    if (!sameOrigin(landed)) {
      if (interactive) await task.handOff();
      return { kind: "needsLogin" };
    }
    if (input.pagePath === "/agent" && isAppPath(pathOf(landed))) {
      return { kind: "agentUnavailable" };
    }
    let response;
    try {
      response = await request(page, UPLOAD_URL, {
        method: "POST",
        headers: input.headers,
        body: input.body,
        cache: "no-store",
        mode: "cors",
        credentials: "include",
        redirect: "error",
        timeout: input.timeoutMs,
      });
    } catch (e) {
      const f = failure(e);
      if (f.kind !== "error") return f;
      if (interactive) await task.handOff();
      return { kind: "fetchFailed" };
    }
    return {
      kind: "ok",
      status: Number(response && response.status) || 0,
      body: response && typeof response.body === "string" ? response.body : "",
      landedPath: input.pagePath,
    };
  }

  const probePage = input.probePage === true;
  const options = {
    method: input.method,
    headers: input.headers,
    cache: "no-store",
    mode: "same-origin",
    credentials: "same-origin",
    redirect: "error",
    timeout: input.timeoutMs,
  };
  if (typeof input.body === "string") options.body = input.body;

  if (probePage) {
    if (input.pagePath !== "/agent" || input.path !== "/agent") return { kind: "rejected" };
    const page = await managedPage(task, "/agent", input.navTimeoutMs, true);
    const cur = await page.url();
    if (!sameOrigin(cur)) {
      if (interactive) await task.handOff();
      return { kind: "needsLogin" };
    }
    const targetPath = isAppPath(pathOf(cur)) ? "/app" : "/agent";
    let response;
    try {
      response = await request(page, targetPath, options);
    } catch (e) {
      const f = failure(e);
      if (f.kind !== "error") return f;
      if (interactive) await task.handOff();
      return { kind: "fetchFailed" };
    }
    return {
      kind: "ok",
      status: Number(response && response.status) || 0,
      body: response && typeof response.body === "string" ? response.body : "",
      landedPath: targetPath,
    };
  }

  const page = await managedPage(task, input.pagePath, input.navTimeoutMs, false);
  const landed = await page.url();
  if (!sameOrigin(landed)) {
    if (interactive) await task.handOff();
    return { kind: "needsLogin" };
  }
  if (input.pagePath === "/agent" && isAppPath(pathOf(landed))) {
    return { kind: "agentUnavailable" };
  }
  let response;
  try {
    response = await request(page, input.path, options);
  } catch (e) {
    const f = failure(e);
    if (f.kind !== "error") return f;
    if (interactive) await task.handOff();
    return { kind: "fetchFailed" };
  }
  const out = {
    kind: "ok",
    status: Number(response && response.status) || 0,
    body: response && typeof response.body === "string" ? response.body : "",
    landedPath: input.pagePath,
  };
  if (input.afterUsage && typeof input.afterUsage === "object") {
    try {
      out.usage = await fetchUsageInPage(page, input.afterUsage);
    } catch {
      out.usage = { queryError: "query_fetch_failed" };
    }
  }
  return out;
}

let result;
let nonce = "";
try {
  const parsed = JSON.parse(decode("__TEAMPROXY_GEMINI_EGO_INPUT__"));
  if (parsed && typeof parsed.resultNonce === "string") nonce = parsed.resultNonce;
  result = await run(parsed);
} catch (e) {
  result = failure(e);
}
if (!requested) result.notSent = true;
emit(result, nonce);
"#;
