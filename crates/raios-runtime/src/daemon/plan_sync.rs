//! Keeps plan files and tasks in step: imports a plan when its file changes, and once
//! for every registered project when the daemon starts.
//! See docs/superpowers/specs/2026-12-17-task-tracking-design.md.

use super::state::DaemonState;
use raios_core::plan_tasks::sync::{import_if_trackable, plan_age_days, PLAN_DIRS};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};

fn import_blocking(path: PathBuf) {
    let result = raios_core::db::open_db()
        .map_err(|e| e.to_string())
        .and_then(|mut conn| import_if_trackable(&mut conn, &path).map_err(|e| e.to_string()));
    match result {
        Ok(Some(r)) if r.created + r.updated + r.conflicts > 0 => println!(
            "[Plan Sync] {}: {} created, {} updated, {} conflicts",
            path.display(),
            r.created,
            r.updated,
            r.conflicts
        ),
        Ok(_) => {}
        Err(e) => eprintln!("[Plan Sync] {} failed: {e}", path.display()),
    }
}

/// At start only plans no older than this many days (the older of file date and the date in the name) are imported (`RAIOS_PLAN_IMPORT_DAYS`,
/// default 14). Older plans are history: their boxes were never ticked, so importing them
/// would offer finished work to agents. `raios plan import <file>` still takes any file.
fn recent_days() -> u64 {
    std::env::var("RAIOS_PLAN_IMPORT_DAYS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(14)
}

fn plan_files(project: &Path) -> Vec<PathBuf> {
    let days = recent_days();
    PLAN_DIRS
        .iter()
        .filter_map(|d| std::fs::read_dir(project.join(d)).ok())
        .flatten()
        .filter_map(Result::ok)
        .map(|e| e.path())
        .filter(|p| plan_age_days(p).is_some_and(|age| age < days))
        .collect()
}

/// The write-back of a marker changes the file again. Importing it is a no-op
/// (file and database agree), so no echo guard is needed.
pub async fn start_plan_sync_worker(
    state: Arc<RwLock<DaemonState>>,
    mut changes: broadcast::Receiver<String>,
) {
    let roots: Vec<PathBuf> = state
        .read()
        .await
        .projects
        .iter()
        .map(|p| PathBuf::from(&p.local_path))
        .collect();
    let startup = tokio::task::spawn_blocking(move || {
        let mut files: Vec<PathBuf> = roots.iter().flat_map(|r| plan_files(r)).collect();
        // The main checkout first, so a linked worktree's copy of the same plan is skipped.
        files.sort_by_key(|f| {
            !raios_core::plan_tasks::sync::repo_file(f).is_some_and(|r| r.is_main)
        });
        files.into_iter().for_each(import_blocking);
    });
    let _ = startup.await;

    while let Some(path) = super::watch::next_change(&mut changes).await {
        if !raios_core::plan_tasks::sync::is_plan_path(&path) {
            continue;
        }
        let in_project = state
            .read()
            .await
            .projects
            .iter()
            .any(|p| path.starts_with(&p.local_path));
        if in_project {
            let _ = tokio::task::spawn_blocking(move || import_blocking(path)).await;
        }
    }
}
