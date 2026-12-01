//! Where an approved file change may be written.

use super::sandbox::SandboxGuard;
use super::PolicyConfig;
use std::path::{Path, PathBuf};

pub struct FileChangeBoundary {
    pub workspace: PathBuf,
    pub blocked_paths: Vec<String>,
    pub allowed_paths: Vec<String>,
    pub project_roots: Vec<PathBuf>,
    pub home: Option<PathBuf>,
}

impl FileChangeBoundary {
    /// The boundary from the active policy and the registered projects.
    pub fn current(workspace: &Path) -> Self {
        let (policy, _) = PolicyConfig::load_active();
        let mut blocked_paths = policy.filesystem.blocked_paths;
        // A change must never reach the files that decide what is allowed.
        let own = [
            dirs::config_dir().map(|d| d.join("raios")),
            PolicyConfig::configured_path(),
        ];
        blocked_paths.extend(
            own.into_iter()
                .flatten()
                .map(|p| p.to_string_lossy().into_owned()),
        );
        let project_roots = crate::db::open_db()
            .and_then(|conn| crate::db::load_all_projects(&conn))
            .map(|rows| rows.into_iter().map(|r| PathBuf::from(r.path)).collect())
            .unwrap_or_default();
        Self {
            workspace: workspace.to_path_buf(),
            blocked_paths,
            allowed_paths: policy.filesystem.allowed_paths,
            project_roots,
            home: dirs::home_dir(),
        }
    }

    /// The resolved path to write to, or why the change is refused.
    pub fn check(&self, target: &Path) -> Result<PathBuf, String> {
        let resolved = SandboxGuard::new(self.workspace.clone())
            .with_blocked_paths(self.blocked_paths.clone())
            .with_allowed_paths(self.allowed_paths.clone())
            .check(target)
            .map_err(|e| e.to_string())?;
        // Git runs what `.git` holds (hooks, config), outside any agent sandbox.
        if resolved
            .components()
            .any(|c| c.as_os_str().eq_ignore_ascii_case(".git"))
        {
            return Err(format!(
                "Access Denied: {target:?} is inside a .git directory"
            ));
        }
        if !self
            .project_roots
            .iter()
            .any(|root| self.grants(root, &resolved))
        {
            return Err(format!(
                "Access Denied: {target:?} is not inside a registered project"
            ));
        }
        Ok(resolved)
    }

    /// Any local client may register a project, so a root that covers the home
    /// directory or lies in one of its dot directories grants nothing.
    fn grants(&self, root: &Path, resolved: &Path) -> bool {
        let Ok(root) = root.canonicalize() else {
            return false;
        };
        if let Some(home) = self.home.as_ref().and_then(|h| h.canonicalize().ok()) {
            let hidden = root.strip_prefix(&home).is_ok_and(|rest| {
                rest.components()
                    .any(|c| c.as_os_str().to_string_lossy().starts_with('.'))
            });
            if home.starts_with(&root) || hidden {
                return false;
            }
        }
        resolved.starts_with(&root)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `<tmp>/ws` is the workspace, with one registered project `ws/app`.
    fn setup() -> (tempfile::TempDir, FileChangeBoundary) {
        let tmp = tempfile::tempdir().unwrap();
        for dir in ["home", "ws/app/.git/hooks", "ws/other", "ws/app/secret"] {
            std::fs::create_dir_all(tmp.path().join(dir)).unwrap();
        }
        let boundary = FileChangeBoundary {
            workspace: tmp.path().to_path_buf(),
            blocked_paths: vec![tmp
                .path()
                .join("ws/app/secret")
                .to_string_lossy()
                .into_owned()],
            allowed_paths: vec![],
            project_roots: vec![tmp.path().join("ws/app")],
            home: Some(tmp.path().join("home")),
        };
        (tmp, boundary)
    }

    #[test]
    fn a_file_in_a_registered_project_is_allowed() {
        let (tmp, boundary) = setup();
        assert!(boundary.check(&tmp.path().join("ws/app/new.txt")).is_ok());
    }

    #[test]
    fn a_file_outside_every_registered_project_is_refused() {
        let (tmp, boundary) = setup();
        for path in ["ws/other/new.txt", "ws/new.txt", "ws/app/../other/new.txt"] {
            assert!(boundary.check(&tmp.path().join(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn blocked_paths_and_git_directories_are_refused() {
        let (tmp, boundary) = setup();
        for path in [
            "ws/app/secret/key",
            "ws/app/.git/hooks/pre-commit",
            "ws/app/.GIT/config",
        ] {
            assert!(boundary.check(&tmp.path().join(path)).is_err(), "{path}");
        }
    }

    #[test]
    fn allowed_paths_limit_file_changes() {
        let (tmp, mut boundary) = setup();
        std::fs::create_dir_all(tmp.path().join("ws/app/docs")).unwrap();
        boundary.allowed_paths = vec![tmp
            .path()
            .join("ws/app/docs")
            .to_string_lossy()
            .into_owned()];

        assert!(boundary
            .check(&tmp.path().join("ws/app/docs/new.md"))
            .is_ok());
        assert!(boundary.check(&tmp.path().join("ws/app/new.txt")).is_err());
    }

    #[test]
    fn a_project_that_covers_the_home_directory_grants_nothing() {
        let (tmp, mut boundary) = setup();
        for root in [tmp.path().to_path_buf(), tmp.path().join("home")] {
            boundary.project_roots = vec![root.clone()];
            let target = tmp.path().join("home/.profile");
            assert!(boundary.check(&target).is_err(), "{root:?}");
        }
    }

    #[test]
    fn a_project_inside_a_hidden_home_directory_grants_nothing() {
        let (tmp, mut boundary) = setup();
        let hidden = tmp.path().join("home/.config/autostart");
        std::fs::create_dir_all(&hidden).unwrap();
        boundary.project_roots = vec![hidden.clone()];

        assert!(boundary.check(&hidden.join("x.desktop")).is_err());
    }

    #[test]
    fn the_current_boundary_protects_raios_settings_and_lists_projects() {
        let _db = crate::test_support::IsolatedDb::new();
        let conn = crate::db::open_db().unwrap();
        crate::db::upsert_project(
            &conn,
            "app",
            "test",
            "/srv/app",
            None,
            "beklemede",
            None,
            None,
            None,
            None,
        )
        .unwrap();

        let boundary = FileChangeBoundary::current(Path::new("/srv"));

        let settings = dirs::config_dir().unwrap().join("raios");
        assert!(boundary
            .blocked_paths
            .contains(&settings.to_string_lossy().into_owned()));
        assert_eq!(boundary.project_roots, [PathBuf::from("/srv/app")]);
    }
}
