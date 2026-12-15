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
//! - closes only its own Agent-owned space (`op: "closeSpace"`) when `validSpace`, ownership and
//!   `profileId` all match;
//! - keeps that space's managed Page on `https://gemini.google.com/agent` or `/app`, never
//!   silently switching an `/agent` request to `/app` (during `probePage` scans, only an actual
//!   browser redirect to `/app` sets `landedPath` to `/app`; a transient `/agent` fetch error fails
//!   explicitly as `fetchFailed`);
//! - runs one same-origin `page.fetch` (`cache: no-store`, `mode: same-origin`,
//!   `credentials: same-origin`, `redirect: error`) or one fixed image upload (`op: "upload"`,
//!   `POST https://push.clients6.google.com/upload/`, `mode: cors`, `credentials: include`,
//!   `redirect: error`) and prints a single result line — the status, body and fixed landed page
//!   path only (no headers, no URL, no cookie);
//! - on an interactive call that finds Gemini signed out, hands the space to the user so they
//!   sign in themselves in the visible EGO window.
//!
//! It never touches other tabs, cookies or storage (no `cdp`, `evaluate`, `claimTaskSpace`,
//! `saveAs`, `process.env`, `import`, `require`, `response.headers`, `response.url`).

/// Stand-in for the base64 JSON input (replaced exactly once).
pub(crate) const INPUT_SLOT: &str = "__TEAMPROXY_GEMINI_EGO_INPUT__";
/// Prefix of the one result line the script prints.
pub(crate) const RESULT_MARK: &str = "TEAMPROXY_GEMINI_EGO_RESULT ";
/// Name of the Agent-owned TaskSpace used for the default Gemini profile.
pub const SPACE_NAME: &str = "TeamProxy Gemini";

pub(crate) const EGO_SCRIPT: &str = r#"const MARK = "TEAMPROXY_GEMINI_EGO_RESULT ";
const ORIGIN = "https://gemini.google.com";
const UPLOAD_URL = "https://push.clients6.google.com/upload/";
const SPACE = "TeamProxy Gemini";
const PAGES = ["/agent", "/app"];

const emit = (result) => console.log("\n" + MARK + JSON.stringify(result));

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
  if (!PAGES.includes(input.pagePath) || (input.op !== "handOff" && !fetchOk && !uploadOk)) {
    return { kind: "rejected" };
  }

  const opened = await openSpace(spaceName, profileId, interactive);
  if (opened.stop) return opened.stop;
  const task = opened.task;
  if (input.op === "handOff") {
    await task.handOff();
    return { kind: "released" };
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
      response = await page.fetch(UPLOAD_URL, {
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
      response = await page.fetch(targetPath, options);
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
    response = await page.fetch(input.path, options);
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

let result;
try {
  result = await run(JSON.parse(decode("__TEAMPROXY_GEMINI_EGO_INPUT__")));
} catch (e) {
  result = failure(e);
}
emit(result);
"#;
