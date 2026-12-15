//! The one fixed browser script handed to `ego-browser nodejs` (stdin). It is a constant: the
//! request travels only as base64 JSON in [`INPUT_SLOT`], inside a double-quoted string literal
//! — base64 has no quote, backslash or newline, so request data can never become code.
//!
//! What the script does, and nothing else:
//! - uses one Agent-owned TaskSpace named [`SPACE_NAME`] (a user-owned space of that name is
//!   left alone and reported; a space whose control is with the user is taken back only on an
//!   interactive call — the user pressed 「EGO 연결 확인」 — otherwise reported);
//! - keeps that space's managed Page on `https://gemini.google.com/agent`, navigating it only
//!   when it is elsewhere;
//! - runs one same-origin `page.fetch` (`cache: no-store`, `mode: same-origin`,
//!   `credentials: same-origin`, `redirect: error`) and prints a single result line —
//!   the status and the body only (no headers, no URL, no cookie);
//! - on an interactive call that finds Gemini signed out, hands the space to the user so they
//!   sign in themselves in the visible EGO window.
//!
//! It never touches other tabs, profiles, cookies or storage (no `cdp`, `evaluate`,
//! `profiles`, `claimTaskSpace`).

/// Stand-in for the base64 JSON input (replaced exactly once).
pub(crate) const INPUT_SLOT: &str = "__TEAMPROXY_GEMINI_EGO_INPUT__";
/// Prefix of the one result line the script prints.
pub(crate) const RESULT_MARK: &str = "TEAMPROXY_GEMINI_EGO_RESULT ";
/// Name of the Agent-owned TaskSpace used for Gemini.
pub const SPACE_NAME: &str = "TeamProxy Gemini";

pub(crate) const EGO_SCRIPT: &str = r#"const MARK = "TEAMPROXY_GEMINI_EGO_RESULT ";
const ORIGIN = "https://gemini.google.com";
const SPACE = "TeamProxy Gemini";
const PAGES = ["/agent"];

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

async function openSpace(interactive) {
  const spaces = typeof listTaskSpaces === "function" ? await listTaskSpaces() : [];
  const entry = (Array.isArray(spaces) ? spaces : []).find((s) => s && s.name === SPACE);
  if (entry && entry.ownership === "agentDelegatedToUser") {
    if (!interactive) return { stop: { kind: "handedOff" } };
    return { task: await takeOverTaskSpace(entry.id) };
  }
  if (entry && entry.ownership === "user") return { stop: { kind: "spaceInUse" } };
  return { task: await taskSpace(SPACE) };
}

async function managedPage(task, pagePath, navTimeout) {
  const pages = await task.pages();
  const page = pages.length > 0 ? pages[0] : await task.newPage();
  const url = await page.url();
  if (!sameOrigin(url) || pathOf(url) !== pagePath) {
    await page.goto(ORIGIN + pagePath, { timeout: navTimeout });
  }
  return page;
}

async function run(input) {
  const interactive = input.interactive === true;
  const fetchOk = input.op === "fetch" && typeof input.path === "string" && input.path.startsWith("/") && !input.path.startsWith("//");
  if (!PAGES.includes(input.pagePath) || (input.op !== "handOff" && !fetchOk)) return { kind: "rejected" };
  const opened = await openSpace(interactive);
  if (opened.stop) return opened.stop;
  const task = opened.task;
  if (input.op === "handOff") {
    await task.handOff();
    return { kind: "released" };
  }
  const page = await managedPage(task, input.pagePath, input.navTimeoutMs);
  if (!sameOrigin(await page.url())) {
    if (interactive) await task.handOff();
    return { kind: "needsLogin" };
  }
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
