use crate::cortex::store::VectorResult;
use crate::cortex::Cortex;
use raios_core::config::Config;
use std::path::PathBuf;

pub enum CortexRequest {
    Search {
        query: String,
        top_k: usize,
        scope: Option<PathBuf>,
        reply: tokio::sync::oneshot::Sender<Vec<VectorResult>>,
    },
    IndexFile {
        path: PathBuf,
    },
    Reindex {
        scope: PathBuf,
        reply: tokio::sync::oneshot::Sender<usize>,
    },
}

struct CortexWorkerState {
    cortex: Cortex,
}

impl CortexWorkerState {
    fn index(&mut self, scope: Option<&std::path::Path>) {
        let indexed = match scope {
            Some(dir) => self.cortex.index_project(dir),
            None => self.cortex.index_workspace(&workspace_root()),
        };
        if let Err(e) = indexed {
            eprintln!("[Cortex Worker] On-demand indexing failed: {e:?}");
        }
    }

    fn handle(&mut self, req: CortexRequest) {
        match req {
            CortexRequest::Search {
                query,
                top_k,
                scope,
                reply,
            } => {
                // Scanning checks persisted mtimes; only changed files run inference.
                // Answer from what is stored, then catch up: indexing changed files
                // can take far longer than the client waits.
                // shortcut: one worker thread, so the next search still waits for
                // that catch-up; index on a second thread if this shows up.
                let known = self.cortex.has_indexed(scope.as_deref());
                if !known {
                    self.index(scope.as_deref());
                }
                let hits = match scope.as_deref() {
                    Some(dir) => self.cortex.search_scoped(&query, top_k, dir),
                    None => self.cortex.search(&query, top_k),
                };
                // Dropping `reply` tells the client there is no answer.
                match hits {
                    Ok(hits) => drop(reply.send(hits)),
                    Err(e) => eprintln!("[Cortex Worker] Search failed: {e:?}"),
                }
                if known {
                    self.index(scope.as_deref());
                }
            }
            CortexRequest::IndexFile { path } => {
                if let Err(e) = self.cortex.index_file(&path) {
                    eprintln!("[Cortex Worker] Failed to index {}: {e}", path.display());
                }
            }
            CortexRequest::Reindex { scope, reply } => {
                let n = self.cortex.index_project(&scope).unwrap_or(0);
                let _ = reply.send(n);
            }
        }
    }
}

fn workspace_root() -> PathBuf {
    Config::load()
        .unwrap_or_else(|| Config::from_detect_result(Config::auto_detect()))
        .dev_ops_path
}

fn run_cortex_worker(
    eager_indexing: bool,
    mut rx: tokio::sync::mpsc::Receiver<CortexRequest>,
    initialize: impl Fn() -> anyhow::Result<CortexWorkerState>,
) {
    let mut state = None;
    if eager_indexing {
        match initialize() {
            Ok(mut worker) => {
                println!("[Cortex Worker] Starting initial indexing...");
                match worker.cortex.index_workspace(&workspace_root()) {
                    Ok(n) => {
                        println!("[Cortex Worker] Initial indexing complete. {n} files indexed.")
                    }
                    Err(e) => eprintln!("[Cortex Worker] Initial indexing failed: {e:?}"),
                }
                state = Some(worker);
            }
            Err(e) => eprintln!("[Cortex Worker] Failed to initialize Cortex: {e:?}"),
        }
    } else {
        println!("[Cortex Worker] Ready (model and indexing deferred until first request).");
    }

    while let Some(req) = rx.blocking_recv() {
        // Before the first search/reindex, filesystem events must not load the
        // model. The first on-demand scan catches these changes from disk.
        if state.is_none() && matches!(req, CortexRequest::IndexFile { .. }) {
            continue;
        }
        if state.is_none() {
            match initialize() {
                Ok(worker) => state = Some(worker),
                Err(e) => {
                    eprintln!("[Cortex Worker] Failed to initialize Cortex: {e:?}");
                    continue;
                }
            }
        }
        if let Some(worker) = state.as_mut() {
            worker.handle(req);
        }
    }
}

pub fn spawn_cortex_worker(eager_indexing: bool) -> tokio::sync::mpsc::Sender<CortexRequest> {
    let (tx, rx) = tokio::sync::mpsc::channel::<CortexRequest>(64);
    std::thread::spawn(move || {
        // Bound Rayon work too (tokenization and HNSW graph construction).
        let pool = match rayon::ThreadPoolBuilder::new().num_threads(2).build() {
            Ok(pool) => pool,
            Err(e) => {
                eprintln!("[Cortex Worker] Failed to create bounded thread pool: {e}");
                return;
            }
        };
        pool.install(|| {
            run_cortex_worker(eager_indexing, rx, || {
                println!("[Cortex Worker] Loading model on demand...");
                Ok(CortexWorkerState {
                    cortex: Cortex::init()?,
                })
            });
        });
    });
    tx
}

pub fn is_indexable(path: &str) -> bool {
    let p = path.to_lowercase();
    p.ends_with(".rs")
        || p.ends_with(".ts")
        || p.ends_with(".js")
        || p.ends_with(".py")
        || p.ends_with(".md")
        || p.ends_with(".txt")
        || p.ends_with(".json")
        || p.ends_with(".toml")
}

#[cfg(test)]
mod tests {

    #[test]
    fn startup_and_file_events_do_not_load_model() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        tx.try_send(super::CortexRequest::IndexFile {
            path: "changed.rs".into(),
        })
        .unwrap();
        drop(tx);
        super::run_cortex_worker(false, rx, || panic!("idle worker loaded model"));
    }

    #[test]
    fn first_search_loads_model_and_init_failure_can_retry() {
        let (tx, rx) = tokio::sync::mpsc::channel(4);
        for _ in 0..2 {
            let (reply, _result) = tokio::sync::oneshot::channel();
            tx.try_send(super::CortexRequest::Search {
                query: "test".into(),
                top_k: 1,
                scope: None,
                reply,
            })
            .unwrap();
        }
        drop(tx);
        let attempts = std::cell::Cell::new(0);
        super::run_cortex_worker(false, rx, || {
            attempts.set(attempts.get() + 1);
            anyhow::bail!("simulated model unavailable")
        });
        assert_eq!(attempts.get(), 2);
    }
}
