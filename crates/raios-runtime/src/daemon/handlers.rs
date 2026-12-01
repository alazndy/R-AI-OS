use super::state::DaemonState;
use crate::proxy_store::CapabilityProxy;
use crate::session::SessionStore;
use raios_core::security::{Umai, UmaiDecision};
use sha2::{Digest, Sha256};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;
use tokio::sync::{broadcast, RwLock};

/// Records one daemon WS command decision into the tamper-evident audit ledger.
/// Mirrors `McpServer::record_tool_audit` (src/mcp/tools.rs) so both dispatch
/// paths feed the same `raios policy suggest` learning pipeline.
fn record_ws_tool_audit(
    umai: &Umai,
    cmd_name: &str,
    raw_payload: Option<&str>,
    decision: &UmaiDecision,
) -> Result<(), String> {
    let conn = raios_core::db::open_db().map_err(|e| format!("audit ledger unavailable: {e}"))?;
    let event_type = match decision {
        UmaiDecision::Allow => "tool_allow",
        UmaiDecision::Deny(_) => "tool_deny",
        UmaiDecision::Confirm(_) => "tool_confirm",
    };
    let args_hash = format!("{:x}", Sha256::digest(raw_payload.unwrap_or("").as_bytes()));
    let actor = std::env::var("RAIOS_AGENT_IDENTITY").unwrap_or_else(|_| "claude_kaira".into());
    raios_core::security::record_tool_decision(
        &conn,
        cmd_name,
        &args_hash,
        umai.rule_source(cmd_name),
        event_type,
        &actor,
    )
    .map_err(|e| format!("audit write failed: {e}"))
}

/// Collects every string in an incoming WS command that AgentShield (UMAI
/// Layer 1, see `security/umai.rs`) needs to regex-scan before dispatch.
///
/// Most commands carry their payload in a top-level `input`/`query`/
/// `shell_cmd` field. `CreateTaskGraph` is the exception: its shell commands
/// live in a nested `nodes[].shell_cmd` array, one per graph node. Without
/// pulling those in explicitly, the scan below silently never saw them —
/// AgentShield's dangerous-pattern check (`rm -rf /`, `curl … | sh`, etc.)
/// had a blind spot for the exact field that `daemon/cmd/task_graph.rs`
/// later hands to a shell.
fn collect_scan_payload(v: &serde_json::Value) -> Option<String> {
    let mut parts: Vec<&str> = Vec::new();
    if let Some(s) = v.get("input").and_then(|p| p.as_str()) {
        parts.push(s);
    }
    if let Some(s) = v.get("query").and_then(|p| p.as_str()) {
        parts.push(s);
    }
    if let Some(s) = v.get("shell_cmd").and_then(|p| p.as_str()) {
        parts.push(s);
    }
    if let Some(nodes) = v.get("nodes").and_then(|n| n.as_array()) {
        for node in nodes {
            if let Some(s) = node.get("shell_cmd").and_then(|p| p.as_str()) {
                parts.push(s);
            }
        }
    }
    (!parts.is_empty()).then(|| parts.join("\n"))
}

/// All context needed to handle one TCP client connection.
pub struct ClientHandle {
    pub socket: tokio::net::TcpStream,
    pub addr: std::net::SocketAddr,
    pub rx: broadcast::Receiver<String>,
    pub telem_rx: broadcast::Receiver<String>,
    pub tx: broadcast::Sender<String>,
    pub state: Arc<RwLock<DaemonState>>,
    pub execution_proxy: super::proxy::ExecutionProxy,
    pub server_token: String,
    pub sessions: Arc<SessionStore>,
    pub factory: Arc<crate::factory::Factory>,
    pub proxy: Arc<CapabilityProxy>,
    pub graph_store: Arc<raios_core::task_graph::GraphStore>,
    pub swarm_store: Arc<crate::swarm::store::SwarmStore>,
    pub evolution_store: Arc<crate::evolution::CandidateStore>,
    pub umai: raios_core::security::Umai,
}

/// Checks a raw first line from a new connection against the expected
/// `AUTH <token>` challenge, using a constant-time comparison so the
/// response timing doesn't leak how many leading bytes of the token matched.
/// Pulled out as a pure function so the auth decision itself — the part a
/// careless refactor is most likely to quietly break — can be unit tested
/// without standing up a full ClientHandle (socket, DB-backed stores, etc).
fn check_auth_line(line: &str, server_token: &str) -> bool {
    match line.trim().strip_prefix("AUTH ") {
        Some(provided) => raios_core::security::constant_time_compare(
            provided.as_bytes(),
            server_token.as_bytes(),
        ),
        None => false,
    }
}

/// The `HH:MM:SS` part of a stored timestamp.
fn clock_time(ts: &str) -> &str {
    ts.get(11..19).unwrap_or(ts)
}

/// Limits for a client that has not authenticated yet.
const AUTH_LINE_LIMIT: u64 = 4096;
const AUTH_TIMEOUT: std::time::Duration =
    std::time::Duration::from_secs(if cfg!(test) { 1 } else { 10 });

pub async fn handle_client_connection(h: ClientHandle) {
    let mut socket = h.socket;
    let addr = h.addr;
    let mut rx = h.rx;
    let mut telem_rx = h.telem_rx;
    let _tx_sender = h.tx;
    let state_for_client = h.state;
    let proxy_for_client = h.execution_proxy;
    let server_token = h.server_token;
    let sessions_for_client = h.sessions;
    let factory_for_client = h.factory;
    let proxy_for_client_cap = h.proxy;
    let graph_store_for_client = h.graph_store;
    let swarm_store_for_client = h.swarm_store;
    let evolution_store_for_client = h.evolution_store;
    let umai = h.umai;

    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
    use tokio::sync::broadcast::error::RecvError;
    let (reader, mut writer) = socket.split();
    let mut reader = BufReader::new(reader);
    let mut line = String::new();

    // Authentication challenge
    let mut limited = (&mut reader).take(AUTH_LINE_LIMIT);
    let read = tokio::time::timeout(AUTH_TIMEOUT, limited.read_line(&mut line)).await;
    // An over-long line is cut at the limit, so it can never match the token.
    if !matches!(read, Ok(Ok(n)) if n > 0) || !check_auth_line(&line, &server_token) {
        println!(
            "[Daemon] Auth failed for client {}. Dropping connection.",
            addr
        );
        let _ = writer
            .write_all(b"{\"event\":\"Error\",\"message\":\"Authentication failed\"}\n")
            .await;
        return;
    }
    println!("[Daemon] Client {} authenticated.", addr);

    // Auto-start session
    let session_id = sessions_for_client.start("daemon-client", None);
    let session_msg = serde_json::json!({ "event": "SessionStarted", "session_id": session_id });
    let _ = writer
        .write_all(format!("{}\n", session_msg).as_bytes())
        .await;

    // Replay last 200 log entries so TUI has history on connect
    if let Ok(conn) = raios_core::db::open_db() {
        if let Ok(entries) = raios_core::db::cp_logs_replay(&conn, 200) {
            for (ts, sender, content) in entries {
                let replay = serde_json::json!({
                    "event": "NewLog",
                    "log": {
                        "timestamp": clock_time(&ts),
                        "sender": sender,
                        "content": content
                    }
                });
                if writer
                    .write_all(format!("{}\n", replay).as_bytes())
                    .await
                    .is_err()
                {
                    return;
                }
            }
        }
    }

    // `select!` drops the read when another branch wins. `read_until` keeps the
    // bytes it already took in `pending`; `read_line` would lose them.
    let mut pending = Vec::new();
    let mut telem_open = true;
    loop {
        tokio::select! {
            res = reader.read_until(b'\n', &mut pending) => {
                if res.is_err() || pending.is_empty() { break; }
                let Ok(line) = String::from_utf8(std::mem::take(&mut pending)) else { break; };

                if let Ok(query) = serde_json::from_str::<raios_contracts::Query>(&line) {
                    // The TUI Store is an envelope, so every typed snapshot query
                    // returns a coherent projection instead of replacing unrelated
                    // route state with defaults.
                    let snapshot_result = raios_core::db::open_db()
                        .map_err(|error| error.to_string())
                        .and_then(|conn| crate::control_plane::service::load_system_snapshot(&conn));
                    let event = match snapshot_result {
                        Ok(snapshot) => raios_contracts::Event::SnapshotUpdated(Box::new(snapshot)),
                        Err(error) => raios_contracts::Event::CommandFailed {
                            idempotency_key: format!("query:{query:?}"),
                            problem: raios_contracts::Problem::internal(error),
                        },
                    };
                    if let Ok(serialized) = serde_json::to_string(&event) {
                        let _ = writer.write_all(format!("{serialized}\n").as_bytes()).await;
                    }
                    continue;
                }

                if let Ok(cmd) = serde_json::from_str::<raios_contracts::Command>(&line) {
                    if let Ok(mut conn) = raios_core::db::open_db() {
                        let actor = if addr.ip().is_loopback() {
                            crate::control_plane::service::ControlActor::local_session()
                        } else {
                            crate::control_plane::service::ControlActor::remote_session("remote_tcp_session")
                        };
                        match crate::control_plane::service::dispatch_control_command(&mut conn, &actor, &cmd) {
                            Ok(res_val) => {
                                let ack = raios_contracts::Event::CommandSucceeded {
                                    idempotency_key: cmd.idempotency_key().to_string(),
                                    result: res_val,
                                };
                                if let Ok(serialized) = serde_json::to_string(&ack) {
                                    let _ = writer.write_all(format!("{serialized}\n").as_bytes()).await;
                                }
                                if let Ok(snap) = crate::control_plane::service::load_system_snapshot(&conn) {
                                    let evt = raios_contracts::Event::SnapshotUpdated(Box::new(snap));
                                    if let Ok(serialized) = serde_json::to_string(&evt) {
                                        let _ = writer.write_all(format!("{serialized}\n").as_bytes()).await;
                                    }
                                }
                            }
                            Err(problem) => {
                                let err_evt = raios_contracts::Event::CommandFailed {
                                    idempotency_key: cmd.idempotency_key().to_string(),
                                    problem,
                                };
                                if let Ok(serialized) = serde_json::to_string(&err_evt) {
                                    let _ = writer.write_all(format!("{serialized}\n").as_bytes()).await;
                                }
                            }
                        }
                    }
                    continue;
                }

                if let Ok(cmd) = serde_json::from_str::<raios_contracts::FactoryCommand>(&line) {
                    if let Ok(mut conn) = raios_core::db::open_db() {
                        let actor = if addr.ip().is_loopback() {
                            crate::control_plane::service::ControlActor::local_session()
                        } else {
                            crate::control_plane::service::ControlActor::remote_session("remote_tcp_session")
                        };
                        let factory_enabled = raios_core::config::Config::load()
                            .map(|config| config.factory.enabled)
                            .unwrap_or(false);
                        match crate::product_factory::dispatch_factory_command(
                            &mut conn,
                            &actor,
                            factory_enabled,
                            &cmd,
                        ) {
                            Ok(result) => {
                                let ack = raios_contracts::Event::CommandSucceeded {
                                    idempotency_key: cmd.idempotency_key().to_owned(),
                                    result: Some(result),
                                };
                                if let Ok(serialized) = serde_json::to_string(&ack) {
                                    let _ = writer.write_all(format!("{serialized}\n").as_bytes()).await;
                                }
                                if let Ok(snapshot) = crate::control_plane::service::load_system_snapshot(&conn) {
                                    let event = raios_contracts::Event::SnapshotUpdated(Box::new(snapshot));
                                    if let Ok(serialized) = serde_json::to_string(&event) {
                                        let _ = writer.write_all(format!("{serialized}\n").as_bytes()).await;
                                    }
                                }
                            }
                            Err(problem) => {
                                let event = raios_contracts::Event::CommandFailed {
                                    idempotency_key: cmd.idempotency_key().to_owned(),
                                    problem,
                                };
                                if let Ok(serialized) = serde_json::to_string(&event) {
                                    let _ = writer.write_all(format!("{serialized}\n").as_bytes()).await;
                                }
                            }
                        }
                    }
                    continue;
                }

                if let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) {
                    let cmd_name = v["command"].as_str().unwrap_or("");
                    let combined_payload = collect_scan_payload(&v);
                    let raw_payload = combined_payload.as_deref();
                    let mut umai_result = umai.check(cmd_name, raw_payload);
                    if let Err(e) =
                        record_ws_tool_audit(&umai, cmd_name, raw_payload, &umai_result)
                    {
                        // Fail closed: an allowed command that cannot be
                        // audited must not run.
                        if umai_result.is_allowed() {
                            umai_result = UmaiDecision::Deny(format!("audit: {e}"));
                        }
                    }
                    if !umai_result.is_allowed() {
                        let _ = writer
                            .write_all(format!("{}\n", umai_result.into_error_json()).as_bytes())
                            .await;
                        continue;
                    }

                    match v["command"].as_str().unwrap_or("") {
                        "AgentInfo" => {
                            if let Some(agent) = v["agent"].as_str() {
                                let project = v["project"].as_str();
                                sessions_for_client.record_event(
                                    &session_id,
                                    "agent_info",
                                    &format!("agent={} project={}", agent, project.unwrap_or("-")),
                                );
                                if let Ok(conn) = rusqlite::Connection::open(
                                    crate::session::SessionStore::default_path(),
                                ) {
                                    if let Err(e) = conn.execute(
                                        "UPDATE sessions SET agent=?1, project=COALESCE(?2, project) WHERE id=?3",
                                        rusqlite::params![agent, project, session_id],
                                    ) {
                                        eprintln!("[Daemon] AgentInfo DB update failed: {e}");
                                    }
                                }
                                let _ = writer.write_all(b"{\"event\":\"AgentInfoAck\"}\n").await;
                            }
                        }
                        "Search" => {
                            if let Some(query) = v["query"].as_str() {
                                let s = state_for_client.read().await;
                                if let Some(ref idx) = s.index {
                                    let results = idx.search(query);
                                    if let Ok(serialized) = serde_json::to_string(&results) {
                                        let response = format!(
                                            "{{\"event\":\"SearchResults\",\"results\":{serialized}}}\n"
                                        );
                                        let _ = writer.write_all(response.as_bytes()).await;
                                    }
                                }
                            }
                        }
                        "VectorSearch" => {
                            if let Some(query) = v["query"].as_str() {
                                let top_k = v["top_k"].as_u64().unwrap_or(10) as usize;
                                let scope = v["scope"].as_str().map(std::path::PathBuf::from);
                                let vector_hits = {
                                    let tx_opt = { state_for_client.read().await.cortex_tx.clone() };
                                    match tx_opt {
                                        Some(tx) => {
                                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                                            let sent = tx.send(crate::daemon::cortex::CortexRequest::Search {
                                                query: query.to_string(),
                                                top_k,
                                                scope,
                                                reply: reply_tx,
                                            }).await.is_ok();
                                            if sent {
                                                tokio::time::timeout(std::time::Duration::from_secs(10), reply_rx)
                                                    .await
                                                    .ok()
                                                    .and_then(|r| r.ok())
                                                    .unwrap_or_default()
                                            } else {
                                                vec![]
                                            }
                                        }
                                        None => vec![],
                                    }
                                };
                                let bm25_hits = {
                                    let s = state_for_client.read().await;
                                    if let Some(ref idx) = s.index { idx.search(query) } else { vec![] }
                                };
                                let fused = crate::hybrid_search::fuse(bm25_hits, vector_hits.clone(), top_k);
                                let results: Vec<serde_json::Value> = fused.iter().map(|r| {
                                    serde_json::json!({
                                        "path": r.path.to_string_lossy(),
                                        "project": r.project,
                                        "snippet": r.snippet,
                                        "line": r.start_line,
                                        "score": r.rrf_score,
                                        "source": r.source.label()
                                    })
                                }).collect();
                                if let (Ok(results_json), Ok(hits_json)) = (
                                    serde_json::to_string(&results),
                                    serde_json::to_string(&vector_hits),
                                ) {
                                    let response = format!(
                                        "{{\"event\":\"VectorResults\",\"results\":{results_json},\"vector_hits\":{hits_json}}}\n"
                                    );
                                    let _ = writer.write_all(response.as_bytes()).await;
                                }
                            }
                        }
                        "CortexReindex" => {
                            if let Some(scope_str) = v["scope"].as_str() {
                                let scope = std::path::PathBuf::from(scope_str);
                                let indexed = {
                                    let tx_opt = { state_for_client.read().await.cortex_tx.clone() };
                                    match tx_opt {
                                        Some(tx) => {
                                            let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
                                            let sent = tx.send(crate::daemon::cortex::CortexRequest::Reindex {
                                                scope,
                                                reply: reply_tx,
                                            }).await.is_ok();
                                            if sent {
                                                tokio::time::timeout(std::time::Duration::from_secs(60), reply_rx)
                                                    .await
                                                    .ok()
                                                    .and_then(|r| r.ok())
                                                    .unwrap_or(0)
                                            } else {
                                                0
                                            }
                                        }
                                        None => 0,
                                    }
                                };
                                let response = format!(
                                    "{{\"event\":\"CortexReindexed\",\"indexed\":{}}}\n",
                                    indexed
                                );
                                let _ = writer.write_all(response.as_bytes()).await;
                            }
                        }
                        "Handover" => {
                            let target = v["target"].as_str().unwrap_or("unknown");
                            let instruction = v["instruction"].as_str().unwrap_or("");
                            let project_path = v["project_path"].as_str().unwrap_or("");
                            let mut s = state_for_client.write().await;
                            s.handover_count += 1;
                            let limit = 5;
                            if s.handover_count > limit {
                                println!("[Daemon] Handover limit exceeded. Requesting human approval.");
                                let msg = serde_json::json!({
                                    "event": "HumanApprovalRequired",
                                    "target": target,
                                    "instruction": instruction,
                                    "reason": format!("Handover limit ({limit}) exceeded"),
                                });
                                let _ = writer.write_all(format!("{msg}\n").as_bytes()).await;
                            } else {
                                println!("[Daemon] Auto-approving handover to {}. Count: {}", target, s.handover_count);
                                let msg = serde_json::json!({
                                    "event": "HandoverApproved",
                                    "target": target,
                                    "instruction": instruction,
                                    "count": s.handover_count,
                                });
                                let _ = writer.write_all(format!("{msg}\n").as_bytes()).await;
                                let proxy = proxy_for_client.clone();
                                let target_str = target.to_string();
                                let path_str = project_path.to_string();
                                tokio::spawn(async move {
                                    let _ = proxy.spawn_agent(&target_str, &path_str, 3600).await;
                                });
                            }
                            sessions_for_client.record_event(
                                &session_id, "handover", &format!("target={target}"),
                            );
                        }
                        "HealthScan" => {
                            let s = state_for_client.read().await;
                            if let Ok(report_json) = serde_json::to_string(&s.health_reports) {
                                let response = format!(
                                    "{{\"event\":\"HealthReport\",\"report\":{report_json}}}\n"
                                );
                                let _ = writer.write_all(response.as_bytes()).await;
                                let delta = format!("{{\"event\":\"HealthDelta\",\"report\":{report_json}}}");
                                let _ = _tx_sender.send(delta);
                            }
                        }
                        "GetState" => {
                            let s = state_for_client.read().await;
                            let _ = writer.write_all(format!("{}\n", s.sync_payload()).as_bytes()).await;
                        }
                        "GetLogs" => {
                            let limit = v["limit"].as_u64().unwrap_or(200) as usize;
                            if let Ok(conn) = raios_core::db::open_db() {
                                if let Ok(entries) = raios_core::db::cp_logs_replay(&conn, limit) {
                                    for (ts, sender, content) in entries {
                                        let msg = serde_json::json!({
                                            "event": "NewLog",
                                            "log": {
                                                "timestamp": clock_time(&ts),
                                                "sender": sender,
                                                "content": content
                                            }
                                        });
                                        if writer.write_all(format!("{}\n", msg).as_bytes()).await.is_err() {
                                            break;
                                        }
                                    }
                                }
                            }
                        }
                        // ── file change ──────────────────────────────────────────────────
                        "RequestFileChange" => {
                            super::cmd::file::handle_request_file_change(
                                &v, &state_for_client, &sessions_for_client, &session_id, &mut writer,
                            ).await;
                        }
                        "ApproveFileChange" => {
                            if matches!(
                                super::cmd::file::handle_approve_file_change(
                                    &v, &state_for_client, &mut writer,
                                ).await,
                                super::cmd::CmdResult::Continue
                            ) {
                                continue;
                            }
                        }
                        "HumanApproval" => {
                            super::cmd::file::handle_human_approval(
                                &v, &state_for_client, &mut writer,
                            ).await;
                        }
                        "GetPendingDiffs" => {
                            super::cmd::file::handle_get_pending_diffs(
                                &state_for_client, &mut writer,
                            ).await;
                        }
                        "ApproveDiff" => {
                            if matches!(
                                super::cmd::file::handle_approve_diff(
                                    &v, &state_for_client, &mut writer,
                                ).await,
                                super::cmd::CmdResult::Disconnect
                            ) {
                                return;
                            }
                        }
                        "RejectDiff" => {
                            super::cmd::file::handle_reject_diff(
                                &v, &state_for_client, &mut writer,
                            ).await;
                        }
                        // ── job factory ──────────────────────────────────────────────────
                        "SubmitJob" => {
                            super::cmd::jobs::handle_submit_job(
                                &v, &factory_for_client, &mut writer,
                            ).await;
                        }
                        "GetJob" => {
                            super::cmd::jobs::handle_get_job(
                                &v, &factory_for_client, &mut writer,
                            ).await;
                        }
                        "ListInbox" => {
                            super::cmd::jobs::handle_list_inbox(
                                &v, &factory_for_client, &mut writer,
                            ).await;
                        }
                        "ListRunning" => {
                            super::cmd::jobs::handle_list_running(
                                &factory_for_client, &mut writer,
                            ).await;
                        }
                        // ── capabilities ─────────────────────────────────────────────────
                        "ExecuteCapability" => {
                            super::cmd::capability::handle_execute_capability(
                                &v, &proxy_for_client_cap, &mut writer,
                            ).await;
                        }
                        "RouteCapability" => {
                            super::cmd::capability::handle_route_capability(
                                &v, &proxy_for_client_cap, &mut writer,
                            ).await;
                        }
                        "ListCapabilities" => {
                            super::cmd::capability::handle_list_capabilities(
                                &proxy_for_client_cap, &mut writer,
                            ).await;
                        }
                        // ── instinct / evolution ──────────────────────────────────────────
                        "ListInstinctCandidates" => {
                            super::cmd::evolution::handle_list_instinct_candidates(
                                &v, &mut writer,
                            ).await;
                        }
                        "PromoteInstinct" => {
                            super::cmd::evolution::handle_promote_instinct(
                                &v, &mut writer,
                            ).await;
                        }
                        "ListEvolutionCandidates" => {
                            super::cmd::evolution::handle_list_evolution_candidates(
                                &v, &evolution_store_for_client, &mut writer,
                            ).await;
                        }
                        "PromoteEvolutionCandidate" => {
                            super::cmd::evolution::handle_promote_evolution_candidate(
                                &v, &evolution_store_for_client, &mut writer,
                            ).await;
                        }
                        "PruneExpiredCandidates" => {
                            super::cmd::evolution::handle_prune_expired_candidates(
                                &evolution_store_for_client, &mut writer,
                            ).await;
                        }
                        // ── task graph ────────────────────────────────────────────────────
                        "CreateTaskGraph" => {
                            super::cmd::task_graph::handle_create_task_graph(
                                &v, &graph_store_for_client, &mut writer,
                            ).await;
                        }
                        "ExecuteTaskGraph" => {
                            super::cmd::task_graph::handle_execute_task_graph(
                                &v, &graph_store_for_client, &factory_for_client, &mut writer,
                            ).await;
                        }
                        "GetTaskGraph" => {
                            super::cmd::task_graph::handle_get_task_graph(
                                &v, &graph_store_for_client, &mut writer,
                            ).await;
                        }
                        // ── swarm ─────────────────────────────────────────────────────────
                        "CreateSwarmTask" => {
                            super::cmd::swarm::handle_create_swarm_task(
                                &v, &swarm_store_for_client, &mut writer,
                            ).await;
                        }
                        "GetSwarmTask" => {
                            super::cmd::swarm::handle_get_swarm_task(
                                &v, &swarm_store_for_client, &mut writer,
                            ).await;
                        }
                        "ListSwarmTasks" => {
                            super::cmd::swarm::handle_list_swarm_tasks(
                                &swarm_store_for_client, &mut writer,
                            ).await;
                        }
                        "ApproveSwarmTask" => {
                            super::cmd::swarm::handle_approve_swarm_task(
                                &v, &swarm_store_for_client, &mut writer,
                            ).await;
                        }
                        "RejectSwarmTask" => {
                            super::cmd::swarm::handle_reject_swarm_task(
                                &v, &swarm_store_for_client, &mut writer,
                            ).await;
                        }
                        _ => {}
                    }
                }
            }

            // Control channel — guaranteed delivery, high priority
            msg_res = rx.recv() => {
                if let Ok(msg) = msg_res {
                    let mut payload = msg.clone();
                    payload.push('\n');
                    if writer.write_all(payload.as_bytes()).await.is_err() {
                        break;
                    }
                }
            }

            // Telemetry channel — lossy: missed messages are skipped
            msg_res = telem_rx.recv(), if telem_open => {
                match msg_res {
                    Ok(mut payload) => {
                        payload.push('\n');
                        if writer.write_all(payload.as_bytes()).await.is_err() {
                            break;
                        }
                    }
                    Err(RecvError::Lagged(_)) => {}
                    Err(RecvError::Closed) => telem_open = false,
                }
            }
        }
    }

    sessions_for_client.end(&session_id, None);

    // Auto-append to memory.md if we know the project
    if let Some(sess) = sessions_for_client.get(&session_id) {
        if let Some(proj) = &sess.project {
            if let Some(config) = raios_core::config::Config::load() {
                let mem_path = config.dev_ops_path.join(proj).join("memory.md");
                if mem_path.exists() {
                    sessions_for_client.append_to_memory(&session_id, &mem_path);
                }
            }
        }
    }
    println!("[Daemon] Session {} ended for client {}", session_id, addr);
}

#[cfg(test)]
mod payload_scan_tests {
    use super::collect_scan_payload;
    use serde_json::json;

    #[test]
    fn collects_top_level_input_field() {
        let v = json!({ "command": "ExecuteCapability", "input": "danger" });
        assert_eq!(collect_scan_payload(&v).as_deref(), Some("danger"));
    }

    #[test]
    fn collects_nested_node_shell_cmds() {
        let v = json!({
            "command": "CreateTaskGraph",
            "goal": "build",
            "nodes": [
                { "id": "a", "description": "d", "shell_cmd": "rm -rf /" },
                { "id": "b", "description": "d", "shell_cmd": "echo ok" },
            ]
        });
        let payload = collect_scan_payload(&v).unwrap();
        assert!(payload.contains("rm -rf /"), "payload was: {payload}");
        assert!(payload.contains("echo ok"), "payload was: {payload}");
    }

    #[test]
    fn returns_none_when_nothing_scannable() {
        let v = json!({ "command": "ListProjects" });
        assert_eq!(collect_scan_payload(&v), None);
    }

    /// End-to-end regression test: before this fix, AgentShield's dangerous-
    /// pattern scan (`raios_core::security::Umai`, Layer 1) never received a
    /// `CreateTaskGraph` node's `shell_cmd` at all, so a node like
    /// `{"shell_cmd": "rm -rf /"}` sailed through UMAI untouched (its fate
    /// then depended entirely on `default_action` in raios-policy.toml).
    /// With `collect_scan_payload` wired into the dispatch loop, the same
    /// payload is now denied by Layer 1 before Layer 2 (the policy rule) is
    /// even consulted.
    #[test]
    fn nested_shell_cmd_dangerous_pattern_is_denied_by_umai() {
        use raios_core::security::Umai;

        let v = json!({
            "command": "CreateTaskGraph",
            "goal": "build",
            "nodes": [
                { "id": "a", "description": "d", "shell_cmd": "rm -rf /" }
            ]
        });
        let payload = collect_scan_payload(&v);
        let umai = Umai::new(None);
        let decision = umai.check("CreateTaskGraph", payload.as_deref());
        assert!(!decision.is_allowed(), "expected Deny, got {decision:?}");
    }
}

#[cfg(test)]
mod auth_handshake_tests {
    use super::*;
    use crate::proxy_store::CapabilityStore;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    #[test]
    fn correct_token_authenticates() {
        assert!(check_auth_line("AUTH secret123\n", "secret123"));
    }

    #[test]
    fn wrong_token_is_rejected() {
        assert!(!check_auth_line("AUTH wrong\n", "secret123"));
    }

    #[test]
    fn missing_auth_prefix_is_rejected() {
        assert!(!check_auth_line("secret123\n", "secret123"));
        assert!(!check_auth_line(
            "{\"command\":\"ListProjects\"}\n",
            "secret123"
        ));
    }

    #[test]
    fn empty_line_is_rejected() {
        assert!(!check_auth_line("", "secret123"));
        assert!(!check_auth_line("\n", "secret123"));
    }

    #[test]
    fn trailing_whitespace_is_trimmed() {
        assert!(check_auth_line("AUTH secret123\r\n", "secret123"));
    }

    /// Builds a real ClientHandle backed by tempdir-local SQLite files —
    /// never the shared `~/.config/raios/workspace.db` — so this test can't
    /// leak state into (or get confused by) a developer's real daemon data.
    /// `pub(super)` so the sibling `dispatch_loop_tests` module can reuse it.
    pub(super) fn test_client_handle(
        socket: TcpStream,
        addr: std::net::SocketAddr,
        server_token: String,
        tmp: &tempfile::TempDir,
    ) -> ClientHandle {
        let (tx, rx) = broadcast::channel::<String>(16);
        let telem_rx = tx.subscribe();
        let state = DaemonState::new();
        ClientHandle {
            socket,
            addr,
            rx,
            telem_rx,
            tx: tx.clone(),
            execution_proxy: super::super::proxy::ExecutionProxy::new(state.clone()),
            state,
            server_token,
            sessions: Arc::new(SessionStore::new(tmp.path().join("sessions.db"))),
            factory: Arc::new(crate::factory::Factory::new(tx)),
            proxy: Arc::new(CapabilityProxy::new(CapabilityStore::new())),
            graph_store: Arc::new(raios_core::task_graph::GraphStore::new(
                tmp.path().join("graph.db"),
            )),
            swarm_store: Arc::new(crate::swarm::store::SwarmStore::new(
                tmp.path().join("swarm.db"),
            )),
            evolution_store: Arc::new(crate::evolution::CandidateStore::new(
                tmp.path().join("evolution.db"),
            )),
            umai: Umai::new(None),
        }
    }

    /// The one integration-level path that's safe to exercise automatically:
    /// a rejected AUTH returns before `handle_client_connection` ever calls
    /// `raios_core::db::open_db()` (the shared, non-injectable global DB), so
    /// this can run in any environment without touching real daemon state.
    /// The success path is covered indirectly by `correct_token_authenticates`
    /// above; a full success-path integration test is deliberately not
    /// attempted here since it would hit that shared database.
    #[tokio::test]
    async fn wrong_token_over_real_socket_is_dropped() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let mut client = TcpStream::connect(addr).await.unwrap();
        let (socket, peer_addr) = listener.accept().await.unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let handle = test_client_handle(socket, peer_addr, "correct-token".into(), &tmp);
        let server_task = tokio::spawn(handle_client_connection(handle));

        client
            .write_all(b"AUTH definitely-wrong-token\n")
            .await
            .unwrap();

        let mut buf = [0u8; 512];
        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(resp.contains("\"event\":\"Error\""), "response was: {resp}");
        assert!(
            resp.contains("Authentication failed"),
            "response was: {resp}"
        );

        // Server must close right after rejecting. The socket is dropped
        // (not gracefully shut down) on the server side, so the client's
        // next read may see either a clean EOF (n == 0, typical on
        // Linux/macOS) or a connection-reset error (typical on Windows,
        // where an abruptly dropped socket more readily produces a RST
        // instead of a FIN under CI scheduling — confirmed flaky here as
        // `ConnectionReset`/WSAECONNRESET on windows-latest, not a real
        // product defect). Either outcome means the same thing: the server
        // did not leave the connection open.
        match client.read(&mut buf).await {
            Ok(0) => {}
            Ok(n) => panic!("expected the connection to be closed, but read {n} more byte(s)"),
            Err(e) if e.kind() == std::io::ErrorKind::ConnectionReset => {}
            Err(e) => panic!("expected EOF or a connection-reset, got: {e}"),
        }

        server_task.await.unwrap();
    }

    /// Sends `first` and expects the daemon to give up on the connection.
    async fn assert_dropped_before_auth(first: &[u8]) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (socket, peer_addr) = listener.accept().await.unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let handle = test_client_handle(socket, peer_addr, "correct-token".into(), &tmp);
        let server_task = tokio::spawn(handle_client_connection(handle));
        client.write_all(first).await.unwrap();

        let finished = tokio::time::timeout(std::time::Duration::from_secs(5), server_task).await;

        finished.expect("the connection must be dropped").unwrap();
    }

    #[tokio::test]
    async fn a_client_that_never_authenticates_is_dropped() {
        assert_dropped_before_auth(b"").await;
    }

    #[tokio::test]
    async fn an_endless_auth_line_is_dropped() {
        assert_dropped_before_auth(&[b'a'; 8192]).await;
    }

    #[test]
    fn a_short_timestamp_does_not_panic() {
        assert_eq!(clock_time("2026-01-02T03:04:05Z"), "03:04:05");
        assert_eq!(clock_time("03:04"), "03:04");
    }
}

/// Covers the post-auth command dispatch loop — specifically, that a UMAI
/// deny decision (Layer 1 AgentShield) is actually reflected in what comes
/// back over the wire, not just in the in-process `Umai::check` return value
/// already covered by `payload_scan_tests`. The dispatch loop also calls
/// `raios_core::db::open_db()` (audit ledger write) on every command, which
/// resolves a fixed `$HOME/.config/raios/workspace.db` with no injection
/// seam — these tests redirect HOME/XDG_CONFIG_HOME to a tempdir for their
/// duration, serialized on the crate-wide `TEST_ENV_LOCK` (see lib.rs) since
/// that's process-global state.
#[cfg(all(test, unix))]
mod dispatch_loop_tests {
    use super::auth_handshake_tests::test_client_handle;
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    struct IsolatedHome {
        _lock: std::sync::MutexGuard<'static, ()>,
        original_home: Option<String>,
        original_xdg_config_home: Option<String>,
        _tmp: tempfile::TempDir,
    }

    impl IsolatedHome {
        fn new() -> Self {
            let lock = crate::TEST_ENV_LOCK
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let tmp = tempfile::TempDir::new().unwrap();
            let original_home = std::env::var("HOME").ok();
            let original_xdg_config_home = std::env::var("XDG_CONFIG_HOME").ok();
            std::env::set_var("HOME", tmp.path());
            std::env::remove_var("XDG_CONFIG_HOME");
            Self {
                _lock: lock,
                original_home,
                original_xdg_config_home,
                _tmp: tmp,
            }
        }
    }

    impl Drop for IsolatedHome {
        fn drop(&mut self) {
            match &self.original_home {
                Some(h) => std::env::set_var("HOME", h),
                None => std::env::remove_var("HOME"),
            }
            match &self.original_xdg_config_home {
                Some(v) => std::env::set_var("XDG_CONFIG_HOME", v),
                None => std::env::remove_var("XDG_CONFIG_HOME"),
            }
        }
    }

    #[tokio::test]
    async fn dangerous_shell_cmd_in_create_task_graph_is_denied_over_the_wire() {
        let _home = IsolatedHome::new();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (socket, peer_addr) = listener.accept().await.unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let handle = test_client_handle(socket, peer_addr, "test-token".into(), &tmp);
        let server_task = tokio::spawn(handle_client_connection(handle));

        client.write_all(b"AUTH test-token\n").await.unwrap();

        // Drain the AUTH ack + SessionStarted line before sending a command.
        let mut buf = [0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n]).contains("SessionStarted"),
            "expected SessionStarted after successful auth"
        );

        let cmd = serde_json::json!({
            "command": "CreateTaskGraph",
            "goal": "test",
            "nodes": [
                { "id": "a", "description": "d", "shell_cmd": "rm -rf /" }
            ]
        });
        client
            .write_all(format!("{cmd}\n").as_bytes())
            .await
            .unwrap();

        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.contains("\"event\":\"UmaiBlocked\""),
            "expected the dangerous shell_cmd to be denied over the wire, got: {resp}"
        );

        drop(client);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn a_handover_reply_stays_valid_json_for_any_instruction_text() {
        use tokio::io::{AsyncBufReadExt, BufReader};

        let _home = IsolatedHome::new();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (socket, peer_addr) = listener.accept().await.unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let handle = test_client_handle(socket, peer_addr, "test-token".into(), &tmp);
        // Over the limit, so the daemon asks for approval and starts no agent.
        handle.state.write().await.handover_count = 100;
        let server_task = tokio::spawn(handle_client_connection(handle));

        let (reader, mut writer) = client.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer.write_all(b"AUTH test-token\n").await.unwrap();
        lines.next_line().await.unwrap().unwrap();

        let instruction = "say \"done\"\nthen stop \\ now";
        let cmd = serde_json::json!({
            "command": "Handover",
            "target": "codex_kaira",
            "instruction": instruction,
        });
        writer
            .write_all(format!("{cmd}\n").as_bytes())
            .await
            .unwrap();

        let reply: serde_json::Value = loop {
            let line = tokio::time::timeout(std::time::Duration::from_secs(5), lines.next_line())
                .await
                .expect("no reply")
                .unwrap()
                .unwrap();
            if line.contains("HumanApprovalRequired") {
                break serde_json::from_str(&line).expect("reply is not valid JSON");
            }
        };
        assert_eq!(reply["instruction"], instruction);
        assert_eq!(reply["target"], "codex_kaira");

        drop(writer);
        drop(lines);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn vector_search_with_no_cortex_tx_returns_empty_results() {
        let _home = IsolatedHome::new();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut client = TcpStream::connect(addr).await.unwrap();
        let (socket, peer_addr) = listener.accept().await.unwrap();

        let tmp = tempfile::TempDir::new().unwrap();
        let handle = test_client_handle(socket, peer_addr, "test-token".into(), &tmp);
        {
            let mut s = handle.state.write().await;
            s.cortex_tx = None;
        }

        let server_task = tokio::spawn(handle_client_connection(handle));

        client.write_all(b"AUTH test-token\n").await.unwrap();

        // Drain the AUTH ack
        let mut buf = [0u8; 4096];
        let n = client.read(&mut buf).await.unwrap();
        assert!(
            String::from_utf8_lossy(&buf[..n]).contains("SessionStarted"),
            "expected SessionStarted after successful auth"
        );

        let cmd = serde_json::json!({
            "command": "VectorSearch",
            "query": "hello",
            "top_k": 5
        });
        client
            .write_all(format!("{cmd}\n").as_bytes())
            .await
            .unwrap();

        let n = client.read(&mut buf).await.unwrap();
        let resp = String::from_utf8_lossy(&buf[..n]);
        assert!(
            resp.contains("\"event\":\"VectorResults\""),
            "expected VectorResults event, got: {resp}"
        );
        assert!(
            resp.contains("\"results\":[]"),
            "expected results to be empty when no worker is active, got: {resp}"
        );

        drop(client);
        let _ = server_task.await;
    }

    #[tokio::test]
    async fn a_command_split_around_a_broadcast_is_still_processed() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let _home = IsolatedHome::new();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (socket, peer_addr) = listener.accept().await.unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let handle = test_client_handle(socket, peer_addr, "test-token".into(), &tmp);
        let events = handle.tx.clone();
        let server_task = tokio::spawn(handle_client_connection(handle));

        let (reader, mut writer) = client.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer.write_all(b"AUTH test-token\n").await.unwrap();
        wait_for(&mut lines, "SessionStarted").await;

        writer
            .write_all(b"{\"command\":\"VectorSearch\",")
            .await
            .unwrap();
        // Let the daemon read the first half before the broadcast arrives.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        events.send("{\"event\":\"Ping\"}".into()).unwrap();
        wait_for(&mut lines, "Ping").await;
        writer
            .write_all(b"\"query\":\"hello\",\"top_k\":5}\n")
            .await
            .unwrap();

        wait_for(&mut lines, "VectorResults").await;
        drop((lines, writer));
        let _ = server_task.await;
    }

    async fn wait_for(
        lines: &mut tokio::io::Lines<tokio::io::BufReader<tokio::net::tcp::OwnedReadHalf>>,
        event: &str,
    ) {
        let found = async {
            while let Some(line) = lines.next_line().await.unwrap() {
                if line.contains(event) {
                    return true;
                }
            }
            false
        };
        let found = tokio::time::timeout(std::time::Duration::from_secs(5), found).await;
        assert_eq!(found, Ok(true), "no {event} from the daemon");
    }

    #[tokio::test]
    async fn telemetry_reaches_an_otherwise_idle_client() {
        use tokio::io::{AsyncBufReadExt, BufReader};
        let _home = IsolatedHome::new();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let client = TcpStream::connect(addr).await.unwrap();
        let (socket, peer_addr) = listener.accept().await.unwrap();
        let tmp = tempfile::TempDir::new().unwrap();
        let mut handle = test_client_handle(socket, peer_addr, "test-token".into(), &tmp);
        // The daemon sends telemetry on its own channel.
        let (telemetry, telem_rx) = tokio::sync::broadcast::channel(4);
        handle.telem_rx = telem_rx;
        let server_task = tokio::spawn(handle_client_connection(handle));

        let (reader, mut writer) = client.into_split();
        let mut lines = BufReader::new(reader).lines();
        writer.write_all(b"AUTH test-token\n").await.unwrap();
        wait_for(&mut lines, "SessionStarted").await;
        // Let the daemon reach its idle wait.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        telemetry
            .send("{\"event\":\"ActivePorts\",\"ports\":[]}".into())
            .unwrap();

        wait_for(&mut lines, "ActivePorts").await;
        drop((lines, writer));
        let _ = server_task.await;
    }
}
