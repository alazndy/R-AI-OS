//! Cortex — Semantic Memory Engine for R-AI-OS
//!
//! Provides local, privacy-preserving vector search over the entire Dev Ops
//! workspace. All inference runs on-device via fastembed (ONNX Runtime).
//!
//! # Quick-start
//! ```ignore
//! use r_ai_os::cortex::Cortex;
//! use std::path::Path;
//!
//! let mut cortex = Cortex::init().unwrap();
//! cortex.index_workspace(Path::new("/path/to/your/workspace")).unwrap();
//! let hits = cortex.search("security vulnerability", 10).unwrap();
//! ```

pub mod chunker;
pub mod embedder;
pub mod store;

use anyhow::Result;
use std::path::{Path, PathBuf};
use std::time::SystemTime;
use walkdir::WalkDir;

use chunker::chunk_file;
use embedder::Embedder;
use store::{ChunkMeta, VectorEngine, VectorResult};

// Single source of truth lives in search::indexer — see those constants' doc
// comments for why. Re-exported here so this module's existing `INDEXED_EXTS`/
// `SKIP_DIRS` call sites don't need touching.
use crate::search::indexer::{INDEXED_EXTS, SKIP_DIRS};

/// File name patterns used for memory-targeted indexing and search.
/// Exact filename match (case-sensitive). Used by `index_memory_files` and `search_with_filter`.
pub const MEMORY_PATTERNS: &[&str] = &["memory.md", "AGENTS.md", "MASTER.md", "CLAUDE.md"];

/// Hard cap: never index more than this many files in one call.
/// Prevents runaway indexing on giant workspaces.
const MAX_FILES_PER_INDEX: usize = 5_000;

// ─── Public Cortex struct ─────────────────────────────────────────────────────

/// The semantic memory engine. Wraps the embedder and vector store.
pub struct Cortex {
    embedder: Embedder,
    engine: VectorEngine,
}

impl Cortex {
    /// Initialise the Cortex. Downloads the embedding model on first run.
    pub fn init() -> Result<Self> {
        let embedder = Embedder::init()?;
        let engine = VectorEngine::load();
        Ok(Self { embedder, engine })
    }

    /// Index (or re-index changed files in) a workspace directory.
    /// Skips files that haven't changed since last indexing.
    /// Hard-capped at MAX_FILES_PER_INDEX to avoid runaway indexing.
    pub fn index_workspace(&mut self, root: &Path) -> Result<usize> {
        // Memory files first, outside the cap: otherwise large projects use up
        // the cap before any memory.md is reached.
        let mut indexed = self.index_memory_files(root)?;
        let mut seen = 0usize;

        // Fetch registered projects to avoid blindly scanning the giant root directory
        let projects = raios_core::entities::load_entities(root);

        for proj in projects {
            if !proj.local_path.exists() {
                continue;
            }

            let walker = WalkDir::new(&proj.local_path)
                .max_depth(12) // Android/Java-style package trees (com/lcars/launcher/...) need real depth
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    let n = e.file_name().to_string_lossy();
                    !SKIP_DIRS.contains(&n.as_ref())
                        && !e.path().components().any(|c| c.as_os_str() == ".pnpm")
                })
                .filter_map(|e| e.ok())
                .filter(|e| e.file_type().is_file());

            for entry in walker {
                if seen >= MAX_FILES_PER_INDEX {
                    break; // safety cap hit across all projects
                }
                seen += 1;
                match self.index_file(entry.path()) {
                    Ok(true) => indexed += 1,
                    Ok(false) => {}
                    Err(e) => eprintln!("[cortex] failed to index {}: {e}", entry.path().display()),
                }
            }

            if seen >= MAX_FILES_PER_INDEX {
                break;
            }
        }

        if indexed > 0 {
            self.engine.rebuild_hnsw();
            self.engine.save();
        }
        Ok(indexed)
    }

    /// Index a single project directory with deeper depth (max 12).
    /// Use this when the user has selected a specific project in the TUI.
    pub fn index_project(&mut self, project_path: &Path) -> Result<usize> {
        let mut indexed = 0usize;

        let walker = WalkDir::new(project_path)
            .max_depth(12) // Android/Java-style package trees (com/lcars/launcher/...) need real depth
            .follow_links(false)
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !SKIP_DIRS.contains(&n.as_ref())
                    && !e.path().components().any(|c| c.as_os_str() == ".pnpm")
            })
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file());

        for entry in walker {
            match self.index_file(entry.path()) {
                Ok(true) => indexed += 1,
                Ok(false) => {}
                Err(e) => eprintln!("[cortex] failed to index {}: {e}", entry.path().display()),
            }
        }

        if indexed > 0 {
            self.engine.rebuild_hnsw();
            self.engine.save();
        }
        Ok(indexed)
    }

    /// Rebuilds the search index and saves to disk.
    pub fn rebuild_index(&mut self) {
        self.engine.rebuild_hnsw();
        self.engine.save();
    }

    /// Index a single file. Returns true if it was actually indexed (or re-indexed).
    pub fn index_file(&mut self, path: &Path) -> Result<bool> {
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !INDEXED_EXTS.contains(&ext) {
            return Ok(false);
        }

        let mtime = file_mtime(path);
        let path_str = path.to_string_lossy().into_owned();

        if self.engine.is_indexed(&path_str, mtime) {
            return Ok(false); // unchanged — skip
        }

        let content = std::fs::read_to_string(path)?;
        let chunks = chunk_file(path, &content);
        if chunks.is_empty() {
            return Ok(false);
        }

        let texts: Vec<String> = chunks.iter().map(|c| c.text.clone()).collect();
        let embeddings = self.embedder.embed_batch(texts)?;

        let pairs: Vec<_> = embeddings
            .into_iter()
            .zip(chunks)
            .map(|(emb, chunk)| {
                let meta = ChunkMeta {
                    path: chunk.path,
                    start_line: chunk.start_line,
                    text: chunk.text,
                };
                (emb, meta)
            })
            .collect();

        self.engine.upsert_file(&path_str, mtime, pairs);
        Ok(true)
    }

    /// Semantic search: embed the query and retrieve top-K similar chunks.
    pub fn search(&self, query: &str, top_k: usize) -> Result<Vec<VectorResult>> {
        let emb = self.embedder.embed_one(query)?;
        Ok(self.engine.query(&emb, top_k))
    }

    /// Semantic search filtered to paths under `scope_dir`. The HNSW index is
    /// workspace-wide and shared across every project ever indexed, so a plain
    /// `search()` call can return hits from unrelated projects — this over-fetches
    /// (top_k * 10) then keeps only component-aware path matches under `scope_dir`
    /// (never a naive string prefix — "R-AI-OS" must not match "R-AI-OS-fork").
    pub fn search_scoped(
        &self,
        query: &str,
        top_k: usize,
        scope_dir: &Path,
    ) -> Result<Vec<VectorResult>> {
        let emb = self.embedder.embed_one(query)?;
        let candidates = self.engine.query(&emb, top_k.saturating_mul(10));
        let mut filtered: Vec<VectorResult> = candidates
            .into_iter()
            .filter(|r| crate::search::indexer::in_search_scope(Path::new(&r.path), scope_dir))
            .collect();
        filtered.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        filtered.truncate(top_k);
        Ok(filtered)
    }

    /// Index only memory/agents/master/CLAUDE files across the workspace.
    /// Called automatically when the cortex store is empty and --query is used.
    pub fn index_memory_files(&mut self, root: &Path) -> Result<usize> {
        let mut indexed = 0usize;

        for path in memory_files(root, &memory_project_dirs(root)) {
            match self.index_file(&path) {
                Ok(true) => indexed += 1,
                Ok(false) => {}
                Err(e) => eprintln!("[cortex] failed to index {}: {e}", path.display()),
            }
        }

        if indexed > 0 {
            self.engine.rebuild_hnsw();
            self.engine.save();
        }
        Ok(indexed)
    }

    /// Semantic search filtered to files whose names match any of `filename_patterns`.
    /// Pulls top_k * 10 candidates, filters by filename suffix, returns best top_k sorted by score.
    pub fn search_with_filter(
        &self,
        query: &str,
        top_k: usize,
        filename_patterns: &[&str],
    ) -> Result<Vec<VectorResult>> {
        let emb = self.embedder.embed_one(query)?;
        let candidates = self.engine.query(&emb, top_k.saturating_mul(10));
        let mut filtered: Vec<VectorResult> = candidates
            .into_iter()
            .filter(|r| filename_patterns.iter().any(|pat| r.path.ends_with(pat)))
            .collect();
        filtered.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        filtered.truncate(top_k);
        Ok(filtered)
    }

    /// Number of chunks currently in the index.
    pub fn chunk_count(&self) -> usize {
        self.engine.chunk_count()
    }

    /// Number of files currently indexed.
    pub fn file_count(&self) -> usize {
        self.engine.file_count()
    }
}

/// Every registered project directory. A project on hold keeps its memory
/// searchable, so `load_entities` (which drops those) is not enough on its own;
/// it still provides the `entities.json` fallback.
fn memory_project_dirs(root: &Path) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = raios_core::entities::load_entities(root)
        .into_iter()
        .map(|p| p.local_path)
        .collect();
    if let Ok(conn) = raios_core::db::open_db() {
        match raios_core::db::load_all_projects(&conn) {
            Ok(rows) => dirs.extend(rows.into_iter().map(|row| PathBuf::from(row.path))),
            Err(e) => eprintln!("[cortex] could not list registered projects: {e}"),
        }
    }
    dirs.sort();
    dirs.dedup();
    dirs
}

/// Memory files of the registered projects plus the root's own top level. The
/// root can hold huge unrelated trees (caches, dotfiles), so it is walked fully
/// only when no project is registered.
fn memory_files(root: &Path, projects: &[PathBuf]) -> Vec<PathBuf> {
    let mut walks: Vec<(&Path, usize)> = projects
        .iter()
        .filter(|p| p.exists())
        .map(|p| (p.as_path(), 12))
        .collect();
    // Depth 1 keeps workspace-level files such as `<root>/MASTER.md`.
    let root_depth = if walks.is_empty() { 12 } else { 1 };
    walks.push((root, root_depth));

    walks
        .into_iter()
        .flat_map(|(dir, depth)| {
            WalkDir::new(dir)
                .max_depth(depth)
                .follow_links(false)
                .into_iter()
                .filter_entry(|e| {
                    let n = e.file_name().to_string_lossy();
                    !SKIP_DIRS.contains(&n.as_ref())
                        && !e.path().components().any(|c| c.as_os_str() == ".pnpm")
                })
                .filter_map(|e| e.ok())
                .filter(|e| {
                    e.file_type().is_file() && MEMORY_PATTERNS.iter().any(|p| e.file_name() == *p)
                })
                .map(|e| e.into_path())
        })
        .collect()
}

// ─── Helper ───────────────────────────────────────────────────────────────────

fn file_mtime(path: &Path) -> u64 {
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .and_then(|t| {
            t.duration_since(SystemTime::UNIX_EPOCH)
                .map_err(std::io::Error::other)
        })
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use crate::cortex::store::VectorResult;

    fn make_result(path: &str, score: f32) -> VectorResult {
        VectorResult {
            path: path.to_string(),
            start_line: 1,
            text: "x".into(),
            score,
        }
    }

    fn filter_by_patterns(results: Vec<VectorResult>, patterns: &[&str]) -> Vec<VectorResult> {
        results
            .into_iter()
            .filter(|r| patterns.iter().any(|p| r.path.ends_with(p)))
            .collect()
    }

    #[test]
    fn filter_keeps_only_matching_files() {
        let results = vec![
            make_result("/proj/memory.md", 0.9),
            make_result("/proj/main.rs", 0.8),
            make_result("/proj/CLAUDE.md", 0.7),
            make_result("/proj/README.md", 0.6),
        ];
        let filtered = filter_by_patterns(results, &["memory.md", "CLAUDE.md"]);
        assert_eq!(filtered.len(), 2);
        assert!(filtered
            .iter()
            .all(|r| { r.path.ends_with("memory.md") || r.path.ends_with("CLAUDE.md") }));
    }

    #[test]
    fn filter_respects_top_k_limit() {
        let results = (0..20)
            .map(|i| make_result(&format!("/proj/{}/memory.md", i), 0.9 - i as f32 * 0.01))
            .collect::<Vec<_>>();
        let filtered: Vec<VectorResult> = filter_by_patterns(results, &["memory.md"])
            .into_iter()
            .take(5)
            .collect();
        assert_eq!(filtered.len(), 5);
    }

    #[test]
    fn filter_returns_empty_when_no_match() {
        let results = vec![make_result("/proj/main.rs", 0.9)];
        let filtered = filter_by_patterns(results, &["memory.md"]);
        assert!(filtered.is_empty());
    }

    fn filter_by_scope(results: Vec<VectorResult>, scope: &std::path::Path) -> Vec<VectorResult> {
        let mut filtered: Vec<VectorResult> = results
            .into_iter()
            .filter(|r| std::path::Path::new(&r.path).starts_with(scope))
            .collect();
        filtered.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        filtered
    }

    #[test]
    fn scoped_filter_excludes_paths_outside_the_given_directory() {
        let results = vec![
            make_result("/home/alaz/dev/core/R-AI-OS/src/main.rs", 0.9),
            make_result("/home/alaz/dev/audio/Akort/types.ts", 0.95),
            make_result("/home/alaz/dev/core/R-AI-OS/README.md", 0.7),
        ];
        // No trailing slash — exactly how a real caller (cwd from std::env::current_dir()) would pass it.
        let filtered =
            filter_by_scope(results, std::path::Path::new("/home/alaz/dev/core/R-AI-OS"));
        assert_eq!(filtered.len(), 2);
        assert!(filtered
            .iter()
            .all(|r| std::path::Path::new(&r.path).starts_with("/home/alaz/dev/core/R-AI-OS")));
        // higher-scored out-of-scope result must not leak in even though it outranked in-scope hits
        assert!(!filtered.iter().any(|r| r.path.contains("Akort")));
    }

    #[test]
    fn scoped_filter_does_not_match_sibling_dirs_with_a_shared_prefix() {
        // "/home/alaz/dev/core/R-AI-OS-caution-area-fixes" must NOT match scope
        // "/home/alaz/dev/core/R-AI-OS" — this is exactly why Path::starts_with
        // (component-aware) is used instead of str::starts_with (naive prefix).
        let results = vec![make_result(
            "/home/alaz/dev/core/R-AI-OS-caution-area-fixes/foo.rs",
            0.9,
        )];
        let filtered =
            filter_by_scope(results, std::path::Path::new("/home/alaz/dev/core/R-AI-OS"));
        assert!(filtered.is_empty());
    }

    #[test]
    fn memory_files_cover_projects_and_root_top_level_only() {
        let root = tempfile::tempdir().unwrap();
        let write = |rel: &str| {
            let path = root.path().join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, "# x").unwrap();
            path
        };
        let top = write("MASTER.md");
        let nested = write("proj/docs/memory.md");
        let unrelated = write("cache/memory.md");
        write("proj/node_modules/pkg/CLAUDE.md");
        write("proj/notes.md");

        let mut found = super::memory_files(root.path(), &[root.path().join("proj")]);
        found.sort();
        assert_eq!(found, vec![top.clone(), nested.clone()]);

        let mut all = super::memory_files(root.path(), &[]);
        all.sort();
        assert_eq!(all, vec![top, unrelated, nested]);
    }

    #[test]
    fn memory_is_indexed_for_projects_on_hold_too() {
        let _db = raios_core::test_support::IsolatedDb::new();
        let root = tempfile::tempdir().unwrap();
        let conn = raios_core::db::open_db().unwrap();
        let mut expected = Vec::new();
        for status in ["active", "beklemede", "waiting", "archived"] {
            let dir = root.path().join(status);
            std::fs::create_dir_all(&dir).unwrap();
            raios_core::db::upsert_project(
                &conn,
                status,
                "test",
                &dir.to_string_lossy(),
                None,
                status,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            expected.push(dir.canonicalize().unwrap());
        }

        let mut found: Vec<_> = super::memory_project_dirs(root.path())
            .iter()
            .map(|p| p.canonicalize().unwrap())
            .collect();
        found.sort();
        found.dedup();
        expected.sort();
        assert_eq!(found, expected);
    }
}
