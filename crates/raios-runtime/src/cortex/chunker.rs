//! Cortex — Text Chunker
//!
//! Splits source files into semantically meaningful, overlapping chunks
//! suitable for embedding. Strategy:
//!   - Markdown: split on headings (##, ###) and blank-line paragraphs.
//!   - Code (rs/ts/py/js): split on top-level `fn`/`def`/`function`/`impl` blocks.
//!   - Fallback: sliding window of CHUNK_LINES lines, OVERLAP_LINES overlap.

use std::path::Path;

const CHUNK_LINES: usize = 30;
const OVERLAP_LINES: usize = 5;
const MAX_CHUNK_CHARS: usize = 1500;
const MAX_FILE_BYTES: usize = 512 * 1024; // 512 KB — skip large blobs

/// A single text chunk extracted from a file.
#[derive(Debug, Clone)]
pub struct Chunk {
    /// Absolute path of the source file.
    pub path: String,
    /// 1-indexed line where this chunk starts.
    pub start_line: usize,
    /// Text content (trimmed, max MAX_CHUNK_CHARS chars; longer sections become several chunks).
    pub text: String,
}

/// Split `content` into chunks according to the file's extension.
pub fn chunk_file(path: &Path, content: &str) -> Vec<Chunk> {
    if content.len() > MAX_FILE_BYTES {
        return vec![];
    }

    let path_str = path.to_string_lossy().into_owned();
    let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");

    match ext {
        "md" | "txt" => chunk_markdown(&path_str, content),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "cpp" | "c" => {
            chunk_code(&path_str, content)
        }
        _ => chunk_sliding_window(&path_str, content),
    }
}

// ─── Markdown chunker ─────────────────────────────────────────────────────────

fn chunk_markdown(path: &str, content: &str) -> Vec<Chunk> {
    let mut chunks = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    let mut start_line = 1usize;
    let mut current_start = 1usize;

    for (i, line) in content.lines().enumerate() {
        let line_no = i + 1;

        let is_blank = line.trim().is_empty();

        // Flush on heading or after accumulating enough blank-paragraph text.
        // Headings with no text yet stay with what follows: alone they say nothing.
        if (is_heading(line) && current_lines.iter().any(|l| is_text(l)))
            || (is_blank && current_lines.len() >= CHUNK_LINES)
        {
            flush_chunk(path, &current_lines, current_start, &mut chunks);
            current_lines.clear();
            current_start = line_no;
        }

        current_lines.push(line);
        start_line = line_no;
    }

    if !current_lines.is_empty() {
        flush_chunk(path, &current_lines, current_start, &mut chunks);
    }

    let _ = start_line; // suppress warning
    chunks
}

fn is_heading(line: &str) -> bool {
    line.starts_with("# ") || line.starts_with("## ") || line.starts_with("### ")
}

fn is_text(line: &str) -> bool {
    !line.trim().is_empty() && !is_heading(line)
}

/// One line that describes a chunk: a leading heading alone does not.
pub fn snippet(text: &str) -> String {
    let mut lines = text.trim().lines();
    let first = lines.next().unwrap_or("");
    match lines.find(|l| is_text(l)) {
        Some(body) if is_heading(first) => format!("{first} — {}", body.trim()),
        _ => first.to_string(),
    }
}

// ─── Code chunker ─────────────────────────────────────────────────────────────

fn chunk_code(path: &str, content: &str) -> Vec<Chunk> {
    // Top-level definition starters — language-agnostic heuristic
    let def_patterns = [
        "pub fn ",
        "fn ",
        "async fn ",
        "impl ",
        "struct ",
        "enum ",
        "def ",
        "class ",
        "function ",
        "const ",
        "export ",
    ];

    let mut chunks = Vec::new();
    let mut current_lines: Vec<&str> = Vec::new();
    let mut current_start = 1usize;

    for (i, line) in content.lines().enumerate() {
        let line_no = i + 1;
        let trimmed = line.trim_start();

        let is_def = def_patterns.iter().any(|p| trimmed.starts_with(p));

        if is_def && current_lines.len() > OVERLAP_LINES {
            flush_chunk(path, &current_lines, current_start, &mut chunks);
            // Overlap: keep last OVERLAP_LINES lines
            let keep = current_lines.len().saturating_sub(OVERLAP_LINES);
            let overlap: Vec<&str> = current_lines[keep..].to_vec();
            let overlap_len = overlap.len();
            current_lines = overlap;
            current_start = line_no.saturating_sub(overlap_len);
        }

        current_lines.push(line);

        // Hard size limit
        if current_lines.len() >= CHUNK_LINES * 2 {
            flush_chunk(path, &current_lines, current_start, &mut chunks);
            let keep = current_lines.len().saturating_sub(OVERLAP_LINES);
            let overlap: Vec<&str> = current_lines[keep..].to_vec();
            let overlap_len = overlap.len();
            current_lines = overlap;
            current_start = line_no.saturating_sub(overlap_len);
        }
    }

    if !current_lines.is_empty() {
        flush_chunk(path, &current_lines, current_start, &mut chunks);
    }

    chunks
}

// ─── Sliding window fallback ──────────────────────────────────────────────────

fn chunk_sliding_window(path: &str, content: &str) -> Vec<Chunk> {
    let lines: Vec<&str> = content.lines().collect();
    let mut chunks = Vec::new();
    let mut i = 0usize;

    while i < lines.len() {
        let end = (i + CHUNK_LINES).min(lines.len());
        let window = &lines[i..end];
        flush_chunk(path, window, i + 1, &mut chunks);
        if end == lines.len() {
            break;
        }
        i += CHUNK_LINES - OVERLAP_LINES;
    }

    chunks
}

// ─── Helper ───────────────────────────────────────────────────────────────────

/// Emits the lines as one chunk, or as several when they exceed MAX_CHUNK_CHARS.
/// Nothing is cut off: text that is not indexed cannot be found.
fn flush_chunk(path: &str, lines: &[&str], start_line: usize, out: &mut Vec<Chunk>) {
    if lines.join("\n").trim().len() < 20 {
        return; // Skip trivially small chunks
    }
    let mut push = |text: &str, start_line: usize| {
        let text = text.trim();
        if !text.is_empty() {
            out.push(Chunk {
                path: path.to_string(),
                start_line,
                text: text.to_string(),
            });
        }
    };

    let mut text = String::new();
    let mut chars = 0usize;
    let mut first_line = start_line;
    for (i, line) in lines.iter().enumerate() {
        for part in split_long_line(line) {
            let len = part.chars().count();
            if !text.is_empty() && chars + 1 + len > MAX_CHUNK_CHARS {
                push(&text, first_line);
                text.clear();
                chars = 0;
            }
            if text.is_empty() {
                first_line = start_line + i;
            } else {
                text.push('\n');
                chars += 1;
            }
            text.push_str(part);
            chars += len;
        }
    }
    push(&text, first_line);
}

/// Pieces of at most MAX_CHUNK_CHARS characters, cut at whitespace where possible.
fn split_long_line(mut line: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    while let Some((limit, _)) = line.char_indices().nth(MAX_CHUNK_CHARS) {
        let cut = line[..limit]
            .rfind(char::is_whitespace)
            .filter(|&at| at > 0)
            .unwrap_or(limit);
        parts.push(&line[..cut]);
        line = line[cut..].trim_start();
    }
    parts.push(line);
    parts
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_heading_stays_with_the_text_that_follows_it() {
        let doc = "# Project memory file\n\n## Technical decisions\n\n### Database engine\nSQLite in WAL mode.\n## Current focus\nShip the audit fixes.\n";

        let chunks = chunk_file(Path::new("memory.md"), doc);

        assert_eq!(chunks.len(), 2, "{chunks:?}");
        assert!(chunks[0].text.contains("SQLite in WAL mode."));
        assert_eq!(chunks[0].start_line, 1);
        assert_eq!(chunks[1].start_line, 7);
    }

    #[test]
    fn a_long_section_is_split_and_loses_no_text() {
        let long_line = format!("{} END-OF-LINE", "word ".repeat(700));
        let doc = format!(
            "## Trail\n- first {}\n- second {}\n{long_line}\n- last entry here",
            "a ".repeat(500),
            "b ".repeat(500)
        );

        let chunks = chunk_file(Path::new("memory.md"), &doc);

        let words = |s: &str| s.split_whitespace().map(str::to_string).collect::<Vec<_>>();
        let kept: Vec<String> = chunks.iter().flat_map(|c| words(&c.text)).collect();
        assert_eq!(kept, words(&doc));
        assert!(chunks
            .iter()
            .all(|c| c.text.chars().count() <= MAX_CHUNK_CHARS));
        let second = chunks
            .iter()
            .find(|c| c.text.starts_with("- second"))
            .unwrap();
        assert_eq!(second.start_line, 3);
    }

    #[test]
    fn text_without_spaces_is_split_on_character_boundaries() {
        let doc = "ş".repeat(MAX_CHUNK_CHARS * 2 + 7);

        let chunks = chunk_file(Path::new("memory.md"), &doc);

        assert_eq!(
            chunks.iter().map(|c| c.text.as_str()).collect::<String>(),
            doc
        );
    }

    #[test]
    fn a_snippet_shows_the_heading_and_the_first_text_line() {
        assert_eq!(
            snippet("## Decisions\n\n### Engine\nSQLite in WAL mode.\nMore."),
            "## Decisions — SQLite in WAL mode."
        );
        assert_eq!(snippet("plain first line\nsecond"), "plain first line");
        assert_eq!(snippet("## Only a heading"), "## Only a heading");
    }
}
