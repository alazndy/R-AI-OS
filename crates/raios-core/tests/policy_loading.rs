//! Which security policy applies, depending on what is on disk.
//!
//! An integration test on purpose: it changes the working directory and the
//! environment, so it needs a process of its own.

use raios_core::security::file_change::FileChangeBoundary;
use raios_core::security::policy::PolicyAction;
use raios_core::security::{EgressFilter, PolicyConfig};
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static ENV_LOCK: Mutex<()> = Mutex::new(());

const VARS: [&str; 3] = ["HOME", "XDG_CONFIG_HOME", "RAIOS_POLICY_PATH"];

const PERMISSIVE: &str = "[filesystem]\nenforce_sandbox = false\nallowed_paths = []\n\
                          blocked_paths = []\n\n[tools]\ndefault_action = \"allow\"\n";

/// Empty HOME, config directory and working directory for one test.
struct Sandbox {
    dir: tempfile::TempDir,
    cwd: PathBuf,
    vars: Vec<(&'static str, Option<OsString>)>,
    _lock: MutexGuard<'static, ()>,
}

impl Sandbox {
    fn new() -> Self {
        let lock = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let cwd = std::env::current_dir().unwrap();
        let vars = VARS.iter().map(|v| (*v, std::env::var_os(v))).collect();
        std::env::set_var("HOME", dir.path());
        std::env::set_var("XDG_CONFIG_HOME", dir.path().join(".config"));
        std::env::remove_var("RAIOS_POLICY_PATH");
        std::env::set_current_dir(dir.path()).unwrap();
        Self {
            dir,
            cwd,
            vars,
            _lock: lock,
        }
    }

    fn write(&self, path: &Path, content: &str) -> PathBuf {
        let path = self.dir.path().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, content).unwrap();
        path
    }
}

impl Drop for Sandbox {
    fn drop(&mut self) {
        let _ = std::env::set_current_dir(&self.cwd);
        for (name, value) in &self.vars {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}

fn active() -> PolicyConfig {
    PolicyConfig::try_load_default().expect("a policy always applies")
}

fn assert_denies_everything(policy: &PolicyConfig) {
    for tool in ["list_projects", "GetState", "SubmitJob", "anything"] {
        assert_eq!(policy.tool_action(tool), &PolicyAction::Deny, "{tool}");
    }
    assert!(!EgressFilter::from_policy(policy).is_allowed("https://github.com"));
    // A strict opt-in the unreadable file may have held must not silently lapse.
    assert!(policy
        .preflight
        .as_ref()
        .is_some_and(|p| p.enforce_before_run));
}

#[test]
fn a_policy_file_in_the_working_directory_is_ignored() {
    let sandbox = Sandbox::new();
    sandbox.write(Path::new("raios-policy.toml"), PERMISSIVE);

    assert_ne!(active().tool_action("SubmitJob"), &PolicyAction::Allow);
}

#[test]
fn without_a_file_the_built_in_rules_apply() {
    let _sandbox = Sandbox::new();
    let policy = active();

    for tool in [
        "list_projects",
        "GetState",
        "GetLogs",
        "CortexReindex",
        "RequestFileChange",
        "ApproveFileChange",
        "ApproveDiff",
        "RejectDiff",
    ] {
        assert_eq!(policy.tool_action(tool), &PolicyAction::Allow, "{tool}");
    }
    for tool in ["SubmitJob", "run_build", "git_commit", "anything"] {
        assert_eq!(policy.tool_action(tool), &PolicyAction::Confirm, "{tool}");
    }
}

#[test]
fn a_broken_file_denies_everything() {
    let sandbox = Sandbox::new();
    let file = sandbox.write(Path::new("custom.toml"), "[tools\n");
    std::env::set_var("RAIOS_POLICY_PATH", file);

    assert_denies_everything(&active());
}

#[test]
fn an_explicit_path_that_does_not_exist_denies_everything() {
    let sandbox = Sandbox::new();
    std::env::set_var("RAIOS_POLICY_PATH", sandbox.dir.path().join("nope.toml"));

    assert_denies_everything(&active());
}

#[test]
fn an_explicit_path_is_used() {
    let sandbox = Sandbox::new();
    let file = sandbox.write(Path::new("custom.toml"), PERMISSIVE);
    std::env::set_var("RAIOS_POLICY_PATH", file);

    assert_eq!(active().tool_action("SubmitJob"), &PolicyAction::Allow);
}

#[test]
fn the_file_change_boundary_takes_the_allowed_paths_of_the_policy() {
    let sandbox = Sandbox::new();
    let policy = PERMISSIVE.replace("allowed_paths = []", "allowed_paths = [\"/srv/a\"]");
    let file = sandbox.write(Path::new("custom.toml"), &policy);
    std::env::set_var("RAIOS_POLICY_PATH", file);
    std::env::set_var("RAIOS_DB_PATH", sandbox.dir.path().join("workspace.db"));

    let boundary = FileChangeBoundary::current(Path::new("/srv"));

    std::env::remove_var("RAIOS_DB_PATH");
    assert_eq!(boundary.allowed_paths, ["/srv/a"]);
}

// Only Linux lets a test redirect the config directory through the environment.
#[cfg(target_os = "linux")]
#[test]
fn the_file_in_the_config_directory_is_used_and_a_broken_one_denies() {
    let sandbox = Sandbox::new();
    let relative = Path::new(".config/raios/raios-policy.toml");

    sandbox.write(relative, PERMISSIVE);
    assert_eq!(active().tool_action("SubmitJob"), &PolicyAction::Allow);

    sandbox.write(relative, "not toml [");
    assert_denies_everything(&active());
}
