use raios_core::config::Config;
use raios_core::security::file_change::FileChangeBoundary;
use tokio::io::AsyncWriteExt;

type SharedState = std::sync::Arc<tokio::sync::RwLock<crate::daemon::state::DaemonState>>;

fn approval_workflow_ids(
    approval: &crate::daemon::state::FileChangeApproval,
) -> Option<raios_core::control_plane::FileChangeWorkflowIds> {
    Some(raios_core::control_plane::FileChangeWorkflowIds {
        task_id: approval.task_id.clone()?,
        agent_run_id: approval.agent_run_id.clone()?,
        artifact_id: approval.artifact_id.clone()?,
        approval_id: approval.id.clone(),
        project_id: None,
    })
}

pub async fn handle_request_file_change<W: AsyncWriteExt + Unpin>(
    v: &serde_json::Value,
    state: &SharedState,
    sessions: &crate::session::SessionStore,
    session_id: &str,
    writer: &mut W,
) {
    let path = v["path"].as_str().unwrap_or("").to_string();
    let mut approval_id = None;
    if let Ok(conn) = raios_core::db::open_db() {
        match raios_core::db::create_file_change_workflow(
            &conn,
            &path,
            v["original"].as_str().unwrap_or(""),
            v["new"].as_str().unwrap_or(""),
            v["agent"].as_str().unwrap_or("unknown"),
        ) {
            Ok(ids) => approval_id = Some(ids.approval_id),
            Err(err) => eprintln!("[Daemon] Failed to persist file change workflow: {}", err),
        }
    }
    let mut s = state.write().await;
    s.refresh_pending_from_db();
    sessions.record_event(session_id, "file_change_request", &format!("path={}", path));
    if let Some(approval) = s
        .pending_file_changes
        .iter()
        .find(|a| Some(&a.id) == approval_id.as_ref())
        .cloned()
    {
        let event = serde_json::json!({
            "event": "FileChangeRequested",
            "approval": approval
        });
        let _ = writer.write_all(format!("{}\n", event).as_bytes()).await;
    }
}

/// Returns `CmdResult::Continue` when the change was rejected (preserves original `continue` behaviour).
pub async fn handle_approve_file_change<W: AsyncWriteExt + Unpin>(
    v: &serde_json::Value,
    state: &SharedState,
    writer: &mut W,
) -> super::CmdResult {
    if let Some(id_str) = v["id"].as_str() {
        // No default: a missing or mistyped decision must never approve.
        let Some(approved) = v["approved"].as_bool() else {
            let r = serde_json::json!({
                "event": "FileChangeError",
                "id": id_str,
                "error": "'approved' must be true or false"
            });
            let _ = writer.write_all(format!("{}\n", r).as_bytes()).await;
            return super::CmdResult::Ok;
        };
        let mut s = state.write().await;
        if let Some(pos) = s.pending_file_changes.iter().position(|a| a.id == id_str) {
            let approval = s.pending_file_changes.remove(pos);
            let workflow_ids = approval_workflow_ids(&approval);

            if !approved {
                println!("[Daemon] Rejected file change for: {}", approval.path);
                if let (Some(ids), Ok(conn)) = (workflow_ids, raios_core::db::open_db()) {
                    let _ = raios_core::db::mark_file_change_workflow_rejected(
                        &conn,
                        &ids,
                        "human",
                        "rejected_by_user",
                    );
                }
                s.refresh_pending_from_db();
                return super::CmdResult::Continue;
            }

            println!("[Daemon] Approved file change for: {}", approval.path);
            match Config::load() {
                Some(config) => {
                    match FileChangeBoundary::current(&config.dev_ops_path)
                        .check(std::path::Path::new(&approval.path))
                    {
                        Ok(path) => match std::fs::write(path, &approval.new_content) {
                            Ok(_) => {
                                if let (Some(ids), Ok(conn)) =
                                    (workflow_ids, raios_core::db::open_db())
                                {
                                    let _ = raios_core::db::mark_file_change_workflow_applied(
                                        &conn, &ids, "human",
                                    );
                                }
                            }
                            Err(err) => {
                                eprintln!(
                                    "[Daemon] Failed writing approved file change for {}: {}",
                                    approval.path, err
                                );
                                if let (Some(ids), Ok(conn)) =
                                    (approval_workflow_ids(&approval), raios_core::db::open_db())
                                {
                                    let _ = raios_core::db::mark_file_change_workflow_apply_failed(
                                        &conn,
                                        &ids,
                                        "human",
                                        &format!("write_failed: {}", err),
                                    );
                                }
                            }
                        },
                        Err(err) => {
                            eprintln!(
                                "[Daemon] Rejected file change for {}: {}",
                                approval.path, err
                            );
                            if let (Some(ids), Ok(conn)) =
                                (approval_workflow_ids(&approval), raios_core::db::open_db())
                            {
                                let _ = raios_core::db::mark_file_change_workflow_apply_failed(
                                    &conn,
                                    &ids,
                                    "human",
                                    &format!("validation_failed: {}", err),
                                );
                            }
                        }
                    }
                }
                None => {
                    eprintln!(
                        "[Daemon] Rejected file change for {}: config not loaded",
                        approval.path
                    );
                    if let (Some(ids), Ok(conn)) =
                        (approval_workflow_ids(&approval), raios_core::db::open_db())
                    {
                        let _ = raios_core::db::mark_file_change_workflow_apply_failed(
                            &conn,
                            &ids,
                            "human",
                            "config_not_loaded",
                        );
                    }
                }
            }
            s.refresh_pending_from_db();
        }
    }
    super::CmdResult::Ok
}

pub async fn handle_human_approval<W: AsyncWriteExt + Unpin>(
    v: &serde_json::Value,
    state: &SharedState,
    writer: &mut W,
) {
    if let Some(approved) = v["approved"].as_bool() {
        let mut s = state.write().await;
        if approved {
            println!("[Daemon] Human approved handover. Resetting counter.");
            s.handover_count = 0;
            let _ = writer
                .write_all(b"{\"event\":\"HumanApprovalResult\",\"status\":\"approved\"}\n")
                .await;
        } else {
            println!("[Daemon] Human rejected handover.");
            let _ = writer
                .write_all(b"{\"event\":\"HumanApprovalResult\",\"status\":\"rejected\"}\n")
                .await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::state::{DaemonState, FileChangeApproval};
    use raios_core::test_support::IsolatedDb;

    #[tokio::test]
    async fn an_answer_without_a_boolean_decision_leaves_the_change_pending() {
        let _db = IsolatedDb::new();
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("file.txt");
        let state = DaemonState::new();
        state.write().await.pending_file_changes = vec![FileChangeApproval {
            id: "change-1".into(),
            path: target.to_string_lossy().into_owned(),
            original_content: String::new(),
            new_content: "new".into(),
            agent_name: "agent".into(),
            task_id: None,
            agent_run_id: None,
            artifact_id: None,
        }];

        for request in [
            serde_json::json!({"id": "change-1"}),
            serde_json::json!({"id": "change-1", "approved": "false"}),
            serde_json::json!({"id": "change-1", "approved": null}),
        ] {
            let mut answer = Vec::new();

            handle_approve_file_change(&request, &state, &mut answer).await;

            assert_eq!(
                state.read().await.pending_file_changes.len(),
                1,
                "{request}"
            );
            assert!(!target.exists(), "{request}");
            let event: serde_json::Value = serde_json::from_slice(&answer).unwrap();
            assert_eq!(event["event"], "FileChangeError", "{request}");
        }
    }

    #[tokio::test]
    async fn a_request_is_answered_with_its_own_change_not_an_older_one() {
        let db = IsolatedDb::new();
        let sessions = crate::session::SessionStore::new(db.dir().join("sessions.db"));
        let state = DaemonState::new();
        let mut answer = Vec::new();
        for content in ["first", "second"] {
            answer.clear();
            let request = serde_json::json!({"path": "/tmp/same.txt", "new": content});
            handle_request_file_change(&request, &state, &sessions, "s", &mut answer).await;
        }

        let event: serde_json::Value = serde_json::from_slice(&answer).unwrap();
        assert_eq!(event["approval"]["new_content"], "second");
    }

    // Only Linux lets a test redirect the config directory through the environment.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn approvals_write_only_into_registered_projects() {
        let env = crate::test_workspace::TestWorkspace::new();
        let inside = env.project.join("inside.txt");
        let outside = env.root.join("outside.txt");
        let state = DaemonState::new();

        for target in [&outside, &inside] {
            let path = target.to_string_lossy().into_owned();
            state.write().await.pending_file_changes = vec![FileChangeApproval {
                id: "change-1".into(),
                path: path.clone(),
                original_content: String::new(),
                new_content: "new".into(),
                agent_name: "agent".into(),
                task_id: None,
                agent_run_id: None,
                artifact_id: None,
            }];
            let request = serde_json::json!({"id": "change-1", "approved": true});
            handle_approve_file_change(&request, &state, &mut Vec::new()).await;
        }
        assert!(inside.exists());
        assert!(!outside.exists());
    }
}
