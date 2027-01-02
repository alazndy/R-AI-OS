mod agent_stats;
mod agent_wrapper;
mod anka;
mod anka_timer;
mod audit;
mod cron;
mod db;
mod db_backup_timer;
mod dev;
mod ext;
mod factory;
mod git;
mod handoff;
mod handoff_hook;
mod health;
mod hub;
mod instinct;
mod locate;
mod mem;
mod new;
mod obsidian_sync;
mod policy;
mod refactor;
mod reflect;
mod search;
mod security;
mod session;
mod steer;
mod swarm;
mod systemd_user;
mod task_update;
mod tasks;
mod trace;
mod update_check;
mod version;
mod workspace;
use self::anka::cmd_anka;
use self::factory::cmd_factory;
use self::mem::cmd_mem;
use self::session::{cmd_sessions, cmd_wrapper_note};
use self::task_update::cmd_task_update;
pub use self::task_update::run_refactor_flag;
use self::trace::cmd_trace;

use raios_core::config::Config;
use std::path::{Path, PathBuf};

mod action_types;
mod args;
pub use action_types::*;
pub use args::*;

// `RAIOS_DB_PATH` is process-global. Every test in this crate that reads or
// writes it (task_update.rs, security/owasp.rs) must serialize on this SAME
// lock — two separate per-module Mutexes don't actually synchronize with
// each other and let parallel `cargo test` threads clobber each other's env
// var (same class of bug already fixed once in raios-surface-mcp, see its
// mcp/mod.rs::DB_ENV_LOCK comment and this repo's memory.md PR #26 entry).
#[cfg(test)]
pub(crate) use raios_core::test_support::DB_ENV_LOCK;

// ─── Config helper ────────────────────────────────────────────────────────────

fn load_cfg() -> Config {
    if let Some(cfg) = Config::load() {
        return cfg;
    }
    Config::from_detect_result(Config::auto_detect())
}

pub(crate) fn resolve_project_path(project: Option<String>, dev_ops: &Path) -> PathBuf {
    match project {
        None => std::env::current_dir().unwrap_or_else(|_| dev_ops.to_path_buf()),
        Some(ref p) => {
            let direct = Path::new(p);
            if direct.exists() {
                return direct.to_path_buf();
            }
            if let Ok(conn) = raios_core::db::open_db() {
                if let Ok(projects) = raios_core::db::load_all_projects(&conn) {
                    let exact = projects.iter().find(|pr| pr.name.eq_ignore_ascii_case(p));
                    if let Some(found) = exact.or_else(|| {
                        projects
                            .iter()
                            .find(|pr| pr.name.to_lowercase().contains(&p.to_lowercase()))
                    }) {
                        return PathBuf::from(&found.path);
                    }
                }
            }
            direct.to_path_buf()
        }
    }
}

// ─── Entry point ─────────────────────────────────────────────────────────────

pub fn run(cli: Cli) {
    let cfg = load_cfg();
    let cmd = cli.command.expect("Subcommand missing");
    match cmd {
        Commands::Rules { name } => workspace::cmd_rules(name, &cfg.master_md_path, cli.json),
        Commands::Memory {
            project,
            query,
            top,
        } => workspace::cmd_memory(project, query, top, &cfg.dev_ops_path, cli.json),
        Commands::Mempalace => workspace::cmd_mempalace(&cfg.dev_ops_path, cli.json),
        Commands::Projects => workspace::cmd_projects(&cfg.dev_ops_path, cli.json),
        Commands::Agents => workspace::cmd_agents(cli.json),
        Commands::View { name } => workspace::cmd_view(name, &cfg.master_md_path, cli.json),
        Commands::Discover => workspace::cmd_discover(&cfg.dev_ops_path, cli.json),
        Commands::Health { project } => health::cmd_health(project, &cfg.dev_ops_path, cli.json),
        Commands::Db { command } => db::cmd_db(command, cli.json),
        Commands::Doctor { agent, tier } => dev::cmd_doctor(agent, tier, cli.json),
        Commands::Version => println!("raios v{}", env!("CARGO_PKG_VERSION")),
        Commands::McpServer => {
            if let Err(e) = raios_surface_mcp::mcp_server::run_stdio() {
                eprintln!("MCP server error: {}", e);
                std::process::exit(1);
            }
        }
        Commands::Run {
            agent,
            project,
            timeout,
            handoff,
            name,
            work,
            extra,
        } => {
            use raios_runtime::agent_runner::HandoffAction;
            let action = match handoff.as_str() {
                "accept" => HandoffAction::Accept,
                "reject" => HandoffAction::Reject,
                "complete" => HandoffAction::Complete,
                "defer" => HandoffAction::Defer,
                _ => HandoffAction::Auto,
            };
            if let Err(e) = raios_runtime::agent_runner::run_agent_with_session_labels(
                &agent, project, timeout, extra, action, name, work,
            ) {
                eprintln!("Agent Runner Error: {}", e);
                std::process::exit(1);
            }
        }
        Commands::WrapperNote { note } => {
            if let Err(e) = cmd_wrapper_note(&note, cli.json) {
                eprintln!("Wrapper note rejected: {e}");
                std::process::exit(1);
            }
        }
        Commands::Commit {
            project,
            message,
            push,
            dry_run,
        } => health::cmd_commit(project, message, push, dry_run, &cfg.dev_ops_path, cli.json),
        Commands::Stats => health::cmd_stats(&cfg.dev_ops_path, cli.json),
        Commands::ObsidianSync { vault, dry_run } => {
            obsidian_sync::cmd_obsidian_sync(vault, dry_run, &cfg.dev_ops_path, cli.json)
        }
        Commands::Search {
            query,
            top_k,
            reindex,
            dir,
        } => {
            let scope = dir.unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| cfg.dev_ops_path.clone())
            });
            search::cmd_search(&query, top_k, reindex, &scope, cli.json)
        }
        Commands::Locate {
            pattern,
            dir,
            ignore_case,
            reindex,
        } => {
            let scope = dir.unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| cfg.dev_ops_path.clone())
            });
            locate::cmd_locate(&pattern, &scope, ignore_case, reindex, cli.json)
        }
        Commands::License { project } => {
            security::cmd_license(project, &cfg.dev_ops_path, cli.json)
        }
        Commands::Audit { url, threshold } => {
            let exit = audit::cmd_audit(&url, threshold, cli.json);
            std::process::exit(exit);
        }
        Commands::Security {
            target,
            full,
            watch,
        } => security::cmd_security(target, full, watch, &cfg.dev_ops_path, cli.json),
        Commands::Refactor {
            target,
            high_lines,
            medium_lines,
            high_unwrap,
            medium_unwrap,
            high_nesting,
            medium_nesting,
            ext_config,
        } => refactor::cmd_refactor(
            target,
            &cfg.dev_ops_path,
            cli.json,
            high_lines,
            medium_lines,
            high_unwrap,
            medium_unwrap,
            high_nesting,
            medium_nesting,
            ext_config,
        ),
        Commands::New {
            name,
            category,
            github,
            no_vault,
        } => new::cmd_new(
            &name,
            &category,
            github,
            no_vault,
            &cfg.dev_ops_path,
            cli.json,
        ),
        Commands::Task {
            description,
            project,
            agent,
        } => new::cmd_task(&description, project, agent),
        Commands::Handoff {
            to,
            to_session,
            status,
            msg,
            report,
            project,
            run,
            account,
        } => {
            // Global flags before the subcommand are propagated after clap's
            // local conflict validation, so reject this combination here too.
            if run && cli.json {
                eprintln!("Handoff failed: --run cannot be combined with --json.");
                std::process::exit(1);
            }
            let project_path = resolve_project_path(project, &cfg.dev_ops_path);
            handoff::cmd_handoff(
                to,
                to_session,
                status,
                msg,
                report,
                account,
                &project_path,
                cli.json,
            );
            // clap makes `--run` and `--to-session` exclusive, so `to` is set here.
            if let (true, Some(to)) = (run, to) {
                let agent = match to {
                    HandoffTarget::ClaudeKaira => "claude",
                    HandoffTarget::CodexKaira => "codex",
                    HandoffTarget::OpencodeKaira => "opencode",
                    HandoffTarget::AntigravityKaira => "agy",
                };
                if let Err(error) = raios_runtime::agent_runner::run_agent(
                    agent,
                    Some(project_path.to_string_lossy().into_owned()),
                    None,
                    Vec::new(),
                ) {
                    eprintln!("Receiving agent failed: {error}");
                    std::process::exit(1);
                }
            }
        }
        Commands::Handoffs { command } => {
            if let Err(error) = handoff::cmd_handoffs(command, cli.json) {
                eprintln!("Handoff management failed: {error}");
                std::process::exit(1);
            }
        }
        Commands::Tasks { command } => {
            if let Err(error) = tasks::cmd_tasks(command, cli.json) {
                eprintln!("Task command failed: {error}");
                std::process::exit(1);
            }
        }
        Commands::Steer { agent_id, message } => steer::cmd_steer(agent_id, message, cli.json),
        Commands::Bootstrap { dry_run, yes } => new::cmd_bootstrap(&cfg.bootstrap, dry_run, yes),
        Commands::VersionBump {
            level,
            project,
            changelog,
            tag,
        } => {
            version::cmd_version_bump(&level, project, changelog, tag, &cfg.dev_ops_path, cli.json)
        }
        Commands::VersionInfo { project } => {
            version::cmd_version_info(project, &cfg.dev_ops_path, cli.json)
        }
        Commands::Disk { project } => dev::cmd_disk(project, &cfg.dev_ops_path, cli.json),
        Commands::Clean {
            project,
            dry_run,
            all,
        } => dev::cmd_clean(project, dry_run, all, &cfg.dev_ops_path, cli.json),
        Commands::Ps { procs, top } => dev::cmd_ps(procs, top, cli.json),
        Commands::Usage => dev::cmd_usage(cli.json),
        Commands::KillPort { port } => dev::cmd_kill_port(port, cli.json),
        Commands::Env { project, all } => dev::cmd_env(project, all, &cfg.dev_ops_path, cli.json),
        Commands::Deps {
            project,
            audit,
            all,
        } => dev::cmd_deps(project, audit, all, &cfg.dev_ops_path, cli.json),
        Commands::Build {
            project,
            release,
            check,
        } => dev::cmd_build(project, release, check, &cfg.dev_ops_path, cli.json),
        Commands::Test {
            project,
            all,
            instrumented,
        } => dev::cmd_test(project, all, instrumented, &cfg.dev_ops_path, cli.json),
        Commands::Git { cmd } => git::cmd_git(cmd, &cfg.dev_ops_path, cli.json),
        Commands::Instinct { cmd } => instinct::cmd_instinct(cmd, &cfg.dev_ops_path, cli.json),
        Commands::Ci { project } => dev::cmd_ci(project, &cfg.dev_ops_path, cli.json),
        Commands::CortexIndex { force } => {
            search::cmd_cortex_index(force, &cfg.dev_ops_path, cli.json)
        }
        Commands::Swarm { action } => swarm::cmd_swarm(action, cli.json),
        Commands::Route { query } => swarm::cmd_route(&query, cli.json),
        Commands::Evolve { action } => swarm::cmd_evolve(action, cli.json),
        Commands::VerifyChain { last } => security::cmd_verify_chain(last, cli.json),
        Commands::RateStatus => security::cmd_rate_status(cli.json),
        Commands::PinReset => security::cmd_pin_reset(cli.json),
        Commands::PinStatus => security::cmd_pin_status(cli.json),
        Commands::Quarantine { action } => security::cmd_quarantine(action, cli.json),
        Commands::Secret { action } => security::cmd_secret(action, cli.json),
        Commands::TaskUpdate {
            id,
            status,
            summary,
            skip_verify,
        } => {
            if !tasks::try_plan_update(&id, &status, summary.as_deref(), skip_verify, cli.json) {
                cmd_task_update(&id, &status, cli.json)
            }
        }
        Commands::Plan { command } => {
            if let Err(error) = tasks::cmd_plan(command, cli.json) {
                eprintln!("Plan command failed: {error}");
                std::process::exit(1);
            }
        }
        Commands::Cron { action } => cron::cmd_cron(action, cli.json),
        Commands::AgentWrapper { action } => {
            let a = match action {
                AgentWrapperCmd::Install { agents } => {
                    agent_wrapper::AgentWrapperAction::Install { agents }
                }
                AgentWrapperCmd::Remove { agents } => {
                    agent_wrapper::AgentWrapperAction::Remove { agents }
                }
                AgentWrapperCmd::Status => agent_wrapper::AgentWrapperAction::Status,
            };
            agent_wrapper::cmd_agent_wrapper(a, cli.json);
        }
        Commands::Sessions {
            agent,
            top,
            canvas,
            active,
            project,
            search,
        } => cmd_sessions(
            agent.as_deref(),
            top,
            canvas.as_deref(),
            active,
            project.as_deref(),
            search.as_deref(),
            cli.json,
        ),
        Commands::Resume {
            session,
            list,
            agent,
            project,
            search,
            top,
            dry_run,
        } => {
            if let Err(e) = session::cmd_resume(
                session.as_deref(),
                list,
                agent.as_deref(),
                project.as_deref(),
                search.as_deref(),
                top as usize,
                dry_run,
                cli.json,
            ) {
                eprintln!("Session recovery error: {e}");
                std::process::exit(1);
            }
        }
        Commands::SessionLabel { run_id, name, work } => {
            if let Err(e) =
                session::cmd_session_label(&run_id, name.as_deref(), work.as_deref(), cli.json)
            {
                eprintln!("Session label error: {e}");
                std::process::exit(1);
            }
        }
        Commands::AgentStats { agent } => agent_stats::cmd_agent_stats(agent, cli.json),
        Commands::MemoryGen { project } => {
            raios_runtime::session_memory::cmd_memory_gen(project.as_deref(), cli.json);
        }
        Commands::MemoryArchive {
            project,
            dry_run,
            change_log_kb,
            instincts_kb,
        } => {
            let policy = raios_runtime::memory_archive::ArchivePolicy {
                change_log_bytes: change_log_kb * 1024,
                instinct_bytes: instincts_kb * 1024,
                ..Default::default()
            };
            raios_runtime::memory_archive::cmd_memory_archive(
                project.as_deref(),
                dry_run,
                &policy,
                cli.json,
            );
        }
        Commands::Mem { action } => cmd_mem(action, cli.json),
        Commands::Trace { action } => cmd_trace(action, cli.json),
        Commands::Factory { action } => cmd_factory(action, cli.json),
        Commands::Anka { action } => cmd_anka(action, cli.json),
        Commands::Policy { action } => policy::cmd_policy(action, cli.json),
        Commands::Hub { action } => match action {
            HubAction::Start => hub::cmd_start(cli.json),
            HubAction::Stop => hub::cmd_stop(cli.json),
            HubAction::Status => hub::cmd_status(cli.json),
            HubAction::Install { enable } => hub::cmd_install(enable, cli.json),
            HubAction::Logs { lines } => hub::cmd_logs(lines),
            HubAction::ApiKey { action } => match action {
                HubApiKeyAction::Generate { force } => hub::cmd_api_key_generate(force),
                HubApiKeyAction::Show { reveal } => hub::cmd_api_key_show(reveal),
            },
        },
        Commands::Reflect => reflect::cmd_reflect(&cfg.dev_ops_path, cli.json),
        Commands::PreFlight { project } => {
            let ok = raios_runtime::cli::preflight::cmd_preflight(project, &cfg.dev_ops_path);
            if !ok {
                std::process::exit(1);
            }
        }
        Commands::Ext { name, args } => ext::cmd_ext(&name, &args, &cfg.dev_ops_path, cli.json),
    }
    update_check::maybe_notify_update();
}

#[cfg(test)]
mod tests {
    use super::resolve_project_path;
    use std::path::{Path, PathBuf};

    #[test]
    fn search_cache_pruning_requires_explicit_apply_flag() {
        use clap::Parser;
        let preview = super::Cli::try_parse_from(["raios", "db", "prune-search"]).unwrap();
        assert!(matches!(
            preview.command,
            Some(super::Commands::Db {
                command: super::DbCmd::PruneSearch { apply: false }
            })
        ));
        let apply = super::Cli::try_parse_from(["raios", "db", "prune-search", "--apply"]).unwrap();
        assert!(matches!(
            apply.command,
            Some(super::Commands::Db {
                command: super::DbCmd::PruneSearch { apply: true }
            })
        ));
    }

    #[test]
    fn handoff_run_is_explicit_and_conflicts_with_json_output() {
        use clap::Parser;
        let cli = super::Cli::try_parse_from([
            "raios",
            "handoff",
            "--to",
            "claude-kaira",
            "--status",
            "success",
            "--msg",
            "ready",
            "--run",
        ])
        .unwrap();
        assert!(matches!(
            cli.command,
            Some(super::Commands::Handoff { run: true, .. })
        ));
        assert!(super::Cli::try_parse_from([
            "raios",
            "handoff",
            "--json",
            "--to",
            "claude-kaira",
            "--status",
            "success",
            "--msg",
            "ready",
            "--run",
        ])
        .is_err());
    }

    #[test]
    fn resolve_project_path_with_no_project_uses_the_current_directory() {
        let resolved = resolve_project_path(None, Path::new("/fallback/dev-ops"));
        assert_eq!(
            resolved,
            std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/fallback/dev-ops"))
        );
    }

    #[test]
    fn resolve_project_path_with_an_existing_absolute_path_returns_it_directly() {
        let tmp = tempfile::tempdir().unwrap();
        let resolved = resolve_project_path(Some(tmp.path().display().to_string()), Path::new("."));
        assert_eq!(resolved, tmp.path());
    }
}
