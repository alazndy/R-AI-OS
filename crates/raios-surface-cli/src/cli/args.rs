use super::action_types::*;
use clap::{Parser, Subcommand};
use std::path::PathBuf;

// ─── CLI types ────────────────────────────────────────────────────────────────

#[derive(Parser)]
#[command(
    name = "raios",
    about = "AI OS Terminal Control Center — Rust Edition",
    version
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,
    #[arg(short, long, global = true)]
    pub json: bool,
    /// Quick scan of the current directory for refactor candidates
    #[arg(long)]
    pub refactor: bool,
    /// Connect TUI to a remote R-AI-OS Hub (e.g. 100.x.x.x or cortex.ts.net)
    #[arg(long, global = true)]
    pub remote: Option<String>,
}

#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
pub enum HookEvent {
    UserPrompt,
    PostTool,
}

#[derive(Subcommand)]
pub enum HandoffsCmd {
    /// List handoffs across projects (removed records require --all).
    List {
        #[arg(long)]
        all: bool,
        /// Project name or absolute directory.
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short = 'n', long, default_value = "30", value_parser = clap::value_parser!(u32).range(1..=20000))]
        top: u32,
    },
    /// Confirm that the handoff work is completed.
    Done { id: String },
    /// Remove a handoff from the queue and default list, preserving its history.
    Remove { id: String },
    /// Claude Code hook: announce a handoff waiting for this session.
    Hook {
        /// Hook event: `user-prompt` prints text, `post-tool` prints `additionalContext` JSON.
        #[arg(long, value_enum, default_value = "user-prompt")]
        event: HookEvent,
    },
    /// Deliver a waiting handoff into this `raios run` session.
    Take { id: String },
}

#[derive(Subcommand)]
pub enum PlanCmd {
    /// Import a plan or spec markdown file as tasks. Safe to repeat.
    Import { file: String },
    /// List tracked plan files with their counts, most open work first.
    List,
    /// List old plan files nobody tracks that still have open boxes. Imports nothing.
    Scan {
        /// A plan counts as old at this age in days.
        #[arg(long, default_value_t = 14)]
        older_than_days: u64,
    },
    /// Show the tasks of one tracked plan file.
    Show { file: String },
    /// Mark every not-yet-started task of a plan as completed (or cancelled) and tick the boxes
    /// in the file. Tasks a session works on are left alone. Shows a preview unless `--apply`.
    Close {
        file: String,
        /// Close as cancelled instead of completed.
        #[arg(long)]
        cancelled: bool,
        /// Evidence or reason, kept with the tasks. Say how you know the work is done.
        #[arg(long)]
        summary: Option<String>,
        #[arg(long)]
        apply: bool,
    },
    /// Remove never-started tasks of plan files that have not changed for a while.
    /// Shows what would go; nothing is deleted without `--apply`.
    Prune {
        /// A plan file counts as stale when it is older than this many days (or gone).
        #[arg(long, default_value_t = 14)]
        older_than_days: u64,
        #[arg(long)]
        apply: bool,
    },
}

#[derive(Subcommand)]
pub enum TasksCmd {
    /// List ready tasks, best first.
    Next {
        /// Project name or absolute directory.
        #[arg(short, long)]
        project: Option<String>,
    },
    /// Take a ready task atomically. Without an id, take the best ready task.
    Claim {
        id: Option<String>,
        /// Record the claim as a subagent of the current session.
        #[arg(long)]
        subagent: bool,
    },
    /// Create a real task for unplanned work.
    Add {
        title: String,
        /// Move the current run's work onto the new task.
        #[arg(long)]
        attach: bool,
    },
    /// Show open tasks as a tree. Unplanned work is marked.
    List {
        #[arg(short, long)]
        project: Option<String>,
        #[arg(long)]
        all: bool,
        /// Also show tasks of a plan file that is a copy of one tracked in another git worktree.
        #[arg(long)]
        copies: bool,
    },
    /// Give a task back to ready at once.
    Release { id: String },
    /// Cancel a task. The box in its plan file is marked cancelled too. A task a session is
    /// working on needs `--force`.
    Cancel {
        id: String,
        /// Also cancel a task a session holds; that session's run is closed.
        #[arg(long)]
        force: bool,
        /// Why it was cancelled; kept with the task.
        #[arg(long)]
        note: Option<String>,
    },
    /// Delete a task that belongs to no plan file (unplanned work). A plan task is refused: it
    /// would return at the next import, so cancel it instead.
    Rm { id: String },
    /// Hand a ready task to another session or subagent.
    Dispatch {
        id: String,
        #[arg(long)]
        agent: Option<String>,
        /// `session` (default) or `subagent`.
        #[arg(long = "as", default_value = "session")]
        target: String,
        /// Run in an isolated git worktree through `raios swarm`.
        #[arg(long)]
        worktree: bool,
        /// Show what would run, start nothing.
        #[arg(long)]
        dry_run: bool,
    },
}

#[derive(Subcommand)]
pub enum InstinctCmd {
    /// Add a rule manually to global instincts + project memory.md
    Add {
        rule: String,
        #[arg(short, long)]
        path: Option<PathBuf>,
    },
    /// List all instincts (global + current project)
    List {
        /// Project path or name (optional)
        path: Option<PathBuf>,
    },
    /// Suggest instincts from health analysis with interactive approval
    Suggest { project: Option<String> },
}

#[derive(Subcommand)]
pub enum DbCmd {
    /// Preview contracts whose parent task no longer exists.
    RepairOrphanContracts {
        /// Detach missing task references without deleting contracts (default: preview).
        #[arg(long)]
        apply: bool,
    },
    /// Preview proven-dead wrapper sessions (no age-based cancellation).
    ReconcileSessions {
        /// Close the reported task/run pairs transactionally with audit events.
        #[arg(long)]
        apply: bool,
        /// Also inspect untracked legacy rows from well before the current boot.
        #[arg(long)]
        include_legacy: bool,
    },
    /// Preview globally stale/ineligible BM25 and trigram cache rows.
    PruneSearch {
        /// Delete the reported cache rows transactionally (default: read-only).
        #[arg(long)]
        apply: bool,
    },
    /// Preview deduplication of BM25 snippets into per-line storage.
    NormalizeBm25 {
        /// Convert transactionally; requires a backup and updated CLI/daemon readers.
        #[arg(long)]
        apply: bool,
    },
    /// Run a read-only integrity and storage check against workspace.db.
    Check {
        /// Run SQLite's exhaustive integrity_check instead of quick_check.
        #[arg(long)]
        full: bool,
    },
    /// Create an online, integrity-checked snapshot while aiosd remains live.
    Backup {
        /// Number of managed snapshots to retain (1..=10).
        #[arg(long, default_value_t = raios_core::db::DEFAULT_SNAPSHOT_RETENTION)]
        keep: usize,
    },
    /// Checkpoint committed WAL frames into the main database.
    Checkpoint {
        /// Also truncate the WAL file after a successful checkpoint.
        #[arg(long)]
        truncate: bool,
    },
    /// Install and enable the daily workspace.db backup user timer (units generated from live values)
    BackupTimerInstall,
    /// Stop and remove the workspace.db backup timer; the database and snapshots are retained
    BackupTimerUninstall,
}

#[derive(Subcommand)]
pub enum Commands {
    /// Print master rule files
    Rules { name: Option<String> },
    /// Semantic search or print project memory.md files
    Memory {
        project: Option<String>,
        #[arg(short, long)]
        query: Option<String>,
        #[arg(short = 'n', long, default_value = "5")]
        top: usize,
    },
    /// Print mempalace.yaml
    Mempalace,
    /// List all projects with memory.md
    Projects,
    /// List agent config files and their status
    Agents,
    /// View any known file by name or path
    View { name: String },
    /// Run discovery engine to find new projects
    Discover,
    /// Get health report for a project (dirty, compliance, etc.)
    Health { project: Option<String> },
    /// Check or back up the shared workspace database.
    Db {
        #[command(subcommand)]
        command: DbCmd,
    },
    /// Tiered health check for a provider or agent
    Doctor {
        /// Provider/agent name (e.g. claude, codex, opencode, agy)
        agent: String,
        /// Maximum tier to test (offline, auth, full)
        #[arg(short, long)]
        tier: Option<String>,
    },
    /// Print current version
    Version,
    /// Run as MCP server (stdio transport)
    #[command(name = "mcp-server")]
    McpServer,
    /// Run an agent as a child process with execution proxy
    Run {
        agent: String,
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short, long)]
        timeout: Option<u64>,
        /// Pending handoff decision (auto asks in a terminal; headless auto accepts)
        #[arg(long, default_value = "auto", value_parser = ["auto", "accept", "reject", "complete", "defer"])]
        handoff: String,
        /// Human-readable session name (up to 120 characters)
        #[arg(long)]
        name: Option<String>,
        /// Current work description (up to 2000 characters; secrets rejected)
        #[arg(long)]
        work: Option<String>,
        /// Extra flags forwarded verbatim to the agent binary (e.g. --model opus --print "hi")
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        extra: Vec<String>,
    },
    /// Record an explicit interactive note for the current wrapper child session.
    #[command(name = "wrapper-note")]
    WrapperNote {
        /// User decision or progress note (1..=500 characters; secrets rejected)
        note: String,
    },
    /// Commit dirty projects in bulk (optionally push)
    Commit {
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short, long)]
        message: Option<String>,
        #[arg(long)]
        push: bool,
        #[arg(long)]
        dry_run: bool,
    },
    /// Show workspace portfolio statistics
    Stats,
    /// Sync the Obsidian vault from current raios project data. Every run
    /// FULLY REGENERATES project notes, category MOCs, and the root index —
    /// any manual edits made directly inside a vault note will be
    /// overwritten on the next sync. Notes for projects that vanish or
    /// change status are NOT pruned — they persist as orphans (category
    /// MOCs are always fully rewritten, so they never link to them, but
    /// the note files themselves remain on disk until removed by hand).
    ObsidianSync {
        /// Vault path (default: ~/Obsidian)
        #[arg(long)]
        vault: Option<String>,
        /// Preview what would be written without touching disk.
        #[arg(long)]
        dry_run: bool,
    },
    /// Search the current project (Semantic + BM25). Pass --dir to scan a different directory fully.
    Search {
        query: String,
        #[arg(short, long, default_value = "8")]
        top_k: usize,
        #[arg(long)]
        reindex: bool,
        /// Directory to scan (defaults to the current working directory)
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
    },
    /// Exact/regex search over the trigram index (grep-equivalent, exhaustive within scope)
    Locate {
        pattern: String,
        /// Directory to scan (defaults to the current working directory)
        #[arg(long)]
        dir: Option<std::path::PathBuf>,
        #[arg(short = 'i', long)]
        ignore_case: bool,
        #[arg(long)]
        reindex: bool,
    },
    /// Scan dependency licenses for copyleft (GPL/AGPL/LGPL) and unknown licenses
    License {
        /// Project name or path (omit for current directory)
        project: Option<String>,
    },
    /// Run Google Lighthouse web audit on a URL
    Audit {
        /// URL to audit (e.g. https://example.com)
        url: String,
        /// Fail if any score is below this threshold (0-100)
        #[arg(short, long)]
        threshold: Option<u8>,
    },
    /// Run OWASP security scan — pass a path or project name, or omit for all projects
    Security {
        /// Project name filter or absolute path (omit to scan all)
        target: Option<String>,
        #[arg(long)]
        full: bool,
        #[arg(short, long)]
        watch: bool,
    },
    /// Scan source files for refactor candidates (large files, risky patterns, deep nesting)
    Refactor {
        /// Project name or absolute path (omit for current directory)
        target: Option<String>,
        /// Default line count threshold for HIGH severity (default: 500)
        #[arg(long, default_value_t = 500)]
        high_lines: usize,
        /// Default line count threshold for MEDIUM severity (default: 300)
        #[arg(long, default_value_t = 300)]
        medium_lines: usize,
        /// Default risky-pattern count for HIGH severity (default: 10)
        #[arg(long, default_value_t = 10)]
        high_unwrap: usize,
        /// Default risky-pattern count for MEDIUM severity (default: 5)
        #[arg(long, default_value_t = 5)]
        medium_unwrap: usize,
        /// Default nesting depth threshold for HIGH severity (default: 10)
        #[arg(long, default_value_t = 10)]
        high_nesting: usize,
        /// Default nesting depth threshold for MEDIUM severity (default: 8)
        #[arg(long, default_value_t = 8)]
        medium_nesting: usize,
        /// Per-extension threshold overrides as JSON, e.g. '{"rs":{"high_lines":600},"kt":{"high_lines":800}}'
        #[arg(long)]
        ext_config: Option<String>,
    },
    /// Scaffold a new project following MASTER.md rules
    New {
        name: String,
        #[arg(short, long, default_value = "")]
        category: String,
        #[arg(long)]
        github: bool,
        #[arg(long)]
        no_vault: bool,
    },
    /// Automatically route a task to the best specialist agent
    Task {
        description: String,
        #[arg(short, long)]
        project: Option<String>,
        #[arg(short, long)]
        agent: Option<String>,
    },
    /// Atomically hand a task off to another agent via the control plane (no STATE.json)
    Handoff {
        /// Target agent identity
        #[arg(long, required_unless_present = "to_session")]
        to: Option<HandoffTarget>,
        /// Run id of one running session (`RUN` in `raios sessions --active`) that must receive it.
        #[arg(long, conflicts_with_all = ["to", "account", "run"])]
        to_session: Option<String>,
        /// Outcome of the work being handed off
        #[arg(long)]
        status: HandoffStatus,
        /// Verbatim context for the next agent — no filler. Mutually exclusive
        /// with --report; either one is required.
        #[arg(long)]
        msg: Option<String>,
        /// Path to a JSON file with a structured HandoffReport (findings,
        /// evidence, edge_cases_considered, open_questions, confidence,
        /// what_i_did_not_check) instead of a bare --msg string.
        #[arg(long)]
        report: Option<PathBuf>,
        #[arg(short, long)]
        project: Option<String>,
        /// Start the receiving agent immediately in this project after recording the handoff
        #[arg(long, conflicts_with = "json")]
        run: bool,
        /// Claude account that must receive it (`default` for ~/.claude, `work` for ~/.claude-work).
        #[arg(long, conflicts_with = "run")]
        account: Option<String>,
    },
    /// List handoffs, confirm completed work, or remove queued handoffs.
    Handoffs {
        #[command(subcommand)]
        command: HandoffsCmd,
    },
    /// Import plan files as tasks.
    Plan {
        #[command(subcommand)]
        command: PlanCmd,
    },
    /// Track plan tasks: take ready work, add unplanned work, dispatch to other agents.
    Tasks {
        #[command(subcommand)]
        command: TasksCmd,
    },
    /// Inject a message into a currently-running, daemon-spawned agent
    /// session (best-effort — does not know if the target is mid-turn).
    Steer {
        /// The agent process id (UUID) reported by `raios agents`/`raios sessions`.
        agent_id: String,
        /// The message to inject, as if typed into the agent's session.
        message: String,
    },
    /// Install/enable the tools, Claude Code marketplaces/plugins, and
    /// rule-sync repos configured under [bootstrap] in config.toml
    Bootstrap {
        /// Print the plan and exit without making any changes
        #[arg(long)]
        dry_run: bool,
        /// Skip the confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },
    /// Bump project version (semver) and optionally update CHANGELOG
    VersionBump {
        level: String,
        project: Option<String>,
        #[arg(long)]
        changelog: bool,
        #[arg(long)]
        tag: bool,
    },
    /// Show current version and changelog since last tag
    VersionInfo { project: Option<String> },
    /// Analyze disk usage of a project or all projects
    Disk { project: Option<String> },
    /// Remove build artifacts (target/, node_modules/, __pycache__, etc.)
    Clean {
        project: Option<String>,
        #[arg(long)]
        dry_run: bool,
        #[arg(long)]
        all: bool,
    },
    /// List all listening ports with PID and process name
    Ps {
        #[arg(short, long)]
        procs: bool,
        #[arg(short, long, default_value = "15")]
        top: usize,
    },
    /// Show local usage/quota signals for Codex, Claude, and Antigravity
    Usage,
    /// Kill a process by port number
    KillPort { port: u16 },
    /// Check .env files: missing keys, empty values, undocumented secrets
    Env {
        project: Option<String>,
        #[arg(long)]
        all: bool,
    },
    /// Check dependencies: outdated packages and CVE vulnerabilities
    Deps {
        project: Option<String>,
        #[arg(long)]
        audit: bool,
        #[arg(long)]
        all: bool,
    },
    /// Build a project (auto-detects Rust/Node/Python/Go/Android)
    Build {
        project: Option<String>,
        /// Android: assembleRelease instead of assembleDebug
        #[arg(long)]
        release: bool,
        /// Android: compileDebugKotlin (type-check only, no APK)
        #[arg(long)]
        check: bool,
    },
    /// Run tests for a project (auto-detects Rust/Node/Python/Go/Android)
    Test {
        project: Option<String>,
        /// Test all projects in portfolio
        #[arg(long)]
        all: bool,
        /// Android: run connectedAndroidTest (requires connected device/emulator)
        #[arg(long)]
        instrumented: bool,
    },
    /// Git operations on any project
    Git {
        #[command(subcommand)]
        cmd: GitCommands,
    },
    /// Manage project instincts (learned rules)
    Instinct {
        #[command(subcommand)]
        cmd: InstinctCmd,
    },
    /// Show GitHub Actions CI/CD status for a project
    Ci { project: Option<String> },
    /// Index or re-index the Cortex semantic memory store
    CortexIndex {
        #[arg(long)]
        force: bool,
    },
    /// Manage parallel swarm tasks in isolated git worktrees
    Swarm {
        #[command(subcommand)]
        action: SwarmAction,
    },
    /// Semantically route a query to the best matching raios capability
    Route { query: String },
    /// Manage evolutionary instinct candidates learned from job outcomes
    Evolve {
        #[command(subcommand)]
        action: EvolveAction,
    },
    /// Verify the integrity of the audit ledger hash chain (tamper detection)
    #[command(name = "verify-chain")]
    VerifyChain {
        /// Show last N entries before the result
        #[arg(short = 'n', long, default_value = "0")]
        last: usize,
    },
    /// Show MCP tool rate-limit configuration from raios-policy.toml
    #[command(name = "rate-status")]
    RateStatus,
    /// Show or reset the MCP tool manifest pin (supply-chain tamper detection)
    #[command(name = "pin-reset")]
    PinReset,
    /// Show the current pinned tool manifest hash
    #[command(name = "pin-status")]
    PinStatus,
    /// Manage the MCP tool call quarantine queue (Phase 14)
    Quarantine {
        #[command(subcommand)]
        action: QuarantineAction,
    },
    /// Manage TTL-scoped secret leases for MCP tools (Phase 12)
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Update a task's status (used by VS Code sidebar write-back)
    #[command(name = "task-update")]
    TaskUpdate {
        /// Task ID (cp_tasks.id)
        id: String,
        /// New status: pending | in_progress | completed | cancelled
        #[arg(long)]
        status: String,
        /// What was done. Stored for plan tasks and shown to the tasks that depend on this one.
        #[arg(long)]
        summary: Option<String>,
        /// Complete without running the plan item's `(verify: ...)` command. Logged.
        #[arg(long)]
        skip_verify: bool,
    },
    /// Manage autonomous scheduled agent jobs
    Cron {
        #[command(subcommand)]
        action: CronAction,
    },
    /// Install/remove shell wrapper functions that route agent commands through raios
    #[command(name = "agent-wrapper")]
    AgentWrapper {
        #[command(subcommand)]
        action: AgentWrapperCmd,
    },
    /// Set the name or current work of an existing wrapper session (full run ID)
    #[command(name = "session-label")]
    SessionLabel {
        run_id: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        work: Option<String>,
    },
    /// Select and resume a saved conversation across all projects
    Resume {
        /// Full agent:conversation-id, native ID or a linked wrapper run ID
        session: Option<String>,
        /// List saved conversations without launching an agent
        #[arg(long, conflicts_with = "session")]
        list: bool,
        /// Agent filter for the global inventory
        #[arg(long)]
        agent: Option<String>,
        /// Exact project path (inventory defaults to every project)
        #[arg(long)]
        project: Option<String>,
        /// Search names, work descriptions or IDs
        #[arg(long)]
        search: Option<String>,
        /// Number of saved conversations to display
        #[arg(short='n', long, default_value="30", value_parser=clap::value_parser!(u32).range(1..=20000))]
        top: u32,
        /// Print the exact continuation plan without launching
        #[arg(long)]
        dry_run: bool,
    },
    /// Show recent wrapper-routed agent sessions
    Sessions {
        /// Filter by agent name (claude, codex, opencode, agy)
        agent: Option<String>,
        /// Number of sessions to show (default: 15)
        #[arg(short = 'n', long, default_value = "15")]
        top: usize,
        /// Show only running sessions
        #[arg(long)]
        active: bool,
        /// Filter by exact project name or path
        #[arg(long)]
        project: Option<String>,
        /// Search names, work descriptions, summaries, or run IDs
        #[arg(long)]
        search: Option<String>,
        /// Render one session's event stream as a Mermaid canvas
        #[arg(long)]
        canvas: Option<String>,
    },
    /// Show per-agent performance stats: run count, success rate, average
    /// duration, exit_reason distribution — aggregated from cp_agent_runs.
    /// Does not report token usage or repetition (not tracked anywhere today).
    #[command(name = "agent-stats")]
    AgentStats {
        /// Agent identity to filter to (e.g. claude_kaira). Omit for all agents.
        agent: Option<String>,
    },
    /// Generate a memory.md Change Log entry from the last Claude session transcript
    #[command(name = "memory-gen")]
    MemoryGen {
        /// Project path or name (omit for current directory)
        project: Option<String>,
    },
    /// Move the oldest memory.md log entries to memory.archive.md (nothing is deleted)
    #[command(name = "memory-archive")]
    MemoryArchive {
        /// Project path (omit for current directory)
        project: Option<String>,
        /// Show what would move without changing any file
        #[arg(long)]
        dry_run: bool,
        /// Change Log size to keep in memory.md, in KB
        #[arg(long, default_value_t = 24)]
        change_log_kb: usize,
        /// Instincts size to keep in memory.md, in KB
        #[arg(long, default_value_t = 16)]
        instincts_kb: usize,
    },
    /// Manage the always-on R-AI-OS Cortex Hub (aiosd daemon)
    Hub {
        #[command(subcommand)]
        action: HubAction,
    },
    /// Manage raios-native memory items (stored in raios DB, LLM-independent)
    #[command(name = "mem")]
    Mem {
        #[command(subcommand)]
        action: MemAction,
    },
    /// Record and search operational command outcomes and fix context
    Trace {
        #[command(subcommand)]
        action: TraceAction,
    },
    /// Read or safely execute local Ocak (Product Factory) lifecycle commands
    #[command(name = "ocak", alias = "factory")]
    Factory {
        #[command(subcommand)]
        action: FactoryAction,
    },
    /// Search historical agent transcripts through the read-only ANKA cache
    Anka {
        #[command(subcommand)]
        action: AnkaAction,
    },
    /// Manage the MCP/WS tool-call security policy (raios-policy.toml)
    Policy {
        #[command(subcommand)]
        action: PolicyCmd,
    },
    /// Workspace-wide health reflection: dirty projects, stale docs, score
    Reflect,
    /// Pre-commit gate: staged check, secrets, CVE audit, security scan
    #[command(name = "pre-flight")]
    PreFlight {
        /// Project name or path (omit for current directory)
        project: Option<String>,
    },
    /// Run a raios extension command  (raios ext <name> <subcommand> [args...])
    Ext {
        /// Extension name, or 'list' to show all discovered extensions
        name: String,
        /// Subcommand and its arguments
        #[arg(trailing_var_arg = true, allow_hyphen_values = true)]
        args: Vec<String>,
    },
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::error::ErrorKind;

    #[test]
    fn recovery_selection_and_readonly_modes_parse() {
        for args in [
            vec!["raios", "resume"],
            vec!["raios", "resume", "--list", "--json"],
            vec!["raios", "resume", "codex:uuid", "--dry-run", "--json"],
            vec![
                "raios",
                "resume",
                "--list",
                "--agent",
                "claude",
                "--project",
                "/workspace",
                "--search",
                "repair",
            ],
        ] {
            Cli::try_parse_from(args).unwrap();
        }
        assert!(Cli::try_parse_from(["raios", "resume", "id", "--list"]).is_err());
        assert!(Cli::try_parse_from(["raios", "resume", "--top", "0"]).is_err());
    }

    #[test]
    fn session_labels_stay_in_wrapper_and_agent_flags_are_forwarded() {
        let cli = Cli::try_parse_from([
            "raios",
            "run",
            "codex",
            "--name",
            "Cache repair",
            "--work",
            "Check backup",
            "--",
            "--model",
            "test",
        ])
        .unwrap();
        match cli.command {
            Some(Commands::Run {
                name, work, extra, ..
            }) => {
                assert_eq!(name.as_deref(), Some("Cache repair"));
                assert_eq!(work.as_deref(), Some("Check backup"));
                assert_eq!(extra, vec!["--model", "test"]);
            }
            _ => panic!("expected run"),
        }
        Cli::try_parse_from([
            "raios",
            "sessions",
            "codex",
            "--active",
            "--project",
            ".",
            "--search",
            "backup",
            "-n",
            "1",
        ])
        .unwrap();
        Cli::try_parse_from([
            "raios",
            "session-label",
            "run-id",
            "--work",
            "Validate results",
        ])
        .unwrap();
    }

    #[test]
    fn policy_init_requires_an_explicit_home_choice() {
        let error = Cli::try_parse_from(["raios", "anka", "policy-init"])
            .err()
            .expect("a missing --home is a usage error, never an inferred default");
        assert_eq!(error.kind(), ErrorKind::MissingRequiredArgument);
    }

    #[test]
    fn policy_init_accepts_exactly_the_two_documented_home_choices() {
        for choice in ["keep", "exclude"] {
            Cli::try_parse_from(["raios", "anka", "policy-init", "--home", choice])
                .expect("both documented choices parse");
        }
        let error =
            Cli::try_parse_from(["raios", "anka", "policy-init", "--home", "silently-keep"])
                .err()
                .expect("no invented choices are accepted");
        assert_eq!(error.kind(), ErrorKind::InvalidValue);
    }

    #[test]
    fn policy_show_parses_as_a_read_only_command() {
        Cli::try_parse_from(["raios", "anka", "policy-show"]).expect("`show` takes no arguments");
    }

    #[test]
    fn timer_install_and_uninstall_parse_without_arguments() {
        Cli::try_parse_from(["raios", "anka", "timer-install"])
            .expect("`timer-install` takes no arguments");
        Cli::try_parse_from(["raios", "anka", "timer-uninstall"])
            .expect("`timer-uninstall` takes no arguments");
    }

    #[test]
    fn db_backup_timer_commands_parse_without_arguments() {
        let install = Cli::try_parse_from(["raios", "db", "backup-timer-install"])
            .expect("`backup-timer-install` takes no arguments");
        assert!(matches!(
            install.command,
            Some(Commands::Db {
                command: DbCmd::BackupTimerInstall
            })
        ));

        let uninstall = Cli::try_parse_from(["raios", "db", "backup-timer-uninstall"])
            .expect("`backup-timer-uninstall` takes no arguments");
        assert!(matches!(
            uninstall.command,
            Some(Commands::Db {
                command: DbCmd::BackupTimerUninstall
            })
        ));

        assert!(
            Cli::try_parse_from(["raios", "db", "backup-timer-install", "unexpected"]).is_err(),
            "the timer commands take no positional or flag arguments"
        );
    }
}
