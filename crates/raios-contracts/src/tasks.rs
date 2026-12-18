//! Task tracking contracts: plan tasks, claims and task briefs.
//!
//! See `docs/superpowers/specs/2026-12-17-task-tracking-design.md`.

use serde::{Deserialize, Serialize};

/// State of one task as agents and surfaces see it.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskState {
    /// Waiting for a dependency. Marker `[ ]`.
    Queued,
    /// All dependencies are done and nobody holds it. Marker `[ ]`.
    Ready,
    /// A run holds it. Marker `[~]`.
    InProgress,
    /// Done. Marker `[x]`.
    Completed,
    /// Dropped on purpose. Marker `[-]`.
    Cancelled,
    /// Stopped with an error.
    Failed,
}

/// What kind of row a task is.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    /// Imported from a plan file or created with `raios tasks add`.
    Plan,
    /// Where a session sits when it has no real task ("unplanned work").
    Holder,
}

/// One task with its place in the tree.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskNodeDto {
    /// Task identifier.
    pub id: String,
    /// Parent task, when this is a sub-task.
    pub parent_id: Option<String>,
    /// Short title.
    pub title: String,
    /// Current state.
    pub state: TaskState,
    /// Row kind.
    pub kind: TaskKind,
    /// Plan file the task came from, when it came from one.
    pub source_path: Option<String>,
    /// Tasks that must be completed first.
    pub depends_on: Vec<String>,
    /// Sub-tasks completed, for a parent task.
    pub done: u32,
    /// Sub-tasks in total, for a parent task.
    pub total: u32,
    /// Agent suggested by `(agent: x)` in the plan, if any.
    pub agent_hint: Option<String>,
    /// Run that currently holds the task.
    pub running_run_id: Option<String>,
    /// Name of the registered project the task belongs to, when it has one.
    #[serde(default)]
    pub project: Option<String>,
}

/// Outcome of importing one plan file.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct PlanImportReportDto {
    /// Tasks created.
    pub created: u32,
    /// Existing tasks whose title or order changed.
    pub updated: u32,
    /// Tasks whose file state differed from the database state.
    pub conflicts: u32,
    /// Plan lines the parser could not read, as `line: reason`.
    pub warnings: Vec<String>,
}

/// Self-contained brief given to the session or subagent that takes a task.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskBriefDto {
    /// Task identifier.
    pub task_id: String,
    /// Title.
    pub title: String,
    /// Description and acceptance criteria, as written in the plan.
    pub description: String,
    /// Plan file and heading the task belongs to.
    pub plan_ref: Option<String>,
    /// Files the plan names for this task.
    pub files: Vec<String>,
    /// Summaries of the tasks this one depends on.
    pub dependency_summaries: Vec<DependencySummaryDto>,
    /// Agent suggested by `(agent: x)` on the task or a parent heading.
    #[serde(default)]
    pub agent_hint: Option<String>,
}

/// Summary a finished task left for its successors.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct DependencySummaryDto {
    /// Finished task.
    pub task_id: String,
    /// Its title.
    pub title: String,
    /// What was done, as written by the agent. Empty when the agent gave none.
    pub summary: String,
}

/// Result of `raios tasks claim`.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ClaimResultDto {
    /// The brief of the claimed task, or `None` when nothing was ready.
    pub brief: Option<TaskBriefDto>,
    /// Run opened for the claim.
    pub run_id: Option<String>,
}
