# Task tracking for all agent work

Status: proposed. Nothing is built. Skeleton and open points are at the end.

## Problem

Agents do work that no task records. Design specs and implementation plans live as markdown under `docs/superpowers/` and are not linked to `cp_tasks`.

The task table is full of noise instead. On 2026-12-17 `cp_tasks` held 496 rows. About 480 were `Session: <agent>` rows that the wrapper creates for every `raios run`. 412 of them were `failed` because the session ended with a non-zero exit code (Ctrl-C, reboot, kill). Only about 10 were real tasks (`Handoff → ...`). The tables for plans, task graphs, task list items and edges were empty.

## Goal

- Every piece of agent work is a task: design, plan, each plan step, and the work itself.
- Tasks have an order, states and sub-tasks.
- Work that needs an order runs in that order. Work that does not can be taken by another agent in parallel.
- It works the same for Claude, Codex and OpenCode.

## Decisions (agreed with the user, 2026-12-17)

- **States:** to do, doing, done, cancelled. Stored as `queued`/`ready`, `in_progress`, `completed`, `cancelled`. `queued` and `ready` are the names the task graph code already uses (`wf_task_graph.rs`, `mark_control_task_ready`: `queued` → `ready`). `raios task-update` also accepts the older word `pending`; it is read as `queued`.
- **A task does not belong to a session.** Any ready task, parallel or in a sequence, can go to any session or subagent. One session works on many tasks, one after another. See "Sessions, subagents and dispatch".
- **Sub-tasks** use `parent_task_id`, any depth.
- **Order** is a dependency, not a list position. A task starts only when everything it depends on is `completed`. A task with no unmet dependency is ready, and any agent may claim it.
- **Markdown markers:** `[ ]` to do, `[~]` doing, `[x]` done, `[-]` cancelled.
- **A session is a run, not a task.** It belongs to `cp_agent_runs` and attaches to a task.
- **Old records** (the 412 failed session rows and one orphan `in_progress` row): decide after the new system works. Do not touch them now.

## Existing parts to reuse

| Part | Use |
|---|---|
| `cp_tasks` (`parent_task_id`, `plan_id`, `priority`, `assignee_*`) | tasks and sub-tasks |
| `cp_plans` | one row per spec or plan file |
| `cp_task_edges` (`edge_kind = 'blocks'`) | dependencies |
| `cp_task_list_items` (`source_path`, `display_order`) | link from a task to its markdown line |
| `cp_scheduler_list_ready` | the ready queue; it already uses `ready`/`blocked` and respects approval and budget gates |
| `raios task-update` | status write-back (already writes `memory.md` checkboxes) |
| `raios-hub` (aiosd) | background watcher |

## Markdown grammar

For `docs/superpowers/{specs,plans}/*.md` in every registered project.

- A heading that has checkbox lines under it is a task. Its checkboxes are sub-tasks. A nested checkbox is a deeper sub-task.
- Siblings run in file order: each depends on the one before it.
- `(parallel)` at the end of a heading removes the dependency on the previous sibling.
- `(after: 1, 3)` at the end of a heading depends on those siblings, by their number in the file.
- `(verify: cargo test -p x)` at the end of a checkbox runs that command before the task can be completed. A failing command marks the task failed. Only these tools run: `cargo test|check|clippy|build|fmt`, `npm|pnpm|yarn test`, `pytest`, `go test`. No shell syntax. The plan file must lie inside the task's registered project. `raios task-update --skip-verify` bypasses it and logs the bypass; MCP `task_complete` cannot bypass.
- A checkbox with a marker: `- [ ]`, `- [~]`, `- [x]`, `- [-]`.
- `(agent: codex)` at the end of a heading is a hint for `raios tasks dispatch`. A line `files: a.rs, b.rs` under a heading lists the files the task edits; `dispatch` uses it to warn about overlap.
- The plan title is the first `#` heading. The plan status is derived (see below).

## State rules

- **Leaf task:** set directly (`pending` → `ready` → `in_progress` → `completed`, or `cancelled`).
- **Parent task:** never set by hand. All children `completed` → `completed`. Any child `in_progress` or `completed` → `in_progress`. Otherwise `pending` or `ready`.
- **ready:** all `blocks` dependencies are `completed`, and no pending approval. Promotion `queued` → `ready` happens when a dependency completes and at import. Reuse `mark_control_task_ready`.
- **Start rule:** `raios task-update <id> --status in_progress` on a task that is not `ready` is refused and names the blocking tasks.
- **Claim:** `raios task claim [<id>] --agent <name>` takes the given ready task, or the best ready one (priority, then file order). It is one atomic update: two agents never get the same task.
- **Progress** is shown as `done/total` for every plan and every parent task.

## Capture

1. **Import:** `raios plan import <file.md>`. Idempotent. A task is matched by `(source_path, item_key)`, where `item_key` is the ordinal path (`2`, `2.1`), so editing a title does not create a duplicate. Reordering items changes their keys.
2. **Watcher:** `raios-hub` watches `docs/superpowers/**` of registered projects, debounces writes, and imports. This does not depend on any agent hook.
3. **Two-way status:** a changed marker in the file updates the task. `raios task-update` rewrites the marker in the file. The sync keeps, per task, the last state it saw on both sides. Only the file changed: the file wins. Only the database changed: the database wins. Both changed: the database wins, because a command is explicit, and the conflict is logged on the task. No timestamps are compared (file mtime and database time are not comparable).
   - **No echo:** the watcher records the hash of every file it writes and ignores the change event that follows.
4. **Sessions:** see "Wrapper integration" below.
5. **Rule for agents:** add one line to the constitution: before work, claim a task; after work, set its state. Hooks are only a speed-up.

## Safety of the ready queue

Checked in the code (2026-12-17). `cp_scheduler_list_ready` has one production caller: `execute_graph_async` in `raios-runtime/src/daemon/cmd/task_graph.rs`. It runs only for an explicit graph id, keeps only `ready` tasks whose `plan_id` equals that graph id, and then needs a shell command stored for a graph node (`cp_task_graph_shell_cmd`). It runs that command through the factory. It never starts an agent. The other daemon loop (`run_scheduler_pass`) runs `cp_scheduled_jobs`, which is empty.

So an imported plan task cannot be run by accident, as long as two rules hold:

- Plan ids never equal a graph id. Imported plans get their own ids.
- Imported tasks never get a graph node or a shell command.

A test must keep both true (see Tests).

## Wrapper integration

Facts from the code (2026-12-17):

- `cp_session_start_named` (`raios-core/src/db/wf_sessions.rs`) creates, in one transaction: a `cp_tasks` row titled `Session: <agent>`, a run contract, a `cp_agent_runs` row, a `cp_wrapper_resume` row and a `cp_wrapper_processes` row. It is called from `agent_runner/phases.rs::start_wrapper_session` and from `wf_session_resume.rs` (resume creates another session task).
- `cp_agent_runs.task_id` is `NOT NULL` with `ON DELETE CASCADE`. A run always needs a task.
- `cp_finish_wrapper_session` checks `run.task_id == task_id` and then sets the task to `completed` or `failed` from the exit code. This is where the 412 `failed` rows come from.
- `raios handoff` opens its own `Handoff → <agent>` task. The wrapper that later takes the handoff opens a second, separate session task, so one piece of work is recorded twice.

Design:

1. **Which task a run belongs to**, first match wins:
   1. `raios run <agent> --task <id>` or `RAIOS_TASK` in the environment.
   2. A waiting handoff for this project and agent: use that handoff's task.
   3. Resume: the task of the earlier run with the same native conversation (see point 5).
   4. Otherwise the **holder task** of the project and agent: one reusable row, titled `Unplanned work: <agent>`, kind marked as holder. It exists only so the `NOT NULL` link holds. The wrapper never creates a new task per session. The holder is a placeholder, not a hiding place: every run on it is shown as **unplanned** (in `raios tasks list`, `raios sessions` and the tray). The session block tells the agent to make a real task with `raios tasks add "<what>" --attach`, which moves the current run from the holder to the new task.
2. **A session end no longer changes a task.** The run keeps the result (`succeeded` or `failed`, exit reason, summary). A task changes only when the agent runs `raios task-update` or a plan marker changes. Reason: a process exit says nothing about whether the work is done.
3. **Resume** attaches the new run to the same task as the run it resumes. It does not create a task.
4. **The agent is told what to do.** The wrapper exports `RAIOS_WRAPPER_TASK_ID`, and the session block it injects names the task, shows `raios task next`, `raios task claim` and `raios task-update`, and prints the rule from the constitution. This works for Claude, Codex and OpenCode alike.
5. **Interrupted work is released after a grace period, and a resumed run takes it back.**
   - Today `reconcile_sessions` (`wrapper_liveness.rs`) closes a dead session through `cp_finish_wrapper_session(success=false)`, which marks the task `failed`. It runs on every tmux restore (`raios db reconcile-sessions --apply`) and on every daemon scheduler tick (`daemon/scheduler.rs`). The new rule goes in the same place: the run is closed as failed, the task is not touched.
   - A task whose runs are all dead stays `in_progress` for a grace period (default 15 minutes, configurable). After that the scheduler tick sets it to `ready` and logs the interruption on the task. This covers the orphan `0cb36bf8` case.
   - Reason for the grace: after a reboot every wrapper is dead at once, and tmux-resurrect brings the agents back a short time later. Without a grace period every task would go to `ready` first and another agent could claim it.
   - **Resume re-takes the task.** `cp_bind_wrapper_resume` already ties a new run to the same `native_session_id` as the closed one. The task is the one of that earlier run. If it is still `in_progress` or `ready` and nobody else claimed it, the resumed run takes it (atomic). If someone else claimed it, the run attaches to the holder and the session block says so.
   - By hand: `raios tasks release <id>` returns a task to `ready` at once.
6. **Old rows are untouched.** Existing `Session: ...` tasks keep working. `raios sessions` keeps its fields (`task_id`, `task_status`); for a run on a holder task, `task_status` shows the holder status and tools should read the run `status` instead.
7. **Many agents, one project.** See the next section. A real task has at most one running run. Runs on the holder task are the exception and are told apart by `run_id`.

Tests: the wrapper start for each of the four cases above; resume; session end leaves the task untouched; a dead run releases its task; handoff plus wrapper makes one task, not two; the six modules above still pass with a shared holder task.

## Sessions, subagents and dispatch

Principle: the dependency decides **when** a task is ready. Who does it, and where, is free.

Facts from the code: `cp_agent_runs` already allows many runs per task (`attempt`; providers `wrapper`, `handoff`, `swarm`, `daemon`). A run has exactly one `task_id`. The wrapper exports `RAIOS_WRAPPER_RUN_ID`, and a subagent started inside a session inherits it. `raios swarm` already runs tasks in isolated git worktrees (`start`, `list`, `approve`, `reject`).

Model:

- **Task → many runs.** Attempts, retries, a later agent. A real task has **at most one running run** (a partial unique index, see Schema change). That is the claim.
- **Session → one root run plus task runs.** The root run (provider `wrapper`) stays on the holder task for the whole session. It keeps the process witnesses and the resume record, exactly as today. `raios tasks claim <id>` opens a **task run** (provider `task`, `root_run_id` = the root) on the claimed task. Finishing or releasing the task ends that run; the root keeps going. A session can do task 2, then task 3, then an unplanned task, each as its own task run.
- **Subagent → child run.** A subagent calls `raios tasks claim <id>`. The CLI reads `RAIOS_WRAPPER_RUN_ID` and opens a run with provider `subagent` and `parent_run_id` set to the run that started it. It has no process witnesses. When the root session dies, its open child runs are closed as interrupted and their tasks follow the release rule.
- **Parallel work** is parallel claims: separate sessions or subagents, separate tasks, each claim atomic.
- **Sequential work** may also go to another session or subagent. Nothing ties a successor to its predecessor's session. The context travels in the task (below).

Dispatch (always explicit; nothing is started automatically, because every agent costs money):

```
raios tasks dispatch <id> [--agent claude|codex|opencode] [--as session|subagent] [--worktree]
```

- `--as session` (default): starts `raios run <agent> --task <id>`. Inside tmux it opens a new window. The task brief is the first prompt.
- `--as subagent`: prints the brief and the exact claim line for the parent agent to hand to its subagent. The constitution already says to brief a subagent fully; the brief now carries the task id.
- `--worktree`: runs the session in an isolated git worktree through the existing `raios swarm` machinery, and the result goes through `swarm approve`/`reject`. Use it for parallel tasks that edit files in one repository. Without it, two sessions share one working tree and can overwrite each other. A plan may list files per task; `dispatch` warns when two running tasks list the same file.
- Agent hint: `(agent: codex)` at the end of a heading suggests who should do the task. It is only a default for `dispatch`.

The task brief is self-contained: title, description, acceptance criteria, plan path and heading, files named in the plan, the **summaries of the tasks it depends on**, and the three commands (`claim`, `task-update`, `tasks add`).

Completion carries context: `raios task-update <id> --status completed --summary "<what was done>"`. The summary is stored on the run and appears in the brief of every task that depends on this one. An agent finishing a leaf task without a summary gets a warning.

Resume: a resumed session takes back the task of its **last open run**, the one that was running when it died. The rule in "Wrapper integration" point 5 (grace period, re-take) applies per run.

Unplanned work: the root run stays on the holder for the whole session. The holder is where a session sits when it has no real task. Claiming a real task does not move the root.

## Module audit (2026-12-17, read-only)

Read: `wf_file_change`, `wf_handoff`, `session_recovery`, `wrapper_liveness`, `control_plane/service/snapshots`, `factory_cycles`, and `swarm` (`store.rs`, `wf_swarm.rs`).

| Module | Finding | Consequence |
|---|---|---|
| `wf_file_change` | Creates its own task and one `daemon` run per file change. `cp_load_pending_file_change_approvals` uses `LIMIT 1` on runs by task. | Safe: these tasks never get a second run. No change. |
| `wf_handoff` | Creates its own task (`assignee_id` = target agent) and one `handoff` run. Superseding and delivery filter on `provider='handoff'`, `awaiting_approval` and the `handover` approval type. Joins are per run id. | Safe with many runs per task. Plan tasks must not use `awaiting_approval`. No change. |
| `factory_cycles` | Own task and one `factory` run, `attempt 1`. | Safe. No change. |
| `snapshots` | Passes `task_id` through to DTOs. | Safe. Consumers see more runs. |
| `session_recovery`, `raios sessions`, `wrapper_liveness`, `wf_sessions` | Six queries filter `provider='wrapper'`. Liveness takes a run with no process witness as unverified and decides by age. | **Task runs must not use provider `wrapper`.** With provider `task` and `subagent` all six queries ignore them without any edit. |
| `reconcile_sessions` | Closes a dead root through `cp_finish_wrapper_session(false)`. | Must also close the open task and subagent runs of that root, so the release rule sees them. |
| `ORIGIN_EXPR` (control_plane.rs) | A task with `plan_id` is labelled `task_graph`. | Imported plan tasks would be mislabelled. Add an origin `plan` before the `task_graph` branch, and `unplanned` for holder tasks. |
| `swarm` | `create_swarm_workflow` creates its **own** task. `mark_swarm_workflow_merged` completes the task. `mark_swarm_workflow_rejected` **cancels** the task. | For a dispatched plan task: a variant that creates only the swarm run on an existing task. Merged completes it. Rejected must return the task to `ready` with a note, not cancel it. |

Not read: the TUI and VS Code views that list runs.

## Schema change

- `cp_task_list_items.item_key TEXT NOT NULL DEFAULT ''` with a unique index on `(source_path, item_key)`.
- `cp_agent_runs.root_run_id TEXT` (nullable; the session root, NULL for a root run) and `cp_agent_runs.parent_run_id TEXT` (nullable; the run that started a subagent). New provider values `task` and `subagent`.
- A partial unique index: at most one `running` run per task, except holder tasks. This is the atomic claim.
- A marker for holder tasks. `assignee_id` is taken by handoff (target agent), so use a new column `kind` (`plan`, `holder`, other) instead.

## Contracts (skeleton)

Naming: the existing `raios task "<description>"` (routes a task to an agent) takes a positional argument and is called by the VS Code extension (`CommandBridge.ts`) and documented in the wiki, so it stays as it is. New commands go under a new noun, `tasks`, in the same way as `handoff` and `handoffs`. `raios task-update` stays too.

```
raios plan import <file.md> [--project <p>] [--json]   → plan id, task count, created/updated/unchanged
raios plan list   [--project <p>] [--json]             → plans with done/total
raios plan show   <plan-id> [--json]                   → tree with states and blockers
raios tasks next    [--project <p>] [--json]           → ready tasks, best first
raios tasks claim   [<id>] --agent <name> [--json]     → claimed task or "none ready"
raios tasks add     "<what>" [--project <p>] [--attach] → a real ad-hoc task; --attach moves the current run to it
raios tasks list    [--project <p>] [--json]           → open tasks as a tree, unplanned runs marked
raios tasks release <id>                               → back to ready at once
raios tasks dispatch <id> [--agent a] [--as session|subagent] [--worktree]   → start or brief; see above
raios task-update <id> --status <s> [--summary <t>] [--json]   → refuses when not ready; rewrites the marker; the summary feeds successors
```

Rust (to place in `raios-core/src/db/`):

```
fn parse_plan(md: &str) -> ParsedPlan                  // pure, no database
fn import_plan(conn, path, parsed) -> ImportReport     // idempotent
fn recompute_ready(conn, plan_id) -> usize             // promotion and parent states
fn claim_task(conn, id: Option<&str>, agent) -> Result<Option<Task>>   // atomic
fn write_marker(path, item_key, state) -> Result<()>   // file side of task-update
```

## Tests

- `parse_plan`: nesting, `(parallel)`, `(after: n)`, all four markers, no checkboxes, duplicate headings.
- Import twice gives zero changes the second time. Renaming a heading keeps the task.
- A parent's state follows its children in every combination.
- Start rule refuses a blocked task and names the blockers.
- Two claims on one ready task: one wins, one gets nothing.
- Marker write-back keeps the rest of the file byte for byte.
- Watcher: edit, write, delete a plan file. The marker write-back does not trigger a second import (hash check).
- Safety of the ready queue: an imported ready task is never returned by the `execute_graph_async` path (own plan id, no graph node, no shell command).
- Conflict rule: file-only change, database-only change, and both changed.
- Release: a dead run does not change its task before the grace period ends; after it the task is `ready` with a note; a resume inside the grace period takes the same task back; a resume after another agent claimed it attaches to the holder.
- Reboot: with every wrapper dead at once, no task moves to `ready` inside the grace period.
- `raios task "<description>"` still works as before.
- One session, three tasks in a row: three runs, one root, one set of process witnesses; the session closes cleanly.
- Two sessions claim the same ready task at once: one run is created. Two real tasks run in parallel without conflict.
- A subagent claim creates a child run with the right parent; the root dying closes the child as interrupted.
- A sequential successor dispatched to another session sees the predecessor's summary in its brief.
- `dispatch --worktree` goes through `swarm`; `dispatch` warns on two running tasks that list the same file.
- Resume takes the last open run's task, not the first.

## Repo rules that apply (from CLAUDE.md)

- Read and write `cp_*` data only through the `cp_*` functions in `raios-core/src/db/`. No ad-hoc SQL.
- Writes that need idempotency and audit (`import`, `claim`, `task-update`) go through `dispatch_control_command`, so each gets a command in `raios-contracts` and a handler in `raios-runtime/src/control_plane/`.
- The watcher lives with the daemon loops in `raios-runtime/src/daemon/`. It touches the file system, so it needs a threat model for the pull request: watch only registered project roots, do not follow symlinks out of them, cap file size, and never execute file content.
- Tests use `raios_core::test_support::IsolatedDb` or an in-memory connection. `scripts/check-test-isolation.sh` must pass.
- A user-visible change updates `CHANGELOG.md`. Before merge: `cargo fmt`, `cargo clippy -D warnings`, `cargo test --workspace --locked`.
- New CLI commands touch `raios-surface-cli`. New MCP tools (for example `claim_task`) also touch the four places listed in CLAUDE.md: tool schema and dispatch, the static manifest, capability defaults, and `raios-policy.toml`.

## Out of scope for now

- The tray app and the tmux panel. They read this model afterwards.
- Mirroring Claude Code's own to-do list (`TodoWrite`).
- Cleaning the old `Session: ...` rows.

## Built differently from the first design (2026-12-17)

- **Dependencies** are stored in a new table `cp_task_deps`, not `cp_task_edges`: that table requires a `task_graphs` row, and plan tasks must not have a graph.
- **Plan id** of imported tasks is `planfile:<path>`; unplanned tasks use `unplanned`. Both have `kind = 'plan'`. Origin labels `plan` and `unplanned` were added before `task_graph`.
- **Claim** is `cp_task_claim(root_run_id, task_id, as_subagent)`. A subagent passes `--subagent`, because it inherits the session's environment and cannot be told apart otherwise.
- **`add --attach`** starts the new task at once with a task run; the root run is not moved.
- **Grace period** is the environment variable `RAIOS_TASK_GRACE_MINUTES` (default 15), read by the daemon tick.
- **Watcher** is a daemon worker (`daemon/plan_sync.rs`), not `raios-hub`. It imports `plans/*.md` always and `specs/*.md` only when they have checkboxes (a design document without boxes would turn every heading into a task). It scans registered projects at start. No echo guard: importing a file the sync just wrote changes nothing.
- **Unplanned work** is not a holder task row. `raios tasks list` shows running wrapper sessions with no running task run, which needs no new rows and no change to session start. The session's own `Session: ...` task is unchanged, so it still ends `failed` on a non-zero exit.
- **Wrapper:** the managed session block in `~/.claude/CLAUDE.md` gained one line naming the task commands. Codex and OpenCode get nothing from the wrapper; their instruction comes from the constitution line.
- **Dispatch** (built, except `--worktree`) never claims for the receiver: the prompt tells the new session or subagent to run `raios tasks claim <id>` itself, so the atomic claim and the one-run rule hold. First prompt per agent follows `agent_runner.rs`: positional for claude and codex, `--prompt` for opencode, `--prompt-interactive` for agy. `RAIOS_WRAPPER_RUN_ID` is set for every agent, so claim works for all four.
- **`dispatch --worktree`** creates a swarm row with `cp_task_id` set and `cp_agent_run_id` NULL (`SwarmStore::create_for_plan_task`). `SwarmStore::set_status` writes to `cp_*` only when both ids are present, so `swarm approve` / `reject` merge or discard the git branch and never complete or cancel the plan task. The task state comes from `raios task-update`; completing the task moves the swarm row to review. The `swarm` workflow code is unchanged.
- **First run found a flood (2026-12-17):** after the install, the daemon imported 10,369 tasks from 306 plan files, almost all from old plans whose boxes were never ticked, and three copies of plans that live in several git worktrees. Fixes: the start-up scan only takes plans no older than `RAIOS_PLAN_IMPORT_DAYS` (default 14; age is the older of the file date and the date in the name, because a checkout renews file dates), and `raios plan prune` removes never-started tasks of old plans that nobody worked on. Copies of one plan in several git worktrees are tracked once (below).
- **One copy per plan across worktrees.** `repo_file` reads `.git` (a directory in the main checkout, `gitdir: <common>/worktrees/<name>` in a linked worktree), so two paths with the same shared git dir and the same path below the worktree root are one plan. `tracked_twin` picks the copy to keep: agent work first (a run, or a task `in_progress`; boxes ticked in the file do not count, every copy has them), then the main checkout, then the smaller path. The daemon scans main checkouts first and skips a copy whose twin is tracked; `raios plan prune` removes copies already imported, whatever their age. Writing a status back goes to the tracked copy, which can be in another worktree than the agent's.
- **Not built yet:** `raios plan list/show`, resume re-take, the swarm variant for an existing task (needed by `--worktree`), the constitution line.

## Open points

Still open:

- TUI and VS Code views that list runs: not read. They will see extra runs of providers `task` and `subagent`.
- `swarm`: whether to extend `create_swarm_workflow` or add a sibling for an existing task. Decide at the skeleton.
- Where the grace period (default 15 minutes) is configured.
- Plans without checkboxes (the existing R-AI-OS plans have none) import as one task per heading, `queued` or `ready` by their dependencies.
- Work tree: the R-AI-OS tree holds someone's work in progress on `fix/project-scoped-inbox`, an uncommitted memory-search change (4 files, from this session) and this spec. The task work needs its own branch. Do not start Rust before the owner decides how to separate them.

Settled by reading the code (2026-12-17):

- Nothing starts agents from `ready` tasks. See "Safety of the ready queue".
- `queued` and `ready` already exist in the task graph code; the spec reuses them.
- The dead-session path is `reconcile_sessions`; release goes there.
- The command noun is `tasks` (plural); `raios task "<description>"` is not touched.
