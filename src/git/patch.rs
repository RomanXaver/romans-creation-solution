use anyhow::{Context as _, Result, bail};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Old,
    New,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RowRef {
    pub hunk: usize,
    pub row: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HunkLine {
    Context(String),
    Added(String),
    Removed(String),
    NoNewline,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Hunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    pub lines: Vec<HunkLine>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FilePatch {
    pub header: String,
    pub hunks: Vec<Hunk>,
}

fn hunk_range(range: &str) -> Option<(usize, usize)> {
    match range.split_once(',') {
        Some((start, len)) => Some((start.parse().ok()?, len.parse().ok()?)),
        None => Some((range.parse().ok()?, 1)),
    }
}

fn hunk_header(line: &str) -> Option<Hunk> {
    let mut parts = line.strip_prefix("@@ ")?.split(' ');
    let (old_start, old_len) = hunk_range(parts.next()?.strip_prefix('-')?)?;
    let (new_start, new_len) = hunk_range(parts.next()?.strip_prefix('+')?)?;
    Some(Hunk {
        old_start,
        old_len,
        new_start,
        new_len,
        lines: Vec::new(),
    })
}

pub fn parse_patch(diff: &str) -> Result<FilePatch> {
    let mut header = String::new();
    let mut hunks: Vec<Hunk> = Vec::new();
    for line in diff.split_inclusive('\n') {
        let line = line.strip_suffix('\n').unwrap_or(line);
        if line.starts_with("@@") {
            hunks.push(hunk_header(line).with_context(|| format!("bad hunk header: {line}"))?);
            continue;
        }
        let Some(hunk) = hunks.last_mut() else {
            header.push_str(line);
            header.push('\n');
            continue;
        };
        let parsed = match line.split_at_checked(1) {
            Some((" ", text)) => HunkLine::Context(text.to_string()),
            Some(("+", text)) => HunkLine::Added(text.to_string()),
            Some(("-", text)) => HunkLine::Removed(text.to_string()),
            Some(("\\", _)) => HunkLine::NoNewline,
            None => HunkLine::Context(String::new()),
            Some(_) => bail!("unexpected line in hunk: {line}"),
        };
        hunk.lines.push(parsed);
    }
    Ok(FilePatch { header, hunks })
}

pub fn file_sections(diff: &str) -> Vec<(String, &str)> {
    let mut starts = Vec::new();
    let mut offset = 0;
    let (mut old_left, mut new_left) = (0, 0);
    let mut has_hunk = false;
    for line in diff.split_inclusive('\n') {
        let start = offset;
        offset += line.len();
        if old_left > 0 || new_left > 0 {
            match line.as_bytes().first() {
                Some(b'\\') => {}
                Some(b'-') => old_left -= 1,
                Some(b'+') => new_left -= 1,
                _ => {
                    old_left -= 1;
                    new_left -= 1;
                }
            }
            continue;
        }
        let file_header = line.starts_with("--- ") && (has_hunk || starts.is_empty());
        if line.starts_with("diff --git ") || file_header {
            starts.push(start);
            has_hunk = false;
        } else if let Some(hunk) = hunk_header(line.trim_end_matches('\n')) {
            (old_left, new_left) = (hunk.old_len, hunk.new_len);
            has_hunk = true;
        }
    }
    starts
        .iter()
        .enumerate()
        .map(|(ix, &start)| {
            let end = starts.get(ix + 1).copied().unwrap_or(diff.len());
            let section = &diff[start..end];
            (section_path(section), section)
        })
        .collect()
}

fn section_path(section: &str) -> String {
    let header: String = section
        .lines()
        .take_while(|line| !line.starts_with("@@"))
        .map(|line| format!("{line}\n"))
        .collect();
    let path = |prefix: &str, side: &str| {
        path_after(&header, prefix)
            .filter(|path| path != "/dev/null")
            .map(|path| path.strip_prefix(side).map(str::to_string).unwrap_or(path))
    };
    path("+++ ", "b/")
        .or_else(|| path("--- ", "a/"))
        .unwrap_or_default()
}

pub fn row_of(file: &FilePatch, side: Side, line: usize) -> Option<RowRef> {
    for (hunk_ix, hunk) in file.hunks.iter().enumerate() {
        let (mut old, mut new) = (hunk.old_start, hunk.new_start);
        for (row, hunk_line) in hunk.lines.iter().enumerate() {
            let (on_old, on_new) = match hunk_line {
                HunkLine::Context(_) => (true, true),
                HunkLine::Removed(_) => (true, false),
                HunkLine::Added(_) => (false, true),
                HunkLine::NoNewline => (false, false),
            };
            let hit = match side {
                Side::Old => on_old && old == line,
                Side::New => on_new && new == line,
            };
            if hit {
                return Some(RowRef { hunk: hunk_ix, row });
            }
            old += usize::from(on_old);
            new += usize::from(on_new);
        }
    }
    None
}

fn render_hunk(hunk: &Hunk) -> String {
    let mut out = format!(
        "@@ -{},{} +{},{} @@\n",
        hunk.old_start, hunk.old_len, hunk.new_start, hunk.new_len
    );
    for line in &hunk.lines {
        match line {
            HunkLine::Context(text) => out.push_str(&format!(" {text}\n")),
            HunkLine::Added(text) => out.push_str(&format!("+{text}\n")),
            HunkLine::Removed(text) => out.push_str(&format!("-{text}\n")),
            HunkLine::NoNewline => out.push_str("\\ No newline at end of file\n"),
        }
    }
    out
}

pub fn hunk_patch(file: &FilePatch, hunk: usize) -> String {
    format!("{}{}", file.header, render_hunk(&file.hunks[hunk]))
}

fn side_lengths(lines: &[HunkLine]) -> (usize, usize) {
    lines.iter().fold((0, 0), |(old, new), line| match line {
        HunkLine::Context(_) => (old + 1, new + 1),
        HunkLine::Removed(_) => (old + 1, new),
        HunkLine::Added(_) => (old, new + 1),
        HunkLine::NoNewline => (old, new),
    })
}

fn lines_before(start: usize, len: usize) -> usize {
    if len == 0 { start } else { start - 1 }
}

fn start_after(before: usize, len: usize) -> usize {
    if len == 0 { before } else { before + 1 }
}

fn partial_lines(
    hunk: &Hunk,
    selected: impl Fn(usize) -> bool,
    reverse: bool,
) -> Option<Vec<HunkLine>> {
    let mut lines = Vec::new();
    let mut changed = false;
    let mut dropped_previous = false;
    for (row, line) in hunk.lines.iter().enumerate() {
        let kept = match line {
            HunkLine::Added(text) | HunkLine::Removed(text) if !selected(row) => {
                let keeps_as_context = matches!(line, HunkLine::Added(_)) == reverse;
                keeps_as_context.then(|| HunkLine::Context(text.clone()))
            }
            HunkLine::Added(_) | HunkLine::Removed(_) => {
                changed = true;
                Some(line.clone())
            }
            HunkLine::NoNewline if dropped_previous => None,
            _ => Some(line.clone()),
        };
        dropped_previous = kept.is_none();
        lines.extend(kept);
    }
    end_last_old_line(&mut lines);
    changed.then_some(lines)
}

fn end_last_old_line(lines: &mut Vec<HunkLine>) {
    let Some(marker) = lines.iter().position(|line| *line == HunkLine::NoNewline) else {
        return;
    };
    if marker == 0 || marker + 1 == lines.len() {
        return;
    }
    let HunkLine::Context(text) = lines[marker - 1].clone() else {
        return;
    };
    lines[marker - 1] = HunkLine::Removed(text.clone());
    lines.insert(marker + 1, HunkLine::Added(text));
}

fn path_after(header: &str, prefix: &str) -> Option<String> {
    header
        .lines()
        .find_map(|line| line.strip_prefix(prefix))
        .map(str::to_string)
}

fn partial_header(header: &str, has_old: bool, has_new: bool) -> String {
    let new_path = path_after(header, "+++ b/");
    let old_path = path_after(header, "--- a/");
    let mut out = String::new();
    for line in header.lines() {
        let line = match (line, &new_path, &old_path) {
            ("--- /dev/null", Some(path), _) if has_old => format!("--- a/{path}"),
            ("+++ /dev/null", _, Some(path)) if has_new => format!("+++ b/{path}"),
            _ if line.starts_with("new file mode") && has_old => continue,
            _ if line.starts_with("deleted file mode") && has_new => continue,
            _ => line.to_string(),
        };
        out.push_str(&line);
        out.push('\n');
    }
    out
}

pub fn lines_patch(file: &FilePatch, from: RowRef, to: RowRef, reverse: bool) -> Option<String> {
    let key = |r: RowRef| (r.hunk, r.row);
    let (first, last) = (key(from).min(key(to)), key(from).max(key(to)));
    let mut hunks = Vec::new();
    let mut offset: isize = 0;
    for (hunk_ix, hunk) in file.hunks.iter().enumerate() {
        let selected = |row| (first..=last).contains(&(hunk_ix, row));
        let Some(lines) = partial_lines(hunk, selected, reverse) else {
            continue;
        };
        let (old_len, new_len) = side_lengths(&lines);
        let (old_start, new_start) = if reverse {
            let new_before = lines_before(hunk.new_start, hunk.new_len);
            let old_before = new_before.checked_add_signed(-offset)?;
            (start_after(old_before, old_len), hunk.new_start)
        } else {
            let old_before = lines_before(hunk.old_start, hunk.old_len);
            let new_before = old_before.checked_add_signed(offset)?;
            (hunk.old_start, start_after(new_before, new_len))
        };
        offset += new_len as isize - old_len as isize;
        hunks.push(Hunk {
            old_start,
            old_len,
            new_start,
            new_len,
            lines,
        });
    }
    if hunks.is_empty() {
        return None;
    }
    let (has_old, has_new) = hunks.iter().fold((false, false), |(old, new), hunk| {
        (old || hunk.old_len > 0, new || hunk.new_len > 0)
    });
    let mut out = partial_header(&file.header, has_old, has_new);
    for hunk in &hunks {
        out.push_str(&render_hunk(hunk));
    }
    Some(out)
}

pub type LineAt = (Side, usize);

pub fn staging_patch(
    file: &FilePatch,
    selection: Option<(LineAt, LineAt)>,
    clicked: Option<LineAt>,
    reverse: bool,
) -> Option<String> {
    if let Some((start, end)) = selection {
        let from = row_of(file, start.0, start.1)?;
        let to = row_of(file, end.0, end.1)?;
        return lines_patch(file, from, to, reverse);
    }
    if file.hunks.is_empty() {
        return None;
    }
    let hunk = clicked
        .and_then(|(side, line)| row_of(file, side, line))
        .map_or(0, |row| row.hunk);
    Some(hunk_patch(file, hunk))
}

#[cfg(test)]
mod tests {
    use super::*;

    const DIFF: &str = "diff --git a/f.txt b/f.txt
index 1111111..2222222 100644
--- a/f.txt
+++ b/f.txt
@@ -1,3 +1,3 @@ fn main
 one
-two
+TWO
 three
@@ -9 +9,2 @@
 nine
+ten
\\ No newline at end of file
";

    fn row(hunk: usize, row: usize) -> RowRef {
        RowRef { hunk, row }
    }

    #[test]
    fn parses_header_and_hunks() {
        let file = parse_patch(DIFF).unwrap();

        assert_eq!(
            file.header,
            "diff --git a/f.txt b/f.txt\nindex 1111111..2222222 100644\n--- a/f.txt\n+++ b/f.txt\n"
        );
        assert_eq!(
            file.hunks,
            vec![
                Hunk {
                    old_start: 1,
                    old_len: 3,
                    new_start: 1,
                    new_len: 3,
                    lines: vec![
                        HunkLine::Context("one".to_string()),
                        HunkLine::Removed("two".to_string()),
                        HunkLine::Added("TWO".to_string()),
                        HunkLine::Context("three".to_string()),
                    ],
                },
                Hunk {
                    old_start: 9,
                    old_len: 1,
                    new_start: 9,
                    new_len: 2,
                    lines: vec![
                        HunkLine::Context("nine".to_string()),
                        HunkLine::Added("ten".to_string()),
                        HunkLine::NoNewline,
                    ],
                },
            ]
        );
    }

    #[test]
    fn rejects_a_malformed_hunk_header() {
        assert!(parse_patch("--- a/f\n+++ b/f\n@@ -x +1 @@\n").is_err());
    }

    #[test]
    fn maps_lines_on_each_side_to_rows() {
        let file = parse_patch(DIFF).unwrap();

        assert_eq!(row_of(&file, Side::Old, 2), Some(row(0, 1)));
        assert_eq!(row_of(&file, Side::New, 2), Some(row(0, 2)));
        assert_eq!(row_of(&file, Side::New, 3), Some(row(0, 3)));
        assert_eq!(row_of(&file, Side::New, 10), Some(row(1, 1)));
        assert_eq!(row_of(&file, Side::Old, 5), None);
    }

    #[test]
    fn hunk_patch_holds_the_header_and_one_hunk() {
        let file = parse_patch(DIFF).unwrap();

        assert_eq!(
            hunk_patch(&file, 1),
            "diff --git a/f.txt b/f.txt\nindex 1111111..2222222 100644\n--- a/f.txt\n+++ b/f.txt\n@@ -9,1 +9,2 @@\n nine\n+ten\n\\ No newline at end of file\n"
        );
    }

    #[test]
    fn lines_patch_keeps_only_the_selected_added_line() {
        let file = parse_patch(DIFF).unwrap();

        let patch = lines_patch(&file, row(0, 2), row(0, 2), false).unwrap();

        assert!(
            patch.ends_with("@@ -1,3 +1,4 @@\n one\n two\n+TWO\n three\n"),
            "{patch}"
        );
    }

    #[test]
    fn reverse_lines_patch_keeps_only_the_selected_removed_line() {
        let file = parse_patch(DIFF).unwrap();

        let patch = lines_patch(&file, row(0, 1), row(0, 1), true).unwrap();

        assert!(
            patch.ends_with("@@ -1,4 +1,3 @@\n one\n-two\n TWO\n three\n"),
            "{patch}"
        );
    }

    #[test]
    fn lines_patch_shifts_later_hunks_by_earlier_changes() {
        let file = parse_patch(DIFF).unwrap();

        let patch = lines_patch(&file, row(0, 2), row(1, 1), false).unwrap();

        assert!(patch.contains("@@ -1,3 +1,4 @@\n"), "{patch}");
        assert!(
            patch.ends_with("@@ -9,1 +10,2 @@\n nine\n+ten\n\\ No newline at end of file\n"),
            "{patch}"
        );
    }

    #[test]
    fn lines_patch_without_a_change_in_range_is_none() {
        let file = parse_patch(DIFF).unwrap();

        assert_eq!(lines_patch(&file, row(0, 0), row(0, 0), false), None);
    }

    #[test]
    fn staging_patch_picks_lines_hunk_or_nothing() {
        let file = parse_patch(DIFF).unwrap();
        let header = file.header.clone();
        let first_hunk = "@@ -1,3 +1,3 @@\n one\n-two\n+TWO\n three\n";
        let second_hunk = "@@ -9,1 +9,2 @@\n nine\n+ten\n\\ No newline at end of file\n";
        let added_line = "@@ -1,3 +1,4 @@\n one\n two\n+TWO\n three\n";
        let removed_line = "@@ -1,4 +1,3 @@\n one\n-two\n TWO\n three\n";
        let mode_only =
            parse_patch("diff --git a/f b/f\nold mode 100644\nnew mode 100755\n").unwrap();
        let cases = [
            (
                "default first hunk",
                &file,
                None,
                None,
                false,
                Some(first_hunk),
            ),
            (
                "clicked line in second hunk",
                &file,
                None,
                Some((Side::New, 10)),
                false,
                Some(second_hunk),
            ),
            (
                "selection",
                &file,
                Some(((Side::New, 2), (Side::New, 2))),
                Some((Side::New, 10)),
                false,
                Some(added_line),
            ),
            (
                "staged selection",
                &file,
                Some(((Side::Old, 2), (Side::Old, 2))),
                None,
                true,
                Some(removed_line),
            ),
            ("no hunks", &mode_only, None, None, false, None),
        ];

        for (name, file, selection, clicked, reverse, expected) in cases {
            let expected = expected.map(|hunk| format!("{header}{hunk}"));
            assert_eq!(
                staging_patch(file, selection, clicked, reverse),
                expected,
                "{name}"
            );
        }
    }

    #[test]
    fn a_git_diff_splits_into_one_section_per_file_named_by_its_new_path() {
        let second = "diff --git a/g.txt b/g.txt\n--- a/g.txt\n+++ /dev/null\n@@ -1 +0,0 @@\n-g\n";
        let diff = format!("{DIFF}{second}");

        let sections = file_sections(&diff);

        assert_eq!(
            sections,
            [("f.txt".to_string(), DIFF), ("g.txt".to_string(), second)]
        );
    }

    #[test]
    fn a_plain_diff_splits_at_file_headers_but_not_at_lines_inside_a_hunk() {
        let first = "--- a/one.txt\n+++ b/one.txt\n@@ -1 +1 @@\n--- x\n+++ y\n";
        let second = "--- a/two.txt\n+++ b/two.txt\n@@ -3,0 +4,1 @@\n+c\n";
        let diff = format!("{first}{second}");

        let sections = file_sections(&diff);

        assert_eq!(
            sections,
            [
                ("one.txt".to_string(), first),
                ("two.txt".to_string(), second)
            ]
        );
    }
}
