//! JSON-RPC 2.0 MCP server (`2026-07-28` and the older `initialize` versions) in front of the
//! tools. Every call passes the same gate: switch on → the owner's account → the tool's own
//! rules → written to the access log. Only then does an answer leave.

use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Instant;

use super::access::Deny;
use super::audit::{self, Entry};
use super::config::{self, ToolsConfig};
use super::owner::{self, Caller};
use super::tasks::tool::{self as task_tool, Asked};
use super::tasks::Tasks;
use super::tools::{self, Tool};

const MODERN_VERSION: &str = "2026-07-28";
const LEGACY_VERSIONS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const VERSION_META_KEY: &str = "io.modelcontextprotocol/protocolVersion";
const CLIENT_CAPS_META_KEY: &str = "io.modelcontextprotocol/clientCapabilities";
const SERVER_INFO_META_KEY: &str = "io.modelcontextprotocol/serverInfo";
const OFF_CODE: i64 = -32001;

fn server_identity() -> Value {
    json!({ "name": "teamproxy-chatgpt-tools", "version": env!("CARGO_PKG_VERSION") })
}

fn server_capabilities() -> Value {
    json!({ "tools": { "listChanged": false } })
}

fn supported_versions() -> Vec<&'static str> {
    std::iter::once(MODERN_VERSION)
        .chain(LEGACY_VERSIONS.iter().copied())
        .collect()
}

pub(super) fn rpc_error(id: Value, code: i64, message: &str, data: Option<Value>) -> Value {
    let mut error = json!({ "code": code, "message": message });
    if let Some(data) = data {
        error["data"] = data;
    }
    json!({ "jsonrpc": "2.0", "id": id, "error": error })
}

fn rpc_success(id: Value, mut result: Value, modern: bool) -> Value {
    if modern {
        result["resultType"] = json!("complete");
        result["_meta"] = json!({ SERVER_INFO_META_KEY: server_identity() });
    }
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn valid_id(id: &Value) -> bool {
    id.is_i64() || id.is_u64() || id.as_str().is_some_and(|s| !s.is_empty() && s.len() <= 128)
}

/// Settings as they are now, only while the tools are on.
fn enabled_config(dir: &Path) -> Result<ToolsConfig, Deny> {
    match config::load(dir) {
        Ok(cfg) if cfg.tools_enabled => Ok(cfg),
        Ok(_) => Err(Deny::Off),
        Err(_) => Err(Deny::ConfigUnreadable),
    }
}

async fn on_disk<T: Send + 'static>(
    work: impl FnOnce() -> Result<T, Deny> + Send + 'static,
) -> Result<T, Deny> {
    tokio::task::spawn_blocking(work)
        .await
        .unwrap_or(Err(Deny::ConfigUnreadable))
}

/// What came with a message besides the message.
#[derive(Debug, Clone, Default)]
pub struct Origin {
    /// Account identifiers from the request headers.
    pub subjects: Vec<String>,
    /// The tunnel's id of the request: the same one again is the same request, sent twice.
    pub request_id: Option<String>,
}

/// A refused call: why, and what else the caller may know.
#[derive(Debug)]
pub(super) struct Refusal {
    pub deny: Deny,
    pub data: Option<Value>,
}

impl From<Deny> for Refusal {
    fn from(deny: Deny) -> Self {
        Self { deny, data: None }
    }
}

pub struct ToolsMcpServer {
    dir: PathBuf,
    tasks: Arc<Tasks>,
}

impl ToolsMcpServer {
    /// The server for the state folder of `tasks`.
    pub fn new(tasks: Arc<Tasks>) -> Self {
        Self { dir: tasks.dir().to_path_buf(), tasks }
    }

    /// Answer one JSON-RPC message (`None` for a notification); a tool call by `deadline`.
    pub async fn handle(&self, msg: &Value, origin: &Origin, deadline: Instant) -> Option<Value> {
        let id = msg.get("id").cloned();
        let method = msg.get("method").and_then(Value::as_str);
        let well_formed = msg.get("jsonrpc").and_then(Value::as_str) == Some("2.0")
            && id.as_ref().is_none_or(valid_id);
        let Some(method) = method.filter(|_| well_formed) else {
            let id = id.filter(valid_id).unwrap_or(Value::Null);
            return Some(rpc_error(id, -32600, "Invalid Request", None));
        };
        let id = id?;

        let empty = Map::new();
        let params = match msg.get("params") {
            None => &empty,
            Some(Value::Object(m)) => m,
            Some(_) => return Some(rpc_error(id, -32602, "Params must be an object", None)),
        };
        let meta = match params.get("_meta") {
            None => None,
            Some(Value::Object(m)) => Some(m),
            Some(_) => return Some(rpc_error(id, -32602, "Metadata must be an object", None)),
        };
        let modern = method == "server/discover"
            || meta.is_some_and(|m| m.contains_key(VERSION_META_KEY) || m.contains_key(CLIENT_CAPS_META_KEY));

        if method == "tools/call" {
            let caller = Caller::from_call(meta, &origin.subjects);
            let result = match self.call_tool(params, caller, origin.request_id.as_deref(), deadline).await {
                Ok(data) => json!({
                    "isError": false,
                    "content": [{ "type": "text", "text": data.to_string() }],
                    "structuredContent": data,
                }),
                Err(Refusal { deny, data: None }) => json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": deny.message() }],
                }),
                Err(Refusal { deny, data: Some(data) }) => json!({
                    "isError": true,
                    "content": [{ "type": "text", "text": format!("{} {data}", deny.message()) }],
                    "structuredContent": data,
                }),
            };
            return Some(rpc_success(id, result, modern));
        }

        let dir = self.dir.clone();
        let cfg = match on_disk(move || enabled_config(&dir)).await {
            Ok(cfg) => cfg,
            Err(deny) => return Some(rpc_error(id, OFF_CODE, deny.message(), None)),
        };
        if modern {
            let requested = meta
                .and_then(|m| m.get(VERSION_META_KEY))
                .and_then(Value::as_str)
                .unwrap_or_default();
            if requested != MODERN_VERSION {
                let data = json!({ "supported": supported_versions(), "requested": requested });
                return Some(rpc_error(id, -32022, "Unsupported protocol version", Some(data)));
            }
        }
        let result = match method {
            "server/discover" => json!({
                "supportedVersions": supported_versions(),
                "capabilities": server_capabilities(),
            }),
            "initialize" => {
                let offered = params
                    .get("protocolVersion")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let agreed = LEGACY_VERSIONS
                    .iter()
                    .find(|v| **v == offered)
                    .unwrap_or(&LEGACY_VERSIONS[0]);
                json!({
                    "protocolVersion": agreed,
                    "capabilities": server_capabilities(),
                    "serverInfo": server_identity(),
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({ "tools": catalog(&cfg) }),
            _ => return Some(rpc_error(id, -32601, "Method not found", None)),
        };
        Some(rpc_success(id, result, modern))
    }

    async fn call_tool(
        &self,
        params: &Map<String, Value>,
        caller: Caller,
        request_id: Option<&str>,
        deadline: Instant,
    ) -> Result<Value, Refusal> {
        let tool = params.get("name").and_then(Value::as_str).and_then(Tool::parse);
        let empty = Map::new();
        let args = match params.get("arguments") {
            None => Some(&empty),
            Some(given) => given.as_object(),
        };
        let mut project = None;
        let work = self.gated(tool, args, caller, request_id, deadline, &mut project);
        let outcome = tokio::time::timeout_at(deadline.into(), work)
            .await
            .unwrap_or(Err(Deny::Timeout.into()));

        let path = args
            .and_then(|a| a.get("path").or_else(|| a.get("path_glob")))
            .and_then(Value::as_str);
        let refused = outcome.as_ref().err().map(|r| r.deny);
        let entry = Entry::new(tool.map_or("(unknown)", Tool::name), project.as_deref(), path, refused);
        let dir = self.dir.clone();
        let logged = tokio::task::spawn_blocking(move || audit::record(&dir, &entry)).await;
        if matches!(logged, Ok(Ok(()))) {
            return outcome;
        }
        let answer = outcome?;
        // Work nobody could look up in the log does not go on either.
        if let (Some(Tool::TaskStart), Some(id)) = (tool, answer["task_id"].as_str()) {
            self.tasks.cancel(id);
        }
        Err(Deny::LogFailed.into())
    }

    /// `project` becomes the asked project once it is known to be an allowed one (the log never
    /// keeps another text a caller sends as a name).
    async fn gated(
        &self,
        tool: Option<Tool>,
        args: Option<&Map<String, Value>>,
        caller: Caller,
        request_id: Option<&str>,
        deadline: Instant,
        project: &mut Option<String>,
    ) -> Result<Value, Refusal> {
        let (dir, who) = (self.dir.clone(), caller.clone());
        let cfg = on_disk(move || {
            let cfg = enabled_config(&dir)?;
            owner::authorize(&dir, &who)?;
            Ok(cfg)
        })
        .await?;
        let tool = tool.ok_or(Deny::UnknownTool)?;
        let args = args.ok_or(Deny::BadArguments)?;
        *project = args
            .get("project")
            .and_then(Value::as_str)
            .filter(|name| cfg.folders.iter().any(|f| f.name == *name))
            .map(str::to_string);
        let data = if tool.is_task() {
            if !cfg.tasks_enabled {
                return Err(Deny::TasksOff.into());
            }
            let Caller::Subject(owner) = &caller else {
                return Err(Deny::NoIdentity.into());
            };
            let asked = Asked { cfg: &cfg, owner, request_id, deadline };
            if let Some(id) = args.get("task_id").and_then(Value::as_str) {
                *project = asked.find(&self.dir, id).map(|t| t.project);
            }
            task_tool::run(tool, &self.tasks, &asked, args).await?
        } else {
            tools::run(tool, &cfg, args, deadline).await?
        };
        let dir = self.dir.clone();
        on_disk(move || still_allowed(&dir, &cfg, &caller, tool)).await?;
        Ok(data)
    }
}

/// The tools ChatGPT may call with these settings.
fn catalog(cfg: &ToolsConfig) -> Value {
    let mut all = tools::catalog();
    if let Some(list) = all.as_array_mut().filter(|_| cfg.tasks_enabled) {
        list.extend(task_tool::catalog());
    }
    all
}

/// Looked at once more when the answer is ready: switched off, the allowed folders changed or
/// the account taken away while the tool ran, and the answer stays here.
fn still_allowed(dir: &Path, before: &ToolsConfig, caller: &Caller, tool: Tool) -> Result<(), Deny> {
    let now = enabled_config(dir)?;
    if tool.is_task() && !now.tasks_enabled {
        return Err(Deny::TasksOff);
    }
    if now.folders != before.folders {
        return Err(Deny::UnknownProject);
    }
    if !owner::is_owner(dir, caller) {
        return Err(Deny::NotOwner);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_answer_is_held_back_when_its_permission_ended_meanwhile() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().join("state");
        let caller = Caller::Subject("ab".repeat(32));
        let before = config::set_enabled(&dir, true).unwrap();
        owner::open_pairing(&dir).unwrap();
        assert_eq!(owner::authorize(&dir, &caller), Ok(true));
        let still_allowed =
            |dir: &Path, before: &ToolsConfig, caller: &Caller| super::still_allowed(dir, before, caller, Tool::Search);
        assert_eq!(still_allowed(&dir, &before, &caller), Ok(()));
        assert_eq!(super::still_allowed(&dir, &before, &caller, Tool::TaskStatus), Err(Deny::TasksOff));

        config::set_enabled(&dir, false).unwrap();
        assert_eq!(still_allowed(&dir, &before, &caller), Err(Deny::Off));
        let folder = config::AllowedFolder { name: "x".into(), path: tmp.path().into() };
        config::update(&dir, |c| {
            c.tools_enabled = true;
            c.folders.push(folder);
            Ok(())
        })
        .unwrap();
        assert_eq!(still_allowed(&dir, &before, &caller), Err(Deny::UnknownProject));

        // Even while a new pairing is open: a call from before never becomes the owner.
        config::update(&dir, |c| {
            c.folders.clear();
            Ok(())
        })
        .unwrap();
        owner::reset(&dir).unwrap();
        owner::open_pairing(&dir).unwrap();
        assert_eq!(still_allowed(&dir, &before, &caller), Err(Deny::NotOwner));
        assert_eq!(owner::load(&dir), owner::Owner::None);
    }
}
