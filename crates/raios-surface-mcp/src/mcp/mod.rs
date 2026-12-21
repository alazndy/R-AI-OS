//! MCP (Model Context Protocol) server — stdio transport, JSON-RPC 2.0
//!
//! Launch: `raios mcp-server`
//! Claude Code integration (settings.json):
//!   "mcpServers": { "raios": { "command": "raios", "args": ["mcp-server"] } }

mod resources;
mod tools;
mod tools_dev;
mod tools_factory;
mod tools_git;
mod tools_swarm;
mod tools_tasks;
mod tools_workspace;

use anyhow::Result;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};

use raios_core::config::Config;
use raios_core::security::quarantine::{self, QuarantineStore};
use raios_core::security::rate_limiter::RateLimiter;
use raios_core::security::tool_pin;
use raios_core::security::{EgressFilter, Umai};

// ─── JSON-RPC types ───────────────────────────────────────────────────────────

#[derive(Debug, Deserialize)]
pub(super) struct RpcRequest {
    /// Required to exist in the incoming JSON for the shape to match, but
    /// its value (always "2.0") is never inspected — no protocol version
    /// negotiation is implemented.
    #[allow(dead_code)]
    jsonrpc: String,
    pub(super) id: Option<Value>,
    pub(super) method: String,
    #[serde(default)]
    pub(super) params: Value,
}

#[derive(Debug, Serialize)]
pub(super) struct RpcResponse {
    jsonrpc: &'static str,
    id: Value,
    #[serde(skip_serializing_if = "Option::is_none")]
    result: Option<Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<RpcError>,
}

#[derive(Debug, Serialize)]
pub(super) struct RpcError {
    code: i32,
    message: String,
}

impl RpcResponse {
    pub(super) fn ok(id: Value, result: Value) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: Some(result),
            error: None,
        }
    }
    pub(super) fn err(id: Value, code: i32, message: impl Into<String>) -> Self {
        Self {
            jsonrpc: "2.0",
            id,
            result: None,
            error: Some(RpcError {
                code,
                message: message.into(),
            }),
        }
    }
}

// ─── Server context ───────────────────────────────────────────────────────────

pub(super) struct McpServer {
    pub(super) config: Config,
    rate_limiter: RateLimiter,
    quarantine: QuarantineStore,
    pin_broken: bool,
    umai: Umai,
    /// Domain allowlist/blocklist for outbound network calls made by tools,
    /// enforced in `handle_tools_call` against each tool's declared network
    /// capability (see `security::capabilities`).
    egress: EgressFilter,
    /// Explicitly blocked filesystem path prefixes (e.g. `~/.ssh`) from
    /// `[filesystem] blocked_paths`, enforced against every path-resolving
    /// tool's declared filesystem capability.
    blocked_paths: Vec<String>,
    /// `[filesystem] allowed_paths`: when set, narrows those paths further.
    allowed_paths: Vec<String>,
    /// Capability of the tool call currently being dispatched. Set by
    /// `handle_tools_call` and read by `authorize_path`, the single filesystem
    /// gate every path resolver goes through. `None` outside a dispatch, in
    /// which case `authorize_path` fails closed.
    active_caps: Option<raios_core::security::policy::ToolCapabilities>,
}

impl McpServer {
    fn new() -> Self {
        let config =
            Config::load().unwrap_or_else(|| Config::from_detect_result(Config::auto_detect()));
        let policy = raios_core::security::PolicyConfig::try_load_default();
        let umai = Umai::new(policy.clone());
        let rate_limiter = policy
            .as_ref()
            .map(|p| RateLimiter::from_policy(p.rate_limits.clone()))
            .unwrap_or_else(RateLimiter::disabled);
        let egress = policy
            .as_ref()
            .map(EgressFilter::from_policy)
            .unwrap_or_else(EgressFilter::disabled);
        let blocked_paths = policy
            .as_ref()
            .map(|p| p.filesystem.blocked_paths.clone())
            .unwrap_or_default();
        let allowed_paths = policy
            .as_ref()
            .map(|p| p.filesystem.allowed_paths.clone())
            .unwrap_or_default();
        let quarantine = QuarantineStore::from_policy(policy.and_then(|p| p.quarantine));

        if quarantine.is_enabled() {
            match raios_core::db::open_db() {
                Ok(conn) => {
                    if let Err(e) = quarantine::ensure_table(&conn) {
                        eprintln!("[raios] quarantine table init failed: {e}");
                    }
                }
                Err(e) => eprintln!("[raios] quarantine store unavailable: {e}"),
            }
        }

        let manifest_json =
            serde_json::to_string(&Self::static_tools_manifest()).unwrap_or_default();
        let pin_broken = match tool_pin::verify_or_pin(&manifest_json) {
            Ok(fresh) => {
                if fresh {
                    eprintln!("[raios] Tool manifest pinned (first run).");
                }
                false
            }
            Err(e) => {
                eprintln!("[raios] SECURITY WARNING: {e}");
                true
            }
        };

        Self {
            config,
            rate_limiter,
            quarantine,
            pin_broken,
            umai,
            egress,
            blocked_paths,
            allowed_paths,
            active_caps: None,
        }
    }

    #[cfg(test)]
    fn new_for_test() -> Self {
        Self {
            config: Config::from_detect_result(Config::auto_detect()),
            rate_limiter: RateLimiter::disabled(),
            quarantine: QuarantineStore::disabled(),
            pin_broken: false,
            umai: Umai::new(None),
            egress: EgressFilter::disabled(),
            blocked_paths: Vec::new(),
            allowed_paths: Vec::new(),
            active_caps: None,
        }
    }

    fn static_tools_manifest() -> serde_json::Value {
        json!({
            "tools": [
                "update_state","handover","add_task","get_health","get_inbox","list_projects",
                "get_stats","semantic_search","anka_recall","project_info","portfolio_status",
                "disk_usage","list_ports","usage_status","version_info","version_bump","env_status",
                "deps_status","run_build","run_tests","git_status","git_log","git_diff",
                "git_commit","ask_architect","get_validation_errors","session_note",
                "create_swarm_task","list_swarm_tasks","approve_swarm_task",
                "route_capability","list_evolution_candidates","promote_evolution_candidate",
                "get_agent_stats","factory_overview","factory_execute","steer_agent","agent_doctor",
                "locate_search",
                "tasks_next","task_claim","task_release","task_complete","task_cancel","plan_list"
            ]
        })
    }

    fn handle(&mut self, req: RpcRequest) -> Option<RpcResponse> {
        let id = req.id.clone().unwrap_or(Value::Null);
        let is_notification = req.id.is_none();

        let result = match req.method.as_str() {
            "initialize" => self.handle_initialize(&req.params),
            "initialized" => return None,
            "ping" => Ok(json!({})),
            "resources/list" => self.handle_resources_list(),
            "resources/read" => self.handle_resources_read(&req.params),
            "tools/list" => self.handle_tools_list(),
            "tools/call" => self.handle_tools_call(&req.params),
            other => Err(format!("method_not_found:{}", other)),
        };

        if is_notification {
            return None;
        }
        Some(match result {
            Ok(v) => RpcResponse::ok(id, v),
            Err(msg) if msg.starts_with("capability:") => RpcResponse::err(id, -32024, msg),
            Err(msg) if msg.starts_with("umai:") => RpcResponse::err(id, -32026, msg),
            Err(msg) if msg.starts_with("umai_confirm:") => RpcResponse::err(id, -32025, msg),
            Err(msg) if msg.starts_with("rate_limit:") => RpcResponse::err(id, -32029, msg),
            Err(msg) if msg.starts_with("tool_pin:") => RpcResponse::err(id, -32028, msg),
            Err(msg) if msg.starts_with("quarantine:") => RpcResponse::err(id, -32027, msg),
            Err(msg) if msg.starts_with("audit:") => RpcResponse::err(id, -32030, msg),
            Err(msg) if msg.starts_with("method_not_found:") => RpcResponse::err(id, -32601, msg),
            Err(msg) => RpcResponse::err(id, -32603, msg),
        })
    }

    pub(super) fn handle_initialize(&self, _params: &Value) -> Result<Value, String> {
        Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": {
                "resources": { "subscribe": false, "listChanged": false },
                "tools": {}
            },
            "serverInfo": { "name": "raios", "version": env!("CARGO_PKG_VERSION") }
        }))
    }
}

// ─── Entry point ─────────────────────────────────────────────────────────────

pub fn run_stdio() -> Result<()> {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut out = io::BufWriter::new(stdout.lock());
    let mut server = McpServer::new();

    for line in stdin.lock().lines() {
        let line = match line {
            Ok(l) if l.is_empty() => continue,
            Ok(l) => l,
            Err(_) => break,
        };

        let req: RpcRequest = match serde_json::from_str(&line) {
            Ok(r) => r,
            Err(e) => {
                let err_response = json!({
                    "jsonrpc": "2.0",
                    "id": null,
                    "error": { "code": -32700, "message": format!("Parse error: {}", e) }
                });
                let json = serde_json::to_string(&err_response)?;
                writeln!(out, "{}", json)?;
                out.flush()?;
                continue;
            }
        };

        if let Some(response) = server.handle(req) {
            let json = serde_json::to_string(&response)?;
            writeln!(out, "{}", json)?;
            out.flush()?;
        }
    }
    Ok(())
}

// `RAIOS_DB_PATH` is process-global. Every test in this crate that reads or
// writes it (across tools.rs's resolve_git_path_tests and
// tools_workspace.rs's resolve_search_scope_tests) must serialize on this
// SAME lock — two separate per-module Mutexes don't actually synchronize
// with each other and let parallel `cargo test` threads clobber each
// other's env var (reproduced live in CI: one test's temp DB leaked into
// another's `open_db()` call, causing a spurious "Project not found").
#[cfg(test)]
pub(super) use raios_core::test_support::DB_ENV_LOCK;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rpc_response_ok_carries_result_and_no_error() {
        let response = RpcResponse::ok(json!(1), json!({"pong": true}));
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert_eq!(value["id"], 1);
        assert_eq!(value["result"], json!({"pong": true}));
        assert!(value.get("error").is_none());
    }

    #[test]
    fn rpc_response_err_carries_code_and_message_and_no_result() {
        let response = RpcResponse::err(Value::Null, -32601, "method_not_found:frobnicate");
        let value = serde_json::to_value(&response).unwrap();
        assert_eq!(value["jsonrpc"], "2.0");
        assert!(value["id"].is_null());
        assert_eq!(value["error"]["code"], -32601);
        assert_eq!(value["error"]["message"], "method_not_found:frobnicate");
        assert!(value.get("result").is_none());
    }

    #[test]
    fn the_pinned_manifest_names_exactly_the_advertised_tools() {
        let names = |value: &serde_json::Value, key: Option<&str>| {
            let mut out: Vec<String> = value["tools"]
                .as_array()
                .expect("tools array")
                .iter()
                .map(|t| key.map_or(t, |k| &t[k]).as_str().expect("name").to_string())
                .collect();
            out.sort_unstable();
            out
        };
        let advertised = McpServer::new_for_test().handle_tools_list().unwrap();

        assert_eq!(
            names(&McpServer::static_tools_manifest(), None),
            names(&advertised, Some("name"))
        );
    }

    #[test]
    fn static_tools_manifest_lists_every_dispatched_tool_at_least_once() {
        let manifest = McpServer::static_tools_manifest();
        let tools = manifest["tools"].as_array().expect("tools array");
        assert!(!tools.is_empty());
        let names: Vec<&str> = tools.iter().filter_map(|v| v.as_str()).collect();
        // Regression guard: the Ocak/Product Factory tools must stay registered
        // under their existing names even after the CLI-facing rename to `ocak`.
        assert!(names.contains(&"factory_overview"));
        assert!(names.contains(&"factory_execute"));
        assert!(names.contains(&"semantic_search"));
        // No duplicate tool names.
        let mut sorted = names.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(sorted.len(), names.len(), "duplicate tool name in manifest");
    }
}
