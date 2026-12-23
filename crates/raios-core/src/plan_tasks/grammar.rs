//! Pure parser for the plan markdown grammar. No database, no file access.

use raios_contracts::TaskState;

/// One parsed plan item: a heading with checkboxes, or one checkbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlanItem {
    /// Ordinal path inside the file (`2`, `2.1`). Survives title edits; reordering changes it.
    pub item_key: String,
    /// Key of the parent item, for a checkbox under a heading.
    pub parent_key: Option<String>,
    /// Title without markers and annotations.
    pub title: String,
    /// State read from the marker. Headings and unmarked items are `Queued`;
    /// `Queued` versus `Ready` is decided later from dependencies.
    pub marker: TaskState,
    /// `(parallel)` was written.
    pub parallel: bool,
    /// Item keys this item waits for: the previous sibling unless `(parallel)`,
    /// or the siblings named by `(after: ...)`.
    pub after: Vec<String>,
    /// `(agent: codex)` hint.
    pub agent_hint: Option<String>,
    /// `(verify: cargo test -p x)`: run before the task may be completed. Only the item's own marker.
    pub verify: Option<String>,
    /// `files: a.rs, b.rs` line under the item.
    pub files: Vec<String>,
    /// 1-based line of the item, for warnings and marker rewrites.
    pub line: usize,
}

/// Result of parsing one file.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ParsedPlan {
    /// Plan title: the first `#` heading.
    pub title: Option<String>,
    /// Items in file order.
    pub items: Vec<PlanItem>,
    /// Lines that could not be read, as `line: reason`.
    pub warnings: Vec<String>,
    /// The file has at least one checkbox. A design document without any is not a plan.
    pub has_checkboxes: bool,
}

struct Raw {
    level: usize, // heading level 1..6, or 100 + indent for a checkbox
    is_heading: bool,
    title: String,
    marker: TaskState,
    parallel: bool,
    after_nums: Vec<usize>,
    agent_hint: Option<String>,
    verify: Option<String>,
    files: Vec<String>,
    line: usize,
    parent: Option<usize>,
    has_check: bool, // this node or a descendant is a checkbox
}

fn marker_state(c: char) -> Option<TaskState> {
    match c {
        ' ' => Some(TaskState::Queued),
        '~' => Some(TaskState::InProgress),
        'x' | 'X' => Some(TaskState::Completed),
        '-' => Some(TaskState::Cancelled),
        _ => None,
    }
}

/// Split `- [x] text` into (indent width, marker char, text).
fn checkbox(line: &str) -> Option<(usize, char, &str)> {
    let indent = line.len() - line.trim_start().len();
    let rest = line.trim_start();
    let rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))?;
    let mut chars = rest.chars();
    if chars.next()? != '[' {
        return None;
    }
    let c = chars.next()?;
    if chars.next()? != ']' {
        return None;
    }
    let text = chars.as_str();
    if !text.is_empty() && !text.starts_with(' ') {
        return None;
    }
    Some((indent, c, text.trim()))
}

/// Strip trailing `(parallel)`, `(after: 1, 3)`, `(agent: x)` annotations.
fn annotations(
    title: &str,
    line: usize,
    warnings: &mut Vec<String>,
) -> (String, bool, Vec<usize>, Option<String>, Option<String>) {
    let mut t = title.trim().to_string();
    let (mut parallel, mut after, mut agent, mut verify) = (false, Vec::new(), None, None);
    while t.ends_with(')') {
        let Some(open) = t.rfind('(') else { break };
        let inner = t[open + 1..t.len() - 1].trim().to_string();
        let lower = inner.to_lowercase();
        if lower == "parallel" {
            parallel = true;
        } else if let Some(v) = lower.strip_prefix("after:") {
            for part in v.split(',') {
                match part.trim().parse::<usize>() {
                    Ok(n) => after.push(n),
                    Err(_) => warnings.push(format!("{line}: bad number in (after: ...)")),
                }
            }
        } else if let Some(v) = lower.strip_prefix("agent:") {
            let v = v.trim();
            if !v.is_empty() {
                agent = Some(v.to_string());
            }
        } else if lower.starts_with("verify:") {
            // Keep the case of the command; `lower` is only for matching the marker.
            let v = inner["verify:".len()..].trim();
            if !v.is_empty() {
                verify = Some(v.to_string());
            }
        } else {
            break;
        }
        t.truncate(open);
        t = t.trim_end().to_string();
    }
    (t, parallel, after, agent, verify)
}

fn files_line(line: &str) -> Option<Vec<String>> {
    let t = line.trim().trim_start_matches(['-', '*']).trim();
    let rest = t
        .strip_prefix("files:")
        .or_else(|| t.strip_prefix("Files:"))?;
    let files: Vec<String> = rest
        .split(',')
        .map(|f| f.trim().trim_matches('`').to_string())
        .filter(|f| !f.is_empty())
        .collect();
    Some(files)
}

/// Parse plan markdown into items.
pub fn parse_plan(text: &str) -> ParsedPlan {
    let mut out = ParsedPlan::default();
    let mut raws: Vec<Raw> = Vec::new();
    let mut stack: Vec<usize> = Vec::new();
    let mut fenced = false;

    for (i, line) in text.lines().enumerate() {
        let n = i + 1;
        if line.trim_start().starts_with("```") || line.trim_start().starts_with("~~~") {
            fenced = !fenced;
            continue;
        }
        if fenced {
            continue;
        }
        let hashes = line.chars().take_while(|c| *c == '#').count();
        let is_heading = (1..=6).contains(&hashes) && line[hashes..].starts_with(' ');
        if is_heading {
            let raw_title = line[hashes..].trim();
            if hashes == 1 && out.title.is_none() {
                out.title = Some(raw_title.to_string());
                continue;
            }
            let (title, parallel, after_nums, agent_hint, verify) =
                annotations(raw_title, n, &mut out.warnings);
            while stack.last().is_some_and(|&p| raws[p].level >= hashes) {
                stack.pop();
            }
            raws.push(Raw {
                level: hashes,
                is_heading: true,
                title,
                marker: TaskState::Queued,
                parallel,
                after_nums,
                agent_hint,
                verify,
                files: vec![],
                line: n,
                parent: stack.last().copied(),
                has_check: false,
            });
            stack.push(raws.len() - 1);
        } else if let Some((indent, c, body)) = checkbox(line) {
            let Some(marker) = marker_state(c) else {
                out.warnings
                    .push(format!("{n}: unknown checkbox marker [{c}]"));
                continue;
            };
            let (title, parallel, after_nums, agent_hint, verify) =
                annotations(body, n, &mut out.warnings);
            let level = 100 + indent;
            while stack
                .last()
                .is_some_and(|&p| !raws[p].is_heading && raws[p].level >= level)
            {
                stack.pop();
            }
            let parent = stack.last().copied();
            raws.push(Raw {
                level,
                is_heading: false,
                title,
                marker,
                parallel,
                after_nums,
                agent_hint,
                verify,
                files: vec![],
                line: n,
                parent,
                has_check: true,
            });
            let idx = raws.len() - 1;
            let mut p = parent;
            while let Some(pi) = p {
                raws[pi].has_check = true;
                p = raws[pi].parent;
            }
            stack.push(idx);
        } else if let Some(files) = files_line(line) {
            if let Some(&top) = stack.last() {
                raws[top].files.extend(files);
            }
        }
    }

    // A file with any checkbox: only headings that contain one are tasks.
    // A file with none: every heading is a task.
    let any_check = raws.iter().any(|r| !r.is_heading);
    out.has_checkboxes = any_check;
    let keep: Vec<bool> = raws
        .iter()
        .map(|r| !r.is_heading || r.has_check || !any_check)
        .collect();

    // Nearest kept ancestor.
    let kept_parent = |mut p: Option<usize>| {
        while let Some(pi) = p {
            if keep[pi] {
                return Some(pi);
            }
            p = raws[pi].parent;
        }
        None
    };
    let mut keys: Vec<Option<String>> = vec![None; raws.len()];
    let mut kids: std::collections::HashMap<Option<usize>, Vec<usize>> =
        std::collections::HashMap::new();
    // Position among the kept siblings, 1-based. Found while collecting them: searching the
    // sibling list for every item would be quadratic in the number of items.
    let mut ordinal = vec![0usize; raws.len()];
    for (i, r) in raws.iter().enumerate() {
        if keep[i] {
            let par = kept_parent(r.parent);
            let list = kids.entry(par).or_default();
            list.push(i);
            ordinal[i] = list.len();
        }
    }
    for (i, r) in raws.iter().enumerate() {
        if !keep[i] {
            continue;
        }
        let par = kept_parent(r.parent);
        let sibs = &kids[&par];
        let ord = ordinal[i];
        keys[i] = Some(match par {
            Some(p) => format!("{}.{ord}", keys[p].as_deref().unwrap_or("")),
            None => ord.to_string(),
        });
        let mut after = Vec::new();
        if r.after_nums.is_empty() {
            if !r.parallel && ord > 1 {
                after.push(keys[sibs[ord - 2]].clone().unwrap_or_default());
            }
        } else {
            for &num in &r.after_nums {
                match sibs.get(num.wrapping_sub(1)) {
                    Some(&s) if s != i && num >= 1 && s < i => {
                        after.push(keys[s].clone().unwrap_or_default())
                    }
                    _ => out.warnings.push(format!(
                        "{}: (after: {num}) names no earlier sibling",
                        r.line
                    )),
                }
            }
        }
        out.items.push(PlanItem {
            item_key: keys[i].clone().unwrap_or_default(),
            parent_key: par.and_then(|p| keys[p].clone()),
            title: r.title.clone(),
            marker: r.marker,
            parallel: r.parallel,
            after,
            agent_hint: r.agent_hint.clone(),
            verify: r.verify.clone(),
            files: r.files.clone(),
            line: r.line,
        });
    }
    out
}

/// Return `text` with the checkbox marker on `line` replaced by the marker of `state`.
/// `None` when the line is not a checkbox (headings have no marker).
pub fn write_marker(text: &str, line: usize, state: TaskState) -> Option<String> {
    let ch = match state {
        TaskState::InProgress => '~',
        TaskState::Completed => 'x',
        TaskState::Cancelled => '-',
        TaskState::Queued | TaskState::Ready | TaskState::Failed => ' ',
    };
    let mut out = String::with_capacity(text.len());
    let mut done = false;
    for (i, l) in text.split_inclusive('\n').enumerate() {
        if i + 1 == line {
            let (indent, c, _) = checkbox(l.trim_end_matches(['\n', '\r']))?;
            let open = l.find('[')?;
            debug_assert!(open >= indent && c != '\0');
            out.push_str(&l[..open + 1]);
            out.push(ch);
            out.push_str(&l[open + 1 + c.len_utf8()..]);
            done = true;
        } else {
            out.push_str(l);
        }
    }
    done.then_some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = "# Plan X\n\n## A schema\n- [x] one\n- [~] two\n- [ ] three (parallel)\n\n## B parser (agent: codex)\nfiles: a.rs, `b.rs`\n- [ ] p1\n  - [ ] p1a\n- [ ] p2 (after: 1)\n\n## C docs (after: 1)\n- [-] d\n\n## Notes\nno boxes here\n```\n## not a heading\n- [ ] not a task\n```\n";

    #[test]
    fn verify_marker_keeps_the_command_as_written() {
        let p = parse_plan("# P\n- [ ] build it (verify: cargo test -p Raios-Core) (agent: codex)\n- [ ] no marker\n");
        let it = &p.items[0];
        assert_eq!(it.verify.as_deref(), Some("cargo test -p Raios-Core"));
        assert_eq!(it.agent_hint.as_deref(), Some("codex"));
        assert_eq!(it.title, "build it");
        assert_eq!(p.items[1].verify, None);
    }

    fn item<'a>(p: &'a ParsedPlan, key: &str) -> &'a PlanItem {
        p.items
            .iter()
            .find(|i| i.item_key == key)
            .unwrap_or_else(|| panic!("no {key}"))
    }

    #[test]
    fn keys_titles_and_title() {
        let p = parse_plan(PLAN);
        assert_eq!(p.title.as_deref(), Some("Plan X"));
        let keys: Vec<_> = p.items.iter().map(|i| i.item_key.as_str()).collect();
        assert_eq!(
            keys,
            ["1", "1.1", "1.2", "1.3", "2", "2.1", "2.1.1", "2.2", "3", "3.1"]
        );
        assert_eq!(item(&p, "2").title, "B parser");
        assert_eq!(item(&p, "2.1.1").parent_key.as_deref(), Some("2.1"));
    }

    #[test]
    fn markers_and_annotations() {
        let p = parse_plan(PLAN);
        assert_eq!(item(&p, "1.1").marker, TaskState::Completed);
        assert_eq!(item(&p, "1.2").marker, TaskState::InProgress);
        assert_eq!(item(&p, "3.1").marker, TaskState::Cancelled);
        assert!(item(&p, "1.3").parallel);
        assert_eq!(item(&p, "2").agent_hint.as_deref(), Some("codex"));
        assert_eq!(item(&p, "2").files, ["a.rs", "b.rs"]);
    }

    #[test]
    fn dependencies() {
        let p = parse_plan(PLAN);
        assert!(item(&p, "1").after.is_empty());
        assert_eq!(item(&p, "1.2").after, ["1.1"]);
        assert!(item(&p, "1.3").after.is_empty()); // parallel
        assert_eq!(item(&p, "2").after, ["1"]);
        assert_eq!(item(&p, "2.2").after, ["2.1"]); // (after: 1)
        assert_eq!(item(&p, "3").after, ["1"]); // (after: 1) overrides previous sibling
    }

    #[test]
    fn headings_without_boxes_and_code_fences_are_ignored() {
        let p = parse_plan(PLAN);
        assert!(p
            .items
            .iter()
            .all(|i| i.title != "Notes" && i.title != "not a task"));
    }

    #[test]
    fn plan_without_boxes_is_one_task_per_heading() {
        let p = parse_plan("# T\n## One\ntext\n## Two\n");
        let t: Vec<_> = p.items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(t, ["One", "Two"]);
        assert_eq!(p.items[1].after, ["1"]);
    }

    #[test]
    fn checkboxes_are_reported() {
        assert!(parse_plan(PLAN).has_checkboxes);
        assert!(!parse_plan("# T\n## One\ntext\n").has_checkboxes);
    }

    #[test]
    fn a_file_with_many_items_parses_in_linear_time() {
        let text = "- [ ] x\n".repeat(60_000);
        let p = parse_plan(&text);
        assert_eq!(p.items.len(), 60_000);
        assert_eq!(p.items[59_999].item_key, "60000");
    }

    #[test]
    fn bad_after_warns() {
        let p = parse_plan("## A\n- [ ] x (after: 9)\n");
        assert_eq!(p.warnings.len(), 1);
        assert!(p.warnings[0].starts_with("2:"));
    }

    #[test]
    fn write_marker_changes_only_that_line() {
        let out = write_marker(PLAN, 5, TaskState::Completed).unwrap();
        assert!(out.contains("- [x] two"));
        assert_eq!(out.len(), PLAN.len());
        assert_eq!(out.replace("[x] two", "[~] two"), PLAN);
        assert!(write_marker(PLAN, 3, TaskState::Completed).is_none()); // heading
        assert!(write_marker(PLAN, 999, TaskState::Completed).is_none());
    }
}
