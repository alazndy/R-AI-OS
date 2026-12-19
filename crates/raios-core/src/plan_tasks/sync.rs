//! Import of parsed plans into `cp_*` tables and ready-state computation.

use super::grammar::{parse_plan, PlanItem};
use crate::db::project_id_for_file_path;
use anyhow::{Context, Result};
use raios_contracts::{PlanImportReportDto, TaskState};
use rusqlite::{params, Connection, OptionalExtension, TransactionBehavior};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

fn now() -> String {
    chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string()
}

fn state_str(s: TaskState) -> &'static str {
    match s {
        TaskState::Queued => "queued",
        TaskState::Ready => "ready",
        TaskState::InProgress => "in_progress",
        TaskState::Completed => "completed",
        TaskState::Cancelled => "cancelled",
        TaskState::Failed => "failed",
    }
}

/// `queued`, `ready` and the legacy `pending` all mean "not started" for sync purposes.
fn norm(s: &str) -> &str {
    match s {
        "ready" | "pending" => "queued",
        other => other,
    }
}

/// Plan id of the tasks imported from one file. Never equals a task graph id.
pub fn plan_id_for(source_path: &str) -> String {
    format!("planfile:{source_path}")
}

/// Where plan files live, below a project root.
pub const PLAN_DIRS: [&str; 2] = ["docs/superpowers/plans", "docs/superpowers/specs"];

/// True for `<project>/docs/superpowers/{plans,specs}/*.md`.
pub fn is_plan_path(path: &Path) -> bool {
    let s = path.to_string_lossy().replace('\\', "/");
    path.extension().is_some_and(|e| e == "md")
        && PLAN_DIRS
            .iter()
            .any(|d| s.rsplit_once('/').is_some_and(|(dir, _)| dir.ends_with(d)))
}

/// Import a file the watcher saw. Plans (`plans/`) are always tasks; a design document
/// (`specs/`) only when it has checkboxes. `None` when the file was skipped.
pub fn import_if_trackable(
    conn: &mut Connection,
    path: &Path,
) -> Result<Option<PlanImportReportDto>> {
    if !is_plan_path(path) || !path.is_file() {
        return Ok(None);
    }
    // A symlink inside a plan directory can point anywhere. The file that is read, and that a
    // status is later written into, must itself be a plan file.
    if !path.canonicalize().is_ok_and(|c| is_plan_path(&c)) {
        return Ok(None);
    }
    if tracked_twin(conn, path).is_some() {
        return Ok(None);
    }
    let in_specs = path
        .to_string_lossy()
        .replace('\\', "/")
        .contains("/specs/");
    if in_specs && !parse_plan(&std::fs::read_to_string(path)?).has_checkboxes {
        return Ok(None);
    }
    import_plan(conn, path).map(Some)
}

/// A file inside a git repository: the git directory all its worktrees share, and its path
/// below the worktree root.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RepoFile {
    /// The shared `.git` directory.
    pub common_dir: PathBuf,
    /// Path of the file below the worktree root.
    pub relative: PathBuf,
    /// True in the main checkout, false in a linked worktree.
    pub is_main: bool,
}

/// Locate `path` in its repository by reading `.git` (no `git` process). A linked worktree has
/// a `.git` file `gitdir: <common>/worktrees/<name>`.
pub fn repo_file(path: &Path) -> Option<RepoFile> {
    let path = path.canonicalize().ok()?;
    for root in path.ancestors().skip(1) {
        let git = root.join(".git");
        let relative = path.strip_prefix(root).ok()?.to_path_buf();
        if git.is_dir() {
            return Some(RepoFile {
                common_dir: git.canonicalize().ok()?,
                relative,
                is_main: true,
            });
        }
        if git.is_file() {
            let text = std::fs::read_to_string(&git).ok()?;
            let gitdir = text.trim().strip_prefix("gitdir:")?.trim();
            let gitdir = if Path::new(gitdir).is_absolute() {
                PathBuf::from(gitdir)
            } else {
                root.join(gitdir)
            };
            let worktrees = gitdir.parent()?;
            // A submodule's gitdir is not below a `worktrees` directory: it is its own repository.
            let (common_dir, is_main) = if worktrees.file_name()? == "worktrees" {
                (worktrees.parent()?.canonicalize().ok()?, false)
            } else {
                (gitdir.canonicalize().ok()?, true)
            };
            return Some(RepoFile {
                common_dir,
                relative,
                is_main,
            });
        }
    }
    None
}

/// Whether anyone worked on the plan tracked under `source`.
/// `strict`: any task past `queued`/`ready` counts, including boxes ticked in the file.
/// Not strict: only agent work counts, a run or a task `in_progress`. Copies of one plan in
/// several worktrees carry the same ticked boxes, so those say nothing about which copy is used.
fn has_progress(conn: &Connection, source: &str, strict: bool) -> bool {
    let beyond_open = if strict {
        "t.status NOT IN ('queued','ready','pending')"
    } else {
        "t.status = 'in_progress'"
    };
    conn.query_row(
        &format!(
            "SELECT COUNT(*) FROM cp_task_list_items li JOIN cp_tasks t ON t.id = li.task_id
             WHERE li.source_path = ?1
               AND ({beyond_open} OR EXISTS (SELECT 1 FROM cp_agent_runs r WHERE r.task_id = t.id))"
        ),
        params![source],
        |r| r.get::<_, i64>(0),
    )
    .is_ok_and(|n| n > 0)
}

/// Another tracked copy of the same file (same repository, same path below the worktree root,
/// for example in a linked git worktree) that should be the one tracked instead of `path`.
/// The copy someone worked on wins, then the main checkout, then the smaller path.
pub fn tracked_twin(conn: &Connection, path: &Path) -> Option<String> {
    let me = repo_file(path)?;
    let mine = path.canonicalize().ok()?.to_string_lossy().into_owned();
    let rel = me.relative.to_string_lossy().into_owned();
    let mut st = conn
        .prepare(
            "SELECT DISTINCT source_path FROM cp_task_list_items
             WHERE source_kind = 'plan_file' AND substr(source_path, -length(?1)) = ?1",
        )
        .ok()?;
    let candidates: Vec<String> = st
        .query_map(params![rel], |r| r.get(0))
        .ok()?
        .filter_map(Result::ok)
        .collect();
    let rank = |p: &str, is_main: bool| {
        (
            has_progress(conn, p, false),
            is_main,
            std::cmp::Reverse(p.to_string()),
        )
    };
    let my_rank = rank(&mine, me.is_main);
    candidates
        .into_iter()
        .filter(|c| *c != mine)
        .filter_map(|c| {
            repo_file(Path::new(&c))
                .filter(|o| o.common_dir == me.common_dir && o.relative == me.relative)
                .map(|o| (rank(&c, o.is_main), c))
        })
        .filter(|(r, _)| *r > my_rank)
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, c)| c)
}

/// What `prune_stale` found or removed.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct PruneReport {
    /// Plan files that count as stale, or as a copy of a file tracked elsewhere.
    pub files: u32,
    /// Of those, copies of a file that is tracked in another git worktree.
    pub duplicates: u32,
    /// Tasks of those files that were never started.
    pub tasks: u32,
}

/// Age of a plan in days: the older of its file date and the date in its name
/// (`2026-08-17-foo.md`). The file date alone is not enough: a checkout or a new git
/// worktree makes every file look new.
pub fn plan_age_days(path: &Path) -> Option<u64> {
    let by_mtime = std::fs::metadata(path)
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.elapsed().ok())
        .map(|d| d.as_secs() / 86_400);
    let by_name = path
        .file_name()
        .and_then(|n| n.to_str())
        .and_then(|n| n.get(..10))
        .and_then(|d| chrono::NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
        .map(|d| (chrono::Local::now().date_naive() - d).num_days().max(0) as u64);
    match (by_mtime, by_name) {
        (Some(a), Some(b)) => Some(a.max(b)),
        (a, b) => a.or(b),
    }
}

/// Remove the tasks of plans that were never started and are old (or whose file is gone).
/// A plan with any task past `queued`/`ready`, or with any run, is left whole: someone
/// worked on it. The file stays; `raios plan import <file>` brings the tasks back.
/// With `apply` false nothing is deleted.
pub fn prune_stale(
    conn: &mut Connection,
    older_than_days: u64,
    apply: bool,
) -> Result<PruneReport> {
    let sources: Vec<String> = {
        let mut st = conn.prepare(
            "SELECT DISTINCT source_path FROM cp_task_list_items WHERE source_kind = 'plan_file'",
        )?;
        let v = st
            .query_map([], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        v
    };
    let mut report = PruneReport::default();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    for source in sources {
        let duplicate = tracked_twin(&tx, Path::new(&source)).is_some();
        if !duplicate && plan_age_days(Path::new(&source)).is_some_and(|age| age < older_than_days)
        {
            continue;
        }
        let worked_on = has_progress(&tx, &source, !duplicate);
        if worked_on {
            continue;
        }
        let ids: Vec<String> = {
            let mut st =
                tx.prepare("SELECT task_id FROM cp_task_list_items WHERE source_path = ?1")?;
            let v = st
                .query_map(params![source], |r| r.get(0))?
                .collect::<rusqlite::Result<_>>()?;
            v
        };
        report.files += 1;
        report.duplicates += u32::from(duplicate);
        report.tasks += ids.len() as u32;
        if apply {
            for id in &ids {
                tx.execute("DELETE FROM cp_tasks WHERE id = ?1", params![id])?;
            }
        }
    }
    tx.commit()?;
    Ok(report)
}

/// Import or refresh one plan file. Idempotent: the key is `(source_path, item_key)`.
///
/// File to database only. A task changed in the database stays as it is until its marker is
/// written back to the file; when both sides changed, the database wins and the task gets a note.
/// A plan file larger than this is refused: a plan is a short document, and parsing and
/// importing scale with its size.
pub const MAX_PLAN_BYTES: u64 = 1 << 20;
/// More items than this in one file is refused for the same reason.
pub const MAX_PLAN_ITEMS: usize = 5_000;

pub fn import_plan(conn: &mut Connection, path: &Path) -> Result<PlanImportReportDto> {
    let size = std::fs::metadata(path)
        .with_context(|| format!("read {}", path.display()))?
        .len();
    anyhow::ensure!(
        size <= MAX_PLAN_BYTES,
        "plan file too large ({size} bytes, limit {MAX_PLAN_BYTES})"
    );
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let source = path.canonicalize()?.to_string_lossy().into_owned();
    let parsed = parse_plan(&text);
    anyhow::ensure!(
        parsed.items.len() <= MAX_PLAN_ITEMS,
        "plan file has too many items ({}, limit {MAX_PLAN_ITEMS})",
        parsed.items.len()
    );
    let project_id = project_id_for_file_path(conn, &source);
    let plan_id = plan_id_for(&source);
    let mut report = PlanImportReportDto {
        warnings: parsed.warnings.clone(),
        ..Default::default()
    };

    let parents: HashSet<&str> = parsed
        .items
        .iter()
        .filter_map(|i| i.parent_key.as_deref())
        .collect();
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut ids: HashMap<&str, String> = HashMap::new();

    for (order, item) in parsed.items.iter().enumerate() {
        let leaf = !parents.contains(item.item_key.as_str());
        let parent_id = item.parent_key.as_deref().and_then(|k| ids.get(k)).cloned();
        let existing: Option<(String, String, Option<String>)> = tx
            .query_row(
                "SELECT t.id, t.status, li.synced_state
                 FROM cp_task_list_items li JOIN cp_tasks t ON t.id = li.task_id
                 WHERE li.source_path = ?1 AND li.item_key = ?2",
                params![source, item.item_key],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let task_id = match existing {
            None => {
                let id = uuid::Uuid::new_v4().to_string();
                let status = if leaf {
                    state_str(item.marker)
                } else {
                    "queued"
                };
                let ts = now();
                tx.execute(
                    "INSERT INTO cp_tasks (id, project_id, plan_id, parent_task_id, title, description,
                         priority, status, kind, created_at, updated_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, '', 50, ?6, 'plan', ?7, ?7)",
                    params![id, project_id, plan_id, parent_id, item.title, status, ts],
                )?;
                tx.execute(
                    "INSERT INTO cp_task_list_items
                         (task_id, source_kind, source_path, display_order, item_key, synced_state)
                     VALUES (?1, 'plan_file', ?2, ?3, ?4, ?5)",
                    params![id, source, order as i64, item.item_key, norm(status)],
                )?;
                report.created += 1;
                id
            }
            Some((id, status, synced)) => {
                let changed = tx.execute(
                    "UPDATE cp_tasks SET title = ?2, parent_task_id = ?3, updated_at = ?4
                     WHERE id = ?1 AND (title <> ?2 OR parent_task_id IS NOT ?3)",
                    params![id, item.title, parent_id, now()],
                )?;
                report.updated += changed as u32;
                tx.execute(
                    "UPDATE cp_task_list_items SET display_order = ?2 WHERE task_id = ?1",
                    params![id, order as i64],
                )?;
                if leaf {
                    sync_state(&tx, &id, &status, synced.as_deref(), item, &mut report)?;
                }
                id
            }
        };
        ids.insert(item.item_key.as_str(), task_id);
    }

    // Dependencies are rebuilt from the file every time.
    tx.execute(
        "DELETE FROM cp_task_deps WHERE task_id IN
             (SELECT task_id FROM cp_task_list_items WHERE source_path = ?1)",
        params![source],
    )?;
    for item in &parsed.items {
        for dep in &item.after {
            if let (Some(t), Some(d)) = (ids.get(item.item_key.as_str()), ids.get(dep.as_str())) {
                tx.execute(
                    "INSERT OR IGNORE INTO cp_task_deps (task_id, depends_on_task_id) VALUES (?1, ?2)",
                    params![t, d],
                )?;
            }
        }
    }

    // Items deleted from the file: an unstarted task is cancelled. Started or finished work stays.
    let keys: HashSet<&str> = parsed.items.iter().map(|i| i.item_key.as_str()).collect();
    let rows: Vec<(String, String)> = {
        let mut st = tx.prepare(
            "SELECT li.task_id, li.item_key FROM cp_task_list_items li
             JOIN cp_tasks t ON t.id = li.task_id
             WHERE li.source_path = ?1 AND li.item_key <> '' AND t.status IN ('queued','ready','pending')",
        )?;
        let v = st
            .query_map(params![source], |r| Ok((r.get(0)?, r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        v
    };
    for (id, key) in rows {
        if !keys.contains(key.as_str()) {
            tx.execute(
                "UPDATE cp_tasks SET status = 'cancelled', updated_at = ?2 WHERE id = ?1",
                params![id, now()],
            )?;
            report.updated += 1;
        }
    }
    tx.commit()?;

    recompute_ready(conn, &source)?;
    Ok(report)
}

/// Write the database state of a plan task back to its marker in the plan file.
/// Returns false when the task has no marker (a heading, or an unplanned task).
pub fn write_back(conn: &Connection, task_id: &str) -> Result<bool> {
    let row: Option<(String, String, String)> = conn
        .query_row(
            "SELECT li.source_path, li.item_key, t.status FROM cp_task_list_items li
             JOIN cp_tasks t ON t.id = li.task_id WHERE li.task_id = ?1 AND li.item_key <> ''",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((source, key, status)) = row else {
        return Ok(false);
    };
    if !is_plan_path(Path::new(&source)) {
        return Ok(false);
    }
    let text = std::fs::read_to_string(&source).with_context(|| format!("read {source}"))?;
    let Some(item) = parse_plan(&text)
        .items
        .into_iter()
        .find(|i| i.item_key == key)
    else {
        return Ok(false);
    };
    let state = match status.as_str() {
        "in_progress" => TaskState::InProgress,
        "completed" => TaskState::Completed,
        "cancelled" => TaskState::Cancelled,
        _ => TaskState::Queued,
    };
    let Some(new_text) = super::grammar::write_marker(&text, item.line, state) else {
        return Ok(false);
    };
    if new_text != text {
        std::fs::write(&source, new_text).with_context(|| format!("write {source}"))?;
    }
    conn.execute(
        "UPDATE cp_task_list_items SET synced_state = ?2 WHERE task_id = ?1",
        params![task_id, norm(&status)],
    )?;
    Ok(true)
}

/// Two-sided state sync for one leaf task. See "Capture" in the design spec.
fn sync_state(
    tx: &rusqlite::Transaction,
    id: &str,
    db_status: &str,
    synced: Option<&str>,
    item: &PlanItem,
    report: &mut PlanImportReportDto,
) -> Result<()> {
    let file = norm(state_str(item.marker));
    let db = norm(db_status);
    let synced = synced.unwrap_or(db);
    if file == db {
        tx.execute(
            "UPDATE cp_task_list_items SET synced_state = ?2 WHERE task_id = ?1",
            params![id, db],
        )?;
        return Ok(());
    }
    let (file_changed, db_changed) = (file != synced, db != synced);
    if file_changed && !db_changed {
        tx.execute(
            "UPDATE cp_tasks SET status = ?2, updated_at = ?3 WHERE id = ?1",
            params![id, file, now()],
        )?;
        tx.execute(
            "UPDATE cp_task_list_items SET synced_state = ?2 WHERE task_id = ?1",
            params![id, file],
        )?;
    } else if file_changed && db_changed {
        tx.execute(
            "UPDATE cp_task_list_items SET note = ?2 WHERE task_id = ?1",
            params![
                id,
                format!("sync conflict: file said {file}, database said {db}; database kept")
            ],
        )?;
        report.conflicts += 1;
    }
    Ok(())
}

/// Move `queued` tasks whose dependencies are all done to `ready`, and the reverse.
/// Parent tasks take their state from their children. Returns the number of tasks changed.
///
/// A task also waits for everything its ancestors wait for: the first sub-task of a task
/// that is still blocked is not ready either.
pub fn recompute_ready(conn: &mut Connection, source_path: &str) -> Result<u32> {
    struct Node {
        id: String,
        status: String,
        parent: Option<usize>,
        kids: Vec<usize>,
        deps: Vec<usize>,
    }
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let mut nodes: Vec<Node> = Vec::new();
    let mut index: HashMap<String, usize> = HashMap::new();
    let mut parent_ids: Vec<Option<String>> = Vec::new();
    {
        let mut st = tx.prepare(
            "SELECT t.id, t.status, t.parent_task_id FROM cp_task_list_items li
             JOIN cp_tasks t ON t.id = li.task_id
             WHERE li.source_path = ?1 ORDER BY li.display_order",
        )?;
        let rows = st.query_map(params![source_path], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        for row in rows {
            let (id, status, parent) = row?;
            index.insert(id.clone(), nodes.len());
            nodes.push(Node {
                id,
                status,
                parent: None,
                kids: vec![],
                deps: vec![],
            });
            parent_ids.push(parent);
        }
    }
    for (i, p) in parent_ids.iter().enumerate() {
        if let Some(pi) = p.as_ref().and_then(|p| index.get(p)).copied() {
            nodes[i].parent = Some(pi);
            nodes[pi].kids.push(i);
        }
    }
    {
        let mut st = tx.prepare(
            "SELECT d.task_id, d.depends_on_task_id FROM cp_task_deps d
             JOIN cp_task_list_items li ON li.task_id = d.task_id WHERE li.source_path = ?1",
        )?;
        let rows = st.query_map(params![source_path], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })?;
        for row in rows {
            let (t, d) = row?;
            if let (Some(&ti), Some(&di)) = (index.get(&t), index.get(&d)) {
                nodes[ti].deps.push(di);
            }
        }
    }

    // Phase 1: parent state from children, children before parents (file order puts parents first).
    let mut eff: Vec<String> = nodes.iter().map(|n| norm(&n.status).to_string()).collect();
    for i in (0..nodes.len()).rev() {
        if nodes[i].kids.is_empty() {
            continue;
        }
        let k: Vec<&str> = nodes[i].kids.iter().map(|&c| eff[c].as_str()).collect();
        eff[i] = if k.iter().all(|s| *s == "completed" || *s == "cancelled") {
            if k.contains(&"completed") {
                "completed"
            } else {
                "cancelled"
            }
        } else if k.iter().any(|s| *s == "in_progress" || *s == "completed") {
            "in_progress"
        } else {
            "queued"
        }
        .to_string();
    }
    // Phase 2: an unstarted task is ready when it and its ancestors wait for nothing open.
    let done = |s: &str| s == "completed" || s == "cancelled";
    let mut changed = 0u32;
    for i in 0..nodes.len() {
        let target = if eff[i] == "queued" {
            let mut blocked = false;
            let mut at = Some(i);
            while let Some(n) = at {
                if nodes[n].deps.iter().any(|&d| !done(&eff[d])) {
                    blocked = true;
                    break;
                }
                at = nodes[n].parent;
            }
            if blocked {
                "queued"
            } else {
                "ready"
            }
        } else {
            eff[i].as_str()
        };
        if nodes[i].status == target {
            continue;
        }
        // Leaves that are started, failed or finished keep their own state.
        if nodes[i].kids.is_empty()
            && !matches!(nodes[i].status.as_str(), "queued" | "ready" | "pending")
        {
            continue;
        }
        changed += tx.execute(
            "UPDATE cp_tasks SET status = ?2, updated_at = ?3 WHERE id = ?1 AND status <> ?2",
            params![nodes[i].id, target, now()],
        )? as u32;
    }
    tx.commit()?;
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn db() -> Connection {
        let c = Connection::open_in_memory().unwrap();
        c.execute_batch("PRAGMA foreign_keys = ON").unwrap();
        crate::db::migrate_existing(&c).unwrap();
        c
    }

    fn plan(dir: &tempfile::TempDir, body: &str) -> std::path::PathBuf {
        let p = dir.path().join("plan.md");
        std::fs::write(&p, body).unwrap();
        p
    }

    fn status(c: &Connection, title: &str) -> String {
        c.query_row(
            "SELECT status FROM cp_tasks WHERE title = ?1",
            [title],
            |r| r.get(0),
        )
        .unwrap()
    }

    const P: &str = "# P\n## A\n- [ ] a1\n- [ ] a2\n## B\n- [ ] b1\n## C (parallel)\n- [ ] c1\n";

    #[test]
    fn import_creates_tree_and_ready_states() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        let r = import_plan(&mut c, &plan(&d, P)).unwrap();
        assert_eq!(r.created, 7);
        assert_eq!(status(&c, "a1"), "ready");
        assert_eq!(status(&c, "a2"), "queued"); // after a1
        assert_eq!(status(&c, "b1"), "queued"); // B waits for A, so its first child waits too
        assert_eq!(status(&c, "c1"), "ready"); // C is parallel
        assert_eq!(status(&c, "A"), "ready");
    }

    #[test]
    fn import_is_idempotent_and_title_edit_keeps_the_task() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        import_plan(&mut c, &plan(&d, P)).unwrap();
        let r = import_plan(&mut c, &plan(&d, P)).unwrap();
        assert_eq!((r.created, r.updated), (0, 0));
        let r = import_plan(&mut c, &plan(&d, &P.replace("a1", "a1 renamed"))).unwrap();
        assert_eq!((r.created, r.updated), (0, 1));
        let n: i64 = c
            .query_row("SELECT count(*) FROM cp_tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 7);
    }

    #[test]
    fn file_marker_completes_task_and_unblocks_the_next() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        import_plan(&mut c, &plan(&d, P)).unwrap();
        import_plan(&mut c, &plan(&d, &P.replace("- [ ] a1", "- [x] a1"))).unwrap();
        assert_eq!(status(&c, "a1"), "completed");
        assert_eq!(status(&c, "a2"), "ready");
        import_plan(
            &mut c,
            &plan(
                &d,
                &P.replace("- [ ] a1", "- [x] a1")
                    .replace("- [ ] a2", "- [x] a2"),
            ),
        )
        .unwrap();
        assert_eq!(status(&c, "A"), "completed");
        assert_eq!(status(&c, "b1"), "ready");
    }

    #[test]
    fn database_change_survives_import_and_both_changed_is_a_conflict() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        import_plan(&mut c, &plan(&d, P)).unwrap();
        c.execute(
            "UPDATE cp_tasks SET status='in_progress' WHERE title='a1'",
            [],
        )
        .unwrap();
        let r = import_plan(&mut c, &plan(&d, P)).unwrap(); // file unchanged
        assert_eq!((status(&c, "a1").as_str(), r.conflicts), ("in_progress", 0));
        let r = import_plan(&mut c, &plan(&d, &P.replace("- [ ] a1", "- [x] a1"))).unwrap();
        assert_eq!((status(&c, "a1").as_str(), r.conflicts), ("in_progress", 1));
    }

    #[test]
    fn removed_unstarted_item_is_cancelled_started_one_is_kept() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        import_plan(&mut c, &plan(&d, P)).unwrap();
        c.execute(
            "UPDATE cp_tasks SET status='in_progress' WHERE title='a1'",
            [],
        )
        .unwrap();
        import_plan(&mut c, &plan(&d, "# P\n## A\n- [ ] a1\n")).unwrap();
        assert_eq!(status(&c, "a1"), "in_progress");
        assert_eq!(status(&c, "a2"), "cancelled");
    }

    #[test]
    fn watcher_imports_plans_and_only_checkbox_specs() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        let plans = d.path().join("docs/superpowers/plans");
        let specs = d.path().join("docs/superpowers/specs");
        std::fs::create_dir_all(&plans).unwrap();
        std::fs::create_dir_all(&specs).unwrap();
        std::fs::write(plans.join("p.md"), "# P\n## One\ntext\n").unwrap();
        std::fs::write(specs.join("design.md"), "# D\n## Problem\ntext\n").unwrap();
        std::fs::write(specs.join("todo.md"), "# T\n## Work\n- [ ] x\n").unwrap();
        std::fs::write(d.path().join("README.md"), "- [ ] no\n").unwrap();
        assert!(import_if_trackable(&mut c, &plans.join("p.md"))
            .unwrap()
            .is_some());
        assert!(import_if_trackable(&mut c, &specs.join("design.md"))
            .unwrap()
            .is_none());
        assert!(import_if_trackable(&mut c, &specs.join("todo.md"))
            .unwrap()
            .is_some());
        assert!(import_if_trackable(&mut c, &d.path().join("README.md"))
            .unwrap()
            .is_none());
        let n: i64 = c
            .query_row("SELECT count(*) FROM cp_tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 3); // One, Work, x
    }

    #[test]
    fn prune_removes_only_old_plans_nobody_worked_on() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        let started = d.path().join("started.md");
        let idle = d.path().join("idle.md");
        let named = d.path().join("2020-01-02-old-name.md");
        std::fs::write(&started, P).unwrap();
        std::fs::write(&idle, "# I\n## X\n- [ ] x1\n").unwrap();
        std::fs::write(&named, "# N\n## Y\n- [ ] y1\n").unwrap();
        for f in [&started, &idle, &named] {
            import_plan(&mut c, f).unwrap();
        }
        c.execute(
            "UPDATE cp_tasks SET status='in_progress' WHERE title='a1'",
            [],
        )
        .unwrap();
        // everything is new by file date: only the plan with an old date in its name is stale
        assert_eq!(
            prune_stale(&mut c, 14, false).unwrap(),
            PruneReport {
                files: 1,
                duplicates: 0,
                tasks: 2
            }
        );
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(40 * 86_400);
        for f in [&started, &idle] {
            std::fs::File::options()
                .write(true)
                .open(f)
                .unwrap()
                .set_modified(old)
                .unwrap();
        }
        // started.md has a task in progress: kept whole. idle.md and the dated one go.
        let dry = prune_stale(&mut c, 14, false).unwrap();
        assert_eq!((dry.files, dry.tasks), (2, 4));
        let n: i64 = c
            .query_row("SELECT count(*) FROM cp_tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 7 + 2 + 2); // a dry run deletes nothing
        prune_stale(&mut c, 14, true).unwrap();
        let left: i64 = c
            .query_row("SELECT count(*) FROM cp_tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 7);
        assert_eq!(status(&c, "a1"), "in_progress");
        assert!(plan_age_days(&named).is_some_and(|a| a > 1000));
    }

    fn git(dir: &Path, args: &[&str]) {
        let ok = std::process::Command::new("git")
            .args(["-c", "user.name=t", "-c", "user.email=t@t"])
            .args(args)
            .current_dir(dir)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?}");
    }

    /// A repository with one plan and a linked worktree that carries the same plan.
    fn repo_with_worktree() -> (tempfile::TempDir, std::path::PathBuf, std::path::PathBuf) {
        let d = tempfile::tempdir().unwrap();
        let main = d.path().join("main");
        std::fs::create_dir_all(main.join("docs/superpowers/plans")).unwrap();
        git(&main, &["init", "-q"]);
        std::fs::write(main.join("docs/superpowers/plans/p.md"), P).unwrap();
        git(&main, &["add", "."]);
        git(&main, &["commit", "-q", "-m", "i"]);
        let wt = d.path().join("wt");
        git(
            &main,
            &["worktree", "add", "-q", "-b", "b", wt.to_str().unwrap()],
        );
        (
            d,
            main.join("docs/superpowers/plans/p.md"),
            wt.join("docs/superpowers/plans/p.md"),
        )
    }

    #[test]
    fn repo_file_tells_main_checkout_and_linked_worktree_apart() {
        let (_d, main, wt) = repo_with_worktree();
        let (m, w) = (repo_file(&main).unwrap(), repo_file(&wt).unwrap());
        assert!(m.is_main && !w.is_main);
        assert_eq!(
            (m.common_dir, m.relative.clone()),
            (w.common_dir, w.relative)
        );
    }

    #[test]
    fn a_plan_in_a_linked_worktree_is_not_imported_twice() {
        let (_d, main, wt) = repo_with_worktree();
        let mut c = db();
        assert!(import_if_trackable(&mut c, &wt).unwrap().is_some()); // first come
        assert!(import_if_trackable(&mut c, &main).unwrap().is_some()); // the main checkout outranks it
        assert!(import_if_trackable(&mut c, &wt).unwrap().is_none()); // now the copy is skipped
        let sources: i64 = c
            .query_row(
                "SELECT count(DISTINCT source_path) FROM cp_task_list_items",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sources, 2); // the early copy is still there until prune
        let r = prune_stale(&mut c, 14, true).unwrap();
        assert_eq!((r.files, r.duplicates), (1, 1));
        let left: String = c
            .query_row(
                "SELECT DISTINCT source_path FROM cp_task_list_items",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, main.canonicalize().unwrap().to_string_lossy());
    }

    #[test]
    fn the_copy_someone_worked_on_wins_over_the_main_checkout() {
        let (_d, main, wt) = repo_with_worktree();
        let mut c = db();
        import_plan(&mut c, &main).unwrap();
        import_plan(&mut c, &wt).unwrap();
        let wt_src = wt.canonicalize().unwrap().to_string_lossy().into_owned();
        c.execute(
            "UPDATE cp_tasks SET status='in_progress' WHERE id IN
                 (SELECT task_id FROM cp_task_list_items WHERE source_path = ?1 AND item_key = '1.1')",
            [&wt_src],
        )
        .unwrap();
        let r = prune_stale(&mut c, 14, true).unwrap();
        assert_eq!((r.files, r.duplicates), (1, 1));
        let left: String = c
            .query_row(
                "SELECT DISTINCT source_path FROM cp_task_list_items",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(left, wt_src);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_plan_pointing_outside_a_plan_directory_is_never_imported_or_rewritten() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        let plans = d.path().join("docs/superpowers/plans");
        std::fs::create_dir_all(&plans).unwrap();
        let outside = d.path().join("notes.md");
        std::fs::write(&outside, "# N\n## Secret\n- [ ] private item\n").unwrap();
        let link = plans.join("link.md");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        // the daemon path: the link looks like a plan, its target is not one
        assert!(import_if_trackable(&mut c, &link).unwrap().is_none());
        let n: i64 = c
            .query_row("SELECT count(*) FROM cp_tasks", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 0);
        // even when someone imported the target by hand, a status is not written back into it
        import_plan(&mut c, &outside).unwrap();
        c.execute(
            "UPDATE cp_tasks SET status='completed' WHERE title='private item'",
            [],
        )
        .unwrap();
        let id: String = c
            .query_row(
                "SELECT id FROM cp_tasks WHERE title='private item'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert!(!write_back(&c, &id).unwrap());
        assert!(std::fs::read_to_string(&outside)
            .unwrap()
            .contains("- [ ] private item"));
    }

    #[test]
    fn an_oversized_plan_file_is_refused() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        let p = d.path().join("big.md");
        std::fs::write(&p, "- [ ] x\n".repeat(400_000)).unwrap(); // about 3 MB
        assert!(import_plan(&mut c, &p)
            .unwrap_err()
            .to_string()
            .contains("too large"));
    }

    #[test]
    fn plan_tasks_are_not_in_any_task_graph() {
        let (mut c, d) = (db(), tempfile::tempdir().unwrap());
        import_plan(&mut c, &plan(&d, P)).unwrap();
        let graphs: i64 = c
            .query_row("SELECT count(*) FROM task_graphs", [], |r| r.get(0))
            .unwrap();
        let nodes: i64 = c
            .query_row("SELECT count(*) FROM cp_task_graph_nodes", [], |r| r.get(0))
            .unwrap();
        assert_eq!((graphs, nodes), (0, 0));
    }
}
