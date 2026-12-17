//! `raios tasks ...`, `raios plan ...` and the plan-task side of `raios task-update`.
//! See docs/superpowers/specs/2026-12-17-task-tracking-design.md.

use super::{PlanCmd, TasksCmd};
use anyhow::{bail, Context, Result};
use raios_contracts::{TaskBriefDto, TaskNodeDto, TaskState};
use rusqlite::{params, Connection, OptionalExtension};

fn project_id(conn: &Connection, name_or_path: &str) -> Result<i64> {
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

fn root_run() -> Result<String> {
    std::env::var("RAIOS_WRAPPER_RUN_ID").context(
        "not inside a raios session (RAIOS_WRAPPER_RUN_ID is not set); start the agent with `raios run`",
    )
}

fn glyph(s: TaskState) -> &'static str {
    match s {
        TaskState::Queued => "[ ]",
        TaskState::Ready => "[ ]",
        TaskState::InProgress => "[~]",
        TaskState::Completed => "[x]",
        TaskState::Cancelled => "[-]",
        TaskState::Failed => "[!]",
    }
}

fn print_brief(b: &TaskBriefDto) {
    println!("Task {}: {}", b.task_id, b.title);
    if let Some(r) = &b.plan_ref {
        println!("Plan: {r}");
    }
    if !b.description.is_empty() {
        println!("\n{}", b.description);
    }
    if !b.files.is_empty() {
        println!("Files: {}", b.files.join(", "));
    }
    for d in &b.dependency_summaries {
        let text = if d.summary.is_empty() {
            "(no summary)"
        } else {
            &d.summary
        };
        println!("\nDone before you: {}\n{text}", d.title);
    }
    println!(
        "\nWhen finished: raios task-update {} --status completed --summary \"<what you did>\"",
        b.task_id
    );
}

fn print_tree(nodes: &[TaskNodeDto]) {
    let depth = |n: &TaskNodeDto| {
        let (mut d, mut at) = (0, n.parent_id.as_ref());
        while let Some(p) = at {
            d += 1;
            at = nodes
                .iter()
                .find(|x| &x.id == p)
                .and_then(|x| x.parent_id.as_ref());
        }
        d
    };
    let mut last: Option<&Option<String>> = Some(&None);
    for n in nodes {
        if n.parent_id.is_none() && last != Some(&n.source_path) {
            match &n.source_path {
                Some(p) => println!("\n{p}"),
                None => println!("\n(unplanned work)"),
            }
            last = Some(&n.source_path);
        }
        let progress = if n.total > 1 {
            format!("  {}/{}", n.done, n.total)
        } else {
            String::new()
        };
        let ready = if n.state == TaskState::Ready {
            "  ready"
        } else {
            ""
        };
        println!(
            "{}{} {}{progress}{ready}  {}",
            "  ".repeat(depth(n) + 1),
            glyph(n.state),
            n.title,
            n.id
        );
    }
}

pub(super) fn cmd_plan(command: PlanCmd, json: bool) -> Result<()> {
    let mut conn = raios_core::db::open_db()?;
    match command {
        PlanCmd::Import { file } => {
            let r =
                raios_core::plan_tasks::sync::import_plan(&mut conn, std::path::Path::new(&file))?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else {
                println!(
                    "{} created, {} updated, {} conflicts",
                    r.created, r.updated, r.conflicts
                );
                for w in &r.warnings {
                    eprintln!("warning: {w}");
                }
            }
        }
    }
    Ok(())
}

pub(super) fn cmd_tasks(command: TasksCmd, json: bool) -> Result<()> {
    let mut conn = raios_core::db::open_db()?;
    match command {
        TasksCmd::Next { project } => {
            let pid = project
                .as_deref()
                .map(|p| project_id(&conn, p))
                .transpose()?;
            let nodes = raios_core::db::cp_task_tree(&conn, pid, false)?;
            let has_kid: std::collections::HashSet<_> =
                nodes.iter().filter_map(|n| n.parent_id.clone()).collect();
            let ready: Vec<_> = nodes
                .into_iter()
                .filter(|n| n.state == TaskState::Ready && !has_kid.contains(&n.id))
                .collect();
            if json {
                println!("{}", serde_json::to_string_pretty(&ready)?);
            } else if ready.is_empty() {
                println!("No ready task.");
            } else {
                for n in &ready {
                    println!("{}  {}", n.id, n.title);
                }
            }
        }
        TasksCmd::Claim { id, subagent } => {
            let root = root_run()?;
            let r = raios_core::db::cp_task_claim(&mut conn, &root, id.as_deref(), subagent)?;
            if json {
                println!("{}", serde_json::to_string_pretty(&r)?);
            } else if let Some(b) = &r.brief {
                print_brief(b);
            } else {
                println!("No ready task.");
            }
        }
        TasksCmd::Add { title, attach } => {
            let root = root_run()?;
            let id = raios_core::db::cp_task_add_unplanned(&mut conn, &root, &title, attach)?;
            println!("{id}");
        }
        TasksCmd::List { project, all } => {
            let pid = project
                .as_deref()
                .map(|p| project_id(&conn, p))
                .transpose()?;
            let nodes = raios_core::db::cp_task_tree(&conn, pid, all)?;
            let idle = raios_core::db::cp_unplanned_sessions(&conn, pid)?;
            if json {
                println!(
                    "{}",
                    serde_json::json!({ "tasks": nodes, "sessions_without_task": idle })
                );
                return Ok(());
            }
            if nodes.is_empty() {
                println!("No open tasks.");
            } else {
                print_tree(&nodes);
            }
            if !idle.is_empty() {
                println!("\nSessions with no claimed task (unplanned work):");
                for s in &idle {
                    println!(
                        "  {}  {}  {}  since {}",
                        &s.run_id[..s.run_id.len().min(8)],
                        s.agent,
                        s.project.as_deref().unwrap_or("-"),
                        s.started_at.as_deref().unwrap_or("?")
                    );
                }
            }
        }
        TasksCmd::Release { id } => {
            raios_core::db::cp_task_release(&mut conn, &id, None)?;
            raios_core::plan_tasks::sync::write_back(&conn, &id)?;
            println!("Task {id} released");
        }
        TasksCmd::Dispatch { .. } => bail!("`raios tasks dispatch` is not implemented yet"),
    }
    Ok(())
}

/// Handle `raios task-update` for plan tasks. Returns false for any other task,
/// which keeps the old behaviour.
pub(super) fn try_plan_update(id: &str, status: &str, summary: Option<&str>, json: bool) -> bool {
    let Ok(mut conn) = raios_core::db::open_db() else {
        return false;
    };
    let kind: Option<String> = conn
        .query_row("SELECT kind FROM cp_tasks WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .optional()
        .ok()
        .flatten()
        .flatten();
    if kind.as_deref() != Some("plan") {
        return false;
    }
    let state = match status {
        "pending" | "queued" => TaskState::Queued,
        "ready" => TaskState::Ready,
        "in_progress" => TaskState::InProgress,
        "completed" => TaskState::Completed,
        "cancelled" => TaskState::Cancelled,
        "failed" => TaskState::Failed,
        other => {
            eprintln!("Invalid status '{other}'. Valid: pending, ready, in_progress, completed, cancelled, failed");
            std::process::exit(1);
        }
    };
    let result = raios_core::db::cp_task_set_state(&mut conn, id, state, summary)
        .and_then(|w| raios_core::plan_tasks::sync::write_back(&conn, id).map(|_| w));
    match result {
        Ok(warnings) => {
            for w in warnings {
                eprintln!("warning: {w}");
            }
            if json {
                println!("{{\"status\":\"ok\",\"id\":\"{id}\",\"new_status\":\"{status}\"}}");
            } else {
                println!("Task {id} → {status}");
            }
        }
        Err(e) => {
            if json {
                eprintln!(
                    "{{\"status\":\"error\",\"message\":{}}}",
                    serde_json::json!(e.to_string())
                );
            } else {
                eprintln!("{e}");
            }
            std::process::exit(1);
        }
    }
    true
}
