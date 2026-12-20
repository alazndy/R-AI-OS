//! What the window shows: typed JSON from `raios ... --json`, and the pure functions on it.
//! Nothing here touches the GUI, so it is tested without a display.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::process::Command;

use anyhow::{bail, Context, Result};
use raios_contracts::{TaskKind, TaskNodeDto, TaskState};
use serde::Deserialize;

pub const STALE_MEMORY_DAYS: i64 = 30;
pub const NO_PROJECT: &str = "(proje yok)";
pub const NO_PLAN: &str = "Plansız görevler";
pub const AGENTS: [&str; 4] = ["claude", "codex", "opencode", "agy"];

/// `raios tasks list --all --json`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct TaskList {
    pub tasks: Vec<TaskNodeDto>,
    #[serde(default)]
    pub sessions_without_task: Vec<SessionWithoutTask>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SessionWithoutTask {
    pub agent: String,
    pub project: Option<String>,
}

/// One row of `raios handoffs list --json`.
#[derive(Debug, Clone, Deserialize)]
pub struct Handoff {
    pub id: String,
    pub from_agent: String,
    pub to_agent: String,
    pub project: Option<String>,
    /// Where the handoff was written; the agent that takes it starts there.
    #[serde(default)]
    pub directory: Option<String>,
    pub created_at: String,
    pub delivery_status: String,
    pub user_status: Option<String>,
    pub message: String,
}

/// `raios reflect --json`.
#[derive(Debug, Clone, Default, Deserialize)]
pub struct Reflect {
    #[serde(default)]
    pub projects: Vec<ProjectHealth>,
    pub score: Option<i64>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct ProjectHealth {
    pub name: String,
    #[serde(default)]
    pub dirty_files: i64,
    #[serde(default = "yes")]
    pub has_memory: bool,
    pub memory_stale_days: Option<i64>,
    pub last_commit_days: Option<i64>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize)]
pub struct RegisteredProject {
    pub name: String,
    pub path: String,
}

/// Folders whose children are projects themselves; any other parent is a project holding checkouts.
const PROJECT_ROOTS: [&str; 3] = ["Projects", "external", ""];

/// `main` inside `GT-Launcher/` is shown as `GT-Launcher / main`. The bare name stays when two
/// registered projects share it, or when the folder sits directly in a project root.
pub fn display_name(name: &str, registry: &[RegisteredProject]) -> String {
    let mut found = registry
        .iter()
        .filter(|r| r.name.trim_end_matches("/memory.md") == name);
    let (Some(r), None) = (found.next(), found.next()) else {
        return name.to_string();
    };
    // `path` is the project's memory.md: project dir, then its parent.
    let parent = std::path::Path::new(&r.path)
        .parent()
        .and_then(|d| d.parent())
        .and_then(|d| d.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("");
    if PROJECT_ROOTS.contains(&parent) {
        name.to_string()
    } else {
        format!("{parent} / {name}")
    }
}

/// Everything one refresh brings. A part that failed to load is `None` / empty, never an error.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub tasks: Option<TaskList>,
    pub handoffs: Vec<Handoff>,
    pub reflect: Reflect,
    pub daemon_active: bool,
    pub registry: Vec<RegisteredProject>,
}

/// A task with its sub-tasks, as shown in the tree.
#[derive(Debug, Clone, PartialEq)]
pub struct Node {
    pub task: TaskNodeDto,
    pub children: Vec<Node>,
}

/// Top-level tasks of one plan file.
#[derive(Debug, Clone, PartialEq)]
pub struct PlanGroup {
    pub name: String,
    pub nodes: Vec<Node>,
}

/// Run `raios <args>` and parse its stdout as JSON.
pub fn run_json<T: for<'de> Deserialize<'de>>(raios: &Path, args: &[&str]) -> Result<T> {
    let out = Command::new(raios)
        .args(args)
        .output()
        .with_context(|| format!("run {}", raios.display()))?;
    if !out.status.success() {
        bail!(
            "raios {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    serde_json::from_slice(&out.stdout).with_context(|| format!("parse `raios {}`", args.join(" ")))
}

/// Load one snapshot. `with_reflect` adds the slow project-health scan (`reflect` can take a
/// minute); call this off the UI thread. The commands run side by side.
pub fn fetch(raios: &Path, with_reflect: bool) -> Snapshot {
    std::thread::scope(|s| {
        let tasks =
            s.spawn(|| run_json::<TaskList>(raios, &["tasks", "list", "--all", "--json"]).ok());
        let handoffs = s.spawn(|| {
            run_json::<Vec<Handoff>>(raios, &["handoffs", "list", "--json"]).unwrap_or_default()
        });
        let registry = s.spawn(|| {
            run_json::<Vec<RegisteredProject>>(raios, &["projects", "--json"]).unwrap_or_default()
        });
        let reflect = s.spawn(|| {
            if with_reflect {
                run_json::<Reflect>(raios, &["reflect", "--json"]).unwrap_or_default()
            } else {
                Reflect::default()
            }
        });
        Snapshot {
            daemon_active: daemon_active(),
            tasks: tasks.join().ok().flatten(),
            handoffs: handoffs.join().unwrap_or_default(),
            reflect: reflect.join().unwrap_or_default(),
            registry: registry.join().unwrap_or_default(),
        }
    })
}

fn daemon_active() -> bool {
    Command::new("systemctl")
        .args(["--user", "is-active", "raios-hub.service"])
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).trim() == "active")
}

/// Handoffs still waiting for the receiving agent: approved, and not completed or removed.
pub fn open_handoffs(handoffs: &[Handoff]) -> Vec<&Handoff> {
    handoffs
        .iter()
        .filter(|h| {
            h.delivery_status == "approved" && h.user_status.as_deref().is_none_or(str::is_empty)
        })
        .collect()
}

/// `raios run` takes the newest open handoff of a project and agent, never a chosen one. So only
/// that handoff may be started from the window; an older one would start the wrong work.
pub fn is_next_handoff(h: &Handoff, handoffs: &[Handoff]) -> bool {
    open_handoffs(handoffs).iter().all(|o| {
        o.id == h.id
            || o.project != h.project
            || o.to_agent != h.to_agent
            || o.created_at < h.created_at
    })
}

fn state_order(s: TaskState) -> u8 {
    match s {
        TaskState::InProgress => 0,
        TaskState::Ready => 1,
        TaskState::Queued => 2,
        TaskState::Failed => 3,
        TaskState::Completed => 4,
        TaskState::Cancelled => 5,
    }
}

fn project_of(t: &TaskNodeDto) -> &str {
    t.project.as_deref().unwrap_or(NO_PROJECT)
}

/// The task tree. `project` keeps one project's tasks (`None` = all); completed and cancelled
/// branches go when `show_done` is false; a parent stays while any child stays.
pub fn build_tree(tasks: &[TaskNodeDto], project: Option<&str>, show_done: bool) -> Vec<Node> {
    let ids: HashSet<&str> = tasks.iter().map(|t| t.id.as_str()).collect();
    let mut kids: HashMap<Option<&str>, Vec<&TaskNodeDto>> = HashMap::new();
    for t in tasks {
        let parent = t.parent_id.as_deref().filter(|p| ids.contains(p));
        kids.entry(parent).or_default().push(t);
    }
    fn node(
        t: &TaskNodeDto,
        kids: &HashMap<Option<&str>, Vec<&TaskNodeDto>>,
        project: Option<&str>,
        show_done: bool,
    ) -> Option<Node> {
        let children: Vec<Node> = kids
            .get(&Some(t.id.as_str()))
            .into_iter()
            .flatten()
            .filter_map(|c| node(c, kids, project, show_done))
            .collect();
        let own = project.is_none_or(|p| project_of(t) == p)
            && (show_done || !matches!(t.state, TaskState::Completed | TaskState::Cancelled));
        (own || !children.is_empty()).then(|| Node {
            task: t.clone(),
            children,
        })
    }
    let mut roots: Vec<&TaskNodeDto> = kids.get(&None).cloned().unwrap_or_default();
    roots.sort_by(|a, b| (state_order(a.state), &a.title).cmp(&(state_order(b.state), &b.title)));
    roots
        .into_iter()
        .filter_map(|t| node(t, &kids, project, show_done))
        .collect()
}

fn plan_name(t: &TaskNodeDto) -> String {
    t.source_path
        .as_deref()
        .and_then(|p| Path::new(p).file_name())
        .map_or_else(|| NO_PLAN.to_string(), |n| n.to_string_lossy().into_owned())
}

/// Every task of a tree, parents first.
pub fn iter_tasks(nodes: &[Node]) -> Vec<&TaskNodeDto> {
    let mut out = Vec::new();
    for n in nodes {
        out.push(&n.task);
        out.extend(iter_tasks(&n.children));
    }
    out
}

/// Top-level nodes grouped by plan file, groups with running work first, then by name.
pub fn group_by_plan(nodes: Vec<Node>) -> Vec<PlanGroup> {
    let mut groups: BTreeMap<String, Vec<Node>> = BTreeMap::new();
    for n in nodes {
        groups.entry(plan_name(&n.task)).or_default().push(n);
    }
    let mut out: Vec<PlanGroup> = groups
        .into_iter()
        .map(|(name, nodes)| PlanGroup { name, nodes })
        .collect();
    let active = |g: &PlanGroup| {
        iter_tasks(&g.nodes)
            .iter()
            .any(|t| t.state == TaskState::InProgress)
    };
    out.sort_by_key(|g| !active(g)); // stable: name order is kept inside each half
    out
}

/// A ready task with no sub-tasks. A parent is started through its sub-tasks.
pub fn is_startable(task: &TaskNodeDto, all: &[TaskNodeDto]) -> bool {
    task.state == TaskState::Ready
        && !all
            .iter()
            .any(|t| t.parent_id.as_deref() == Some(task.id.as_str()))
}

/// (running, ready) counted over leaf tasks only. A parent's state is derived from its children
/// (a parent with one finished child reads "in progress"), so counting it would report work
/// that nobody is doing.
pub fn work_counts(tasks: &[TaskNodeDto]) -> (usize, usize) {
    let parents: HashSet<&str> = tasks
        .iter()
        .filter_map(|t| t.parent_id.as_deref())
        .collect();
    let leaves = tasks.iter().filter(|t| !parents.contains(t.id.as_str()));
    leaves.fold((0, 0), |(run, ready), t| {
        (
            run + usize::from(t.state == TaskState::InProgress),
            ready + usize::from(t.state == TaskState::Ready),
        )
    })
}

/// A leaf task that has not run yet (or failed) can be cancelled. A running one holds a claim, and a
/// parent's state comes from its children, so neither is offered.
pub fn is_cancellable(task: &TaskNodeDto, all: &[TaskNodeDto]) -> bool {
    matches!(
        task.state,
        TaskState::Ready | TaskState::Queued | TaskState::Failed
    ) && !all
        .iter()
        .any(|t| t.parent_id.as_deref() == Some(task.id.as_str()))
}

/// Plan titles keep their Markdown emphasis (`**Step 1: ...**`); the window shows plain text.
pub fn clean_title(title: &str) -> String {
    title.replace("**", "").trim().to_string()
}

/// Per-project counts for the project list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectRow {
    pub name: String,
    /// What the list shows; `name` is what tasks and health reports use.
    pub label: String,
    pub running: usize,
    pub ready: usize,
    pub dirty: i64,
}

/// One row per project that has tasks or a health entry, sorted by name ignoring case.
/// Counts cover leaf tasks only: a parent's state is derived from its children.
pub fn project_rows(snap: &Snapshot) -> Vec<ProjectRow> {
    let mut rows: BTreeMap<String, ProjectRow> = BTreeMap::new();
    if let Some(list) = &snap.tasks {
        let parents: HashSet<&str> = list
            .tasks
            .iter()
            .filter_map(|t| t.parent_id.as_deref())
            .collect();
        for t in list
            .tasks
            .iter()
            .filter(|t| !parents.contains(t.id.as_str()))
        {
            let r = rows.entry(project_of(t).to_string()).or_default();
            r.running += usize::from(t.state == TaskState::InProgress);
            r.ready += usize::from(t.state == TaskState::Ready);
        }
    }
    for p in &snap.reflect.projects {
        rows.entry(p.name.clone()).or_default().dirty = p.dirty_files;
    }
    let mut out: Vec<ProjectRow> = rows
        .into_iter()
        .map(|(name, r)| ProjectRow {
            label: display_name(&name, &snap.registry),
            name,
            ..r
        })
        .collect();
    out.sort_by_key(|r| r.label.to_lowercase());
    out
}

/// Plan leaf tasks that need a person: failed ones, and ones marked in progress that no run holds
/// (the session died or was released by hand). Session rows are skipped: they have no plan to fix.
pub fn needs_attention(tasks: &[TaskNodeDto]) -> HashSet<String> {
    let parents: HashSet<&str> = tasks
        .iter()
        .filter_map(|t| t.parent_id.as_deref())
        .collect();
    tasks
        .iter()
        .filter(|t| t.kind == TaskKind::Plan && !parents.contains(t.id.as_str()))
        .filter(|t| {
            t.state == TaskState::Failed
                || (t.state == TaskState::InProgress && t.running_run_id.is_none())
        })
        .map(|t| t.id.clone())
        .collect()
}

/// Projects whose `memory.md` is missing or older than [`STALE_MEMORY_DAYS`], worst first.
pub fn stale_memory(reflect: &Reflect) -> Vec<&ProjectHealth> {
    let mut v: Vec<&ProjectHealth> = reflect
        .projects
        .iter()
        .filter(|p| !p.has_memory || p.memory_stale_days.unwrap_or(0) > STALE_MEMORY_DAYS)
        .collect();
    v.sort_by_key(|p| {
        std::cmp::Reverse(if p.has_memory {
            p.memory_stale_days.unwrap_or(0)
        } else {
            i64::MAX
        })
    });
    v
}

pub fn state_label(state: TaskState) -> &'static str {
    match state {
        TaskState::Queued => "sırada",
        TaskState::Ready => "hazır",
        TaskState::InProgress => "çalışıyor",
        TaskState::Completed => "tamamlandı",
        TaskState::Cancelled => "iptal",
        TaskState::Failed => "başarısız",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use raios_contracts::TaskKind;

    fn task(
        id: &str,
        title: &str,
        state: TaskState,
        project: Option<&str>,
        parent: Option<&str>,
    ) -> TaskNodeDto {
        TaskNodeDto {
            id: id.into(),
            parent_id: parent.map(Into::into),
            title: title.into(),
            state,
            kind: TaskKind::Plan,
            source_path: None,
            depends_on: vec![],
            done: 0,
            total: 0,
            agent_hint: None,
            running_run_id: None,
            project: project.map(Into::into),
        }
    }

    fn sample() -> Vec<TaskNodeDto> {
        vec![
            task("p", "Plan", TaskState::InProgress, Some("app"), None),
            task("a", "step a", TaskState::InProgress, Some("app"), Some("p")),
            task("b", "step b", TaskState::Ready, Some("app"), Some("p")),
            task("c", "solo", TaskState::Ready, Some("other"), None),
            task("d", "no project", TaskState::Queued, None, None),
            task("e", "done thing", TaskState::Completed, Some("app"), None),
        ]
    }

    fn ids(nodes: &[Node]) -> Vec<&str> {
        nodes.iter().map(|n| n.task.id.as_str()).collect()
    }

    #[test]
    fn the_tree_nests_sub_tasks_and_filters_by_project() {
        let ts = sample();
        let tree = build_tree(&ts, None, true);
        let plan = tree.iter().find(|n| n.task.id == "p").unwrap();
        assert_eq!(ids(&plan.children), ["a", "b"]);
        assert_eq!(ids(&build_tree(&ts, Some("other"), true)), ["c"]);
        assert_eq!(ids(&build_tree(&ts, Some(NO_PROJECT), true)), ["d"]);
    }

    #[test]
    fn completed_work_can_be_hidden_but_a_parent_with_open_children_stays() {
        let ts = sample();
        let shown = ids(&build_tree(&ts, Some("app"), false)).join(",");
        assert!(!shown.contains('e'));
        assert!(shown.contains('p'));
    }

    #[test]
    fn roots_are_ordered_running_first_then_by_title() {
        let ts = sample();
        let tree = build_tree(&ts, None, true);
        assert_eq!(ids(&tree), ["p", "c", "d", "e"]); // running, ready, queued, completed
    }

    #[test]
    fn a_task_whose_parent_is_missing_becomes_a_root() {
        let ts = vec![task("x", "orphan", TaskState::Ready, None, Some("gone"))];
        assert_eq!(ids(&build_tree(&ts, None, true)), ["x"]);
    }

    #[test]
    fn only_a_ready_task_without_sub_tasks_is_startable() {
        let ts = sample();
        let startable: Vec<&str> = ts
            .iter()
            .filter(|t| is_startable(t, &ts))
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(startable, ["b", "c"]);
    }

    #[test]
    fn a_parent_derived_state_is_not_counted_as_work() {
        let ts = vec![
            task("p", "parent", TaskState::InProgress, None, None),
            task("a", "done child", TaskState::Completed, None, Some("p")),
            task("b", "next child", TaskState::Ready, None, Some("p")),
            task("r", "really running", TaskState::InProgress, None, None),
            task("y", "ready", TaskState::Ready, None, None),
        ];
        assert_eq!(work_counts(&ts), (1, 2));
    }

    #[test]
    fn only_a_waiting_or_failed_leaf_can_be_cancelled() {
        let ts = vec![
            task("p", "parent", TaskState::Queued, None, None),
            task("q", "queued leaf", TaskState::Queued, None, Some("p")),
            task("r", "running", TaskState::InProgress, None, None),
            task("d", "done", TaskState::Completed, None, None),
            task("f", "failed", TaskState::Failed, None, None),
            task("y", "ready", TaskState::Ready, None, None),
        ];
        let ids: Vec<&str> = ts
            .iter()
            .filter(|t| is_cancellable(t, &ts))
            .map(|t| t.id.as_str())
            .collect();
        assert_eq!(ids, ["q", "f", "y"]);
    }

    #[test]
    fn roots_group_by_plan_file_with_running_work_first() {
        let mut ts = vec![
            task("1", "x", TaskState::Ready, None, None),
            task("2", "y", TaskState::InProgress, None, None),
            task("3", "w", TaskState::Ready, None, None),
        ];
        ts[0].source_path = Some("/p/b-plan.md".into());
        ts[1].source_path = Some("/p/z-plan.md".into());
        let names: Vec<String> = group_by_plan(build_tree(&ts, None, true))
            .into_iter()
            .map(|g| g.name)
            .collect();
        assert_eq!(names, ["z-plan.md", "Plansız görevler", "b-plan.md"]);
    }

    #[test]
    fn project_rows_count_leaves_only_and_carry_dirty_files() {
        let snap = Snapshot {
            tasks: Some(TaskList {
                tasks: sample(),
                sessions_without_task: vec![],
            }),
            reflect: Reflect {
                projects: vec![ProjectHealth {
                    name: "app".into(),
                    dirty_files: 2,
                    has_memory: true,
                    memory_stale_days: Some(3),
                    last_commit_days: Some(1),
                }],
                score: Some(80),
            },
            ..Default::default()
        };
        let rows = project_rows(&snap);
        let app = rows.iter().find(|r| r.name == "app").unwrap();
        assert_eq!((app.running, app.ready, app.dirty), (1, 1, 2)); // parent "p" is not counted
        assert!(rows.iter().any(|r| r.name == NO_PROJECT));
    }

    #[test]
    fn only_waiting_handoffs_are_open() {
        let h = |status: &str, user: Option<&str>| Handoff {
            id: "i".into(),
            from_agent: "a".into(),
            to_agent: "b".into(),
            project: None,
            directory: None,
            created_at: "t".into(),
            delivery_status: status.into(),
            user_status: user.map(Into::into),
            message: "m".into(),
        };
        let all = [
            h("approved", None),
            h("approved", Some("completed")),
            h("rejected", Some("removed")),
            h("approved", Some("")),
        ];
        assert_eq!(open_handoffs(&all).len(), 2);
    }

    #[test]
    fn only_the_newest_open_handoff_of_a_project_and_agent_can_start() {
        let h = |id: &str, project: &str, at: &str| Handoff {
            id: id.into(),
            from_agent: "a".into(),
            to_agent: "claude_kaira".into(),
            project: Some(project.into()),
            directory: None,
            created_at: at.into(),
            delivery_status: "approved".into(),
            user_status: None,
            message: "m".into(),
        };
        let all = [
            h("old", "p", "2026-12-01 10:00:00"),
            h("new", "p", "2026-12-02 10:00:00"),
            h("other", "q", "2026-11-01 10:00:00"),
        ];
        assert!(!is_next_handoff(&all[0], &all));
        assert!(is_next_handoff(&all[1], &all));
        assert!(
            is_next_handoff(&all[2], &all),
            "another project is independent"
        );
    }

    #[test]
    fn checkouts_inside_a_project_folder_are_labelled_with_it() {
        let reg = |n: &str, p: &str| RegisteredProject {
            name: format!("{n}/memory.md"),
            path: p.into(),
        };
        let r = vec![
            reg("main", "/h/Projects/GT-Launcher/main/memory.md"),
            reg("relfix", "/h/Projects/GT-Launcher/relfix/memory.md"),
            reg("GTab", "/h/Projects/GTab/memory.md"),
            reg("filmcraft", "/h/Projects/external/filmcraft/memory.md"),
            reg("dup", "/h/Projects/A/dup/memory.md"),
            reg("dup", "/h/Projects/B/dup/memory.md"),
        ];
        assert_eq!(display_name("main", &r), "GT-Launcher / main");
        assert_eq!(display_name("GTab", &r), "GTab");
        assert_eq!(display_name("filmcraft", &r), "filmcraft");
        assert_eq!(display_name("dup", &r), "dup");
        assert_eq!(display_name("unknown", &r), "unknown");
    }

    #[test]
    fn needs_attention_lists_failed_and_orphaned_leaf_tasks_only() {
        let mut held = task("held", "held", TaskState::InProgress, None, None);
        held.running_run_id = Some("run".into());
        let tasks = vec![
            task("failed", "f", TaskState::Failed, None, None),
            task("orphan", "o", TaskState::InProgress, None, None),
            held,
            task("done", "d", TaskState::Completed, None, None),
            task("parent", "p", TaskState::Failed, None, None),
            task("child", "c", TaskState::Queued, None, Some("parent")),
        ];
        let mut got: Vec<String> = needs_attention(&tasks).into_iter().collect();
        got.sort();
        assert_eq!(got, ["failed", "orphan"]);
    }

    #[test]
    fn stale_and_missing_memory_are_listed_worst_first() {
        let p = |name: &str, has: bool, days: Option<i64>| ProjectHealth {
            name: name.into(),
            dirty_files: 0,
            has_memory: has,
            memory_stale_days: days,
            last_commit_days: None,
        };
        let r = Reflect {
            projects: vec![
                p("fresh", true, Some(3)),
                p("old", true, Some(90)),
                p("bare", false, None),
                p("edge", true, Some(30)),
            ],
            score: None,
        };
        let names: Vec<&str> = stale_memory(&r).iter().map(|p| p.name.as_str()).collect();
        assert_eq!(names, ["bare", "old"]);
    }

    #[test]
    fn markdown_emphasis_is_removed_from_titles() {
        assert_eq!(
            clean_title("**Step 1: Write the test**"),
            "Step 1: Write the test"
        );
    }

    #[test]
    fn the_real_json_shapes_parse() {
        let tasks = r#"{"sessions_without_task":[{"agent":"claude_kaira","project":null,"run_id":"r"}],
            "tasks":[{"id":"1","parent_id":null,"title":"t","state":"in_progress","kind":"plan","source_path":null,
            "depends_on":[],"done":0,"total":0,"agent_hint":null,"running_run_id":null}]}"#;
        let list: TaskList = serde_json::from_str(tasks).unwrap();
        assert_eq!(list.tasks[0].state, TaskState::InProgress);
        assert!(list.tasks[0].project.is_none()); // an older raios has no `project`
        let reflect = r#"{"projects":[{"name":"x","dirty_files":0,"has_memory":true,"has_readme":true,"has_sigmap":false,"last_commit_days":7,"memory_stale_days":14}],"score":79}"#;
        assert_eq!(
            serde_json::from_str::<Reflect>(reflect).unwrap().projects[0].memory_stale_days,
            Some(14)
        );
    }
}
