use crate::daemon::state::DaemonState;
use raios_core::entities::EntityProject;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Command;
use std::sync::Arc;
use tokio::sync::{broadcast, RwLock};
use tokio::time::{sleep, Duration};

/// What one scan learned about a repository.
#[derive(Clone, Default)]
struct RepoScan {
    /// Branch, plus ` (dirty)` when the tree has changes.
    git_state: String,
    /// Stars and last update time reported by GitHub.
    github: Option<(Option<u32>, String)>,
}

type Scanner = Arc<dyn Fn(&EntityProject) -> Option<RepoScan> + Send + Sync>;

/// Background worker that periodically updates Git status for all projects.
pub async fn start_git_worker(
    state: Arc<RwLock<DaemonState>>,
    tx: broadcast::Sender<String>,
    interval: Duration,
) {
    println!("[Daemon] Git Worker started.");

    // Stagger startup to avoid CPU spike with health worker
    sleep(Duration::from_secs(60)).await;

    let scanner: Scanner = Arc::new(scan_repo);
    // The state seen last time, so only real changes are logged.
    let mut seen = HashMap::new();

    loop {
        if state.read().await.projects.is_empty() {
            sleep(Duration::from_secs(5)).await;
            continue;
        }

        let mut conn = raios_core::db::open_db().ok();
        run_git_pass(&state, &tx, conn.as_mut(), &mut seen, &scanner).await;

        // Wait before next scan (e.g., 2 minutes)
        sleep(interval).await;
    }
}

/// One scan of every project. `status` is the lifecycle value and is never
/// touched here.
async fn run_git_pass(
    state: &RwLock<DaemonState>,
    tx: &broadcast::Sender<String>,
    conn: Option<&mut rusqlite::Connection>,
    seen: &mut HashMap<PathBuf, String>,
    scanner: &Scanner,
) {
    let projects = state.read().await.projects.clone();
    println!(
        "[Daemon] Scanning Git status for {} projects...",
        projects.len()
    );
    // `git` and `gh` block for a long time: no state lock, no runtime thread.
    let scanner = Arc::clone(scanner);
    let scans = tokio::task::spawn_blocking(move || {
        projects
            .into_iter()
            .filter_map(|proj| scanner(&proj).map(|scan| (proj, scan)))
            .collect::<Vec<_>>()
    })
    .await
    .unwrap_or_default();

    for (proj, scan) in &scans {
        let previous = seen.insert(proj.local_path.clone(), scan.git_state.clone());
        if let (Some(previous), Some(conn)) = (previous, conn.as_deref()) {
            if previous != scan.git_state {
                log_status_change_as_activity(conn, &proj.name, &previous, &scan.git_state);
            }
        }
    }

    // Other workers may have replaced the list meanwhile, so match by path.
    let mut s = state.write().await;
    let mut updated = false;
    for (proj, scan) in scans {
        let Some((stars, last)) = scan.github else {
            continue;
        };
        let live = s
            .projects
            .iter_mut()
            .find(|live| live.local_path == proj.local_path);
        if let Some(live) = live {
            if live.stars != stars || live.last_commit.as_ref() != Some(&last) {
                live.stars = stars;
                live.last_commit = Some(last);
                updated = true;
            }
        }
    }

    if updated {
        println!("[Daemon] Git data updated. Broadcasting StateSync.");
        let msg = s.sync_payload();
        let _ = tx.send(msg.to_string());
    }
}

/// Reads one repository with `git`, and GitHub through `gh` when it has a URL.
fn scan_repo(proj: &EntityProject) -> Option<RepoScan> {
    if !proj.local_path.join(".git").exists() {
        return None;
    }
    let git = |args: &[&str]| {
        Command::new("git")
            .current_dir(&proj.local_path)
            .args(args)
            .output()
            .ok()
    };
    let branch = git(&["rev-parse", "--abbrev-ref", "HEAD"])
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".to_string());
    let dirty = git(&["status", "--porcelain"]).is_some_and(|o| !o.stdout.is_empty());
    let git_state = if dirty {
        format!("{} (dirty)", branch)
    } else {
        branch
    };

    Some(RepoScan {
        git_state,
        github: proj.github.as_deref().and_then(github_stats),
    })
}

fn github_stats(url: &str) -> Option<(Option<u32>, String)> {
    if !url.contains("github.com") {
        return None;
    }
    let repo = url
        .trim_end_matches(".git")
        .split("github.com/")
        .last()
        .filter(|repo| !repo.is_empty())?;
    let output = Command::new("gh")
        .args([
            "api",
            &format!("repos/{}", repo),
            "--template",
            "{{.stargazers_count}}|{{.updated_at}}",
        ])
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let (stars, last) = text.trim().split_once('|')?;
    Some((stars.parse().ok(), last.to_string()))
}

/// Log a routine `activity_events` row for a project's git status change.
/// Best-effort: a failed write is logged to stderr but never propagated —
/// this must never break the git-status update itself.
fn log_status_change_as_activity(
    conn: &rusqlite::Connection,
    project_name: &str,
    old_status: &str,
    new_status: &str,
) {
    let summary = format!("{project_name}: {old_status} → {new_status}");
    if let Err(e) = raios_core::db::log_activity_event(
        conn,
        "git",
        Some(project_name),
        "routine",
        &summary,
        None,
    ) {
        eprintln!("[Daemon] Failed to log git activity event for {project_name}: {e}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn log_status_change_as_activity_writes_routine_row_with_old_and_new_status() {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        raios_core::db::migrate_existing(&conn).unwrap(); // see Task 5 note on locating the real helper name

        log_status_change_as_activity(&conn, "demo-project", "active", "beklemede");

        let (tier, summary): (String, String) = conn
            .query_row(
                "SELECT tier, summary FROM activity_events WHERE source = 'git'",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(tier, "routine");
        // Exact-structure assertion: "active" and "beklemede" share no substring
        // relationship, so this can only pass if the *distinct* old and new
        // status values both landed in their correct position around the
        // arrow — it cannot pass under a log-after-mutate bug where both
        // arguments accidentally carry the new status.
        assert_eq!(summary, "demo-project: active → beklemede");
    }

    fn state_with_one_project(status: &str) -> Arc<RwLock<DaemonState>> {
        let state = DaemonState::default();
        let state = Arc::new(RwLock::new(state));
        state.try_write().unwrap().projects = vec![EntityProject {
            name: "demo".into(),
            category: "test".into(),
            local_path: PathBuf::from("/srv/demo"),
            github: None,
            status: status.into(),
            stars: None,
            last_commit: None,
            version: None,
            version_nickname: None,
        }];
        state
    }

    fn reports(git_state: &'static str) -> Scanner {
        Arc::new(move |_| {
            Some(RepoScan {
                git_state: git_state.into(),
                github: Some((Some(7), "2026-01-01T00:00:00Z".into())),
            })
        })
    }

    fn git_summaries(conn: &rusqlite::Connection) -> Vec<String> {
        conn.prepare("SELECT summary FROM activity_events WHERE source = 'git' ORDER BY id")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap()
    }

    #[tokio::test]
    async fn a_scan_keeps_the_lifecycle_status_and_stores_github_data() {
        let state = state_with_one_project("production");
        let (tx, mut rx) = broadcast::channel(4);

        run_git_pass(
            &state,
            &tx,
            None,
            &mut HashMap::new(),
            &reports("main (dirty)"),
        )
        .await;

        let s = state.read().await;
        assert_eq!(s.projects[0].status, "production");
        assert_eq!(s.projects[0].stars, Some(7));
        assert!(rx.try_recv().is_ok(), "clients are told about the new data");
    }

    #[tokio::test]
    async fn only_a_change_between_two_scans_is_logged() {
        let state = state_with_one_project("active");
        let (tx, _rx) = broadcast::channel(4);
        let mut conn = rusqlite::Connection::open_in_memory().unwrap();
        raios_core::db::migrate_existing(&conn).unwrap();
        let mut seen = HashMap::new();

        for git_state in ["main", "main", "main (dirty)"] {
            let scanner = reports(git_state);
            run_git_pass(&state, &tx, Some(&mut conn), &mut seen, &scanner).await;
        }

        assert_eq!(git_summaries(&conn), ["demo: main → main (dirty)"]);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn state_stays_readable_while_a_scan_is_running() {
        let state = state_with_one_project("active");
        let (tx, _rx) = broadcast::channel(4);
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let scanner: Scanner = Arc::new(move |_| {
            started_tx.send(()).unwrap();
            // A slow scan; the timeout keeps a failing run from hanging.
            let _ = release_rx
                .lock()
                .unwrap()
                .recv_timeout(std::time::Duration::from_secs(3));
            None
        });
        let pass_state = Arc::clone(&state);
        let pass = tokio::spawn(async move {
            run_git_pass(&pass_state, &tx, None, &mut HashMap::new(), &scanner).await;
        });
        tokio::task::spawn_blocking(move || started_rx.recv().unwrap())
            .await
            .unwrap();

        let read = tokio::time::timeout(Duration::from_secs(1), state.read()).await;

        let readable = read.is_ok();
        drop(read);
        release_tx.send(()).unwrap();
        pass.await.unwrap();
        assert!(readable, "the scan must not hold the state lock");
    }
}
