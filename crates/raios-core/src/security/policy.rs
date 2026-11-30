use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

use raios_core::security::quarantine::QuarantineConfig;
use raios_core::security::rate_limiter::RateLimitConfig;

/// Environment variable naming a policy file outside the config directory.
pub const POLICY_PATH_ENV: &str = "RAIOS_POLICY_PATH";

/// The rules that apply when the user has no policy file.
const BUILT_IN_POLICY: &str = include_str!("../../../../raios-policy.toml");

/// Where the policy in force came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PolicySource {
    File(PathBuf),
    BuiltIn,
    Invalid { path: PathBuf, error: String },
}

// ─── Config Schema ────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PolicyConfig {
    pub server: Option<ServerPolicy>,
    pub filesystem: FilesystemPolicy,
    pub tools: ToolsPolicy,
    /// Optional agent-run preflight gate. Absent means disabled so older
    /// policy files continue to behave exactly as before.
    pub preflight: Option<PreflightPolicy>,
    /// Optional egress (network) filtering rules
    pub egress: Option<EgressPolicy>,
    /// Optional rate limiting rules (Phase 13)
    pub rate_limits: Option<RateLimitConfig>,
    /// Optional quarantine rules (Phase 14)
    pub quarantine: Option<QuarantineConfig>,
    /// Optional scriptable lifecycle hooks
    pub hooks: Option<HooksPolicy>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct HooksPolicy {
    pub pre_tool_call: Option<String>,
    pub run_start: Option<String>,
    pub run_end: Option<String>,
    pub handoff_sent: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerPolicy {
    pub http_port: Option<u16>,
    /// Optional hub (remote access) configuration
    pub hub: Option<HubPolicy>,
}

/// Controls how the Cortex Hub exposes its ports to the network.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HubPolicy {
    /// "localhost" (default) | "tailscale" | "all"
    #[serde(default = "HubPolicy::default_bind_mode")]
    pub bind_mode: String,
    /// Trusted CIDR for remote clients (default: Tailscale range 100.64.0.0/10)
    #[serde(default = "HubPolicy::default_trusted_cidr")]
    pub trusted_cidr: String,
    /// SHA-256 hex hash of the remote API key (never store the key in plaintext)
    pub api_key_hash: Option<String>,
    /// Set to true only when this server sits behind a same-host reverse
    /// proxy (nginx, Caddy, Cloudflare Tunnel, etc). When true, the HTTP
    /// auth middleware trusts the leftmost `X-Forwarded-For` address as the
    /// real client IP instead of the raw TCP peer — otherwise every
    /// proxied request looks like it came from localhost and silently
    /// gets checked against the session token instead of the API key.
    /// Only honored when the direct TCP peer is itself loopback, so a
    /// remote attacker can't spoof this header to impersonate a proxy.
    #[serde(default)]
    pub trusted_proxy: bool,
    /// Allowed CORS Origins for browser-based API access (default: ["http://localhost:5173", "http://127.0.0.1:5173"])
    #[serde(default = "HubPolicy::default_cors_allowed_origins")]
    pub cors_allowed_origins: Vec<String>,
}

impl HubPolicy {
    fn default_bind_mode() -> String {
        "localhost".into()
    }
    fn default_trusted_cidr() -> String {
        "100.64.0.0/10".into()
    }
    fn default_cors_allowed_origins() -> Vec<String> {
        vec![
            "http://localhost:5173".into(),
            "http://127.0.0.1:5173".into(),
        ]
    }
}

impl Default for HubPolicy {
    fn default() -> Self {
        Self {
            bind_mode: Self::default_bind_mode(),
            trusted_cidr: Self::default_trusted_cidr(),
            api_key_hash: None,
            trusted_proxy: false,
            cors_allowed_origins: Self::default_cors_allowed_origins(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EgressPolicy {
    pub enabled: bool,
    pub deny_all: Option<bool>,
    pub allowed_domains: Vec<String>,
    pub blocked_domains: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilesystemPolicy {
    pub enforce_sandbox: bool,
    pub allowed_paths: Vec<String>,
    pub blocked_paths: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PolicyAction {
    Allow,
    Deny,
    Confirm,
}

impl PolicyAction {
    pub fn as_str(&self) -> &'static str {
        match self {
            PolicyAction::Allow => "allow",
            PolicyAction::Deny => "deny",
            PolicyAction::Confirm => "confirm",
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolsPolicy {
    pub default_action: PolicyAction,
    /// No rules beyond `default_action` is a completely valid policy — an
    /// absent list shouldn't force every minimal `[tools]` block to spell
    /// out `rules = []`.
    #[serde(default)]
    pub rules: Vec<ToolRule>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PreflightPolicy {
    pub enforce_before_run: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolRule {
    pub name: String,
    pub action: PolicyAction,
    /// Optional explicit capability declaration for this tool, overriding the
    /// built-in default from `security::capabilities::default_for`. Absent by
    /// default so existing `raios-policy.toml` files keep working unchanged.
    #[serde(default)]
    pub capabilities: Option<ToolCapabilities>,
}

/// Declares what a tool is allowed to touch — filesystem paths (as glob
/// patterns), network domains, and whether it may spawn subprocesses.
///
/// This is a *capability* grant, not a rule action: even an `Allow`-ed tool
/// with no declared capability cannot smuggle in a filesystem or network
/// access it never asked for ("no ambient authority"). See
/// `security::capabilities` for enforcement and the built-in default map.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct ToolCapabilities {
    /// Glob patterns for paths this tool may read. `["*"]` means "whatever
    /// path the tool resolves for itself" (used by portfolio tools that
    /// operate on a caller-supplied project path rather than a fixed root).
    #[serde(default)]
    pub fs_read: Vec<String>,
    /// Glob patterns for paths this tool may write.
    #[serde(default)]
    pub fs_write: Vec<String>,
    /// Domains this tool may connect to (checked against the egress policy).
    #[serde(default)]
    pub network: Vec<String>,
    /// Whether this tool is expected to spawn subprocesses (cargo, git, …).
    /// Declarative only today — surfaced via `raios policy caps` for
    /// visibility, not yet enforced at a process-spawn chokepoint.
    #[serde(default)]
    pub exec: bool,
}

// ─── Load & Query ─────────────────────────────────────────────────────────────

impl PolicyConfig {
    pub fn load_from_file(path: &Path) -> Result<Self> {
        let content = std::fs::read_to_string(path)
            .map_err(|e| anyhow!("Failed to read policy file {:?}: {}", path, e))?;
        let config: PolicyConfig = toml::from_str(&content)
            .map_err(|e| anyhow!("Failed to parse policy TOML {:?}: {}", path, e))?;
        Ok(config)
    }

    /// Returns the resolved policy action for the given tool name.
    pub fn tool_action(&self, tool_name: &str) -> &PolicyAction {
        self.tools
            .rules
            .iter()
            .find(|r| r.name == tool_name)
            .map(|r| &r.action)
            .unwrap_or(&self.tools.default_action)
    }

    /// Returns `Ok(())` if the tool is allowed, `Err(...)` if denied,
    /// or `Err(...)` containing "confirm:" prefix if user confirmation is needed.
    pub fn validate_tool_call(&self, tool_name: &str) -> Result<()> {
        match self.tool_action(tool_name) {
            PolicyAction::Allow => Ok(()),
            PolicyAction::Deny => Err(anyhow!(
                "Policy Denied: tool '{}' is blocked by security policy",
                tool_name
            )),
            PolicyAction::Confirm => Err(anyhow!(
                "confirm:Policy requires user confirmation before running tool '{}'",
                tool_name
            )),
        }
    }

    /// Validates tool call against TOML policy action AND executes pre_tool_call hook if configured and allowed.
    pub fn validate_tool_call_with_hook(
        &self,
        tool_name: &str,
        payload: Option<super::hooks::HookPayload>,
    ) -> Result<()> {
        self.validate_tool_call(tool_name)?;

        if let Some(h) = &self.hooks {
            if let Some(script) = &h.pre_tool_call {
                let default_payload = super::hooks::HookPayload {
                    hook: "pre_tool_call".into(),
                    tool_name: Some(tool_name.into()),
                    args_json: None,
                    project: None,
                    agent: None,
                    timestamp: chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string(),
                };
                let p = payload.as_ref().unwrap_or(&default_payload);
                if let super::hooks::HookOutcome::Blocked { reason } =
                    super::hooks::run_hook("pre_tool_call", script, p)
                {
                    return Err(anyhow!("Hook Blocked pre_tool_call: {}", reason));
                }
            }
        }

        Ok(())
    }

    /// Returns `true` if this tool needs interactive confirmation.
    pub fn needs_confirmation(&self, tool_name: &str) -> bool {
        matches!(self.tool_action(tool_name), PolicyAction::Confirm)
    }

    /// The policy in force, wrapped for callers that treat policy as optional.
    /// It is always `Some`: see [`Self::load_active`].
    pub fn try_load_default() -> Option<Self> {
        Some(Self::load_active().0)
    }

    /// The policy in force and where it came from.
    ///
    /// Only `RAIOS_POLICY_PATH` or the user's config directory are read, never
    /// the working directory: that content belongs to whoever wrote the project.
    /// Without a file the shipped rules apply; a file that cannot be used denies
    /// everything, so a typo can never widen access.
    pub fn load_active() -> (Self, PolicySource) {
        let explicit = std::env::var_os(POLICY_PATH_ENV).is_some();
        let Some(path) = Self::configured_path() else {
            return (Self::built_in(), PolicySource::BuiltIn);
        };
        let missing = matches!(
            std::fs::symlink_metadata(&path),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound
        );
        if missing && !explicit {
            return (Self::built_in(), PolicySource::BuiltIn);
        }
        match Self::load_from_file(&path) {
            Ok(config) => (config, PolicySource::File(path)),
            Err(error) => {
                // The parser's message quotes file content, so only the path is logged.
                eprintln!(
                    "[raios] security policy {} cannot be used; denying everything. \
                     Run `raios policy show` for the reason.",
                    path.display()
                );
                let error = error.to_string();
                (Self::deny_all(), PolicySource::Invalid { path, error })
            }
        }
    }

    /// Where the user's policy file belongs, whether or not it exists yet.
    pub fn configured_path() -> Option<PathBuf> {
        match std::env::var_os(POLICY_PATH_ENV) {
            Some(path) => Some(path.into()),
            None => Some(dirs::config_dir()?.join("raios").join("raios-policy.toml")),
        }
    }

    /// The policy file in use, if one is — `raios policy suggest --apply`
    /// appends to this file.
    pub fn default_path() -> Option<PathBuf> {
        match Self::load_active().1 {
            PolicySource::File(path) => Some(path),
            PolicySource::BuiltIn | PolicySource::Invalid { .. } => None,
        }
    }

    fn built_in() -> Self {
        toml::from_str(BUILT_IN_POLICY).expect("the shipped raios-policy.toml parses")
    }

    fn deny_all() -> Self {
        Self {
            server: None,
            filesystem: Self::built_in().filesystem,
            tools: ToolsPolicy {
                default_action: PolicyAction::Deny,
                rules: vec![],
            },
            preflight: Some(PreflightPolicy {
                enforce_before_run: true,
            }),
            egress: Some(EgressPolicy {
                enabled: true,
                deny_all: Some(true),
                allowed_domains: vec![],
                blocked_domains: vec![],
            }),
            rate_limits: None,
            quarantine: None,
            hooks: None,
        }
    }
}

// ─── Tests ───────────────────────────────────────────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::TempDir;

    fn write_policy(tmp: &TempDir, content: &str) -> std::path::PathBuf {
        let path = tmp.path().join("raios-policy.toml");
        fs::write(&path, content).unwrap();
        path
    }

    const SAMPLE_TOML: &str = r#"
[server]
http_port = 42071

[filesystem]
enforce_sandbox = true
allowed_paths = []
blocked_paths = ["C:/Users/example/.ssh"]

[tools]
default_action = "confirm"

[[tools.rules]]
name = "list_projects"
action = "allow"

[[tools.rules]]
name = "run_build"
action = "deny"
"#;

    #[test]
    fn load_and_query_allow() {
        let tmp = TempDir::new().unwrap();
        let path = write_policy(&tmp, SAMPLE_TOML);
        let config = PolicyConfig::load_from_file(&path).unwrap();
        assert_eq!(config.tool_action("list_projects"), &PolicyAction::Allow);
        assert!(config.validate_tool_call("list_projects").is_ok());
    }

    #[test]
    fn load_and_query_deny() {
        let tmp = TempDir::new().unwrap();
        let path = write_policy(&tmp, SAMPLE_TOML);
        let config = PolicyConfig::load_from_file(&path).unwrap();
        assert_eq!(config.tool_action("run_build"), &PolicyAction::Deny);
        let err = config.validate_tool_call("run_build").unwrap_err();
        assert!(err.to_string().contains("Policy Denied"));
    }

    #[test]
    fn unknown_tool_falls_back_to_default_confirm() {
        let tmp = TempDir::new().unwrap();
        let path = write_policy(&tmp, SAMPLE_TOML);
        let config = PolicyConfig::load_from_file(&path).unwrap();
        assert_eq!(config.tool_action("get_stats"), &PolicyAction::Confirm);
        assert!(config.needs_confirmation("get_stats"));
        let err = config.validate_tool_call("get_stats").unwrap_err();
        assert!(err.to_string().starts_with("confirm:"));
    }

    #[test]
    fn filesystem_policy_fields_load_correctly() {
        let tmp = TempDir::new().unwrap();
        let path = write_policy(&tmp, SAMPLE_TOML);
        let config = PolicyConfig::load_from_file(&path).unwrap();
        assert!(config.filesystem.enforce_sandbox);
        assert!(config
            .filesystem
            .blocked_paths
            .contains(&"C:/Users/example/.ssh".to_string()));
    }

    #[test]
    fn hub_trusted_proxy_defaults_to_false_when_absent() {
        assert!(!HubPolicy::default().trusted_proxy);

        let tmp = TempDir::new().unwrap();
        let toml = format!("{SAMPLE_TOML}\n[server.hub]\nbind_mode = \"all\"\n");
        let path = write_policy(&tmp, &toml);
        let config = PolicyConfig::load_from_file(&path).unwrap();
        assert!(!config.server.unwrap().hub.unwrap().trusted_proxy);
    }

    #[test]
    fn hub_trusted_proxy_can_be_enabled_explicitly() {
        let tmp = TempDir::new().unwrap();
        let toml =
            format!("{SAMPLE_TOML}\n[server.hub]\nbind_mode = \"all\"\ntrusted_proxy = true\n");
        let path = write_policy(&tmp, &toml);
        let config = PolicyConfig::load_from_file(&path).unwrap();
        assert!(config.server.unwrap().hub.unwrap().trusted_proxy);
    }

    /// README's "Phase 2 — Policy Manager" example is the first thing a new
    /// user copies into their own raios-policy.toml. It previously used
    /// `default = "allow"` (real field: `default_action`) and `tool = "..."`
    /// with a `path_glob` (real field: `name`; no path_glob rule action
    /// exists at all) — a config built from that example silently failed to
    /// parse. This test extracts the actual fenced example from README.md
    /// and parses it against the real schema, so a future doc/schema drift
    /// fails CI instead of only being found by a user's broken config.
    /// The README's policy examples, put together, must be a file the loader
    /// accepts: a rejected file denies everything.
    #[test]
    fn readme_security_examples_form_a_loadable_policy() {
        let readme_path = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../README.md");
        let content =
            std::fs::read_to_string(&readme_path).expect("README.md should exist at repo root");
        let section = content
            .split("### Phase 1 — Filesystem Jail")
            .nth(1)
            .expect("README heading 'Phase 1 — Filesystem Jail' missing")
            .split("### Redaction Engine")
            .next()
            .unwrap();
        let example: String = section
            .split("```toml")
            .skip(1)
            .map(|rest| rest.split("```").next().expect("unterminated toml fence"))
            .collect();

        let parsed: PolicyConfig = toml::from_str(&example).unwrap_or_else(|e| {
            panic!("README policy examples are not a loadable policy: {e}\n{example}")
        });
        assert!(parsed.filesystem.enforce_sandbox);
        assert_eq!(parsed.tools.default_action, PolicyAction::Confirm);
        assert!(parsed.egress.is_some_and(|e| e.enabled));
    }
}
