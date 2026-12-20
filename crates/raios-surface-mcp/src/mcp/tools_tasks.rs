//! Task tools: the same steps as `raios tasks ...`, for agents that talk MCP.

use serde_json::{json, Value};

use super::McpServer;

fn text(t: impl Into<String>) -> Value {
    json!({ "content": [{ "type": "text", "text": t.into() }] })
}

fn json_text(v: &impl serde::Serialize) -> Result<Value, String> {
    let t = serde_json::to_string_pretty(v).map_err(|e| e.to_string())?;
    Ok(text(t))
}

fn id_arg(args: &Value) -> Result<&str, String> {
    args["id"].as_str().ok_or_else(|| "missing id".to_string())
}

impl McpServer {
    pub(super) fn task_tool_defs() -> Vec<Value> {
        vec![
            json!({ "name": "tasks_next", "description": "List ready plan tasks you can claim (leaf tasks whose dependencies are done), best first.", "inputSchema": { "type": "object", "properties": { "project": {"type":"string","description":"Project name or path (optional)"} } } }),
            json!({ "name": "task_claim", "description": "Claim a ready plan task for this session and get its brief. Without id, takes the best ready task of the session's project. Needs an agent started with `raios run`.", "inputSchema": { "type": "object", "properties": { "id": {"type":"string","description":"Task id (optional)"}, "subagent": {"type":"boolean","description":"Claim as a subagent of this session"} } } }),
            json!({ "name": "task_release", "description": "Give a claimed task back so another session can take it.", "inputSchema": { "type": "object", "properties": { "id": {"type":"string"} }, "required": ["id"] } }),
            json!({ "name": "task_complete", "description": "Mark a plan task completed. The summary is given to tasks that depend on it. The plan file box is ticked.", "inputSchema": { "type": "object", "properties": { "id": {"type":"string"}, "summary": {"type":"string","description":"What was done"} }, "required": ["id","summary"] } }),
            json!({ "name": "task_cancel", "description": "Cancel a plan task. A task a session works on needs force.", "inputSchema": { "type": "object", "properties": { "id": {"type":"string"}, "force": {"type":"boolean"}, "note": {"type":"string"} }, "required": ["id"] } }),
            json!({ "name": "plan_list", "description": "List tracked plan files with their done and open counts.", "inputSchema": { "type": "object", "properties": {} } }),
        ]
    }

    pub(super) fn tool_tasks_next(&self, args: &Value) -> Result<Value, String> {
        let conn = raios_core::db::open_db().map_err(|e| e.to_string())?;
        let pid = match args["project"].as_str() {
            Some(p) => Some(raios_core::db::cp_project_id(&conn, p).map_err(|e| e.to_string())?),
            None => None,
        };
        let ready = raios_core::db::cp_next_ready(&conn, pid).map_err(|e| e.to_string())?;
        json_text(&ready)
    }

    /// Claims for the session this server runs in: the agent was started by `raios run`, which
    /// sets `RAIOS_WRAPPER_RUN_ID`. Same rule as the CLI.
    pub(super) fn tool_task_claim(&self, args: &Value) -> Result<Value, String> {
        let root = std::env::var("RAIOS_WRAPPER_RUN_ID").map_err(|_| {
            "not inside a raios session (RAIOS_WRAPPER_RUN_ID is not set); start the agent with `raios run`"
                .to_string()
        })?;
        let mut conn = raios_core::db::open_db().map_err(|e| e.to_string())?;
        let r = raios_core::db::cp_task_claim(
            &mut conn,
            &root,
            args["id"].as_str(),
            args["subagent"].as_bool().unwrap_or(false),
        )
        .map_err(|e| e.to_string())?;
        json_text(&r)
    }

    pub(super) fn tool_task_release(&self, args: &Value) -> Result<Value, String> {
        let id = id_arg(args)?;
        let mut conn = raios_core::db::open_db().map_err(|e| e.to_string())?;
        raios_core::db::cp_task_release(&mut conn, id, None).map_err(|e| e.to_string())?;
        raios_core::plan_tasks::sync::write_back(&conn, id).map_err(|e| e.to_string())?;
        Ok(text(format!("Task {id} released")))
    }

    pub(super) fn tool_task_complete(&self, args: &Value) -> Result<Value, String> {
        let id = id_arg(args)?;
        let summary = args["summary"]
            .as_str()
            .filter(|s| !s.trim().is_empty())
            .ok_or("missing summary: the next task is given it")?;
        let mut conn = raios_core::db::open_db().map_err(|e| e.to_string())?;
        // No skip flag here: an agent must not be able to bypass its own verify command.
        let out =
            raios_runtime::plan_task_ops::complete_plan_task(&mut conn, id, Some(summary), false)
                .map_err(|e| e.to_string())?;
        let mut msg = format!("Task {id} completed");
        if out.swarm_ready {
            msg.push_str("; its swarm branch is ready for review");
        }
        for w in &out.warnings {
            msg.push_str(&format!("\nwarning: {w}"));
        }
        Ok(text(msg))
    }

    pub(super) fn tool_task_cancel(&self, args: &Value) -> Result<Value, String> {
        let id = id_arg(args)?;
        let mut conn = raios_core::db::open_db().map_err(|e| e.to_string())?;
        let warnings = raios_core::db::cp_task_cancel(
            &mut conn,
            id,
            args["force"].as_bool().unwrap_or(false),
            args["note"].as_str(),
        )
        .map_err(|e| e.to_string())?;
        raios_core::plan_tasks::sync::write_back(&conn, id).map_err(|e| e.to_string())?;
        let mut msg = format!("Task {id} cancelled");
        for w in &warnings {
            msg.push_str(&format!("\nwarning: {w}"));
        }
        Ok(text(msg))
    }

    pub(super) fn tool_plan_list(&self) -> Result<Value, String> {
        let conn = raios_core::db::open_db().map_err(|e| e.to_string())?;
        let plans = raios_core::plan_tasks::report::list_plans(&conn).map_err(|e| e.to_string())?;
        json_text(&plans)
    }
}

#[cfg(test)]
mod tests {
    use crate::mcp::DB_ENV_LOCK;
    use serde_json::{json, Value};

    const PLAN: &str = "# P\n## A\n- [ ] first\n- [ ] second\n";

    /// A temp DB with one imported plan; `f` gets the plan file path.
    fn with_plan<R>(f: impl FnOnce(&std::path::Path) -> R) -> R {
        let _lock = DB_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let original = std::env::var("RAIOS_DB_PATH").ok();
        let db = tempfile::NamedTempFile::new().unwrap();
        std::env::set_var("RAIOS_DB_PATH", db.path());
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("docs/superpowers/plans/p.md");
        std::fs::create_dir_all(plan.parent().unwrap()).unwrap();
        std::fs::write(&plan, PLAN).unwrap();
        let mut conn = raios_core::db::open_db().unwrap();
        raios_core::plan_tasks::sync::import_plan(&mut conn, &plan).unwrap();
        drop(conn);
        let out = f(&plan);
        match original {
            Some(v) => std::env::set_var("RAIOS_DB_PATH", v),
            None => std::env::remove_var("RAIOS_DB_PATH"),
        }
        out
    }

    fn body(v: &Value) -> Value {
        serde_json::from_str(v["content"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn first_ready(server: &super::McpServer) -> String {
        let ready = body(&server.tool_tasks_next(&json!({})).unwrap());
        ready[0]["id"].as_str().unwrap().to_string()
    }

    #[test]
    fn every_task_tool_is_listed_and_has_capabilities() {
        let defs = super::McpServer::task_tool_defs();
        let names: Vec<&str> = defs.iter().map(|d| d["name"].as_str().unwrap()).collect();
        assert_eq!(names.len(), 6);
        for n in names {
            assert!(
                raios_core::security::capabilities::ALL_TOOLS.contains(&n),
                "{n}"
            );
        }
    }

    #[test]
    fn tasks_next_and_plan_list_show_the_imported_plan() {
        with_plan(|_| {
            let server = super::McpServer::new_for_test();
            let ready = body(&server.tool_tasks_next(&json!({})).unwrap());
            // Items of a plan run in order: only the first is ready.
            assert_eq!(ready.as_array().unwrap().len(), 1);
            assert_eq!(ready[0]["title"], "first");
            let plans = body(&server.tool_plan_list().unwrap());
            assert_eq!(plans[0]["total"], 2);
        });
    }

    #[test]
    fn task_complete_needs_a_summary_then_ticks_the_box() {
        with_plan(|plan| {
            let server = super::McpServer::new_for_test();
            let id = first_ready(&server);
            let err = server.tool_task_complete(&json!({ "id": id })).unwrap_err();
            assert!(err.contains("missing summary"), "{err}");
            server
                .tool_task_complete(&json!({ "id": id, "summary": "done it" }))
                .unwrap();
            let file = std::fs::read_to_string(plan).unwrap();
            assert!(file.contains("- [x] first"), "{file}");
            assert!(file.contains("- [ ] second"));
        });
    }

    #[test]
    fn task_cancel_marks_the_box_and_a_finished_task_is_refused() {
        with_plan(|plan| {
            let server = super::McpServer::new_for_test();
            let id = first_ready(&server);
            server.tool_task_cancel(&json!({ "id": id })).unwrap();
            assert!(std::fs::read_to_string(plan)
                .unwrap()
                .contains("- [-] first"));
            assert!(server.tool_task_cancel(&json!({ "id": id })).is_err());
        });
    }

    #[test]
    fn task_claim_outside_a_raios_session_is_refused() {
        let _lock = DB_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let original = std::env::var("RAIOS_WRAPPER_RUN_ID").ok();
        std::env::remove_var("RAIOS_WRAPPER_RUN_ID");
        let err = super::McpServer::new_for_test()
            .tool_task_claim(&json!({}))
            .unwrap_err();
        if let Some(v) = original {
            std::env::set_var("RAIOS_WRAPPER_RUN_ID", v);
        }
        assert!(err.contains("not inside a raios session"), "{err}");
    }

    #[test]
    fn a_tool_without_an_id_is_refused() {
        let server = super::McpServer::new_for_test();
        assert_eq!(
            server.tool_task_release(&json!({})).unwrap_err(),
            "missing id"
        );
        assert_eq!(
            server.tool_task_cancel(&json!({})).unwrap_err(),
            "missing id"
        );
    }
}
