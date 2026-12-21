//! Claim, release and finish plan tasks. One running run per real task.
//!
//! A session keeps its root run (provider `wrapper`) for its whole life. Each claim opens a
//! separate task run (provider `task`, or `subagent`) with `root_run_id` set. See
//! docs/superpowers/specs/2026-12-17-task-tracking-design.md.

use crate::plan_tasks::grammar::parse_plan;
use crate::plan_tasks::sync::recompute_ready;
use anyhow::{bail, Context, Result};
use raios_contracts::{
    ClaimResultDto, DependencySummaryDto, TaskBriefDto, TaskKind, TaskNodeDto, TaskState,
};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};

fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn source_of(conn: &Connection, task_id: &str) -> Option<String> {
    conn.query_row(
        "SELECT source_path FROM cp_task_list_items WHERE task_id = ?1 AND source_path <> ''",
        params![task_id],
        |r| r.get(0),
    )
    .optional()
    .ok()
    .flatten()
}

/// Titles of the unfinished tasks this task (or a parent) waits for.
pub fn cp_task_blockers(conn: &Connection, task_id: &str) -> Result<Vec<String>> {
    let mut st = conn.prepare(
        "WITH RECURSIVE chain(id) AS (
             SELECT ?1 UNION SELECT t.parent_task_id FROM cp_tasks t JOIN chain c ON t.id = c.id
             WHERE t.parent_task_id IS NOT NULL)
         SELECT DISTINCT d.title FROM cp_task_deps e JOIN chain ON chain.id = e.task_id
         JOIN cp_tasks d ON d.id = e.depends_on_task_id
         WHERE d.status NOT IN ('completed','cancelled')",
    )?;
    let v = st
        .query_map(params![task_id], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

/// Open a task run on `task_id` (already moved to `in_progress` by the caller, same transaction).
fn open_task_run(
    tx: &Connection,
    root_run_id: &str,
    task_id: &str,
    as_subagent: bool,
) -> Result<String> {
    let (agent, project_id, contract): (String, Option<i64>, String) = tx
        .query_row(
            "SELECT agent_name, project_id, run_contract_id FROM cp_agent_runs
             WHERE id = ?1 AND status = 'running' AND provider = 'wrapper'",
            params![root_run_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .with_context(|| format!("no running session {root_run_id}"))?;
    let parent: Option<String> = if as_subagent {
        tx.query_row(
            "SELECT id FROM cp_agent_runs WHERE root_run_id = ?1 AND status = 'running'
             ORDER BY started_at DESC, id DESC LIMIT 1",
            params![root_run_id],
            |r| r.get(0),
        )
        .optional()?
        .or_else(|| Some(root_run_id.to_string()))
    } else {
        None
    };
    let attempt: i64 = tx.query_row(
        "SELECT COUNT(*) + 1 FROM cp_agent_runs WHERE task_id = ?1",
        params![task_id],
        |r| r.get(0),
    )?;
    let id = uuid::Uuid::new_v4().to_string();
    tx.execute(
        "INSERT INTO cp_agent_runs
            (id, task_id, project_id, provider, agent_name, run_contract_id, attempt, status,
             started_at, root_run_id, parent_run_id)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 'running', ?8, ?9, ?10)",
        params![
            id,
            task_id,
            project_id,
            if as_subagent { "subagent" } else { "task" },
            agent,
            contract,
            attempt,
            now(),
            root_run_id,
            parent
        ],
    )?;
    Ok(id)
}

/// Claim a ready task for the session whose root run is `root_run_id`.
/// With `task_id` `None`, take the best ready leaf task of the session's project.
/// Atomic: two callers never get the same task. `None` brief when nothing is ready.
pub fn cp_task_claim(
    conn: &mut Connection,
    root_run_id: &str,
    task_id: Option<&str>,
    as_subagent: bool,
) -> Result<ClaimResultDto> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let chosen: Option<String> = match task_id {
        Some(id) => {
            let status: Option<(String, Option<String>)> = tx
                .query_row(
                    "SELECT status, kind FROM cp_tasks WHERE id = ?1",
                    params![id],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            match status {
                None => bail!("no task {id}"),
                Some((_, kind)) if kind.as_deref() != Some("plan") => bail!("{id} is not a plan task"),
                Some((s, _)) if s == "ready" => Some(id.to_string()),
                Some((s, _)) => {
                    let b = cp_task_blockers(&tx, id)?;
                    if b.is_empty() {
                        bail!("task {id} is {s}, not ready");
                    }
                    bail!("task {id} is {s}; waiting for: {}", b.join(", "));
                }
            }
        }
        None => tx
            .query_row(
                "SELECT t.id FROM cp_tasks t
                 LEFT JOIN cp_task_list_items li ON li.task_id = t.id
                 WHERE t.kind = 'plan' AND t.status = 'ready'
                   AND NOT EXISTS (SELECT 1 FROM cp_tasks k WHERE k.parent_task_id = t.id)
                   AND t.project_id IS (SELECT project_id FROM cp_agent_runs WHERE id = ?1)
                 ORDER BY t.priority DESC, COALESCE(li.source_path, ''), COALESCE(li.display_order, 0)
                 LIMIT 1",
                params![root_run_id],
                |r| r.get(0),
            )
            .optional()?,
    };
    let Some(id) = chosen else {
        return Ok(ClaimResultDto {
            brief: None,
            run_id: None,
        });
    };
    let moved = tx.execute(
        "UPDATE cp_tasks SET status = 'in_progress', updated_at = ?2 WHERE id = ?1 AND status = 'ready'",
        params![id, now()],
    )?;
    if moved != 1 {
        bail!("task {id} was taken by someone else");
    }
    let run_id = open_task_run(&tx, root_run_id, &id, as_subagent)?;
    tx.commit()?;
    if let Some(src) = source_of(conn, &id) {
        recompute_ready(conn, &src)?;
    }
    Ok(ClaimResultDto {
        brief: Some(cp_task_brief(conn, &id)?),
        run_id: Some(run_id),
    })
}

/// Create a real task for unplanned work. With `attach`, the session starts it at once
/// (a task run is opened on it); without, it is left `ready`.
pub fn cp_task_add_unplanned(
    conn: &mut Connection,
    root_run_id: &str,
    title: &str,
    attach: bool,
) -> Result<String> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let project_id: Option<i64> = tx
        .query_row(
            "SELECT project_id FROM cp_agent_runs WHERE id = ?1 AND provider = 'wrapper'",
            params![root_run_id],
            |r| r.get(0),
        )
        .optional()?
        .with_context(|| format!("no session {root_run_id}"))?;
    let id = uuid::Uuid::new_v4().to_string();
    let ts = now();
    tx.execute(
        "INSERT INTO cp_tasks (id, project_id, plan_id, title, description, priority, status, kind,
             created_at, updated_at)
         VALUES (?1, ?2, 'unplanned', ?3, '', 50, ?4, 'plan', ?5, ?5)",
        params![
            id,
            project_id,
            title,
            if attach { "in_progress" } else { "ready" },
            ts
        ],
    )?;
    if attach {
        open_task_run(&tx, root_run_id, &id, false)?;
    }
    tx.commit()?;
    Ok(id)
}

/// Give an `in_progress` task back to the queue at once, with an optional note.
/// Open task runs of the task are closed as cancelled.
pub fn cp_task_release(conn: &mut Connection, task_id: &str, note: Option<&str>) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let n = tx.execute(
        "UPDATE cp_tasks SET updated_at = ?2,
             status = CASE WHEN plan_id = 'unplanned' THEN 'ready' ELSE 'queued' END
         WHERE id = ?1 AND kind = 'plan' AND status = 'in_progress'",
        params![task_id, now()],
    )?;
    if n != 1 {
        bail!("task {task_id} is not an in-progress plan task");
    }
    tx.execute(
        "UPDATE cp_agent_runs SET status = 'cancelled', ended_at = ?2, exit_reason = 'released'
         WHERE task_id = ?1 AND status = 'running' AND provider IN ('task','subagent')",
        params![task_id, now()],
    )?;
    if let Some(note) = note {
        tx.execute(
            "UPDATE cp_task_list_items SET note = ?2 WHERE task_id = ?1",
            params![task_id, note],
        )?;
    }
    tx.commit()?;
    if let Some(src) = source_of(conn, task_id) {
        recompute_ready(conn, &src)?;
    }
    Ok(())
}

/// True when a session or subagent holds the task right now.
fn has_running_run(conn: &Connection, task_id: &str) -> Result<bool> {
    Ok(conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM cp_agent_runs
                       WHERE task_id = ?1 AND status = 'running' AND provider IN ('task','subagent'))",
        params![task_id],
        |r| r.get(0),
    )?)
}

/// Cancel a leaf plan task. A task a session is working on is refused unless `force`; `force`
/// closes that session's run as cancelled. A finished task cannot be cancelled. `note` is kept
/// on the newest run. Returns warnings for the caller to show.
pub fn cp_task_cancel(
    conn: &mut Connection,
    task_id: &str,
    force: bool,
    note: Option<&str>,
) -> Result<Vec<String>> {
    let status: String = conn
        .query_row(
            "SELECT status FROM cp_tasks WHERE id = ?1",
            params![task_id],
            |r| r.get(0),
        )
        .optional()?
        .with_context(|| format!("no task {task_id}"))?;
    if status == "completed" || status == "cancelled" {
        bail!("task {task_id} is already {status}");
    }
    if !force && has_running_run(conn, task_id)? {
        bail!("task {task_id} is being worked on by a session; release it first or cancel with --force");
    }
    cp_task_set_state(conn, task_id, TaskState::Cancelled, note)
}

/// Delete a task that belongs to no plan file. A plan task would come back at the next import, so
/// it is refused (cancel it instead), and so is a task a session holds. The deletion is logged.
pub fn cp_task_delete(conn: &mut Connection, task_id: &str) -> Result<()> {
    let (plan_id, title): (String, String) = conn
        .query_row(
            "SELECT COALESCE(plan_id, ''), title FROM cp_tasks WHERE id = ?1 AND kind = 'plan'",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .with_context(|| format!("no plan task {task_id}"))?;
    if plan_id != "unplanned" {
        bail!("task {task_id} belongs to a plan file and would return at the next import; cancel it instead");
    }
    if has_running_run(conn, task_id)? {
        bail!("task {task_id} is being worked on by a session; release or cancel it first");
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    // Dependent rows go with the task (ON DELETE CASCADE); runs only lose their task link.
    tx.execute("DELETE FROM cp_tasks WHERE id = ?1", params![task_id])?;
    let _ = crate::db::log_activity_event(
        &tx,
        "tasks_rm",
        None,
        "routine",
        &format!("deleted unplanned task {task_id}: {title}"),
        None,
    );
    tx.commit()?;
    Ok(())
}

/// Release tasks that have had runs, none of them running, the last one ended more than
/// `grace_minutes` ago. A marker set in the file with no run at all is left alone.
/// Returns the number of tasks released.
pub fn cp_task_release_expired(conn: &mut Connection, grace_minutes: u32) -> Result<u32> {
    let cutoff = (chrono::Local::now() - chrono::Duration::minutes(i64::from(grace_minutes)))
        .format("%Y-%m-%d %H:%M:%S")
        .to_string();
    let ids: Vec<String> = {
        let mut st = conn.prepare(
            "SELECT t.id FROM cp_tasks t
             WHERE t.kind = 'plan' AND t.status = 'in_progress'
               AND NOT EXISTS (SELECT 1 FROM cp_tasks k WHERE k.parent_task_id = t.id)
               AND EXISTS (SELECT 1 FROM cp_agent_runs r WHERE r.task_id = t.id
                           AND r.provider IN ('task','subagent'))
               AND NOT EXISTS (SELECT 1 FROM cp_agent_runs r WHERE r.task_id = t.id AND r.status = 'running')
               AND (SELECT MAX(r.ended_at) FROM cp_agent_runs r WHERE r.task_id = t.id) < ?1",
        )?;
        let v = st
            .query_map(params![cutoff], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        v
    };
    for id in &ids {
        cp_task_release(
            conn,
            id,
            Some("released after the session ended without finishing"),
        )?;
    }
    Ok(ids.len() as u32)
}

/// Change the state of a plan task. Returns warnings for the caller to show.
///
/// - `InProgress` is refused unless the task is `ready` (or already `in_progress`).
/// - `Completed`, `Cancelled`, `Failed` close the open task runs and store `summary` on the run.
/// - `Queued` and `Ready` are a release.
pub fn cp_task_set_state(
    conn: &mut Connection,
    task_id: &str,
    state: TaskState,
    summary: Option<&str>,
) -> Result<Vec<String>> {
    let (status, kind, has_kids): (String, Option<String>, bool) = conn
        .query_row(
            "SELECT status, kind, EXISTS(SELECT 1 FROM cp_tasks k WHERE k.parent_task_id = cp_tasks.id)
             FROM cp_tasks WHERE id = ?1",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?
        .with_context(|| format!("no task {task_id}"))?;
    if kind.as_deref() != Some("plan") {
        bail!("{task_id} is not a plan task");
    }
    if has_kids {
        bail!("{task_id} has sub-tasks; its state follows them");
    }
    let mut warnings = Vec::new();
    match state {
        TaskState::Queued | TaskState::Ready => {
            return cp_task_release(conn, task_id, None).map(|()| warnings)
        }
        TaskState::InProgress => {
            if status == "in_progress" {
                return Ok(warnings);
            }
            if status != "ready" {
                let b = cp_task_blockers(conn, task_id)?;
                bail!(
                    "task {task_id} is {status}, not ready; waiting for: {}",
                    b.join(", ")
                );
            }
            conn.execute(
                "UPDATE cp_tasks SET status = 'in_progress', updated_at = ?2 WHERE id = ?1 AND status = 'ready'",
                params![task_id, now()],
            )?;
        }
        TaskState::Completed | TaskState::Cancelled | TaskState::Failed => {
            let (st, run_st) = match state {
                TaskState::Completed => ("completed", "succeeded"),
                TaskState::Cancelled => ("cancelled", "cancelled"),
                _ => ("failed", "failed"),
            };
            if state == TaskState::Completed && summary.is_none_or(|s| s.trim().is_empty()) {
                warnings.push("no --summary: tasks that depend on this one get no context".into());
            }
            let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "UPDATE cp_tasks SET status = ?2, updated_at = ?3 WHERE id = ?1",
                params![task_id, st, now()],
            )?;
            let closed = tx.execute(
                "UPDATE cp_agent_runs SET status = ?2, ended_at = ?3, summary = COALESCE(?4, summary),
                     exit_reason = 'task_' || ?5
                 WHERE task_id = ?1 AND status = 'running' AND provider IN ('task','subagent')",
                params![task_id, run_st, now(), summary, st],
            )?;
            if closed == 0 {
                if let Some(s) = summary {
                    // Done by hand or from the file: keep the summary on the newest run, if any.
                    tx.execute(
                        "UPDATE cp_agent_runs SET summary = ?2 WHERE id =
                             (SELECT id FROM cp_agent_runs WHERE task_id = ?1 ORDER BY started_at DESC LIMIT 1)",
                        params![task_id, s],
                    )?;
                }
            }
            tx.commit()?;
        }
    }
    if let Some(src) = source_of(conn, task_id) {
        recompute_ready(conn, &src)?;
    }
    Ok(warnings)
}

/// Id of a registered project by name or path.
pub fn cp_project_id(conn: &Connection, name_or_path: &str) -> Result<i64> {
    let canon = std::path::Path::new(name_or_path)
        .canonicalize()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| name_or_path.to_string());
    conn.query_row(
        "SELECT id FROM projects WHERE name = ?1 OR path = ?2",
        params![name_or_path, canon],
        |r| r.get(0),
    )
    .optional()?
    .with_context(|| format!("no registered project {name_or_path}"))
}

/// Ready leaf tasks, best first as the tree orders them. `project_id` limits it to one project.
pub fn cp_next_ready(conn: &Connection, project_id: Option<i64>) -> Result<Vec<TaskNodeDto>> {
    let nodes = cp_task_tree(conn, project_id, false)?;
    let has_kid: std::collections::HashSet<String> =
        nodes.iter().filter_map(|n| n.parent_id.clone()).collect();
    Ok(nodes
        .into_iter()
        .filter(|n| n.state == TaskState::Ready && !has_kid.contains(&n.id))
        .collect())
}

/// Build the self-contained brief for one task.
pub fn cp_task_brief(conn: &Connection, task_id: &str) -> Result<TaskBriefDto> {
    let (title, description): (String, String) = conn
        .query_row(
            "SELECT title, description FROM cp_tasks WHERE id = ?1",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?
        .with_context(|| format!("no task {task_id}"))?;
    let li: Option<(String, String)> = conn
        .query_row(
            "SELECT source_path, item_key FROM cp_task_list_items WHERE task_id = ?1 AND item_key <> ''",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .optional()?;
    let mut agent_hint: Option<String> = None;
    let (plan_ref, files) = match &li {
        Some((src, key)) => {
            // A sub-task inherits the files named on its headings.
            let items = std::fs::read_to_string(src)
                .map(|t| parse_plan(&t).items)
                .unwrap_or_default();
            let mut files: Vec<String> = Vec::new();
            let mut at = items.iter().find(|i| &i.item_key == key);
            while let Some(item) = at {
                if agent_hint.is_none() {
                    agent_hint = item.agent_hint.clone();
                }
                for f in &item.files {
                    if !files.contains(f) {
                        files.push(f.clone());
                    }
                }
                at = item
                    .parent_key
                    .as_ref()
                    .and_then(|pk| items.iter().find(|i| &i.item_key == pk));
            }
            (Some(format!("{src} #{key}")), files)
        }
        None => (None, vec![]),
    };
    let mut st = conn.prepare(
        "WITH RECURSIVE chain(id) AS (
             SELECT ?1 UNION SELECT t.parent_task_id FROM cp_tasks t JOIN chain c ON t.id = c.id
             WHERE t.parent_task_id IS NOT NULL)
         SELECT DISTINCT d.id, d.title FROM cp_task_deps e JOIN chain ON chain.id = e.task_id
         JOIN cp_tasks d ON d.id = e.depends_on_task_id WHERE d.status = 'completed'",
    )?;
    let deps: Vec<(String, String)> = st
        .query_map(params![task_id], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut dependency_summaries = Vec::new();
    for (id, dtitle) in deps {
        let mut s = conn.prepare(
            "WITH RECURSIVE sub(id) AS (
                 SELECT ?1 UNION SELECT t.id FROM cp_tasks t JOIN sub ON t.parent_task_id = sub.id)
             SELECT r.summary FROM cp_agent_runs r JOIN sub ON sub.id = r.task_id
             WHERE r.summary IS NOT NULL AND r.summary <> '' AND r.provider IN ('task','subagent')
             ORDER BY r.ended_at",
        )?;
        let parts: Vec<String> = s
            .query_map(params![id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        dependency_summaries.push(DependencySummaryDto {
            task_id: id,
            title: dtitle,
            summary: parts.join("\n"),
        });
    }
    Ok(TaskBriefDto {
        task_id: task_id.to_string(),
        title,
        description,
        plan_ref,
        files,
        dependency_summaries,
        agent_hint,
    })
}

fn parse_state(s: &str) -> TaskState {
    match s {
        "ready" => TaskState::Ready,
        "in_progress" => TaskState::InProgress,
        "completed" => TaskState::Completed,
        "cancelled" => TaskState::Cancelled,
        "failed" => TaskState::Failed,
        _ => TaskState::Queued,
    }
}

/// Plan tasks of a project (or all projects) in file order, with progress counters.
/// Without `all`, finished plans are left out: a plan stays while any of its tasks is open.
pub fn cp_task_tree(
    conn: &Connection,
    project_id: Option<i64>,
    all: bool,
) -> Result<Vec<TaskNodeDto>> {
    let mut st = conn.prepare(
        "SELECT t.id, t.parent_task_id, t.title, t.status, li.source_path,
                (SELECT r.id FROM cp_agent_runs r WHERE r.task_id = t.id AND r.status = 'running'
                    AND r.provider IN ('task','subagent') LIMIT 1),
                (SELECT li2.item_key FROM cp_task_list_items li2 WHERE li2.task_id = t.id),
                p.name
         FROM cp_tasks t LEFT JOIN cp_task_list_items li ON li.task_id = t.id
              LEFT JOIN projects p ON p.id = t.project_id
         WHERE t.kind = 'plan' AND (?1 IS NULL OR t.project_id = ?1)
         ORDER BY COALESCE(li.source_path, '~'), COALESCE(li.display_order, 0), t.created_at",
    )?;
    let mut nodes: Vec<TaskNodeDto> = st
        .query_map(params![project_id], |r| {
            let status: String = r.get(3)?;
            let source: Option<String> = r.get(4)?;
            Ok(TaskNodeDto {
                id: r.get(0)?,
                parent_id: r.get(1)?,
                title: r.get(2)?,
                state: parse_state(&status),
                kind: TaskKind::Plan,
                source_path: source.filter(|s| !s.is_empty()),
                depends_on: vec![],
                done: 0,
                total: 0,
                agent_hint: None,
                running_run_id: r.get(5)?,
                project: r.get(7)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    let pos: std::collections::HashMap<String, usize> = nodes
        .iter()
        .enumerate()
        .map(|(i, n)| (n.id.clone(), i))
        .collect();
    let mut dst = conn.prepare("SELECT task_id, depends_on_task_id FROM cp_task_deps")?;
    let deps = dst.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
    for d in deps {
        let (t, dep) = d?;
        if let Some(&i) = pos.get(&t) {
            nodes[i].depends_on.push(dep);
        }
    }
    // Leaf counts bubble up to every ancestor.
    let has_kid: std::collections::HashSet<String> =
        nodes.iter().filter_map(|n| n.parent_id.clone()).collect();
    for i in 0..nodes.len() {
        if has_kid.contains(&nodes[i].id) {
            continue;
        }
        let done = matches!(nodes[i].state, TaskState::Completed | TaskState::Cancelled);
        let mut at = Some(i);
        while let Some(n) = at {
            nodes[n].total += 1;
            nodes[n].done += u32::from(done);
            at = nodes[n]
                .parent_id
                .as_ref()
                .and_then(|p| pos.get(p))
                .copied();
        }
    }
    if !all {
        let open: std::collections::HashSet<Option<String>> = nodes
            .iter()
            .filter(|n| n.parent_id.is_none() && n.done < n.total)
            .map(|n| n.source_path.clone())
            .collect();
        nodes.retain(|n| open.contains(&n.source_path));
    }
    Ok(nodes)
}

/// A running session that has not claimed any task: unplanned work.
#[derive(Debug, Clone, serde::Serialize)]
pub struct UnplannedSession {
    /// Root run of the session.
    pub run_id: String,
    /// Agent identity, for example `claude_kaira`.
    pub agent: String,
    /// Registered project name, when the session has one.
    pub project: Option<String>,
    /// When the session started.
    pub started_at: Option<String>,
}

/// Running wrapper sessions with no running task or subagent run.
pub fn cp_unplanned_sessions(
    conn: &Connection,
    project_id: Option<i64>,
) -> Result<Vec<UnplannedSession>> {
    let mut st = conn.prepare(
        "SELECT r.id, r.agent_name, p.name, r.started_at
         FROM cp_agent_runs r LEFT JOIN projects p ON p.id = r.project_id
         WHERE r.provider = 'wrapper' AND r.status = 'running'
           AND (?1 IS NULL OR r.project_id = ?1)
           AND NOT EXISTS (SELECT 1 FROM cp_agent_runs c WHERE c.root_run_id = r.id AND c.status = 'running')
         ORDER BY r.started_at DESC",
    )?;
    let v = st
        .query_map(params![project_id], |r| {
            Ok(UnplannedSession {
                run_id: r.get(0)?,
                agent: r.get(1)?,
                project: r.get(2)?,
                started_at: r.get(3)?,
            })
        })?
        .collect::<rusqlite::Result<_>>()?;
    Ok(v)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_tasks::sync::import_plan;

    const P: &str = "# P\n## A\nfiles: x.rs\n- [ ] a1\n- [ ] a2\n## B (parallel)\n- [ ] b1\n";

    fn setup() -> (Connection, tempfile::TempDir, String) {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate_existing(&c).unwrap();
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("plan.md");
        std::fs::write(&p, P).unwrap();
        import_plan(&mut c, &p).unwrap();
        let root = session(&c, "claude_kaira");
        (c, d, root)
    }

    fn session(c: &Connection, agent: &str) -> String {
        let (t, r) = (
            uuid::Uuid::new_v4().to_string(),
            uuid::Uuid::new_v4().to_string(),
        );
        c.execute(
            "INSERT INTO cp_tasks (id,title,description,status,created_at,updated_at)
             VALUES (?1,'Session','', 'in_progress','x','x')",
            [&t],
        )
        .unwrap();
        c.execute(
            "INSERT INTO cp_agent_runs (id,task_id,provider,agent_name,run_contract_id,status,started_at)
             VALUES (?1,?2,'wrapper',?3,'rc','running','2026-01-01 00:00:00')",
            params![r, t, agent],
        )
        .unwrap();
        r
    }

    fn id_of(c: &Connection, title: &str) -> String {
        c.query_row("SELECT id FROM cp_tasks WHERE title = ?1", [title], |r| {
            r.get(0)
        })
        .unwrap()
    }
    fn status(c: &Connection, title: &str) -> String {
        c.query_row(
            "SELECT status FROM cp_tasks WHERE title = ?1",
            [title],
            |r| r.get(0),
        )
        .unwrap()
    }

    #[test]
    fn claim_takes_best_ready_task_once() {
        let (mut c, _d, root) = setup();
        let r = cp_task_claim(&mut c, &root, None, false).unwrap();
        let brief = r.brief.unwrap();
        assert_eq!(brief.title, "a1");
        assert_eq!(brief.files, ["x.rs"]);
        assert_eq!(status(&c, "a1"), "in_progress");
        assert_eq!(status(&c, "A"), "in_progress");
        // the second session gets the other ready task, never the same one
        let other = session(&c, "codex_kaira");
        assert_eq!(
            cp_task_claim(&mut c, &other, None, false)
                .unwrap()
                .brief
                .unwrap()
                .title,
            "b1"
        );
        assert!(cp_task_claim(&mut c, &other, None, false)
            .unwrap()
            .brief
            .is_none());
        let id_a1 = id_of(&c, "a1");
        let again = cp_task_claim(&mut c, &other, Some(&id_a1), false);
        assert!(again.unwrap_err().to_string().contains("in_progress"));
    }

    #[test]
    fn brief_carries_the_agent_hint_of_a_heading() {
        let (mut c, d, _root) = setup();
        let p = d.path().join("plan.md");
        std::fs::write(&p, "# P\n## A (agent: codex)\n- [ ] a1\n").unwrap();
        crate::plan_tasks::sync::import_plan(&mut c, &p).unwrap();
        let id = id_of(&c, "a1");
        assert_eq!(
            cp_task_brief(&c, &id).unwrap().agent_hint.as_deref(),
            Some("codex")
        );
    }

    #[test]
    fn claim_refuses_a_blocked_task_and_names_the_blocker() {
        let (mut c, _d, root) = setup();
        let id_a2 = id_of(&c, "a2");
        let e = cp_task_claim(&mut c, &root, Some(&id_a2), false)
            .unwrap_err()
            .to_string();
        assert!(e.contains("waiting for: a1"), "{e}");
    }

    #[test]
    fn completing_unblocks_and_the_summary_reaches_the_next_brief() {
        let (mut c, _d, root) = setup();
        let a1 = cp_task_claim(&mut c, &root, None, false)
            .unwrap()
            .brief
            .unwrap()
            .task_id;
        let w =
            cp_task_set_state(&mut c, &a1, TaskState::Completed, Some("added the schema")).unwrap();
        assert!(w.is_empty());
        assert_eq!(status(&c, "a2"), "ready");
        let id_a2 = id_of(&c, "a2");
        let brief = cp_task_claim(&mut c, &root, Some(&id_a2), false)
            .unwrap()
            .brief
            .unwrap();
        assert_eq!(brief.dependency_summaries[0].summary, "added the schema");
        let run: String = c
            .query_row(
                "SELECT status FROM cp_agent_runs WHERE task_id = ?1",
                [&a1],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(run, "succeeded");
        let id_a2 = id_of(&c, "a2");
        let w = cp_task_set_state(&mut c, &id_a2, TaskState::Completed, None).unwrap();
        assert_eq!(w.len(), 1);
        assert_eq!(status(&c, "A"), "completed");
    }

    #[test]
    fn one_session_does_three_tasks_and_a_subagent_gets_a_child_run() {
        let (mut c, _d, root) = setup();
        let a1 = cp_task_claim(&mut c, &root, None, false)
            .unwrap()
            .brief
            .unwrap()
            .task_id;
        let id_b1 = id_of(&c, "b1");
        let b1 = cp_task_claim(&mut c, &root, Some(&id_b1), true).unwrap();
        let (prov, parent): (String, Option<String>) = c
            .query_row(
                "SELECT provider, parent_run_id FROM cp_agent_runs WHERE id = ?1",
                [b1.run_id.unwrap()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(prov, "subagent");
        assert!(parent.is_some());
        cp_task_set_state(&mut c, &a1, TaskState::Completed, Some("s")).unwrap();
        let u = cp_task_add_unplanned(&mut c, &root, "fix typo", true).unwrap();
        assert_eq!(status(&c, "fix typo"), "in_progress");
        let runs: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM cp_agent_runs WHERE root_run_id = ?1",
                [&root],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(runs, 3);
        assert!(!u.is_empty());
    }

    #[test]
    fn two_running_runs_on_one_task_are_refused_by_the_index() {
        let (mut c, _d, root) = setup();
        let a1 = cp_task_claim(&mut c, &root, None, false)
            .unwrap()
            .brief
            .unwrap()
            .task_id;
        let e = c.execute(
            "INSERT INTO cp_agent_runs (id,task_id,provider,agent_name,run_contract_id,status)
             VALUES ('dup',?1,'task','x','rc','running')",
            [&a1],
        );
        assert!(e.is_err());
    }

    #[test]
    fn release_and_grace_period() {
        let (mut c, _d, root) = setup();
        let a1 = cp_task_claim(&mut c, &root, None, false)
            .unwrap()
            .brief
            .unwrap()
            .task_id;
        // the session died: its task run was closed as failed, the task stays in_progress
        c.execute("UPDATE cp_agent_runs SET status='failed', ended_at=?2 WHERE task_id=?1 AND provider='task'", params![a1, now()]).unwrap();
        assert_eq!(cp_task_release_expired(&mut c, 15).unwrap(), 0); // inside the grace period
        assert_eq!(status(&c, "a1"), "in_progress");
        c.execute(
            "UPDATE cp_agent_runs SET ended_at='2020-01-01 00:00:00' WHERE task_id=?1",
            [&a1],
        )
        .unwrap();
        assert_eq!(cp_task_release_expired(&mut c, 15).unwrap(), 1);
        assert_eq!(status(&c, "a1"), "ready");
        assert_eq!(status(&c, "A"), "ready");
        // manual release of a running task
        cp_task_claim(&mut c, &root, Some(&a1), false).unwrap();
        cp_task_release(&mut c, &a1, Some("stuck")).unwrap();
        assert_eq!(status(&c, "a1"), "ready");
    }

    #[test]
    fn a_marker_set_in_the_file_without_any_run_is_not_released() {
        let (mut c, _d, _root) = setup();
        c.execute(
            "UPDATE cp_tasks SET status='in_progress' WHERE title='a1'",
            [],
        )
        .unwrap();
        assert_eq!(cp_task_release_expired(&mut c, 0).unwrap(), 0);
        assert_eq!(status(&c, "a1"), "in_progress");
    }

    #[test]
    fn starting_a_blocked_task_by_set_state_is_refused() {
        let (mut c, _d, _root) = setup();
        let id_a2 = id_of(&c, "a2");
        let e = cp_task_set_state(&mut c, &id_a2, TaskState::InProgress, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("waiting for: a1"), "{e}");
        let id_parent = id_of(&c, "A");
        let e = cp_task_set_state(&mut c, &id_parent, TaskState::Completed, None)
            .unwrap_err()
            .to_string();
        assert!(e.contains("sub-tasks"), "{e}");
    }

    #[test]
    fn a_dead_session_closes_its_task_runs_and_the_task_waits_out_the_grace_period() {
        let (mut c, _d, root) = setup();
        let a1 = cp_task_claim(&mut c, &root, None, false)
            .unwrap()
            .brief
            .unwrap()
            .task_id;
        let session_task: String = c
            .query_row(
                "SELECT task_id FROM cp_agent_runs WHERE id = ?1",
                [&root],
                |r| r.get(0),
            )
            .unwrap();
        let tx = c.transaction().unwrap();
        assert!(crate::db::cp_finish_wrapper_session(
            &tx,
            &session_task,
            &root,
            false,
            None,
            "dead"
        )
        .unwrap());
        tx.commit().unwrap();
        let (st, why): (String, String) = c
            .query_row(
                "SELECT status, exit_reason FROM cp_agent_runs WHERE task_id = ?1",
                [&a1],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(
            (st.as_str(), why.as_str()),
            ("failed", "session_interrupted")
        );
        assert_eq!(status(&c, "a1"), "in_progress"); // still held during the grace period
        assert_eq!(cp_task_release_expired(&mut c, 15).unwrap(), 0);
        c.execute(
            "UPDATE cp_agent_runs SET ended_at='2020-01-01 00:00:00' WHERE task_id = ?1",
            [&a1],
        )
        .unwrap();
        assert_eq!(cp_task_release_expired(&mut c, 15).unwrap(), 1);
        assert_eq!(status(&c, "a1"), "ready");
    }

    /// Eight sessions on eight connections race for one ready task: exactly one wins, the
    /// others get nothing, and nobody gets an error (the claim waits for the write lock).
    #[test]
    fn concurrent_sessions_never_claim_the_same_task_twice() {
        let d = tempfile::tempdir().unwrap();
        let db = d.path().join("w.db");
        let plan = d.path().join("plan.md");
        std::fs::write(&plan, "# P\n## Only\n- [ ] one task\n").unwrap();
        let roots: Vec<String> = {
            let mut c = Connection::open(&db).unwrap();
            crate::db::migrate_existing(&c).unwrap();
            import_plan(&mut c, &plan).unwrap();
            (0..8)
                .map(|i| session(&c, &format!("agent{i}_kaira")))
                .collect()
        };
        let results: Vec<Result<bool>> = std::thread::scope(|sc| {
            let hs: Vec<_> = roots
                .iter()
                .map(|root| {
                    let db = db.clone();
                    sc.spawn(move || {
                        let mut c = Connection::open(db)?;
                        c.busy_timeout(std::time::Duration::from_secs(10))?;
                        Ok(cp_task_claim(&mut c, root, None, false)?.brief.is_some())
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let errors: Vec<String> = results
            .iter()
            .filter_map(|r| r.as_ref().err().map(|e| e.to_string()))
            .collect();
        assert!(errors.is_empty(), "claims failed: {errors:?}");
        assert_eq!(results.iter().filter(|r| matches!(r, Ok(true))).count(), 1);
        let running: i64 = Connection::open(&db)
            .unwrap()
            .query_row(
                "SELECT COUNT(*) FROM cp_agent_runs WHERE provider IN ('task','subagent') AND status = 'running'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(running, 1);
    }

    #[test]
    fn the_task_tree_names_the_project_of_each_task() {
        let (c, _d, _root) = setup();
        c.execute(
            "INSERT INTO projects (name, path) VALUES ('app', '/p/app')",
            [],
        )
        .unwrap();
        let pid = c.last_insert_rowid();
        c.execute(
            "UPDATE cp_tasks SET project_id = ?1 WHERE title = 'a1'",
            [pid],
        )
        .unwrap();
        let tree = cp_task_tree(&c, None, true).unwrap();
        let of = |t: &str| tree.iter().find(|n| n.title == t).unwrap().project.clone();
        assert_eq!(of("a1").as_deref(), Some("app"));
        assert_eq!(of("b1"), None);
        // the tree for one project holds only that project's tasks
        let only = cp_task_tree(&c, Some(pid), true).unwrap();
        assert!(only.iter().all(|n| n.project.as_deref() == Some("app")));
    }

    #[test]
    fn a_released_unplanned_task_is_ready_again_not_stuck_queued() {
        let (mut c, _d, root) = setup();
        let u = cp_task_add_unplanned(&mut c, &root, "probe", true).unwrap();
        cp_task_release(&mut c, &u, None).unwrap();
        assert_eq!(status(&c, "probe"), "ready");
    }

    #[test]
    fn cancel_refuses_a_task_a_session_holds_unless_forced() {
        let (mut c, _d, root) = setup();
        cp_task_claim(&mut c, &root, None, false).unwrap();
        let id = id_of(&c, "a1");
        let err = cp_task_cancel(&mut c, &id, false, None)
            .unwrap_err()
            .to_string();
        assert!(err.contains("--force"), "{err}");
        assert_eq!(status(&c, "a1"), "in_progress");
        cp_task_cancel(&mut c, &id, true, Some("not needed")).unwrap();
        assert_eq!(status(&c, "a1"), "cancelled");
        let open: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM cp_agent_runs WHERE task_id = ?1 AND status = 'running'",
                [&id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(open, 0, "the session's run is closed");
    }

    #[test]
    fn cancel_works_on_a_waiting_task_and_not_on_a_finished_one() {
        let (mut c, _d, _root) = setup();
        let id = id_of(&c, "a2");
        cp_task_cancel(&mut c, &id, false, None).unwrap();
        assert_eq!(status(&c, "a2"), "cancelled");
        assert!(cp_task_cancel(&mut c, &id, false, None)
            .unwrap_err()
            .to_string()
            .contains("already cancelled"));
        assert!(cp_task_cancel(&mut c, "missing", false, None).is_err());
    }

    #[test]
    fn only_an_unplanned_task_nobody_holds_can_be_deleted() {
        let (mut c, _d, root) = setup();
        let plan_task = id_of(&c, "a1");
        assert!(cp_task_delete(&mut c, &plan_task)
            .unwrap_err()
            .to_string()
            .contains("plan file"));
        let held = cp_task_add_unplanned(&mut c, &root, "held", true).unwrap();
        assert!(cp_task_delete(&mut c, &held)
            .unwrap_err()
            .to_string()
            .contains("being worked on"));
        let free = cp_task_add_unplanned(&mut c, &root, "free", false).unwrap();
        cp_task_delete(&mut c, &free).unwrap();
        let left: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM cp_tasks WHERE id = ?1",
                [&free],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, 0);
        let logged: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM activity_events WHERE source = 'tasks_rm'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(logged, 1);
    }

    #[test]
    fn a_session_without_a_task_run_is_unplanned_work() {
        let (mut c, _d, root) = setup();
        assert_eq!(cp_unplanned_sessions(&c, None).unwrap().len(), 1);
        cp_task_claim(&mut c, &root, None, false).unwrap();
        assert!(cp_unplanned_sessions(&c, None).unwrap().is_empty());
    }
}
