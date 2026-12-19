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

/// Run `raios <args>`; the error is the last line it printed on stderr.
fn run_raios(raios: &Path, args: &[&str]) -> Result<()> {
    let out = Command::new(raios)
        .args(args)
        .env_remove("TMUX")
        .output()
        .with_context(|| format!("run {}", raios.display()))?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.trim().lines().last().unwrap_or("raios failed"));
    }
    Ok(())
}

/// Cancel a task through `raios tasks cancel`: it refuses a task a session holds and marks the plan file.
pub fn cancel_task(raios: &Path, task_id: &str, title: &str) -> Result<String> {
    run_raios(raios, &["tasks", "cancel", task_id])?;
    Ok(format!("Görev iptal edildi: {title}"))
}

/// Take a handoff out of the queue. Its history stays.
pub fn remove_handoff(raios: &Path, handoff_id: &str, to_agent: &str) -> Result<String> {
    run_raios(raios, &["handoffs", "remove", handoff_id])?;
    Ok(format!("Handoff iptal edildi ({to_agent})"))
}

/// `claude_kaira` -> `claude`: the agent a handoff is addressed to, when `raios run` knows it.
pub fn handoff_agent(to_agent: &str) -> Option<&'static str> {
    let name = to_agent.split('_').next().unwrap_or(to_agent);
    crate::data::AGENTS.iter().copied().find(|a| *a == name)
}

/// Arguments of `raios run` for a waiting handoff; `accept` skips the terminal question.
pub fn handoff_run_args(agent: &str, project: Option<&str>) -> Vec<String> {
    let mut a: Vec<String> = vec!["run".into(), agent.into()];
    if let Some(p) = project {
        a.extend(["--project".into(), p.into()]);
    }
    a.extend(["--handoff".into(), "accept".into()]);
    a
}

/// Open the receiving agent in a terminal, in the folder the handoff names.
pub fn start_handoff(
    raios: &Path,
    agent: &str,
    project: Option<&str>,
    dir: Option<&str>,
) -> Result<String> {
    let mut term = Command::new(TERMINAL);
    term.env_remove("TMUX");
    if let Some(d) = dir.filter(|d| Path::new(d).is_dir()) {
        term.args(["--workdir", d]);
    }
    // The command goes in as separate arguments after the script, so no value is parsed by the shell.
    term.args([
        "-e",
        "sh",
        "-c",
        "\"$@\"; echo; read -r -p 'Kapatmak için Enter' _",
        "sh",
    ])
    .arg(raios)
    .args(handoff_run_args(agent, project))
    .spawn()
    .with_context(|| format!("open {TERMINAL}"))?;
    Ok(format!("{agent} handoff için başlatıldı"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_handoff_goes_to_the_agent_named_before_the_underscore() {
        assert_eq!(handoff_agent("claude_kaira"), Some("claude"));
        assert_eq!(handoff_agent("opencode_kaira"), Some("opencode"));
        assert_eq!(handoff_agent("someone_else"), None);
    }

    #[test]
    fn run_arguments_accept_the_handoff_and_name_the_project_when_known() {
        assert_eq!(
            handoff_run_args("codex", Some("R-AI-OS")),
            [
                "run",
                "codex",
                "--project",
                "R-AI-OS",
                "--handoff",
                "accept"
            ]
        );
        assert_eq!(
            handoff_run_args("codex", None),
            ["run", "codex", "--handoff", "accept"]
        );
    }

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
