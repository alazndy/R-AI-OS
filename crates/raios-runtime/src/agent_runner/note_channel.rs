//! The `wrapper-note` channel between `raios run` and its agent child: files in a
//! private temp directory. A sandboxed child may write there without network
//! access. The child never opens workspace.db; the wrapper validates and
//! persists each note. The random run ID is the access-control boundary.

use std::fs::OpenOptions;
use std::io::{Read, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use std::thread;
use std::time::{Duration, Instant};

const POLL: Duration = Duration::from_millis(20);
const ANSWER_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_REQUEST_BYTES: u64 = 64 * 1024;

pub(super) struct WrapperNoteIpc {
    pub(super) dir: PathBuf,
    stop: Arc<AtomicBool>,
    worker: thread::JoinHandle<()>,
}

impl WrapperNoteIpc {
    /// Stops the worker and removes the directory.
    pub(super) fn close(self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = self.worker.join();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub(super) fn start_wrapper_note_ipc(
    run_id: String,
    project_path: String,
) -> std::io::Result<WrapperNoteIpc> {
    let dir = std::env::temp_dir().join(format!("raios-note-{}", uuid::Uuid::new_v4()));
    std::fs::DirBuilder::new().mode(0o700).create(&dir)?;
    let stop = Arc::new(AtomicBool::new(false));
    let (worker_stop, worker_dir) = (Arc::clone(&stop), dir.clone());
    let worker = thread::spawn(move || {
        while !worker_stop.load(Ordering::Relaxed) {
            serve_pending(&worker_dir, &run_id, &project_path);
            thread::sleep(POLL);
        }
    });
    Ok(WrapperNoteIpc { dir, stop, worker })
}

/// The child can write here, so nothing in the directory is trusted: links and
/// pipes are not read, and an answer never overwrites an existing file.
fn serve_pending(dir: &Path, run_id: &str, project_path: &str) {
    if !std::fs::symlink_metadata(dir).is_ok_and(|m| m.is_dir()) {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for path in entries.flatten().map(|e| e.path()) {
        if path.extension().is_none_or(|e| e != "request") {
            continue;
        }
        let payload = read_request(&path);
        let _ = std::fs::remove_file(&path);
        let Some(payload) = payload else {
            continue;
        };
        let reply = path.with_extension("reply");
        let created = OpenOptions::new().write(true).create_new(true).open(&reply);
        if let Ok(mut file) = created {
            let response = answer(&payload, run_id, project_path).to_string();
            if file.write_all(response.as_bytes()).is_ok() {
                let _ = std::fs::rename(&reply, path.with_extension("response"));
            }
        }
    }
}

fn read_request(path: &Path) -> Option<String> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut payload = String::new();
    file.take(MAX_REQUEST_BYTES)
        .read_to_string(&mut payload)
        .ok()?;
    Some(payload)
}

fn answer(payload: &str, run_id: &str, project_path: &str) -> serde_json::Value {
    let refused = |error: &str| serde_json::json!({"recorded": false, "error": error});
    let value = match serde_json::from_str::<serde_json::Value>(payload) {
        Ok(value) if value["run_id"].as_str() == Some(run_id) => value,
        _ => return refused("invalid wrapper note capability"),
    };
    let Some(note) = value["note"].as_str() else {
        return refused("missing note");
    };
    let recorded = raios_core::db::open_db().and_then(|conn| {
        raios_core::db::cp_record_wrapper_memory_note(&conn, run_id, project_path, note)
    });
    match recorded {
        Ok(event) => {
            crate::session_memory::sync_wrapper_session_note(
                &event.agent_name,
                project_path,
                run_id,
                note,
            );
            serde_json::json!({"recorded": true, "event_id": event.event_id})
        }
        Err(error) => refused(&error.to_string()),
    }
}

/// Child side: hands one note to the wrapper and returns its answer.
pub fn send_wrapper_note(
    dir: &Path,
    run_id: &str,
    note: &str,
) -> Result<serde_json::Value, String> {
    let base = dir.join(uuid::Uuid::new_v4().to_string());
    let partial = base.with_extension("partial");
    let request = base.with_extension("request");
    let response = base.with_extension("response");
    let payload = serde_json::json!({"run_id": run_id, "note": note}).to_string();
    // The rename makes the request appear complete or not at all.
    std::fs::write(&partial, payload)
        .and_then(|()| std::fs::rename(&partial, &request))
        .map_err(|e| format!("cannot send wrapper note: {e}"))?;

    let deadline = Instant::now() + ANSWER_TIMEOUT;
    while !response.exists() {
        if Instant::now() > deadline {
            let _ = std::fs::remove_file(&request);
            return Err("cannot reach wrapper note channel: no answer".into());
        }
        thread::sleep(POLL);
    }
    let answer = std::fs::read_to_string(&response)
        .map_err(|e| format!("cannot read wrapper note response: {e}"))?;
    let _ = std::fs::remove_file(&response);
    serde_json::from_str(&answer).map_err(|_| "invalid wrapper note response".to_string())
}
