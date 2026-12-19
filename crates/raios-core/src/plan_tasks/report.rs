//! Read and close tracked plans: `raios plan list|show|close`.

use anyhow::{bail, Result};
use rusqlite::{params, Connection};

use crate::db::cp_task_set_state;
use raios_contracts::TaskState;

/// Leaf tasks of one plan file, counted by state.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct PlanSummary {
    pub source_path: String,
    pub file_exists: bool,
    pub total: u32,
    pub completed: u32,
    pub cancelled: u32,
    pub in_progress: u32,
    /// Queued or ready: nobody has started them.
    pub open: u32,
}

/// One leaf task of a plan file.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct PlanItem {
    pub id: String,
    pub title: String,
    pub status: String,
}

/// What `close_plan` did or would do.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct CloseReport {
    /// Tasks marked (or that would be marked).
    pub closed: u32,
    /// Tasks left alone because a session is working on them.
    pub skipped_in_progress: u32,
}

/// An old plan file nobody tracks, with boxes still open.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct StalePlan {
    pub path: String,
    pub age_days: u64,
    pub open_boxes: u32,
    pub total_boxes: u32,
}

/// Plan files under `roots` that are at least `older_than_days` old, are not tracked, and still
/// have open boxes. Nothing is imported: the user decides which of them still matter, then runs
/// `raios plan import <file>` or ticks the boxes. Oldest first.
pub fn scan_stale(
    conn: &Connection,
    roots: &[std::path::PathBuf],
    older_than_days: u64,
) -> Result<Vec<StalePlan>> {
    use super::grammar::parse_plan;
    use super::sync::{plan_age_days, PLAN_DIRS};
    let tracked: std::collections::HashSet<String> = conn
        .prepare("SELECT DISTINCT source_path FROM cp_task_list_items")?
        .query_map([], |r| r.get(0))?
        .collect::<rusqlite::Result<_>>()?;
    let mut out = Vec::new();
    for path in roots
        .iter()
        .flat_map(|r| PLAN_DIRS.iter().map(move |d| r.join(d)))
        .filter_map(|d| std::fs::read_dir(d).ok())
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|e| e == "md"))
    {
        let Some(age_days) = plan_age_days(&path).filter(|a| *a >= older_than_days) else {
            continue;
        };
        let name = path.to_string_lossy().into_owned();
        // A plan file is small by contract; a huge one is not a plan and is not read.
        let small = std::fs::metadata(&path).is_ok_and(|m| m.len() <= super::sync::MAX_PLAN_BYTES);
        if tracked.contains(&name) || !small {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        let items = parse_plan(&text).items;
        let parents: std::collections::HashSet<&str> = items
            .iter()
            .filter_map(|i| i.parent_key.as_deref())
            .collect();
        let marked: Vec<_> = items
            .iter()
            .filter(|i| !parents.contains(i.item_key.as_str()))
            .collect();
        let open = marked
            .iter()
            .filter(|i| !matches!(i.marker, TaskState::Completed | TaskState::Cancelled))
            .count() as u32;
        if open > 0 {
            out.push(StalePlan {
                path: name,
                age_days,
                open_boxes: open,
                total_boxes: marked.len() as u32,
            });
        }
    }
    out.sort_by(|a, b| {
        b.age_days
            .cmp(&a.age_days)
            .then_with(|| a.path.cmp(&b.path))
    });
    Ok(out)
}

const LEAF_ITEMS: &str = "FROM cp_task_list_items li JOIN cp_tasks t ON t.id = li.task_id
     WHERE li.source_kind = 'plan_file' AND li.item_key <> ''
       AND NOT EXISTS (SELECT 1 FROM cp_tasks k WHERE k.parent_task_id = t.id)";

/// Every tracked plan file with its counts, most open work first.
pub fn list_plans(conn: &Connection) -> Result<Vec<PlanSummary>> {
    let mut st = conn.prepare(&format!(
        "SELECT li.source_path,
                COUNT(*),
                SUM(t.status = 'completed'),
                SUM(t.status = 'cancelled'),
                SUM(t.status = 'in_progress'),
                SUM(t.status IN ('queued','ready'))
         {LEAF_ITEMS} GROUP BY li.source_path"
    ))?;
    let mut plans = st
        .query_map([], |r| {
            let source_path: String = r.get(0)?;
            Ok(PlanSummary {
                file_exists: std::path::Path::new(&source_path).exists(),
                source_path,
                total: r.get(1)?,
                completed: r.get(2)?,
                cancelled: r.get(3)?,
                in_progress: r.get(4)?,
                open: r.get(5)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    plans.sort_by(|a, b| {
        b.open
            .cmp(&a.open)
            .then_with(|| a.source_path.cmp(&b.source_path))
    });
    Ok(plans)
}

/// Plans are stored under their canonical path (`import_plan`), so a path typed by the user
/// (relative, with `..`, or through a symlink such as macOS `/var`) must be canonicalized too.
fn stored_path(source_path: &str) -> String {
    std::fs::canonicalize(source_path)
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|_| source_path.to_string())
}

/// The leaf tasks of one plan file, in file order.
pub fn show_plan(conn: &Connection, source_path: &str) -> Result<Vec<PlanItem>> {
    let source_path = stored_path(source_path);
    let source_path = source_path.as_str();
    let mut st = conn.prepare(&format!(
        "SELECT t.id, t.title, t.status {LEAF_ITEMS} AND li.source_path = ?1
         ORDER BY li.display_order"
    ))?;
    let items = st
        .query_map(params![source_path], |r| {
            Ok(PlanItem {
                id: r.get(0)?,
                title: r.get(1)?,
                status: r.get(2)?,
            })
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    if items.is_empty() {
        bail!("no tracked plan {source_path}; see `raios plan list`");
    }
    Ok(items)
}

/// Mark every not-yet-started task of a plan as `state` (`Completed` or `Cancelled`) and write
/// the boxes back to the file. A task a session is working on is left alone. Without `apply`
/// nothing changes.
pub fn close_plan(
    conn: &mut Connection,
    source_path: &str,
    state: TaskState,
    summary: Option<&str>,
    apply: bool,
) -> Result<CloseReport> {
    if !matches!(state, TaskState::Completed | TaskState::Cancelled) {
        bail!("a plan can only be closed as completed or cancelled");
    }
    let items = show_plan(conn, source_path)?;
    let mut report = CloseReport::default();
    for item in items {
        match item.status.as_str() {
            "in_progress" => report.skipped_in_progress += 1,
            "queued" | "ready" => {
                report.closed += 1;
                if apply {
                    cp_task_set_state(conn, &item.id, state, summary)?;
                    super::sync::write_back(conn, &item.id)?;
                }
            }
            _ => {}
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plan_tasks::sync::import_plan;

    const P: &str = "# P\n## A\n- [ ] one\n- [x] two\n- [ ] three\n";

    fn setup() -> (Connection, tempfile::TempDir, String) {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate_existing(&c).unwrap();
        let d = tempfile::tempdir().unwrap();
        let p = d.path().join("docs/superpowers/plans/p.md");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, P).unwrap();
        import_plan(&mut c, &p).unwrap();
        // A path that is not canonical: the commands must still find the plan.
        let typed = d.path().join("docs/../docs/superpowers/plans/p.md");
        (c, d, typed.to_string_lossy().into_owned())
    }

    #[test]
    fn list_counts_leaf_tasks_and_show_names_them() {
        let (c, _d, path) = setup();
        let plans = list_plans(&c).unwrap();
        assert_eq!(plans.len(), 1);
        assert_eq!(
            (plans[0].total, plans[0].completed, plans[0].open),
            (3, 1, 2)
        );
        assert!(plans[0].file_exists);
        assert_eq!(show_plan(&c, &path).unwrap().len(), 3);
        assert!(show_plan(&c, "/nope.md").is_err());
    }

    #[test]
    fn scan_lists_old_untracked_plans_with_open_boxes_only() {
        let (c, d, _tracked) = setup();
        let plans = d.path().join("docs/superpowers/plans");
        std::fs::write(plans.join("2020-01-01-old.md"), "# O\n- [ ] a\n- [x] b\n").unwrap();
        std::fs::write(plans.join("2020-01-02-done.md"), "# D\n- [x] a\n").unwrap();
        let found = scan_stale(&c, &[d.path().to_path_buf()], 14).unwrap();
        // p.md is tracked (and new); the done plan has no open box.
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!((found[0].open_boxes, found[0].total_boxes), (1, 2));
    }

    #[test]
    fn close_previews_then_marks_tasks_and_boxes() {
        let (mut c, _d, path) = setup();
        let r = close_plan(&mut c, &path, TaskState::Completed, Some("done"), false).unwrap();
        assert_eq!(r.closed, 2);
        assert_eq!(
            list_plans(&c).unwrap()[0].open,
            2,
            "preview changes nothing"
        );
        close_plan(&mut c, &path, TaskState::Completed, Some("done"), true).unwrap();
        assert_eq!(list_plans(&c).unwrap()[0].completed, 3);
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(!text.contains("[ ]"), "{text}");
        assert!(close_plan(&mut c, &path, TaskState::Failed, None, true).is_err());
    }
}
