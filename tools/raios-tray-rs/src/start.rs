//! Starting a ready task: `raios tasks dispatch`, then the command it prints runs in a terminal.
//! Outside tmux dispatch prints the command instead of opening a window, so TMUX is removed.

use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};

const TERMINAL: &str = "konsole";

/// Arguments of `raios tasks dispatch`.
pub fn dispatch_args(task_id: &str, agent: &str, worktree: bool) -> Vec<String> {
    let mut a: Vec<String> = ["tasks", "dispatch", task_id, "--agent", agent]
        .map(Into::into)
        .into();
    if worktree {
        a.push("--worktree".into());
    }
    a
}

/// The command line dispatch printed: the first line that starts with `raios` (quoted or not).
pub fn command_line(stdout: &str) -> Option<&str> {
    stdout
        .lines()
        .find(|l| l.starts_with("'raios'") || l.starts_with("raios"))
}

/// Run dispatch and open its command in a terminal. Returns a message for the user.
pub fn start(
    raios: &Path,
    task_id: &str,
    title: &str,
    agent: &str,
    worktree: bool,
) -> Result<String> {
    let out = Command::new(raios)
        .args(dispatch_args(task_id, agent, worktree))
        .env_remove("TMUX")
        .output()
        .with_context(|| format!("run {}", raios.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.trim().lines().last().unwrap_or("dispatch failed"));
    }
    let stdout = String::from_utf8_lossy(&out.stdout);
    let Some(line) = command_line(&stdout) else {
        bail!("dispatch printed no command: {}", stdout.trim());
    };
    Command::new(TERMINAL)
        .args([
            "-e",
            "sh",
            "-c",
            &format!("{line}; echo; read -r -p 'Kapatmak için Enter' _"),
        ])
        .spawn()
        .with_context(|| format!("open {TERMINAL}"))?;
    Ok(format!("{agent} başlatıldı: {title}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn worktree_is_added_only_when_asked() {
        assert!(!dispatch_args("t1", "codex", false).contains(&"--worktree".to_string()));
        assert_eq!(
            dispatch_args("t1", "codex", true).last().unwrap(),
            "--worktree"
        );
        assert_eq!(
            dispatch_args("t1", "codex", false)[..3],
            ["tasks", "dispatch", "t1"]
        );
    }

    #[test]
    fn the_printed_command_is_found_among_other_output() {
        let out =
            "Preparing worktree\n'raios' 'run' 'codex' 'x'\nNot inside tmux: run the line above\n";
        assert_eq!(command_line(out), Some("'raios' 'run' 'codex' 'x'"));
        assert_eq!(command_line("nothing useful\n"), None);
    }
}
