//! Setup step log formatting and MSI ListBox wrapping (64-char column limit).

use std::fs;
use std::path::Path;

/// Maximum characters per `ListBox.Text` row (`CHAR(64)` in MSI/wixl).
pub const LISTBOX_MAX_CHARS: usize = 62;

#[derive(Debug, Default)]
pub struct SetupLog {
    lines: Vec<String>,
}

impl SetupLog {
    pub fn push(&mut self, line: impl Into<String>) {
        self.lines.push(line.into());
    }

    pub fn lines(&self) -> &[String] {
        &self.lines
    }

    pub fn write_to(&self, path: &Path) -> Result<(), String> {
        let mut out = String::new();
        for line in &self.lines {
            out.push_str(line);
            out.push_str("\r\n");
        }
        fs::write(path, out).map_err(|e| format!("Failed to write setup log: {e}"))
    }
}

/// Wraps a multi-line setup log into lines that fit inside MSI `ListBox.Text` (`CHAR(64)`).
pub fn wrap_for_listbox(content: &str, max_chars: usize) -> Vec<String> {
    let limit = max_chars.max(16);
    let mut rows = Vec::new();
    for raw in content.lines() {
        let line = raw.trim_end_matches('\r');
        if line.is_empty() {
            continue;
        }
        if line.chars().count() <= limit {
            rows.push(line.to_string());
            continue;
        }
        let mut remaining = line;
        let mut first = true;
        while !remaining.is_empty() {
            let prefix = if first { "" } else { "  " };
            let budget = limit.saturating_sub(prefix.len()).max(8);
            if remaining.chars().count() <= budget {
                rows.push(format!("{prefix}{remaining}"));
                break;
            }
            let split_byte = find_split_byte(remaining, budget);
            let (head, tail) = remaining.split_at(split_byte);
            rows.push(format!("{prefix}{}", head.trim_end()));
            remaining = tail.trim_start();
            first = false;
        }
    }
    rows
}

fn find_split_byte(s: &str, max_chars: usize) -> usize {
    let mut last_break = None;
    let mut limit_byte = s.len();
    for (count, (idx, ch)) in s.char_indices().enumerate() {
        if count == max_chars {
            limit_byte = idx;
            break;
        }
        if (ch == ' ' || ch == '\\' || ch == '/') && count >= max_chars / 3 {
            // Keep path separators with the left chunk when splitting paths.
            last_break = Some(if ch == ' ' { idx } else { idx + ch.len_utf8() });
        }
    }
    last_break.unwrap_or(limit_byte)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wraps_long_paths_within_listbox_limit() {
        let sample = concat!(
            "Action: Install Litematic Preview\r\n",
            "Library: C:\\Users\\ExampleUser\\AppData\\Local\\Programs\\Litematic Preview\\litematic_shell.dll\r\n",
            "Completed successfully.\r\n"
        );
        let rows = wrap_for_listbox(sample, LISTBOX_MAX_CHARS);
        assert!(rows.len() >= 4);
        for row in &rows {
            assert!(
                row.chars().count() <= LISTBOX_MAX_CHARS,
                "row exceeded limit: {row:?}"
            );
        }
        assert_eq!(rows[0], "Action: Install Litematic Preview");
        assert!(rows[1].starts_with("Library: C:\\"));
        assert!(rows[2].starts_with("  "));
        assert_eq!(rows.last().unwrap(), "Completed successfully.");
    }

    #[test]
    fn handles_unicode_without_splitting_codepoints() {
        let long = format!(
            "Path: C:\\Users\\{}\\{}",
            "日本語ユーザー".repeat(4),
            "litematic_shell.dll"
        );
        let rows = wrap_for_listbox(&long, LISTBOX_MAX_CHARS);
        assert!(rows.len() >= 2);
        assert!(rows.iter().all(|r| r.chars().count() <= LISTBOX_MAX_CHARS));
    }
}
