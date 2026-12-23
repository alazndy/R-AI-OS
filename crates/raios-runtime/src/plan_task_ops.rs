//! Plan-task state changes shared by the CLI and the MCP server, so both do the same steps.

use anyhow::{bail, Result};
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

/// Complete a plan task. A `(verify: ...)` marker on its plan item runs first: when it fails, the
/// task is marked failed (with the output tail as its summary) and an error is returned. A
/// marker that cannot be run safely also returns an error and leaves the task as it was.
/// `skip_verify` completes anyway and logs that it did.
pub fn complete_plan_task(
    conn: &mut Connection,
    task_id: &str,
    summary: Option<&str>,
    skip_verify: bool,
) -> Result<StateOutcome> {
    complete_with(conn, task_id, summary, skip_verify, &|cwd, argv| {
        raios_core::plan_tasks::verify::run(cwd, argv, raios_core::plan_tasks::verify::TIMEOUT)
    })
}

type Runner<'a> =
    &'a dyn Fn(&std::path::Path, &[String]) -> Result<raios_core::plan_tasks::verify::VerifyRun>;

fn complete_with(
    conn: &mut Connection,
    task_id: &str,
    summary: Option<&str>,
    skip_verify: bool,
    runner: Runner<'_>,
) -> Result<StateOutcome> {
    use raios_core::plan_tasks::verify;
    if let Some((cmd, cwd)) = verify::resolve(conn, task_id)? {
        if skip_verify {
            let _ = raios_core::db::log_activity_event(
                conn,
                "verify_skipped",
                None,
                "routine",
                &format!("verify skipped for task {task_id}: {cmd}"),
                None,
            );
        } else {
            let argv = verify::parse_command(&cmd)?;
            eprintln!("verify: {cmd}  (in {})", cwd.display());
            let run = runner(&cwd, &argv)?;
            if !run.passed {
                let note = format!("verify failed: {cmd}\n{}", run.tail);
                set_plan_task_state(conn, task_id, TaskState::Failed, Some(&note))?;
                bail!("{note}");
            }
        }
    }
    set_plan_task_state(conn, task_id, TaskState::Completed, summary)
}

#[cfg(test)]
mod tests {
    use super::*;
    use raios_core::plan_tasks::verify::VerifyRun;
    use raios_core::test_support::IsolatedDb;
    use std::cell::Cell;

    /// An in-memory DB with one plan under a registered project; returns the leaf task id.
    fn setup(dir: &std::path::Path, line: &str) -> (Connection, String) {
        let mut c = Connection::open_in_memory().unwrap();
        raios_core::db::migrate_existing(&c).unwrap();
        c.execute(
            "INSERT INTO projects (name, path) VALUES ('proj', ?1)",
            [dir.to_string_lossy()],
        )
        .unwrap();
        let p = dir.join("docs/superpowers/plans/p.md");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("# P\n## A\n- [ ] {line}\n")).unwrap();
        raios_core::plan_tasks::sync::import_plan(&mut c, &p).unwrap();
        let id: String = c
            .query_row(
                "SELECT task_id FROM cp_task_list_items WHERE item_key <> '' ORDER BY display_order DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (c, id)
    }

    fn status(c: &Connection, id: &str) -> String {
        c.query_row("SELECT status FROM cp_tasks WHERE id = ?1", [id], |r| {
            r.get(0)
        })
        .unwrap()
    }

    fn pass(_: &std::path::Path, _: &[String]) -> Result<VerifyRun> {
        Ok(VerifyRun {
            passed: true,
            tail: String::new(),
        })
    }

    fn fail(_: &std::path::Path, _: &[String]) -> Result<VerifyRun> {
        Ok(VerifyRun {
            passed: false,
            tail: "2 tests failed".into(),
        })
    }

    #[test]
    fn passing_verify_completes_the_task() {
        let d = tempfile::tempdir().unwrap();
        // Completing a task also opens the default DB (SwarmStore).
        let _db = IsolatedDb::new();
        let (mut c, id) = setup(d.path(), "work (verify: cargo test)");
        complete_with(&mut c, &id, Some("ok"), false, &pass).unwrap();
        assert_eq!(status(&c, &id), "completed");
    }

    #[test]
    fn failing_verify_marks_the_task_failed_and_keeps_the_output() {
        let d = tempfile::tempdir().unwrap();
        let _db = IsolatedDb::new();
        let (mut c, id) = setup(d.path(), "work (verify: cargo test)");
        let err = complete_with(&mut c, &id, Some("ok"), false, &fail)
            .err()
            .unwrap()
            .to_string();
        assert!(
            err.contains("verify failed") && err.contains("2 tests failed"),
            "{err}"
        );
        assert_eq!(status(&c, &id), "failed");
    }

    #[test]
    fn a_command_off_the_allow_list_never_runs_and_leaves_the_task_alone() {
        let d = tempfile::tempdir().unwrap();
        let _db = IsolatedDb::new();
        let (mut c, id) = setup(d.path(), "work (verify: rm -rf x)");
        let called = Cell::new(false);
        let spy = |_: &std::path::Path, _: &[String]| {
            called.set(true);
            pass(std::path::Path::new("."), &[])
        };
        assert!(complete_with(&mut c, &id, None, false, &spy).is_err());
        assert!(!called.get());
        assert_ne!(status(&c, &id), "completed");
        assert_ne!(status(&c, &id), "failed");
    }

    #[test]
    fn skip_verify_completes_without_running_and_logs_it() {
        let d = tempfile::tempdir().unwrap();
        let _db = IsolatedDb::new();
        let (mut c, id) = setup(d.path(), "work (verify: cargo test)");
        let called = Cell::new(false);
        let spy = |_: &std::path::Path, _: &[String]| {
            called.set(true);
            fail(std::path::Path::new("."), &[])
        };
        complete_with(&mut c, &id, None, true, &spy).unwrap();
        assert!(!called.get());
        assert_eq!(status(&c, &id), "completed");
        let n: i64 = c
            .query_row(
                "SELECT COUNT(*) FROM activity_events WHERE source = 'verify_skipped'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_task_without_a_marker_completes_without_a_runner() {
        let d = tempfile::tempdir().unwrap();
        let _db = IsolatedDb::new();
        let (mut c, id) = setup(d.path(), "work");
        let boom = |_: &std::path::Path, _: &[String]| -> Result<VerifyRun> { panic!("ran") };
        complete_with(&mut c, &id, None, false, &boom).unwrap();
        assert_eq!(status(&c, &id), "completed");
    }
}
