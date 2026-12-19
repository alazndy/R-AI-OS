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

/// The leaf tasks of one plan file, in file order.
pub fn show_plan(conn: &Connection, source_path: &str) -> Result<Vec<PlanItem>> {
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
        (c, d, p.to_string_lossy().into_owned())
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
