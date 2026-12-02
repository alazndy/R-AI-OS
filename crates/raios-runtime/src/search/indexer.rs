use anyhow::Result;
use rusqlite::{params, Connection};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use walkdir::WalkDir;

/// Single source of truth for which file extensions raios's search engines
/// (BM25, trigram, and Cortex — see `cortex::INDEXED_EXTS` re-export) index.
/// Extended 2026-07-10 after discovering raios grep/search were blind to an
/// entire Android/Kotlin project (GT-Launcher): only doc/config-adjacent
/// languages were covered, no mainstream compiled/mobile languages at all.
pub(crate) const INDEXED_EXTS: &[&str] = &[
    "md", "rs", "ts", "tsx", "js", "jsx", "py", "toml", "json", "yaml", "yml", "go", "kt", "kts",
    "java", "swift", "c", "cc", "cpp", "h", "hpp", "cs", "rb", "php", "sh", "sql", "dart",
];

/// Search is optimized for source and documentation, not large generated or
/// vendored text blobs. A single such file can yield millions of distinct
/// trigrams and disproportionately inflate the shared SQLite cache.
pub(crate) const MAX_INDEX_FILE_BYTES: u64 = 1_048_576;

/// Single source of truth for which directories raios's search engines never
/// descend into (see `cortex::SKIP_DIRS` re-export). Extended 2026-07-10 after
/// discovering a real 5.7GB Python `venv/` directory (ultimatevocalremovergui)
/// was being walked to death — this list previously lacked `.venv`/`venv` and
/// several other dependency/build directories that cortex/mod.rs's own
/// (separately maintained, already more complete) copy already had.
pub(crate) const SKIP_DIRS: &[&str] = &[
    "node_modules",
    ".pnpm",
    "target",
    ".git",
    "dist",
    "build",
    ".next",
    ".nuxt",
    "__pycache__",
    ".turbo",
    ".cache",
    ".venv",
    "venv",
    "vendor",
    ".yarn",
    "coverage",
    ".svelte-kit",
    "out",
    ".fastembed_cache",
    // Deployment bundles and generated reports are rebuildable output.
    ".firebase",
    "storybook-static",
    "graphify-out",
    // PlatformIO's vendored dependency cache (embedded/ESP32 projects). Found
    // 2026-08-14: 3,362 files under `.pio/libdeps/**` (mostly LVGL's demo
    // asset .c files, which encode images as thousands of hex-byte tokens
    // per line) accounted for 9.28M of 24.4M total bm25_postings rows (38%)
    // in a 4.4GB-over-cap workspace.db — vendored/generated code, not live
    // workspace source.
    ".pio",
    "libdeps",
    // Ephemeral git-worktree checkouts (Claude Code's isolated-worktree
    // feature lands these at <repo>/.claude/worktrees/<id>/, a full
    // duplicate checkout). Found 2026-07-11: raios locate returned every
    // match twice on GT-Launcher — once from the real source, once from a
    // stale 56MB worktree copy — because "worktrees" wasn't skipped.
    "worktrees",
    ".worktrees",
    // Archive/backup trees are immutable history, not live workspace source.
    // Indexing them duplicates projects and can grow the shared search DB by GBs.
    "archives",
    "Gemini_CLI_System_Backup",
    "backups",
    // Pinned upstream reference clones kept for local lookup, not authored
    // workspace source. Found 2026-08-17 alongside the workspace.db over-cap
    // audit: JUCE (juce-framework/JUCE) and ghostty (ghostty-org/ghostty)
    // together indexed ~4,200 files of third-party framework/terminal source
    // that never surface anything relevant to this workspace's own search.
    "JUCE",
    "ghostty",
];

#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct SearchResult {
    pub path: PathBuf,
    pub project: String,
    pub snippet: String,
    pub score: f32,
    pub line: usize,
}

// (path_index, line_no, snippet)
type Posting = (usize, usize, String);

#[derive(Debug, Clone)]
pub struct ProjectIndex {
    files: Vec<PathBuf>,
    doc_lengths: Vec<usize>,
    inverted: HashMap<String, Vec<Posting>>,
    pub doc_count: usize,
    #[allow(dead_code)]
    db_path: Option<PathBuf>,
}

impl ProjectIndex {
    pub fn build(root: &Path) -> Result<Self> {
        let mut idx = Self {
            files: Vec::new(),
            doc_lengths: Vec::new(),
            inverted: HashMap::new(),
            doc_count: 0,
            db_path: None,
        };

        let walker = WalkDir::new(root)
            .max_depth(12) // Android/Java-style package trees (com/lcars/launcher/...) need real depth
            .into_iter()
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy();
                !SKIP_DIRS.contains(&n.as_ref())
            })
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().is_file());

        for entry in walker {
            let path = entry.path();
            let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
            if !INDEXED_EXTS.contains(&ext) {
                continue;
            }
            if entry
                .metadata()
                .map(|metadata| metadata.len() > MAX_INDEX_FILE_BYTES)
                .unwrap_or(true)
            {
                continue;
            }
            if let Ok(content) = std::fs::read_to_string(path) {
                idx.index_file(path.to_path_buf(), &content);
            }
        }

        Ok(idx)
    }

    fn index_file(&mut self, path: PathBuf, content: &str) -> Vec<(String, usize, String)> {
        let file_id = self.files.len();
        self.files.push(path);
        self.doc_count += 1;

        let mut total_tokens = 0usize;
        let mut new_postings: Vec<(String, usize, String)> = Vec::new();

        for (line_no, line) in content.lines().enumerate() {
            let tokens = tokenize(line);
            total_tokens += tokens.len();
            let snippet: String = line.trim().chars().take(100).collect();
            for token in tokens {
                self.inverted.entry(token.clone()).or_default().push((
                    file_id,
                    line_no + 1,
                    snippet.clone(),
                ));
                new_postings.push((token, line_no + 1, snippet.clone()));
            }
        }

        self.doc_lengths.push(total_tokens.max(1));
        new_postings
    }

    pub fn search(&self, query: &str) -> Vec<SearchResult> {
        let tokens = tokenize(query);
        if tokens.is_empty() {
            return vec![];
        }

        // score[file_id] = (total_score, best_line, best_snippet)
        let mut scores: Vec<Option<(f32, usize, String)>> = vec![None; self.files.len()];

        for token in &tokens {
            let Some(postings) = self.inverted.get(token.as_str()) else {
                continue;
            };

            // BM25-inspired IDF
            let idf = ((self.doc_count as f32 + 1.0) / (postings.len() as f32 + 1.0))
                .ln()
                .max(0.0);

            for &(file_id, line_no, ref snippet) in postings {
                let doc_len = self.doc_lengths[file_id] as f32;
                let tf = 1.0 / (1.0 + doc_len.sqrt() / 80.0);
                let entry = scores[file_id].get_or_insert((0.0, line_no, snippet.clone()));
                entry.0 += tf * idf;
            }
        }

        let mut results: Vec<SearchResult> = scores
            .into_iter()
            .enumerate()
            .filter_map(|(id, opt)| {
                opt.map(|(score, line, snippet)| {
                    let path = &self.files[id];
                    let project = path
                        .components()
                        .rev()
                        .nth(1)
                        .and_then(|c| c.as_os_str().to_str())
                        .unwrap_or("?")
                        .to_string();
                    SearchResult {
                        path: path.clone(),
                        project,
                        snippet,
                        score,
                        line,
                    }
                })
            })
            .collect();

        results.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .unwrap_or(std::cmp::Ordering::Equal)
        });
        results.truncate(15);
        results
    }

    pub fn load_or_build(root: &Path, db_path: &Path, force: bool) -> Result<Self> {
        let root = std::fs::canonicalize(root).unwrap_or_else(|_| root.to_path_buf());
        check_scope(&root)?;
        let conn = open_bm25_db(db_path)?;
        let normalized = super::bm25_storage::normalized_storage(&conn)?;
        let fs = fs_mtimes(&root);
        let mut cached = load_cached_bm25_files(&conn);
        cached.retain(|path, _| in_search_scope(Path::new(path), &root));

        let mut idx = Self {
            files: Vec::new(),
            doc_lengths: Vec::new(),
            inverted: HashMap::new(),
            doc_count: 0,
            db_path: Some(db_path.to_path_buf()),
        };

        let mut stale_ids: Vec<i64> = Vec::new();
        let mut warm_paths: std::collections::HashSet<String> = std::collections::HashSet::new();

        for (path, (file_id, cached_mtime, _)) in &cached {
            match fs.get(path.as_str()) {
                Some(&fs_mtime) if !force && fs_mtime == *cached_mtime => {
                    warm_paths.insert(path.clone());
                }
                // A force rebuild must first evict every cached row in this
                // root, including paths that disappeared because they are now
                // covered by SKIP_DIRS. Otherwise old archive rows live on
                // indefinitely even after `--reindex`.
                _ => stale_ids.push(*file_id),
            }
        }

        let mut batches = Batches::begin(&conn, INDEX_BATCH_FILES)?;
        for id in &stale_ids {
            conn.execute("DELETE FROM bm25_files WHERE id = ?1", params![id])?;
        }
        // Drop the token index before a bulk insert of potentially millions of
        // postings rows — otherwise every single INSERT pays for an incremental
        // B-tree update. Rebuilt in one shot after the loop, before commit.
        // (idx_bm25_postings_file is kept: the DELETE above cascades through it
        // and needs it to stay fast.)
        conn.execute("DROP INDEX IF EXISTS idx_bm25_token", [])?;

        let mut id_to_slot: HashMap<i64, usize> = HashMap::new();
        for (path, (file_id, _, doc_len)) in &cached {
            if warm_paths.contains(path) {
                let slot = idx.files.len();
                id_to_slot.insert(*file_id, slot);
                idx.files.push(PathBuf::from(path));
                idx.doc_lengths.push(*doc_len);
                idx.doc_count += 1;
            }
        }
        {
            let mut stmt = conn.prepare("SELECT p.token,p.line_no,CASE WHEN p.snippet!='' THEN p.snippet ELSE l.snippet END FROM bm25_postings p LEFT JOIN bm25_lines l ON l.file_id=p.file_id AND l.line_no=p.line_no WHERE p.file_id=?1 ORDER BY p.rowid")?;
            for (&file_id, &slot) in &id_to_slot {
                let rows = stmt.query_map([file_id], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, String>(2)?,
                    ))
                })?;
                for row in rows {
                    let (token, line_no, snippet) = row?;
                    idx.inverted
                        .entry(token)
                        .or_default()
                        .push((slot, line_no as usize, snippet));
                }
            }
        }

        {
            // Prepared once and reused for every row instead of re-parsing the
            // SQL text on every call — the previous per-row tx.execute() calls
            // were the dominant cost across millions of postings rows.
            let mut insert_file_stmt = conn.prepare(
                "INSERT OR REPLACE INTO bm25_files (path, mtime_secs, doc_length) VALUES (?1,?2,?3)",
            )?;
            let mut insert_posting_stmt = conn.prepare(
                "INSERT INTO bm25_postings (token, file_id, line_no, snippet) VALUES (?1,?2,?3,?4)",
            )?;
            let mut insert_line_stmt =
                conn.prepare("INSERT INTO bm25_lines (file_id,line_no,snippet) VALUES (?1,?2,?3)")?;

            for (path_str, &fs_mtime) in &fs {
                if warm_paths.contains(path_str) {
                    continue;
                }
                let path = PathBuf::from(path_str);
                if let Ok(content) = std::fs::read_to_string(&path) {
                    let postings = idx.index_file(path.clone(), &content);
                    let doc_len = idx.doc_lengths.last().copied().unwrap_or(1);

                    insert_file_stmt.execute(params![path_str, fs_mtime as i64, doc_len as i64])?;
                    let file_id = conn.last_insert_rowid();
                    let mut stored_lines = std::collections::HashSet::new();
                    for (token, line_no, snippet) in &postings {
                        if normalized && stored_lines.insert(*line_no) {
                            insert_line_stmt.execute(params![file_id, *line_no as i64, snippet])?;
                        }
                        insert_posting_stmt.execute(params![
                            token,
                            file_id,
                            *line_no as i64,
                            if normalized { "" } else { snippet.as_str() }
                        ])?;
                    }
                    batches.file_done()?;
                }
            }
        }
        conn.execute(
            "CREATE INDEX IF NOT EXISTS idx_bm25_token ON bm25_postings(token)",
            [],
        )?;
        batches.finish()?;

        Ok(idx)
    }
}

fn tokenize(text: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut current = String::new();

    for ch in text.chars() {
        if ch.is_alphanumeric() {
            for lc in ch.to_lowercase() {
                current.push(lc);
            }
        } else {
            if current.len() >= 3 {
                tokens.push(std::mem::take(&mut current));
            } else {
                current.clear();
            }
        }
    }
    if current.len() >= 3 {
        tokens.push(current);
    }
    tokens
}

fn open_bm25_db(db_path: &Path) -> anyhow::Result<Connection> {
    if let Some(p) = db_path.parent() {
        let _ = std::fs::create_dir_all(p);
    }
    let conn = Connection::open(db_path)?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA foreign_keys=ON;
         CREATE TABLE IF NOT EXISTS bm25_files (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             path TEXT UNIQUE NOT NULL,
             mtime_secs INTEGER NOT NULL,
             doc_length INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS bm25_postings (
             token TEXT NOT NULL,
             file_id INTEGER NOT NULL REFERENCES bm25_files(id) ON DELETE CASCADE,
             line_no INTEGER NOT NULL,
             snippet TEXT NOT NULL
         );
         CREATE INDEX IF NOT EXISTS idx_bm25_token ON bm25_postings(token);
         CREATE INDEX IF NOT EXISTS idx_bm25_postings_file ON bm25_postings(file_id);",
    )?;
    conn.execute_batch(super::bm25_storage::LINE_SCHEMA)?;
    conn.execute_batch(super::bm25_storage::META_SCHEMA)?;
    // Only a completely empty cache opts in automatically. Existing databases
    // keep legacy writes until the owner's explicit, coordinated conversion.
    conn.execute("INSERT OR IGNORE INTO bm25_storage_meta(key,value) SELECT 'snippet_format','lines_v1' WHERE NOT EXISTS(SELECT 1 FROM bm25_files) AND NOT EXISTS(SELECT 1 FROM bm25_postings)",[])?;
    Ok(conn)
}

/// Files indexed per commit. One commit for a whole build keeps the shared
/// database write-locked for as long as the build runs.
pub(crate) const INDEX_BATCH_FILES: usize = 200;

/// Commits a long index build in small steps so other writers get a turn.
/// A build that stops half way leaves whole files only; the next run adds the rest.
pub(crate) struct Batches<'a> {
    conn: &'a Connection,
    limit: usize,
    pending: usize,
}

impl<'a> Batches<'a> {
    pub(crate) fn begin(conn: &'a Connection, limit: usize) -> Result<Self> {
        conn.execute_batch("BEGIN")?;
        Ok(Self {
            conn,
            limit,
            pending: 0,
        })
    }

    pub(crate) fn file_done(&mut self) -> Result<()> {
        self.pending += 1;
        if self.pending >= self.limit {
            self.conn.execute_batch("COMMIT; BEGIN")?;
            self.pending = 0;
        }
        Ok(())
    }

    pub(crate) fn finish(self) -> Result<()> {
        self.conn.execute_batch("COMMIT")?;
        Ok(())
    }
}

/// An index of the whole home directory (or above) is millions of rows.
/// `home` is passed in so the rule can be tested.
pub(crate) fn check_scope_against(root: &Path, home: Option<&Path>) -> Result<()> {
    match home {
        Some(home) if home.starts_with(root) => Err(anyhow::anyhow!(
            "{} covers the home directory; pass a project directory instead",
            root.display()
        )),
        _ => Ok(()),
    }
}

pub(crate) fn check_scope(root: &Path) -> Result<()> {
    let home = dirs::home_dir().and_then(|h| h.canonicalize().ok());
    check_scope_against(root, home.as_deref())
}

/// Nested checkouts have their own explicit search scopes. Parent scans must
/// neither include their cached results nor evict their independent caches.
pub(crate) fn in_search_scope(path: &Path, root: &Path) -> bool {
    path.strip_prefix(root).is_ok_and(|relative| {
        !relative
            .components()
            .any(|part| matches!(part.as_os_str().to_str(), Some(".worktrees" | "worktrees")))
    })
}

pub(crate) fn fs_mtimes(root: &Path) -> HashMap<String, u64> {
    let mut map = HashMap::new();
    let walker = WalkDir::new(root)
        .max_depth(12) // Android/Java-style package trees (com/lcars/launcher/...) need real depth
        .into_iter()
        .filter_entry(|e| !SKIP_DIRS.contains(&e.file_name().to_string_lossy().as_ref()))
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file());
    for entry in walker {
        let path = entry.path();
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        if !INDEXED_EXTS.contains(&ext) {
            continue;
        }
        let Ok(metadata) = entry.metadata() else {
            continue;
        };
        if metadata.len() > MAX_INDEX_FILE_BYTES {
            continue;
        }
        let mtime = metadata
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_millis() as u64)
            .unwrap_or(0);
        map.insert(path.to_string_lossy().to_string(), mtime);
    }
    map
}

fn load_cached_bm25_files(conn: &Connection) -> HashMap<String, (i64, u64, usize)> {
    let mut map = HashMap::new();
    if let Ok(mut stmt) = conn.prepare("SELECT id, path, mtime_secs, doc_length FROM bm25_files") {
        let _ = stmt
            .query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, i64>(3)?,
                ))
            })
            .map(|rows| {
                for row in rows.flatten() {
                    map.insert(row.1, (row.0, row.2 as u64, row.3 as usize));
                }
            });
    }
    map
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn make_workspace(tmp: &TempDir) -> PathBuf {
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("main.rs"), "fn main() { println!(\"hello\"); }").unwrap();
        fs::write(
            ws.join("lib.rs"),
            "pub fn add(a: i32, b: i32) -> i32 { a + b }",
        )
        .unwrap();
        ws
    }

    #[test]
    fn a_batched_build_lets_other_connections_see_each_batch_before_it_ends() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("b.db");
        let writer = Connection::open(&db).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode=WAL; CREATE TABLE t(x INTEGER)")
            .unwrap();
        let reader = Connection::open(&db).unwrap();
        let seen = || -> i64 {
            reader
                .query_row("SELECT COUNT(*) FROM t", [], |r| r.get(0))
                .unwrap()
        };

        let mut batches = Batches::begin(&writer, 3).unwrap();
        for i in 1..=7 {
            writer.execute("INSERT INTO t VALUES (?1)", [i]).unwrap();
            batches.file_done().unwrap();
            // Rows are visible once their batch is full: 3 after file 3, 6 after file 6.
            assert_eq!(seen(), (i / 3) * 3, "after file {i}");
        }
        batches.finish().unwrap();
        assert_eq!(seen(), 7);
    }

    #[test]
    fn a_build_never_covers_the_home_directory_or_above() {
        let tmp = TempDir::new().unwrap();
        let home = tmp.path().join("home");
        let project = home.join("Projects/app");
        std::fs::create_dir_all(&project).unwrap();
        let other = tmp.path().join("srv");
        std::fs::create_dir_all(&other).unwrap();

        // On Windows "/" has no drive, so take the real filesystem root of the temp path.
        let fs_root = tmp.path().ancestors().last().unwrap();
        for wide in [home.as_path(), tmp.path(), fs_root] {
            assert!(check_scope_against(wide, Some(&home)).is_err(), "{wide:?}");
        }
        for fine in [
            project.as_path(),
            home.join("Projects").as_path(),
            other.as_path(),
        ] {
            assert!(check_scope_against(fine, Some(&home)).is_ok(), "{fine:?}");
        }
        assert!(check_scope_against(tmp.path(), None).is_ok());
    }

    #[test]
    fn parent_search_excludes_nested_worktrees_without_evicting_explicit_scope() {
        let tmp = TempDir::new().unwrap();
        // Search reports canonical paths; macOS temporary directories sit behind a symlink
        // (/var -> /private/var), so the expected paths must be canonical as well.
        let root = tmp.path().canonicalize().unwrap().join("project");
        let branch = root.join(".worktrees/feature");
        fs::create_dir_all(&branch).unwrap();
        fs::write(root.join("main.rs"), "parentmarker commonmarker").unwrap();
        fs::write(branch.join("main.rs"), "branchmarker commonmarker").unwrap();
        let db = tmp.path().join("cache.db");
        assert_eq!(
            ProjectIndex::load_or_build(&branch, &db, false)
                .unwrap()
                .doc_count,
            1
        );
        assert_eq!(
            super::super::trigram::locate(&branch, &db, "commonmarker", false, false)
                .unwrap()
                .len(),
            1
        );
        let parent = ProjectIndex::load_or_build(&root, &db, true).unwrap();
        assert_eq!(parent.doc_count, 1);
        assert!(parent.search("branchmarker").is_empty());
        let matches =
            super::super::trigram::locate(&root, &db, "commonmarker", false, true).unwrap();
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, root.join("main.rs"));
        let conn = Connection::open(&db).unwrap();
        let branch_path = branch.join("main.rs").to_string_lossy().into_owned();
        let preserved: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bm25_files WHERE path=?1",
                [&branch_path],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(preserved, 1);
        assert_eq!(
            ProjectIndex::load_or_build(&branch, &db, false)
                .unwrap()
                .search("branchmarker")
                .len(),
            1
        );
        let preview = super::super::cache_maintenance::prune_search_cache(&db, false).unwrap();
        assert_eq!(preview.bm25.candidate_files, 0);
        assert_eq!(preview.trigram.candidate_files, 0);
    }

    #[test]
    fn load_or_build_creates_index() {
        let tmp = TempDir::new().unwrap();
        let ws = make_workspace(&tmp);
        let db = tmp.path().join("test.db");
        let idx = ProjectIndex::load_or_build(&ws, &db, false).unwrap();
        assert!(idx.doc_count >= 2);
        let results = idx.search("println");
        assert!(!results.is_empty());
    }

    #[test]
    fn generated_output_is_excluded_from_disk_scan_and_bm25_build() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("live.rs"), "fn live_marker() {}\n").unwrap();
        for name in [".firebase", "storybook-static", "graphify-out"] {
            fs::create_dir_all(ws.join(name)).unwrap();
            fs::write(ws.join(name).join("generated.js"), "generated_marker").unwrap();
        }
        // Similar names must remain searchable: exclusions are exact components.
        fs::create_dir_all(ws.join("storybook-static-source")).unwrap();
        fs::write(
            ws.join("storybook-static-source/source.rs"),
            "fn source_marker() {}\n",
        )
        .unwrap();
        assert_eq!(fs_mtimes(&ws).len(), 2);
        let index = ProjectIndex::build(&ws).unwrap();
        assert_eq!(index.doc_count, 2);
        assert!(index.search("generated").is_empty());
        assert!(!index.search("source").is_empty());
    }

    #[test]
    fn fs_mtimes_skips_archive_and_backup_trees() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("live.rs"), "fn live() {}").unwrap();
        fs::create_dir_all(ws.join("archives")).unwrap();
        fs::write(ws.join("archives/old.rs"), "fn archived() {}").unwrap();
        fs::create_dir_all(ws.join("Gemini_CLI_System_Backup")).unwrap();
        fs::write(ws.join("Gemini_CLI_System_Backup/old.rs"), "fn backup() {}").unwrap();

        let files = fs_mtimes(&ws);
        assert_eq!(files.len(), 1);
        assert!(files.keys().next().unwrap().ends_with("live.rs"));
    }

    #[test]
    fn fs_mtimes_skips_pinned_upstream_reference_clones() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("live.rs"), "fn live() {}").unwrap();
        fs::create_dir_all(ws.join("JUCE")).unwrap();
        fs::write(ws.join("JUCE/juce_Component.cpp"), "class Component {};").unwrap();
        fs::create_dir_all(ws.join("ghostty")).unwrap();
        fs::write(ws.join("ghostty/README.md"), "# ghostty terminal").unwrap();

        let files = fs_mtimes(&ws);
        assert_eq!(files.len(), 1);
        assert!(files.keys().next().unwrap().ends_with("live.rs"));
    }

    #[test]
    fn fs_mtimes_skips_platformio_vendor_trees() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("main.cpp"), "void setup() {}").unwrap();
        fs::create_dir_all(ws.join(".pio/libdeps/esp32/lvgl")).unwrap();
        fs::write(
            ws.join(".pio/libdeps/esp32/lvgl/asset.c"),
            "const uint8_t img[] = {0x00};",
        )
        .unwrap();

        let files = fs_mtimes(&ws);
        assert_eq!(files.len(), 1);
        assert!(files.keys().next().unwrap().ends_with("main.cpp"));
    }

    #[test]
    fn fs_mtimes_skips_oversized_source_files() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("small.rs"), "fn small() {}").unwrap();
        fs::write(
            ws.join("generated.rs"),
            vec![b'x'; MAX_INDEX_FILE_BYTES as usize + 1],
        )
        .unwrap();

        let files = fs_mtimes(&ws);
        assert_eq!(files.len(), 1);
        assert!(files.keys().next().unwrap().ends_with("small.rs"));
    }

    #[test]
    fn second_load_uses_cache() {
        let tmp = TempDir::new().unwrap();
        let ws = make_workspace(&tmp);
        let db = tmp.path().join("test.db");
        let idx1 = ProjectIndex::load_or_build(&ws, &db, false).unwrap();
        let count1 = idx1.doc_count;
        let idx2 = ProjectIndex::load_or_build(&ws, &db, false).unwrap();
        assert_eq!(idx2.doc_count, count1);
    }

    #[test]
    fn modified_file_triggers_reindex() {
        let tmp = TempDir::new().unwrap();
        let ws = make_workspace(&tmp);
        let db = tmp.path().join("test.db");
        ProjectIndex::load_or_build(&ws, &db, false).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(100));
        fs::write(ws.join("main.rs"), "fn main() { eprintln!(\"changed\"); }").unwrap();
        let idx2 = ProjectIndex::load_or_build(&ws, &db, false).unwrap();
        let results = idx2.search("changed");
        assert!(!results.is_empty());
    }

    #[test]
    fn scope_isolation_survives_a_different_project_being_indexed() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("test.db");

        let ws_a = tmp.path().join("a");
        fs::create_dir_all(&ws_a).unwrap();
        fs::write(ws_a.join("main.rs"), "fn main() { println!(\"from a\"); }").unwrap();

        let ws_b = tmp.path().join("b");
        fs::create_dir_all(&ws_b).unwrap();
        fs::write(ws_b.join("main.rs"), "fn main() { println!(\"from b\"); }").unwrap();

        let idx_a1 = ProjectIndex::load_or_build(&ws_a, &db, false).unwrap();
        assert_eq!(idx_a1.doc_count, 1);

        // Indexing B must not evict A's cached rows.
        ProjectIndex::load_or_build(&ws_b, &db, false).unwrap();

        let conn = Connection::open(&db).unwrap();
        let a_path = ws_a.join("main.rs").canonicalize().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bm25_files WHERE path = ?1",
                params![a_path.to_string_lossy().to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "project A's cached row must survive indexing project B"
        );

        // Re-loading A must warm-reuse the surviving cache, not rebuild from scratch.
        let idx_a2 = ProjectIndex::load_or_build(&ws_a, &db, false).unwrap();
        assert_eq!(idx_a2.doc_count, idx_a1.doc_count);
        let results = idx_a2.search("println");
        assert!(!results.is_empty());
    }

    #[test]
    fn scope_filter_does_not_match_sibling_dir_with_shared_prefix() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("test.db");

        let ws = tmp.path().join("R-AI-OS");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("main.rs"), "fn main() { println!(\"core\"); }").unwrap();

        let ws_fork = tmp.path().join("R-AI-OS-fork");
        fs::create_dir_all(&ws_fork).unwrap();
        fs::write(ws_fork.join("main.rs"), "fn main() { println!(\"fork\"); }").unwrap();

        ProjectIndex::load_or_build(&ws, &db, false).unwrap();
        ProjectIndex::load_or_build(&ws_fork, &db, false).unwrap();

        let conn = Connection::open(&db).unwrap();
        let core_path = ws.join("main.rs").canonicalize().unwrap();
        let count: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bm25_files WHERE path = ?1",
                params![core_path.to_string_lossy().to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            count, 1,
            "R-AI-OS's cached row must survive indexing the sibling R-AI-OS-fork directory"
        );
    }

    #[test]
    fn cold_build_writes_exactly_the_right_number_of_postings() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("test.db");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(&ws).unwrap();
        fs::write(ws.join("a.rs"), "alpha bravo").unwrap();
        fs::write(ws.join("b.rs"), "charlie delta echo").unwrap();

        ProjectIndex::load_or_build(&ws, &db, false).unwrap();

        let conn = Connection::open(&db).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM bm25_postings", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            count, 5,
            "posting count must equal exact per-file token occurrences, no duplication or loss"
        );
    }

    #[test]
    fn force_rebuild_replaces_rather_than_duplicates() {
        let tmp = TempDir::new().unwrap();
        let ws = make_workspace(&tmp);
        let db = tmp.path().join("test.db");

        ProjectIndex::load_or_build(&ws, &db, true).unwrap();
        let idx2 = ProjectIndex::load_or_build(&ws, &db, true).unwrap();

        let conn = Connection::open(&db).unwrap();
        let file_count: i64 = conn
            .query_row("SELECT COUNT(*) FROM bm25_files", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            file_count, 2,
            "REPLACE semantics must not duplicate rows across repeated force rebuilds"
        );

        let results = idx2.search("println");
        assert!(!results.is_empty());
    }

    #[test]
    fn force_rebuild_prunes_paths_that_are_now_skipped() {
        let tmp = TempDir::new().unwrap();
        let db = tmp.path().join("test.db");
        let ws = tmp.path().join("ws");
        fs::create_dir_all(ws.join("archives")).unwrap();
        fs::write(ws.join("live.rs"), "fn live() {}").unwrap();
        fs::write(ws.join("archives/old.rs"), "fn archived() {}").unwrap();

        // Seed the cache as if it were built before `archives` became a
        // skipped directory; this exercises the real upgrade path.
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch(
            "PRAGMA foreign_keys=ON;
             CREATE TABLE bm25_files (
                 id INTEGER PRIMARY KEY AUTOINCREMENT,
                 path TEXT UNIQUE NOT NULL,
                 mtime_secs INTEGER NOT NULL,
                 doc_length INTEGER NOT NULL
             );
             CREATE TABLE bm25_postings (
                 token TEXT NOT NULL,
                 file_id INTEGER NOT NULL REFERENCES bm25_files(id) ON DELETE CASCADE,
                 line_no INTEGER NOT NULL,
                 snippet TEXT NOT NULL
             );",
        )
        .unwrap();
        let archived = ws.join("archives/old.rs").canonicalize().unwrap();
        conn.execute(
            "INSERT INTO bm25_files (path, mtime_secs, doc_length) VALUES (?1, 0, 1)",
            params![archived.to_string_lossy().to_string()],
        )
        .unwrap();
        drop(conn);

        ProjectIndex::load_or_build(&ws, &db, true).unwrap();

        let conn = Connection::open(&db).unwrap();
        let stale: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM bm25_files WHERE path = ?1",
                params![archived.to_string_lossy().to_string()],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(stale, 0);
    }
}
