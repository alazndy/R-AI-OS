use std::path::Path;

pub fn cmd_security(target: Option<String>, full: bool, watch: bool, dev_ops: &Path, json: bool) {
    let (scan_path, project_filter): (Option<std::path::PathBuf>, Option<String>) = match &target {
        None => (None, None),
        Some(t) => {
            let p = std::path::PathBuf::from(t);
            if p.exists() {
                (Some(p), None)
            } else {
                (None, Some(t.clone()))
            }
        }
    };

    if watch {
        let watch_target = scan_path.unwrap_or_else(|| std::env::current_dir().unwrap_or_default());
        if !watch_target.exists() {
            eprintln!("Path does not exist: {}", watch_target.display());
            std::process::exit(1);
        }
        if let Err(e) = cmd_security_watch(&watch_target, json) {
            eprintln!("Guard error: {e}");
            std::process::exit(1);
        }
        return;
    }
    use raios_core::security::{scan_project, Severity};

    let targets: Vec<(String, std::path::PathBuf)> = if let Some(path) = scan_path {
        vec![("custom".into(), path)]
    } else {
        if let Some(ref q) = project_filter {
            selected(q)
                .into_iter()
                .map(|p| (p.name, p.local_path))
                .collect()
        } else {
            raios_core::entities::load_entities(dev_ops)
                .into_iter()
                .map(|p| (p.name, p.local_path))
                .collect()
        }
    };

    if targets.is_empty() {
        eprintln!("No projects found.");
        return;
    }

    // Best-effort: persist each scanned project's score into health_cache so
    // `raios stats`'s avg_security reflects real data. Only touches
    // security_* columns (see upsert_security_score) — a scan here has no
    // fresh compliance/git/refactor data to report, and a path that isn't a
    // registered project (project_id_for_path returns None) is silently
    // skipped rather than persisted under a fabricated id.
    let conn = raios_core::db::open_db().ok();

    let mut all_reports = Vec::new();
    for (name, path) in &targets {
        if !json {
            eprint!("  scanning {}...", name);
        }
        let report = scan_project(path);
        if !json {
            eprintln!(" {} ({}/100)", report.grade, report.score);
        }
        if let Some(conn) = &conn {
            // `projects.path` is stored canonical/absolute (see
            // raios_core::entities). A target like `.` or a relative path
            // exists on disk but won't string-match that unless it's
            // canonicalized first — falls back to the raw path if
            // canonicalization fails, matching this block's existing
            // best-effort/silent-skip behavior.
            let canonical = path.canonicalize().unwrap_or_else(|_| path.clone());
            let path_str = canonical.to_string_lossy().to_string();
            if let Some(project_id) = raios_core::db::project_id_for_path(conn, &path_str) {
                let _ = raios_core::db::upsert_security_score(
                    conn,
                    project_id,
                    report.grade,
                    report.score,
                    report.issues.len(),
                    report.critical_count(),
                );
            }
        }
        all_reports.push((name.clone(), path.clone(), report));
    }

    if json {
        #[derive(serde::Serialize)]
        struct IssueJson<'a> {
            owasp: &'a str,
            severity: &'a str,
            title: &'a str,
            file: Option<String>,
            line: Option<usize>,
            snippet: Option<&'a String>,
        }
        #[derive(serde::Serialize)]
        struct Row<'a> {
            schema_version: u8,
            name: &'a str,
            path: String,
            score: u8,
            grade: &'a str,
            critical_count: usize,
            high_count: usize,
            issues: Vec<IssueJson<'a>>,
        }
        let rows: Vec<Row> = all_reports
            .iter()
            .map(|(n, p, r)| Row {
                schema_version: 1,
                name: n,
                path: p.display().to_string(),
                score: r.score,
                grade: r.grade,
                critical_count: r.critical_count(),
                high_count: r.high_count(),
                issues: r
                    .issues
                    .iter()
                    .map(|i| IssueJson {
                        owasp: i.owasp,
                        severity: i.severity.label(),
                        title: i.title,
                        file: i.file.as_ref().map(|p| p.display().to_string()),
                        line: i.line,
                        snippet: i.snippet.as_ref(),
                    })
                    .collect(),
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&rows).unwrap_or_default()
        );
        return;
    }

    println!();
    println!("Security Scan Results");
    println!("{}", "─".repeat(72));
    println!(
        "{:<28} {:>5}  {:>5}  {:>4}  {:>4}  {:>4}  {:>4}",
        "Project", "Score", "Grade", "Crit", "High", "Med", "Low"
    );
    println!("{}", "─".repeat(72));

    let mut total_score: u32 = 0;
    let mut total_crit = 0usize;

    for (name, _, report) in &all_reports {
        let crit = report
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Critical)
            .count();
        let high = report
            .issues
            .iter()
            .filter(|i| i.severity == Severity::High)
            .count();
        let med = report
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Medium)
            .count();
        let low = report
            .issues
            .iter()
            .filter(|i| i.severity == Severity::Low)
            .count();
        let name_trunc: String = name.chars().take(27).collect();
        println!(
            "{:<28} {:>5}  {:>5}  {:>4}  {:>4}  {:>4}  {:>4}",
            name_trunc, report.score, report.grade, crit, high, med, low
        );
        total_score += report.score as u32;
        total_crit += crit;
        if full && !report.issues.is_empty() {
            print_report(report, false);
            println!();
        }
    }

    println!("{}", "─".repeat(72));
    let avg = if all_reports.is_empty() {
        0
    } else {
        total_score as usize / all_reports.len()
    };
    println!(
        "Average score: {}/100   Total critical issues: {}",
        avg, total_crit
    );
    if !full && all_reports.iter().any(|(_, _, r)| !r.issues.is_empty()) {
        println!("\nUse --full to see individual issues.");
    }
    println!(
        "\n⚠ Pattern-based scan — findings need human review; a clean result is not proof of absence."
    );
}

pub fn cmd_security_watch(path: &Path, json: bool) -> anyhow::Result<()> {
    use notify::{RecursiveMode, Watcher};
    use raios_core::security::{scan_file, WATCHED_EXTS};
    use std::sync::mpsc::channel;

    let (tx, rx) = channel();
    let mut watcher = notify::recommended_watcher(move |res| {
        let _ = tx.send(res);
    })?;
    watcher.watch(path, RecursiveMode::Recursive)?;
    eprintln!("Guard watching {} (Ctrl+C to stop)", path.display());

    loop {
        match rx.recv() {
            Ok(Ok(event)) => {
                use notify::EventKind;
                if !matches!(event.kind, EventKind::Modify(_) | EventKind::Create(_)) {
                    continue;
                }
                for file_path in &event.paths {
                    let ext = file_path.extension().and_then(|e| e.to_str()).unwrap_or("");
                    if !WATCHED_EXTS.contains(&ext) {
                        continue;
                    }
                    let issues = scan_file(file_path);
                    print_guard_result(file_path, &issues, json);
                    if !issues.is_empty() {
                        send_toast(file_path, &issues);
                    }
                }
            }
            Ok(Err(e)) => eprintln!("[guard] watcher error: {e}"),
            Err(_) => break,
        }
    }
    Ok(())
}

fn print_report(report: &raios_core::security::SecurityReport, json: bool) {
    if json {
        let issues: Vec<serde_json::Value> = report.issues.iter().map(|i| serde_json::json!({
            "owasp": i.owasp, "severity": i.severity.label(), "title": i.title,
            "file": i.file.as_ref().map(|p| p.display().to_string()), "line": i.line, "snippet": i.snippet
        })).collect();
        match serde_json::to_string_pretty(&issues) {
            Ok(j) => println!("{j}"),
            Err(e) => eprintln!("JSON error: {e}"),
        }
        return;
    }
    println!(
        "Security scan: score={}/100 grade={}",
        report.score, report.grade
    );
    if report.issues.is_empty() {
        println!("No issues found");
        return;
    }
    for issue in &report.issues {
        let file_info = issue
            .file
            .as_ref()
            .map(|p| format!(" — {}:{}", p.display(), issue.line.unwrap_or(0)))
            .unwrap_or_default();
        println!(
            "⚠ {} [{}] {}{}",
            issue.severity.label(),
            issue.owasp,
            issue.title,
            file_info
        );
        if let Some(ref s) = issue.snippet {
            println!("   \"{}\"", s);
        }
    }
}

fn print_guard_result(path: &Path, issues: &[raios_core::security::SecurityIssue], json: bool) {
    if json {
        if issues.is_empty() {
            return;
        }
        let out: Vec<serde_json::Value> = issues
            .iter()
            .map(|i| {
                serde_json::json!({
                    "file": path.display().to_string(), "line": i.line, "owasp": i.owasp,
                    "severity": i.severity.label(), "title": i.title, "snippet": i.snippet
                })
            })
            .collect();
        match serde_json::to_string_pretty(&out) {
            Ok(j) => println!("{j}"),
            Err(e) => eprintln!("JSON error: {e}"),
        }
        return;
    }
    if issues.is_empty() {
        eprintln!("  {} clean", path.display());
        return;
    }
    for issue in issues {
        eprintln!(
            "⚠ {} [{}] {} — {}:{}",
            issue.severity.label(),
            issue.owasp,
            issue.title,
            path.display(),
            issue.line.unwrap_or(0)
        );
        if let Some(ref s) = issue.snippet {
            eprintln!("   \"{}\"", s);
        }
    }
}

fn send_toast(path: &Path, issues: &[raios_core::security::SecurityIssue]) {
    let top = match issues.first() {
        Some(i) => i,
        None => return,
    };
    let filename = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| path.display().to_string());
    let body = format!(
        "{} · {} in {}:{}",
        top.owasp,
        top.title,
        filename,
        top.line.unwrap_or(0)
    );
    let summary = format!("[RAIOS GUARD] {}", top.severity.label());
    if let Err(e) = notify_rust::Notification::new()
        .summary(&summary)
        .body(&body)
        .show()
    {
        eprintln!("[guard] toast failed (non-fatal): {e}");
    }
}

/// Registered projects for an explicit name, including those on hold.
fn selected(query: &str) -> Vec<raios_core::entities::EntityProject> {
    raios_core::db::open_db()
        .and_then(|conn| raios_core::entities::select_registered_entities(&conn, query))
        .unwrap_or_else(|e| {
            eprintln!("Cannot read the project list: {e}");
            Vec::new()
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cli::DB_ENV_LOCK;

    /// `raios security <path>` must persist the score it computes into
    /// health_cache for a path that's a registered project — this is what
    /// makes `raios stats`'s avg_security reflect real scan data instead
    /// of staying permanently 0/100.
    #[test]
    fn cmd_security_persists_score_for_a_registered_project() {
        let _lock = DB_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let original_db_path = std::env::var("RAIOS_DB_PATH").ok();
        let tmp_db = tempfile::NamedTempFile::new().unwrap();
        std::env::set_var("RAIOS_DB_PATH", tmp_db.path());
        let tmp_project = tempfile::tempdir().unwrap();
        // `projects.path` is always stored canonical (see
        // entities::discover_all_entities's real registration path), and a
        // tempdir's raw path can differ from its canonical form on macOS
        // (symlinked /tmp) and Windows (8.3 short names) — register under
        // the canonical path here to match real production data instead of
        // asserting a same-machine coincidence that only holds on Linux.
        let project_path = tmp_project.path().canonicalize().unwrap();

        let conn = raios_core::db::open_db().unwrap();
        raios_core::db::upsert_project(
            &conn,
            "SecurityCliTestProject",
            "core",
            &project_path.to_string_lossy(),
            None,
            "active",
            None,
            None,
            None,
            None,
        )
        .unwrap();
        // Pre-existing compliance data from an earlier health-worker scan —
        // must survive `cmd_security`'s security-only persistence.
        let project_id =
            raios_core::db::project_id_for_path(&conn, &project_path.to_string_lossy()).unwrap();
        raios_core::db::upsert_health(
            &conn,
            project_id,
            "A",
            Some(90),
            None,
            None,
            0,
            0,
            false,
            true,
            true,
            None,
            "A",
            90,
            0,
        )
        .unwrap();
        drop(conn);

        cmd_security(
            Some(project_path.to_string_lossy().to_string()),
            false,
            false,
            Path::new("."),
            true,
        );

        let conn = raios_core::db::open_db().unwrap();
        let (compliance_grade, security_grade, security_score): (String, Option<String>, Option<i64>) = conn
            .query_row(
                "SELECT compliance_grade, security_grade, security_score FROM health_cache WHERE project_id = ?1",
                [project_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();

        match original_db_path {
            Some(v) => std::env::set_var("RAIOS_DB_PATH", v),
            None => std::env::remove_var("RAIOS_DB_PATH"),
        }

        assert!(
            security_grade.is_some() && security_score.is_some(),
            "cmd_security scanned the project but never persisted a score to health_cache"
        );
        assert_eq!(
            compliance_grade, "A",
            "cmd_security must not clobber compliance data it didn't compute"
        );
    }

    /// Reproduces a live bug found while manually verifying the fix above:
    /// `raios security .` (the natural way to invoke it inside a project
    /// directory) exists on disk, but its literal string form never matches
    /// `projects.path`, which is always stored canonical/absolute — so the
    /// lookup silently found nothing and no score was ever persisted.
    #[test]
    fn cmd_security_persists_score_for_a_noncanonical_path() {
        let _lock = DB_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let original_db_path = std::env::var("RAIOS_DB_PATH").ok();
        let tmp_db = tempfile::NamedTempFile::new().unwrap();
        std::env::set_var("RAIOS_DB_PATH", tmp_db.path());
        let tmp_project = tempfile::tempdir().unwrap();
        let canonical_path = tmp_project.path().canonicalize().unwrap();
        // Same directory, non-canonical string form — analogous to how `.`
        // resolves to the cwd but doesn't string-match its canonical path.
        let noncanonical_path = canonical_path.join(".");

        let conn = raios_core::db::open_db().unwrap();
        raios_core::db::upsert_project(
            &conn,
            "SecurityCliNoncanonicalTestProject",
            "core",
            &canonical_path.to_string_lossy(),
            None,
            "active",
            None,
            None,
            None,
            None,
        )
        .unwrap();
        let project_id =
            raios_core::db::project_id_for_path(&conn, &canonical_path.to_string_lossy()).unwrap();
        drop(conn);

        cmd_security(
            Some(noncanonical_path.to_string_lossy().to_string()),
            false,
            false,
            Path::new("."),
            true,
        );

        let conn = raios_core::db::open_db().unwrap();
        let security_score: Option<i64> = conn
            .query_row(
                "SELECT security_score FROM health_cache WHERE project_id = ?1",
                [project_id],
                |r| r.get(0),
            )
            .unwrap();

        match original_db_path {
            Some(v) => std::env::set_var("RAIOS_DB_PATH", v),
            None => std::env::remove_var("RAIOS_DB_PATH"),
        }

        assert!(
            security_score.is_some(),
            "a non-canonical but on-disk-identical path must still resolve to the \
             registered project and persist a score"
        );
    }
}
