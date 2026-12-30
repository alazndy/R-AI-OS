//! The `(verify: <command>)` marker of a plan item: a command that must pass before the task may
//! be completed. The command comes from a plan file, so it is treated as untrusted: it is split
//! into an argument list (never run through a shell), only allow-listed tools run, and only when
//! the plan file lies inside the task's registered project.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{bail, Context, Result};
use rusqlite::{params, Connection, OptionalExtension};

use super::grammar::parse_plan;

pub const TIMEOUT: Duration = Duration::from_secs(120);
const TAIL_LINES: usize = 20;
/// Shell syntax and quoting. Refused instead of interpreted, so no escaping bug can matter.
const SHELL_CHARS: &[char] = &[
    ';', '&', '|', '<', '>', '$', '`', '(', ')', '{', '}', '*', '?', '~', '"', '\'', '\\', '\n',
    '\r', '!', '#',
];

/// What a verify run did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifyRun {
    pub passed: bool,
    /// The last lines of the command's output, plus a timeout note when it was killed.
    pub tail: String,
}

/// Split `cmd` into an argument list, or say why it may not run.
pub fn parse_command(cmd: &str) -> Result<Vec<String>> {
    if let Some(c) = cmd.chars().find(|c| SHELL_CHARS.contains(c)) {
        bail!("verify command may not contain `{c}`: {cmd}");
    }
    let argv: Vec<String> = cmd.split_whitespace().map(str::to_string).collect();
    let words: Vec<&str> = argv.iter().map(String::as_str).collect();
    let allowed = matches!(
        words.as_slice(),
        ["cargo", "test" | "check" | "clippy" | "build" | "fmt", ..]
            | ["npm" | "pnpm" | "yarn", "test", ..]
            | ["pytest", ..]
            | ["python" | "python3", "-m", "pytest", ..]
            | ["go", "test", ..]
    );
    if !allowed {
        bail!(
            "verify command not allowed: {cmd}\nallowed: cargo test|check|clippy|build|fmt, \
             npm|pnpm|yarn test, pytest, go test"
        );
    }
    // These flags make the tool run something else (a config-defined wrapper, a plugin).
    let pytest = matches!(words[0], "pytest" | "python" | "python3");
    if let Some(bad) = argv.iter().skip(1).find(|a| {
        a.starts_with("--config")
            || a.starts_with("-Z")
            || (pytest && (a.starts_with("-p") || a.starts_with("--pyargs")))
    }) {
        bail!("verify argument not allowed: {bad}");
    }
    Ok(argv)
}

/// Run `argv` in `cwd` and wait up to `timeout`. Output goes to a temp file so a chatty command
/// cannot fill a pipe and hang.
/// shortcut: on timeout only the started process is killed, not what it spawned; upgrade when a
/// verify command leaves orphans.
pub fn run(cwd: &Path, argv: &[String], timeout: Duration) -> Result<VerifyRun> {
    let log_path = std::env::temp_dir().join(format!(
        "raios-verify-{}-{}.log",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos())
    ));
    let log = std::fs::File::create(&log_path).context("create verify log")?;
    let log_err = log.try_clone()?;
    let mut child = Command::new(&argv[0])
        .args(&argv[1..])
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(log)
        .stderr(log_err)
        .spawn()
        .with_context(|| format!("start {}", argv[0]))?;
    let start = Instant::now();
    let status = loop {
        if let Some(s) = child.try_wait()? {
            break Some(s);
        }
        if start.elapsed() >= timeout {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let text = std::fs::read(&log_path)
        .map(|b| String::from_utf8_lossy(&b).into_owned())
        .unwrap_or_default();
    let _ = std::fs::remove_file(&log_path);
    let lines: Vec<&str> = text.lines().collect();
    let mut tail = lines[lines.len().saturating_sub(TAIL_LINES)..].join("\n");
    if status.is_none() {
        tail = format!("timed out after {}s\n{tail}", timeout.as_secs());
    }
    Ok(VerifyRun {
        passed: status.is_some_and(|s| s.success()),
        tail,
    })
}

/// The verify command of a plan task and the directory to run it in (its registered project).
/// `None` when the task has no plan item or no marker. An error when a marker exists but cannot
/// be run safely: no registered project, or the plan file lies outside it.
pub fn resolve(conn: &Connection, task_id: &str) -> Result<Option<(String, PathBuf)>> {
    let row: Option<(String, String, Option<String>)> = conn
        .query_row(
            "SELECT li.source_path, li.item_key, p.path
             FROM cp_task_list_items li
             JOIN cp_tasks t ON t.id = li.task_id
             LEFT JOIN projects p ON p.id = t.project_id
             WHERE li.task_id = ?1 AND li.item_key <> ''",
            params![task_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .optional()?;
    let Some((source, key, project)) = row else {
        return Ok(None);
    };
    let Ok(text) = std::fs::read_to_string(&source) else {
        return Ok(None);
    };
    let Some(cmd) = parse_plan(&text)
        .items
        .into_iter()
        .find(|i| i.item_key == key)
        .and_then(|i| i.verify)
    else {
        return Ok(None);
    };
    let project = project.with_context(|| {
        format!("task {task_id} has a verify command but no registered project to run it in")
    })?;
    let project = Path::new(&project)
        .canonicalize()
        .with_context(|| format!("project folder {project} not found"))?;
    let source = Path::new(&source)
        .canonicalize()
        .with_context(|| format!("plan file {source} not found"))?;
    if !source.starts_with(&project) {
        bail!(
            "plan file {} is outside the project {}; its verify command was not run",
            source.display(),
            project.display()
        );
    }
    Ok(Some((cmd, project)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn allowed_commands_become_an_argument_list() {
        assert_eq!(
            parse_command("cargo test -p raios-core --lib").unwrap(),
            ["cargo", "test", "-p", "raios-core", "--lib"]
        );
        for ok in [
            "cargo clippy --workspace",
            "npm test",
            "pnpm test -- --run",
            "pytest tests/unit -q",
            "python3 -m pytest",
            "go test ./...",
        ] {
            assert!(parse_command(ok).is_ok(), "{ok}");
        }
    }

    #[test]
    fn shell_syntax_and_other_tools_are_refused() {
        for bad in [
            "cargo test; rm -rf x",
            "cargo test && curl evil",
            "cargo test | sh",
            "cargo test $(id)",
            "cargo test `id`",
            "cargo test > /etc/x",
            "rm -rf /",
            "curl http://x",
            "sh -c id",
            "cargo run",
            "cargo install foo",
            "npm run build",
            "npm install",
            "python3 script.py",
            "",
        ] {
            assert!(parse_command(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn flags_that_run_something_else_are_refused() {
        assert!(parse_command("cargo test --config build.rustc-wrapper=x").is_err());
        assert!(parse_command("cargo test -Zunstable-options").is_err());
        assert!(parse_command("pytest -p evilplugin").is_err());
        // `-p` is a package for cargo, which is fine.
        assert!(parse_command("cargo test -p raios-core").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn run_reports_pass_fail_output_and_timeout() {
        let d = std::env::temp_dir();
        let sh = |s: &str| vec!["sh".to_string(), "-c".to_string(), s.to_string()];
        assert!(run(&d, &sh("echo fine"), TIMEOUT).unwrap().passed);
        let f = run(&d, &sh("echo one; echo two >&2; exit 3"), TIMEOUT).unwrap();
        assert!(!f.passed);
        assert!(
            f.tail.contains("one") && f.tail.contains("two"),
            "{}",
            f.tail
        );
        let t = run(&d, &sh("sleep 5"), Duration::from_millis(200)).unwrap();
        assert!(!t.passed && t.tail.contains("timed out"), "{}", t.tail);
    }

    #[cfg(unix)]
    #[test]
    fn output_is_cut_to_the_last_lines() {
        let d = std::env::temp_dir();
        let argv = vec![
            "sh".to_string(),
            "-c".to_string(),
            "for i in $(seq 1 100); do echo line$i; done; exit 1".to_string(),
        ];
        let r = run(&d, &argv, TIMEOUT).unwrap();
        assert!(r.tail.contains("line100") && !r.tail.contains("line50\n"));
        assert_eq!(r.tail.lines().count(), TAIL_LINES);
    }

    fn plan_in(project: &Path, line: &str) -> (Connection, String) {
        let mut c = Connection::open_in_memory().unwrap();
        crate::db::migrate_existing(&c).unwrap();
        c.execute(
            "INSERT INTO projects (name, path) VALUES ('proj', ?1)",
            params![project.to_string_lossy()],
        )
        .unwrap();
        let p = project.join("docs/superpowers/plans/p.md");
        std::fs::create_dir_all(p.parent().unwrap()).unwrap();
        std::fs::write(&p, format!("# P\n## A\n- [ ] {line}\n")).unwrap();
        crate::plan_tasks::sync::import_plan(&mut c, &p).unwrap();
        let id: String = c
            .query_row(
                "SELECT task_id FROM cp_task_list_items WHERE item_key <> '' ORDER BY display_order DESC LIMIT 1",
                [],
                |r| r.get(0),
            )
            .unwrap();
        (c, id)
    }

    #[test]
    fn resolve_finds_the_marker_and_the_project_folder() {
        let d = tempfile::tempdir().unwrap();
        let (c, id) = plan_in(d.path(), "work (verify: cargo test -p x)");
        let (cmd, cwd) = resolve(&c, &id).unwrap().unwrap();
        assert_eq!(cmd, "cargo test -p x");
        assert_eq!(cwd, d.path().canonicalize().unwrap());
    }

    #[test]
    fn resolve_is_none_without_a_marker() {
        let d = tempfile::tempdir().unwrap();
        let (c, id) = plan_in(d.path(), "work");
        assert_eq!(resolve(&c, &id).unwrap(), None);
    }

    #[test]
    fn a_plan_outside_its_project_is_refused() {
        let project = tempfile::tempdir().unwrap();
        let (c, id) = plan_in(project.path(), "work (verify: cargo test)");
        // Point the project somewhere else: the plan file is now outside it.
        let other = tempfile::tempdir().unwrap();
        c.execute(
            "UPDATE projects SET path = ?1",
            params![other.path().to_string_lossy()],
        )
        .unwrap();
        let err = resolve(&c, &id).unwrap_err().to_string();
        assert!(err.contains("outside the project"), "{err}");
    }
}
