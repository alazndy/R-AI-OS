//! Plan-task state changes shared by the CLI and the MCP server, so both do the same steps.

use anyhow::Result;
use raios_contracts::TaskState;
use rusqlite::Connection;

/// What a state change did, for the caller to show.
pub struct StateOutcome {
    pub warnings: Vec<String>,
    /// A swarm branch for this task now waits for review.
    pub swarm_ready: bool,
}

/// Move a plan task to `state`, write the box back to its plan file, and queue its swarm branch
/// for review when the task is completed.
pub fn set_plan_task_state(
    conn: &mut Connection,
    task_id: &str,
    state: TaskState,
    summary: Option<&str>,
) -> Result<StateOutcome> {
    let warnings = raios_core::db::cp_task_set_state(conn, task_id, state, summary)?;
    raios_core::plan_tasks::sync::write_back(conn, task_id)?;
    let swarm_ready = state == TaskState::Completed
        && crate::swarm::store::SwarmStore::new(raios_core::db::db_path())
            .set_status_for_plan_task(task_id, crate::swarm::SwarmStatus::AwaitingReview);
    Ok(StateOutcome {
        warnings,
        swarm_ready,
    })
}
