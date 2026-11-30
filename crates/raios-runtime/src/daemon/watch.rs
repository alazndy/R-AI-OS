//! File events from the workspace watcher and the workers that act on them.

use super::cortex::CortexRequest;
use super::state::DaemonState;
use crate::search::indexer::SKIP_DIRS;
use notify::{RecursiveMode, Watcher};
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, RwLock};
use tokio::time::sleep;

/// How long changes are collected before they are announced.
pub(super) const BATCH_WINDOW: Duration = Duration::from_secs(2);

/// True for a path with no hidden, build or dependency part below `root`.
fn is_reportable(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        relative.components().all(|part| {
            let name = part.as_os_str().to_string_lossy();
            !name.starts_with('.') && !SKIP_DIRS.contains(&name.as_ref())
        })
    })
}

/// `path` spelled below `root` when the system reports it below `resolved`.
fn as_configured(root: &Path, resolved: &Path, path: PathBuf) -> PathBuf {
    match path.strip_prefix(resolved) {
        Ok(below) => root.join(below),
        Err(_) => path,
    }
}

fn file_changed(path: &Path) -> String {
    serde_json::json!({ "event": "FileChanged", "path": path.display().to_string() }).to_string()
}

/// The next changed file, or `None` once the channel is closed. Missed events
/// are skipped: the next search or sentinel pass reads the files from disk.
pub(super) async fn next_change(rx: &mut broadcast::Receiver<String>) -> Option<PathBuf> {
    loop {
        match rx.recv().await {
            Ok(msg) => {
                let Ok(v) = serde_json::from_str::<serde_json::Value>(&msg) else {
                    continue;
                };
                if v["event"] == "FileChanged" {
                    if let Some(path) = v["path"].as_str() {
                        return Some(path.into());
                    }
                }
            }
            Err(RecvError::Lagged(_)) => {}
            Err(RecvError::Closed) => return None,
        }
    }
}

/// Announces each changed path once per window.
async fn announce(
    mut paths: mpsc::UnboundedReceiver<PathBuf>,
    tx: broadcast::Sender<String>,
    window: Duration,
) {
    while let Some(first) = paths.recv().await {
        sleep(window).await;
        let mut batch = BTreeSet::from([first]);
        while let Ok(path) = paths.try_recv() {
            batch.insert(path);
        }
        // macOS also reports the directories around a change.
        for path in batch.iter().filter(|path| !path.is_dir()) {
            let _ = tx.send(file_changed(path));
        }
    }
}

/// Watches `root` and starts the indexing and validation workers.
pub(super) fn start(
    root: &Path,
    state: Arc<RwLock<DaemonState>>,
    control_tx: broadcast::Sender<String>,
    telem_tx: broadcast::Sender<String>,
    cortex_tx: mpsc::Sender<CortexRequest>,
    window: Duration,
) -> Option<notify::RecommendedWatcher> {
    let mut cortex_rx = telem_tx.subscribe();
    let cortex_state = Arc::clone(&state);
    tokio::spawn(async move {
        while let Some(path) = next_change(&mut cortex_rx).await {
            // Like a full index run, only registered projects are indexed.
            let in_project = cortex_state
                .read()
                .await
                .projects
                .iter()
                .any(|project| path.starts_with(&project.local_path));
            if in_project && super::cortex::is_indexable(&path.to_string_lossy()) {
                let _ = cortex_tx.send(CortexRequest::IndexFile { path }).await;
            }
        }
    });

    let validation_rx = telem_tx.subscribe();
    tokio::spawn(async move {
        super::validation::start_validation_worker(state, validation_rx, control_tx).await;
    });

    let (paths_tx, paths_rx) = mpsc::unbounded_channel();
    tokio::spawn(announce(paths_rx, telem_tx, window));

    let watched = root.to_path_buf();
    // macOS reports resolved paths; projects are matched as they are configured.
    let resolved = root.canonicalize().unwrap_or_else(|_| watched.clone());
    let mut watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else {
            return;
        };
        // Opening or closing a file changes nothing, and our own reads would
        // otherwise count.
        if event.kind.is_access() {
            return;
        }
        for path in event.paths {
            let path = as_configured(&watched, &resolved, path);
            if is_reportable(&watched, &path) {
                let _ = paths_tx.send(path);
            }
        }
    })
    .inspect_err(|e| eprintln!("[Watcher] Not started: {e}"))
    .ok()?;
    // A failure on one directory leaves the earlier watches in place.
    if let Err(e) = watcher.watch(root, RecursiveMode::Recursive) {
        eprintln!("[Watcher] Some of {} is not watched: {e}", root.display());
    }
    Some(watcher)
}

#[cfg(test)]
mod tests {
    use super::*;
    use raios_core::entities::EntityProject;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(5);

    struct Running {
        root: tempfile::TempDir,
        _watcher: notify::RecommendedWatcher,
        control: broadcast::Receiver<String>,
        telemetry: broadcast::Receiver<String>,
        cortex: mpsc::Receiver<CortexRequest>,
    }

    /// A watched workspace that is itself the only registered project.
    fn running() -> Running {
        running_with_project("")
    }

    /// A watched workspace with one registered project at `project`.
    fn running_with_project(project: &str) -> Running {
        let root = tempfile::tempdir().unwrap();
        for dir in ["target", "node_modules", ".git"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        if !project.is_empty() {
            std::fs::create_dir(root.path().join(project)).unwrap();
        }
        let state = Arc::new(RwLock::new(DaemonState::default()));
        state.try_write().unwrap().projects = vec![EntityProject {
            name: "demo".into(),
            category: "test".into(),
            local_path: root.path().join(project),
            github: None,
            status: "active".into(),
            stars: None,
            last_commit: None,
            version: None,
            version_nickname: None,
        }];
        let (control_tx, control) = broadcast::channel(256);
        let (telem_tx, telemetry) = broadcast::channel(64);
        let (cortex_tx, cortex) = mpsc::channel(64);
        let watcher = start(
            root.path(),
            state,
            control_tx,
            telem_tx,
            cortex_tx,
            Duration::from_millis(300),
        )
        .expect("watcher");
        Running {
            root,
            _watcher: watcher,
            control,
            telemetry,
            cortex,
        }
    }

    /// Paths announced until nothing new arrives for a second.
    async fn announced(rx: &mut broadcast::Receiver<String>) -> Vec<PathBuf> {
        let mut paths = Vec::new();
        while let Ok(Ok(msg)) = timeout(Duration::from_secs(1), rx.recv()).await {
            let v: serde_json::Value = serde_json::from_str(&msg).expect("valid JSON");
            paths.push(PathBuf::from(v["path"].as_str().unwrap()));
        }
        paths
    }

    #[tokio::test]
    async fn a_file_change_reaches_validation_and_indexing() {
        let mut run = running();
        let file = run.root.path().join("notes.md");

        std::fs::write(&file, "hello").unwrap();

        let msg = timeout(WAIT, run.control.recv())
            .await
            .expect("no validation result")
            .unwrap();
        assert!(msg.contains("ValidationError"), "{msg}");
        let request = timeout(WAIT, run.cortex.recv()).await.expect("not indexed");
        assert!(matches!(request, Some(CortexRequest::IndexFile { path }) if path == file));
    }

    #[tokio::test]
    async fn build_and_hidden_files_are_ignored_and_a_burst_is_merged() {
        let mut run = running();
        let root = run.root.path().to_path_buf();
        for ignored in ["target/a.rs", "node_modules/b.js", ".git/index", ".env"] {
            std::fs::write(root.join(ignored), "x").unwrap();
        }
        // Windows does not allow quotes in file names.
        let file = root.join(if cfg!(windows) {
            "say hi.md"
        } else {
            "say \"hi\".md"
        });
        for text in ["one", "two", "three"] {
            std::fs::write(&file, text).unwrap();
        }

        assert_eq!(announced(&mut run.telemetry).await, [file]);
    }

    #[tokio::test]
    async fn a_file_outside_every_project_is_not_indexed() {
        let mut run = running_with_project("demo");
        let inside = run.root.path().join("demo/notes.md");

        std::fs::write(run.root.path().join("private.md"), "x").unwrap();
        announced(&mut run.telemetry).await;
        std::fs::write(&inside, "x").unwrap();

        let request = timeout(WAIT, run.cortex.recv()).await.expect("not indexed");
        assert!(matches!(request, Some(CortexRequest::IndexFile { path }) if path == inside));
    }

    #[test]
    fn a_resolved_event_path_is_spelled_like_the_configured_root() {
        let (root, resolved) = (Path::new("/var/work"), Path::new("/private/var/work"));
        let spelled = |path: &str| as_configured(root, resolved, PathBuf::from(path));

        assert_eq!(spelled("/private/var/work/a.md"), root.join("a.md"));
        assert_eq!(spelled("/var/work/a.md"), root.join("a.md"));
        assert_eq!(spelled("/elsewhere/a.md"), PathBuf::from("/elsewhere/a.md"));
    }

    #[tokio::test]
    async fn a_directory_is_not_announced_as_a_changed_file() {
        let mut run = running();

        std::fs::create_dir(run.root.path().join("src")).unwrap();

        assert!(announced(&mut run.telemetry).await.is_empty());
    }

    #[tokio::test]
    async fn reading_a_file_is_not_a_change() {
        let mut run = running();
        let file = run.root.path().join("notes.md");
        std::fs::write(&file, "hello").unwrap();
        announced(&mut run.telemetry).await;

        std::fs::read_to_string(&file).unwrap();

        assert!(announced(&mut run.telemetry).await.is_empty());
    }

    #[tokio::test]
    async fn a_worker_survives_missing_events() {
        let (tx, mut rx) = broadcast::channel(1);
        for path in ["/a", "/b"] {
            tx.send(file_changed(Path::new(path))).unwrap();
        }

        assert_eq!(next_change(&mut rx).await, Some(PathBuf::from("/b")));
        drop(tx);
        assert_eq!(next_change(&mut rx).await, None);
    }
}
