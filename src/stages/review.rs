use crate::model::{Task, TaskKind};
use crate::prompt::untrusted;
use crate::provider::{DraftComment, MergeRequest, ReviewVerdict};

use super::findings::{Finding, Triage, line_in_diff, to_draft_comment};
use super::flow::StagePaths;
use super::{PromptContext, StageState};

pub fn add_new_drafts(state: &mut StageState, findings: &[Finding]) -> bool {
    let mut added = false;
    for finding in findings {
        if state.triage.contains_key(&finding.id) {
            continue;
        }
        state.triage.insert(finding.id.clone(), Triage::Fix);
        state.review_drafts.push(to_draft_comment(finding));
        added = true;
    }
    added
}

pub fn review_to_post(task: &Task) -> Option<(u64, Vec<DraftComment>)> {
    let TaskKind::Review { number } = task.kind else {
        return None;
    };
    if task.stage_state.review_posted {
        return None;
    }
    Some((number, task.stage_state.review_drafts.clone()))
}

pub fn drop_draft(state: &mut StageState, index: usize) {
    if index < state.review_drafts.len() {
        state.review_drafts.remove(index);
    }
}

pub fn postable_drafts(drafts: &[DraftComment]) -> Vec<DraftComment> {
    drafts
        .iter()
        .filter(|draft| !draft.body.trim().is_empty())
        .cloned()
        .collect()
}

pub fn review_submission(
    summary: &str,
    drafts: &[DraftComment],
    diff: &str,
) -> (String, Vec<DraftComment>) {
    let (inline, outside): (Vec<DraftComment>, Vec<DraftComment>) = postable_drafts(drafts)
        .into_iter()
        .partition(|draft| line_in_diff(diff, &draft.path, draft.line));
    let body = std::iter::once(summary.trim().to_string())
        .filter(|summary| !summary.is_empty())
        .chain((!outside.is_empty()).then(|| {
            outside
                .iter()
                .map(|draft| format!("- `{}:{}`: {}", draft.path, draft.line, draft.body.trim()))
                .collect::<Vec<_>>()
                .join("\n")
        }))
        .collect::<Vec<_>>()
        .join("\n\n");
    (body, inline)
}

pub fn review_context(repo: &str, mr: &MergeRequest, paths: &StagePaths) -> PromptContext {
    let subject = format!(
        "Review merge request !{} ({} \u{2192} {}). \
         Its head is checked out here, detached. Review the diff of this MR against origin/{}.\n\n{}",
        mr.number,
        mr.source_branch,
        mr.target_branch,
        mr.target_branch,
        untrusted(
            &format!("merge request !{}", mr.number),
            &format!("Title: {}\nAuthor: {}\n\n{}", mr.title, mr.author, mr.body)
        )
    );
    PromptContext {
        repo: repo.to_string(),
        issue: None,
        title: mr.title.clone(),
        subject: Some(subject),
        plan: None,
        artifact: None,
        review_file: paths.review_file.clone(),
        mr_file: paths.mr_file.clone(),
        memory_file: paths.memory_file.clone(),
        default_branch: format!("origin/{}", mr.target_branch),
    }
}

pub fn draft_ask_prompt(draft: &DraftComment, question: &str) -> String {
    format!(
        "About your review comment on {}:{} \"{}\": {question}",
        draft.path,
        draft.line,
        draft.body.lines().next().unwrap_or_default()
    )
}

pub fn confirm_text(verdict: ReviewVerdict, number: u64, comments: usize) -> (String, String) {
    let title = match verdict {
        ReviewVerdict::Approve => format!("Approve !{number}?"),
        ReviewVerdict::RequestChanges => format!("Request changes on !{number}?"),
        ReviewVerdict::Comment => format!("Comment on !{number}?"),
    };
    let noun = if comments == 1 { "comment" } else { "comments" };
    (
        title,
        format!("This posts the review with {comments} {noun}."),
    )
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use super::*;
    use crate::model::Workspace;
    use crate::provider::{DiffSide, MrState, Pipeline};
    use crate::stages::findings::Severity;
    use crate::stages::flow::{stage_of_kind, thread_options};
    use crate::stages::workflow::default_workflow;
    use crate::stages::{StageKind, first_prompt};

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n\
                        --- a/src/a.rs\n\
                        +++ b/src/a.rs\n\
                        @@ -1,2 +1,3 @@\n \
                        one\n\
                        +two\n \
                        three\n";

    fn finding(id: &str, line: u32) -> Finding {
        Finding {
            id: id.to_string(),
            file: "src/a.rs".to_string(),
            line,
            severity: Severity::Yellow,
            title: format!("Title {id}"),
            body: format!("Body {id}"),
            fix: None,
        }
    }

    fn draft(line: u32, body: &str) -> DraftComment {
        DraftComment {
            path: "src/a.rs".to_string(),
            line,
            old_line: None,
            side: DiffSide::New,
            body: body.to_string(),
        }
    }

    fn merge_request() -> MergeRequest {
        MergeRequest {
            number: 7,
            title: "Fix cart".to_string(),
            body: "Empties the cart on logout.".to_string(),
            author: "alice".to_string(),
            source_branch: "fix/cart".to_string(),
            target_branch: "develop".to_string(),
            state: MrState::Open,
            draft: false,
            pipeline: Pipeline::Passed,
            approved_by: Vec::new(),
            unresolved_threads: 0,
            url: String::new(),
            has_conflicts: false,
            from_fork: false,
        }
    }

    fn paths() -> StagePaths {
        let files_dir = PathBuf::from("/home/me/.rcs/tasks/t1");
        StagePaths {
            plan: None,
            review_file: files_dir.join("review.json"),
            mr_file: files_dir.join("mr.json"),
            memory_file: files_dir.join("memory.md"),
            files_dir,
        }
    }

    #[test]
    fn each_finding_becomes_one_draft_comment() {
        let mut state = StageState::default();
        let findings = [finding("f1", 2), finding("f2", 3)];

        assert!(add_new_drafts(&mut state, &findings));

        assert_eq!(
            state.review_drafts,
            [
                to_draft_comment(&findings[0]),
                to_draft_comment(&findings[1])
            ]
        );
    }

    #[test]
    fn findings_sharing_an_id_in_the_file_all_become_drafts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("review.json");
        std::fs::write(
            &path,
            r#"[{"id":"f1","file":"src/a.rs","line":2,"severity":"red","title":"A","body":"a"},
               {"id":"f1","file":"src/a.rs","line":3,"severity":"red","title":"B","body":"b"}]"#,
        )
        .unwrap();
        let mut state = StageState::default();

        add_new_drafts(
            &mut state,
            &crate::stages::findings::read_findings(&path).unwrap(),
        );

        assert_eq!(state.review_drafts.len(), 2);
    }

    #[test]
    fn reading_the_same_findings_again_adds_nothing() {
        let mut state = StageState::default();
        let findings = [finding("f1", 2)];
        add_new_drafts(&mut state, &findings);
        state.review_drafts[0].body = "Edited".to_string();

        assert!(!add_new_drafts(&mut state, &findings));

        assert_eq!(state.review_drafts, [draft(2, "Edited")]);
    }

    #[test]
    fn a_new_finding_is_added_after_the_existing_drafts() {
        let mut state = StageState::default();
        add_new_drafts(&mut state, &[finding("f1", 2)]);

        assert!(add_new_drafts(
            &mut state,
            &[finding("f1", 2), finding("f2", 3)]
        ));

        assert_eq!(state.review_drafts.len(), 2);
        assert_eq!(state.review_drafts[1], to_draft_comment(&finding("f2", 3)));
    }

    #[test]
    fn a_dropped_draft_stays_dropped_when_the_findings_are_read_again() {
        let mut state = StageState::default();
        let findings = [finding("f1", 2), finding("f2", 3)];
        add_new_drafts(&mut state, &findings);

        drop_draft(&mut state, 0);
        add_new_drafts(&mut state, &findings);

        assert_eq!(state.review_drafts, [to_draft_comment(&findings[1])]);
    }

    #[test]
    fn dropping_a_missing_draft_changes_nothing() {
        let mut state = StageState::default();
        add_new_drafts(&mut state, &[finding("f1", 2)]);

        drop_draft(&mut state, 5);

        assert_eq!(state.review_drafts.len(), 1);
    }

    #[test]
    fn a_review_is_posted_only_once() {
        let mut review = Workspace::new(PathBuf::from("/repo"), "shop".to_string())
            .tasks
            .remove(0);
        review.kind = TaskKind::Review { number: 7 };
        review.stage_state.review_drafts = vec![draft(2, "Rename")];
        assert_eq!(review_to_post(&review), Some((7, vec![draft(2, "Rename")])));

        review.stage_state.review_posted = true;

        assert_eq!(review_to_post(&review), None);
    }

    #[test]
    fn drafts_with_empty_text_are_not_posted() {
        let drafts = [draft(2, "Rename"), draft(3, "  \n")];

        assert_eq!(postable_drafts(&drafts), [draft(2, "Rename")]);
    }

    #[test]
    fn drafts_inside_the_diff_are_posted_on_their_line() {
        let (body, comments) = review_submission("Looks good", &[draft(2, "Rename")], DIFF);

        assert_eq!(body, "Looks good");
        assert_eq!(comments, [draft(2, "Rename")]);
    }

    #[test]
    fn drafts_outside_the_diff_go_into_the_summary() {
        let drafts = [draft(2, "Rename"), draft(40, "Old bug"), draft(3, " ")];

        let (body, comments) = review_submission("Looks good", &drafts, DIFF);

        assert_eq!(body, "Looks good\n\n- `src/a.rs:40`: Old bug");
        assert_eq!(comments, [draft(2, "Rename")]);
    }

    #[test]
    fn without_a_summary_the_body_holds_only_the_outside_drafts() {
        let (body, _) = review_submission(" ", &[draft(40, "Old bug")], DIFF);

        assert_eq!(body, "- `src/a.rs:40`: Old bug");
    }

    #[test]
    fn the_reviewer_prompt_uses_the_review_skill_on_the_mr_against_its_target() {
        let stage = stage_of_kind(&default_workflow(), StageKind::Review)
            .unwrap()
            .clone();
        let paths = paths();
        let ctx = review_context("shop", &merge_request(), &paths);

        let options = thread_options(&stage, &paths, &ctx, None);
        let prompt = options.first_prompt.clone().unwrap();

        assert_eq!(prompt, first_prompt(&stage, &ctx));
        assert!(
            prompt.starts_with("Use the `code-review` skill."),
            "{prompt}"
        );
        assert!(prompt.contains("!7"), "{prompt}");
        assert!(prompt.contains("fix/cart \u{2192} develop"), "{prompt}");
        assert!(prompt.contains("Empties the cart on logout."), "{prompt}");
        assert!(prompt.contains("against origin/develop"), "{prompt}");
        assert!(
            prompt.contains("/home/me/.rcs/tasks/t1/review.json"),
            "{prompt}"
        );
        assert_eq!(options.model.as_deref(), Some("opus"));
        assert_eq!(options.title.as_deref(), Some("Review"));
        assert_eq!(
            options.env.get("RCS_REVIEW_FILE").map(String::as_str),
            Some("/home/me/.rcs/tasks/t1/review.json")
        );
        assert_eq!(
            options.allowed_paths,
            [Path::new("/home/me/.rcs/tasks/t1").to_path_buf()]
        );
    }

    #[test]
    fn the_mr_title_author_and_description_are_fenced_as_data() {
        let prompt = first_prompt(
            &stage_of_kind(&default_workflow(), StageKind::Review)
                .unwrap()
                .clone(),
            &review_context("shop", &merge_request(), &paths()),
        );

        let start = prompt.find("\n```\n").expect("a fenced block") + 5;
        let end = prompt[start..].find("\n```\n").expect("a closing fence") + start;
        let block = &prompt[start..end];
        assert!(block.contains("Fix cart"), "{prompt}");
        assert!(block.contains("alice"), "{prompt}");
        assert!(block.contains("Empties the cart on logout."), "{prompt}");
        assert!(!prompt[..start].contains("Empties the cart"), "{prompt}");
    }

    #[test]
    fn asking_about_a_draft_names_its_place_and_the_question() {
        assert_eq!(
            draft_ask_prompt(&draft(2, "Rename"), "Why?"),
            "About your review comment on src/a.rs:2 \"Rename\": Why?"
        );
    }

    #[test]
    fn the_confirm_text_names_the_verdict_and_the_comment_count() {
        assert_eq!(
            confirm_text(ReviewVerdict::Approve, 7, 1),
            (
                "Approve !7?".to_string(),
                "This posts the review with 1 comment.".to_string()
            )
        );
        assert_eq!(
            confirm_text(ReviewVerdict::RequestChanges, 7, 3).0,
            "Request changes on !7?"
        );
        assert_eq!(
            confirm_text(ReviewVerdict::Comment, 7, 0),
            (
                "Comment on !7?".to_string(),
                "This posts the review with 0 comments.".to_string()
            )
        );
    }
}
