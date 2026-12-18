//! File events from the workspace watcher and the workers that act on them.

use super::cortex::CortexRequest;
use super::state::DaemonState;
use crate::search::indexer::SKIP_DIRS;
use notify::event::{ModifyKind, RenameMode};
use notify::{EventKind, RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::{broadcast, mpsc, watch, RwLock};
use tokio::time::{interval, sleep};
use walkdir::WalkDir;

/// How long changes are collected before they are announced.
pub(super) const BATCH_WINDOW: Duration = Duration::from_secs(2);
/// How often the watched projects are compared with the registered ones.
pub(super) const PROJECT_CHECK: Duration = Duration::from_secs(60);

/// Hidden, build and dependency names are neither watched nor reported.
fn is_ignored(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    name.starts_with('.') || SKIP_DIRS.contains(&name.as_ref())
}

/// True for a path with no ignored part below `root`.
fn is_reportable(root: &Path, path: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        relative
            .components()
            .all(|part| !is_ignored(part.as_os_str()))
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

/// `top` and everything below it, without ignored entries.
fn walk(top: &Path) -> impl Iterator<Item = walkdir::DirEntry> {
    WalkDir::new(top)
        .into_iter()
        .filter_entry(|entry| entry.depth() == 0 || !is_ignored(entry.file_name()))
        .filter_map(Result::ok)
}

/// A changed path, and whether it was just created or moved there.
type Change = (PathBuf, bool);

fn new_watcher(
    root: &Path,
    changes: mpsc::UnboundedSender<Change>,
) -> notify::Result<notify::RecommendedWatcher> {
    let watched = root.to_path_buf();
    // macOS reports resolved paths; projects are matched as they are configured.
    let resolved = root.canonicalize().unwrap_or_else(|_| watched.clone());
    notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else {
            return;
        };
        // Opening or closing a file changes nothing, and our own reads would
        // otherwise count.
        if event.kind.is_access() {
            return;
        }
        let appeared = event.kind.is_create()
            || matches!(
                event.kind,
                EventKind::Modify(ModifyKind::Name(RenameMode::To | RenameMode::Both))
            );
        for path in event.paths {
            let path = as_configured(&watched, &resolved, path);
            if is_reportable(&watched, &path) {
                let _ = changes.send((path, appeared));
            }
        }
    })
}

/// inotify needs one watch for each directory, so Linux watches only the top
/// level of the workspace and the project directories. macOS and Windows watch
/// a whole tree with one handle.
const WATCH_EACH_DIRECTORY: bool = cfg!(target_os = "linux");

struct Watching {
    watcher: notify::RecommendedWatcher,
    projects: Vec<PathBuf>,
    directories: usize,
    failure: Option<notify::Error>,
}

impl Watching {
    fn new(
        root: &Path,
        projects: Vec<PathBuf>,
        changes: mpsc::UnboundedSender<Change>,
    ) -> notify::Result<Self> {
        let mut watching = Self {
            watcher: new_watcher(root, changes)?,
            projects,
            directories: 0,
            failure: None,
        };
        if WATCH_EACH_DIRECTORY {
            watching.add(root, RecursiveMode::NonRecursive);
            for project in watching.projects.clone() {
                for entry in walk(&project).filter(|entry| entry.file_type().is_dir()) {
                    watching.add(entry.path(), RecursiveMode::NonRecursive);
                }
            }
        } else {
            watching.add(root, RecursiveMode::Recursive);
        }
        Ok(watching)
    }

    /// A failure on one directory leaves the other watches in place.
    fn add(&mut self, directory: &Path, mode: RecursiveMode) {
        match self.watcher.watch(directory, mode) {
            Ok(()) => self.directories += 1,
            Err(e) => {
                self.failure.get_or_insert(e);
            }
        }
    }

    /// The files of one batch. Directories are not reported (macOS names those
    /// around a change). One that appeared inside a project is watched from now
    /// on, and the files it already holds count as changed.
    fn changed_files(&mut self, batch: BTreeMap<PathBuf, bool>) -> BTreeSet<PathBuf> {
        let mut files = BTreeSet::new();
        for (path, appeared) in batch {
            if !path.is_dir() {
                files.insert(path);
            } else if WATCH_EACH_DIRECTORY
                && appeared
                && self.projects.iter().any(|p| path.starts_with(p))
            {
                for entry in walk(&path) {
                    if entry.file_type().is_dir() {
                        self.add(entry.path(), RecursiveMode::NonRecursive);
                    } else {
                        files.insert(entry.into_path());
                    }
                }
            }
        }
        files
    }
}

/// Keeps the watches in step with the registered projects and announces each
/// changed file once per window.
async fn watch_files(
    root: PathBuf,
    state: Arc<RwLock<DaemonState>>,
    tx: broadcast::Sender<String>,
    window: Duration,
    project_check: Duration,
    ready: watch::Sender<usize>,
) {
    let (changes_tx, mut changes) = mpsc::unbounded_channel();
    let mut check = interval(project_check);
    let mut watching: Option<Watching> = None;
    loop {
        tokio::select! {
            _ = check.tick() => {
                let mut projects: Vec<PathBuf> = state
                    .read()
                    .await
                    .projects
                    .iter()
                    .map(|project| project.local_path.clone())
                    .collect();
                projects.sort();
                if watching.as_ref().is_some_and(|w| w.projects == projects) {
                    continue;
                }
                let (root, changes_tx) = (root.clone(), changes_tx.clone());
                // Walking the projects takes a while: keep it off the runtime.
                let built = tokio::task::spawn_blocking(move || {
                    Watching::new(&root, projects, changes_tx)
                })
                .await;
                match built {
                    Ok(Ok(new)) => {
                        println!("[Watcher] Watching {} directories.", new.directories);
                        if let Some(e) = &new.failure {
                            eprintln!("[Watcher] Some directories are not watched: {e}");
                        }
                        ready.send_replace(new.directories);
                        watching = Some(new);
                    }
                    Ok(Err(e)) => eprintln!("[Watcher] Not started: {e}"),
                    Err(e) => eprintln!("[Watcher] Setup task failed: {e}"),
                }
            }
            Some((path, appeared)) = changes.recv() => {
                sleep(window).await;
                let mut batch = BTreeMap::from([(path, appeared)]);
                while let Ok((path, appeared)) = changes.try_recv() {
                    *batch.entry(path).or_default() |= appeared;
                }
                let Some(mut current) = watching.take() else {
                    continue;
                };
                let handled = tokio::task::spawn_blocking(move || {
                    let files = current.changed_files(batch);
                    (current, files)
                })
                .await;
                if let Ok((current, files)) = handled {
                    watching = Some(current);
                    for path in files {
                        let _ = tx.send(file_changed(&path));
                    }
                }
            }
        }
    }
}

/// Starts the file watcher and the indexing and validation workers. The returned
/// value is the number of watched directories, updated when the watches change.
pub(super) fn start(
    root: &Path,
    state: Arc<RwLock<DaemonState>>,
    control_tx: broadcast::Sender<String>,
    telem_tx: broadcast::Sender<String>,
    cortex_tx: mpsc::Sender<CortexRequest>,
    window: Duration,
    project_check: Duration,
) -> watch::Receiver<usize> {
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
    let validation_state = Arc::clone(&state);
    tokio::spawn(async move {
        super::validation::start_validation_worker(validation_state, validation_rx, control_tx)
            .await;
    });

    let plan_rx = telem_tx.subscribe();
    let plan_state = Arc::clone(&state);
    tokio::spawn(super::plan_sync::start_plan_sync_worker(
        plan_state, plan_rx,
    ));

    let (ready_tx, ready_rx) = watch::channel(0);
    tokio::spawn(watch_files(
        root.to_path_buf(),
        state,
        telem_tx,
        window,
        project_check,
        ready_tx,
    ));
    ready_rx
}

#[cfg(test)]
mod tests {
    use super::*;
    use raios_core::entities::EntityProject;
    use tokio::time::timeout;

    const WAIT: Duration = Duration::from_secs(5);

    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    struct Running {
        root: tempfile::TempDir,
        watched: watch::Receiver<usize>,
        state: Arc<RwLock<DaemonState>>,
        control: broadcast::Receiver<String>,
        telemetry: broadcast::Receiver<String>,
        cortex: mpsc::Receiver<CortexRequest>,
    }

    /// A watched workspace that is itself the only registered project.
    async fn running() -> Running {
        running_with_project("").await
    }

    /// A watched workspace with one registered project at `project`.
    async fn running_with_project(project: &str) -> Running {
        let root = tempfile::tempdir().unwrap();
        for dir in ["target", "node_modules", ".git"] {
            std::fs::create_dir(root.path().join(dir)).unwrap();
        }
        running_in(root, project).await
    }

    async fn running_in(root: tempfile::TempDir, project: &str) -> Running {
        std::fs::create_dir_all(root.path().join(project)).unwrap();
        let state = Arc::new(RwLock::new(DaemonState::default()));
        state.try_write().unwrap().projects = vec![registered(root.path().join(project))];
        let (control_tx, control) = broadcast::channel(256);
        let (telem_tx, telemetry) = broadcast::channel(64);
        let (cortex_tx, cortex) = mpsc::channel(64);
        let mut watched = start(
            root.path(),
            state.clone(),
            control_tx,
            telem_tx,
            cortex_tx,
            Duration::from_millis(300),
            Duration::from_millis(200),
        );
        timeout(WAIT, watched.changed()).await.unwrap().unwrap();
        Running {
            root,
            watched,
            state,
            control,
            telemetry,
            cortex,
        }
    }

    fn registered(path: PathBuf) -> EntityProject {
        EntityProject {
            name: "demo".into(),
            category: "test".into(),
            local_path: path,
            github: None,
            status: "active".into(),
            stars: None,
            last_commit: None,
            version: None,
            version_nickname: None,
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
        let mut run = running().await;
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
        let mut run = running().await;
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
        let mut run = running_with_project("demo").await;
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

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn only_project_directories_and_the_top_level_are_watched() {
        let root = tempfile::tempdir().unwrap();
        for dir in ["demo/src", "demo/target/debug", "demo/.git", "other/deep"] {
            std::fs::create_dir_all(root.path().join(dir)).unwrap();
        }
        let mut run = running_in(root, "demo").await;
        let root = run.root.path().to_path_buf();
        // The top level, the project and its source directory.
        assert_eq!(*run.watched.borrow(), 3);

        for file in ["other/a.md", "other/deep/b.md", "demo/src/c.md", "notes.md"] {
            std::fs::write(root.join(file), "x").unwrap();
        }

        assert_eq!(
            announced(&mut run.telemetry).await,
            [root.join("demo/src/c.md"), root.join("notes.md")]
        );
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_new_directory_is_watched_with_what_it_already_holds() {
        let mut run = running_with_project("demo").await;
        let dir = run.root.path().join("demo/new/inner");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("early.md"), "x").unwrap();

        assert_eq!(announced(&mut run.telemetry).await, [dir.join("early.md")]);

        std::fs::write(dir.join("late.md"), "x").unwrap();
        assert_eq!(announced(&mut run.telemetry).await, [dir.join("late.md")]);
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_project_registered_later_is_watched() {
        let mut run = running_with_project("demo").await;
        let second = run.root.path().join("second");
        std::fs::create_dir(&second).unwrap();
        announced(&mut run.telemetry).await;

        run.state
            .write()
            .await
            .projects
            .push(registered(second.clone()));
        timeout(WAIT, run.watched.changed()).await.unwrap().unwrap();
        std::fs::write(second.join("a.md"), "x").unwrap();

        assert_eq!(announced(&mut run.telemetry).await, [second.join("a.md")]);
    }

    #[tokio::test]
    async fn a_directory_is_not_announced_as_a_changed_file() {
        let mut run = running().await;

        std::fs::create_dir(run.root.path().join("src")).unwrap();

        assert!(announced(&mut run.telemetry).await.is_empty());
    }

    #[tokio::test]
    async fn reading_a_file_is_not_a_change() {
        let mut run = running().await;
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
