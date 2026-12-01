use std::collections::HashSet;
use std::path::Path;

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::git::patch::{FilePatch, Side, file_sections, parse_patch, row_of};
use crate::provider::{DiffSide, DraftComment};

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Severity {
    Red,
    Yellow,
    Green,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Finding {
    pub id: String,
    pub file: String,
    pub line: u32,
    pub severity: Severity,
    pub title: String,
    pub body: String,
    pub fix: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum Triage {
    Fix,
    Skip,
    Asked,
}

const MAX_TEXT_CHARS: usize = 10_000;
const ID_PREFIX: &str = "f";

pub fn read_findings(path: &Path) -> Result<Vec<Finding>> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let findings: Vec<Finding> =
        serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    validated(findings).with_context(|| format!("check {}", path.display()))
}

fn validated(mut findings: Vec<Finding>) -> Result<Vec<Finding>> {
    if let Some(finding) = findings.iter().find(|finding| finding.line == 0) {
        bail!("finding {:?} is on line 0, lines start at 1", finding.title);
    }
    let taken: HashSet<String> = findings.iter().map(|finding| finding.id.clone()).collect();
    let mut seen = HashSet::new();
    let mut free = (1..)
        .map(|number| format!("{ID_PREFIX}{number}"))
        .filter(|id| !taken.contains(id));
    for finding in &mut findings {
        if finding.id.is_empty() || !seen.insert(finding.id.clone()) {
            finding.id = free.next().expect("the id range is endless");
        }
        finding.title = capped(&finding.title);
        finding.body = capped(&finding.body);
    }
    Ok(findings)
}

fn capped(text: &str) -> String {
    text.chars().take(MAX_TEXT_CHARS).collect()
}

pub fn relative_to(findings: Vec<Finding>, worktree: &Path) -> Vec<Finding> {
    findings
        .into_iter()
        .map(|finding| Finding {
            file: relative_file(&finding.file, worktree),
            ..finding
        })
        .collect()
}

fn relative_file(file: &str, worktree: &Path) -> String {
    let path = Path::new(file);
    let relative = path.strip_prefix(worktree).unwrap_or(path);
    let relative = relative.strip_prefix(".").unwrap_or(relative);
    relative.to_string_lossy().into_owned()
}

pub fn line_in_diff(diff: &str, file: &str, line: u32) -> bool {
    file_patch(diff, file).is_some_and(|patch| row_of(&patch, Side::New, line as usize).is_some())
}

pub(crate) fn file_patch(diff: &str, file: &str) -> Option<FilePatch> {
    file_sections(diff)
        .into_iter()
        .find(|(path, _)| path == file)
        .and_then(|(_, section)| parse_patch(section).ok())
}

fn description(finding: &Finding) -> String {
    let mut text = format!("{}\n\n{}", finding.title, finding.body);
    if let Some(fix) = &finding.fix {
        text.push_str(&format!("\n\nSuggested fix: {fix}"));
    }
    text
}

pub fn fix_prompt(finding: &Finding) -> String {
    format!(
        "Fix this review finding in {}:{}.\n\n{}",
        finding.file,
        finding.line,
        description(finding)
    )
}

pub fn ask_prompt(finding: &Finding, question: &str) -> String {
    format!(
        "About your finding in {}:{} \"{}\": {question}",
        finding.file, finding.line, finding.title
    )
}

pub fn to_draft_comment(finding: &Finding) -> DraftComment {
    DraftComment {
        path: finding.file.clone(),
        line: finding.line,
        old_line: None,
        side: DiffSide::New,
        body: description(finding),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const TWO_FILES: &str = "diff --git a/src/a.rs b/src/a.rs
index 1111111..2222222 100644
--- a/src/a.rs
+++ b/src/a.rs
@@ -10,3 +10,4 @@
 ten
+new eleven
 old eleven
 old twelve
diff --git a/src/b.rs b/src/b.rs
index 3333333..4444444 100644
--- a/src/b.rs
+++ b/src/b.rs
@@ -1,2 +1,2 @@
-one
+uno
 two
";

    fn finding(fix: Option<&str>) -> Finding {
        Finding {
            id: "f1".to_string(),
            file: "src/x.rs".to_string(),
            line: 42,
            severity: Severity::Yellow,
            title: "Unchecked index".to_string(),
            body: "This panics on an empty list.".to_string(),
            fix: fix.map(str::to_string),
        }
    }

    #[test]
    fn findings_file_is_read_with_and_without_fix() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.json");
        std::fs::write(
            &path,
            r#"[
  {"id":"f1","file":"src/x.rs","line":42,"severity":"yellow","title":"Unchecked index","body":"This panics on an empty list.","fix":"Use get."},
  {"id":"f2","file":"src/x.rs","line":42,"severity":"yellow","title":"Unchecked index","body":"This panics on an empty list."}
]"#,
        )
        .unwrap();

        let findings = read_findings(&path).unwrap();

        let mut second = finding(None);
        second.id = "f2".to_string();
        assert_eq!(findings, [finding(Some("Use get.")), second]);
    }

    fn write_review(dir: &Path, findings: &[(&str, u32, &str)]) -> std::path::PathBuf {
        let entries: Vec<String> = findings
            .iter()
            .map(|(id, line, title)| {
                format!(
                    r#"{{"id":"{id}","file":"src/x.rs","line":{line},"severity":"red","title":"{title}","body":"b"}}"#
                )
            })
            .collect();
        let path = dir.join("review.json");
        std::fs::write(&path, format!("[{}]", entries.join(","))).unwrap();
        path
    }

    fn ids(findings: &[Finding]) -> Vec<&str> {
        findings.iter().map(|finding| finding.id.as_str()).collect()
    }

    #[test]
    fn duplicate_and_empty_ids_are_renumbered_in_file_order() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_review(
            dir.path(),
            &[("a", 1, "t"), ("a", 2, "t"), ("", 3, "t"), ("f1", 4, "t")],
        );

        let findings = read_findings(&path).unwrap();

        assert_eq!(ids(&findings), ["a", "f2", "f3", "f1"]);
    }

    #[test]
    fn long_titles_and_bodies_are_cut() {
        let dir = tempfile::tempdir().unwrap();
        let long = "x".repeat(20_000);
        let path = dir.path().join("review.json");
        std::fs::write(
            &path,
            format!(
                r#"[{{"id":"f1","file":"a","line":1,"severity":"red","title":"{long}","body":"{long}"}}]"#
            ),
        )
        .unwrap();

        let findings = read_findings(&path).unwrap();

        assert_eq!(findings[0].title.chars().count(), 10_000);
        assert_eq!(findings[0].body.chars().count(), 10_000);
    }

    #[test]
    fn a_finding_on_line_zero_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write_review(dir.path(), &[("f1", 0, "t")]);

        let error = read_findings(&path).unwrap_err();

        assert!(format!("{error:#}").contains("line"), "{error:#}");
    }

    #[test]
    fn empty_findings_file_has_no_findings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.json");
        std::fs::write(&path, "[]").unwrap();

        assert!(read_findings(&path).unwrap().is_empty());
    }

    #[test]
    fn broken_findings_file_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.json");
        std::fs::write(&path, "[{\"id\":\"f1\"}]").unwrap();

        let error = read_findings(&path).unwrap_err();

        assert!(format!("{error:#}").contains("review.json"));
    }

    #[test]
    fn added_line_of_the_first_file_is_in_the_diff() {
        assert!(line_in_diff(TWO_FILES, "src/a.rs", 11));
    }

    #[test]
    fn context_line_of_the_first_file_is_in_the_diff() {
        assert!(line_in_diff(TWO_FILES, "src/a.rs", 13));
    }

    #[test]
    fn line_outside_the_hunks_is_not_in_the_diff() {
        assert!(!line_in_diff(TWO_FILES, "src/a.rs", 14));
    }

    #[test]
    fn line_of_the_second_file_is_in_the_diff() {
        assert!(line_in_diff(TWO_FILES, "src/b.rs", 1));
    }

    #[test]
    fn line_number_of_one_file_does_not_match_another_file() {
        assert!(!line_in_diff(TWO_FILES, "src/b.rs", 11));
    }

    #[test]
    fn file_missing_from_the_diff_has_no_lines_in_it() {
        assert!(!line_in_diff(TWO_FILES, "src/c.rs", 1));
    }

    #[test]
    fn fix_prompt_names_place_problem_and_suggested_fix() {
        let prompt = fix_prompt(&finding(Some("Use get.")));

        assert!(prompt.contains("src/x.rs:42"));
        assert!(prompt.contains("Unchecked index"));
        assert!(prompt.contains("This panics on an empty list."));
        assert!(prompt.contains("Use get."));
    }

    #[test]
    fn ask_prompt_carries_the_question_about_the_finding() {
        let prompt = ask_prompt(&finding(None), "Can the list be empty here?");

        assert!(prompt.contains("src/x.rs:42"));
        assert!(prompt.contains("Unchecked index"));
        assert!(prompt.contains("Can the list be empty here?"));
    }

    #[test]
    fn draft_comment_sits_on_the_new_side_of_the_finding_line() {
        let comment = to_draft_comment(&finding(None));

        assert_eq!(
            comment,
            DraftComment {
                path: "src/x.rs".to_string(),
                line: 42,
                old_line: None,
                side: DiffSide::New,
                body: "Unchecked index\n\nThis panics on an empty list.".to_string(),
            }
        );
    }

    #[test]
    fn draft_comment_ends_with_the_suggested_fix() {
        let comment = to_draft_comment(&finding(Some("Use get.")));

        assert!(comment.body.ends_with("\n\nSuggested fix: Use get."));
    }
}
