//! A private HOME, config and workspace with one registered project, for tests
//! of code that writes approved file changes.

use raios_core::test_support::IsolatedDb;
use std::ffi::OsString;
use std::path::PathBuf;

const VARS: [&str; 3] = ["HOME", "XDG_CONFIG_HOME", "RAIOS_POLICY_PATH"];

pub(crate) struct TestWorkspace {
    /// The configured workspace root.
    pub root: PathBuf,
    /// The only registered project, inside `root`.
    pub project: PathBuf,
    saved: Vec<(&'static str, Option<OsString>)>,
    _db: IsolatedDb,
    _dir: tempfile::TempDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl TestWorkspace {
    pub fn new() -> Self {
        let lock = crate::TEST_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let root = dir.path().join("ws");
        let project = root.join("app");
        let config = home.join(".config/raios");
        std::fs::create_dir_all(&config).unwrap();
        std::fs::create_dir_all(&project).unwrap();
        std::fs::write(
            config.join("config.toml"),
            format!("dev_ops_path = '{}'\n", root.display()),
        )
        .unwrap();
        let saved = VARS.map(|v| (v, std::env::var_os(v))).to_vec();
        std::env::set_var("HOME", &home);
        std::env::set_var("XDG_CONFIG_HOME", home.join(".config"));
        std::env::remove_var("RAIOS_POLICY_PATH");
        let db = IsolatedDb::new();
        let conn = raios_core::db::open_db().unwrap();
        let path = project.to_string_lossy();
        raios_core::db::upsert_project(
            &conn, "app", "test", &path, None, "active", None, None, None, None,
        )
        .unwrap();
        Self {
            root,
            project,
            saved,
            _db: db,
            _dir: dir,
            _lock: lock,
        }
    }
}

impl Drop for TestWorkspace {
    fn drop(&mut self) {
        for (name, value) in &self.saved {
            match value {
                Some(v) => std::env::set_var(name, v),
                None => std::env::remove_var(name),
            }
        }
    }
}
