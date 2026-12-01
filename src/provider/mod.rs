use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::git::Repo;
use crate::git::patch::{FilePatch, HunkLine, Side, row_of};
use crate::model::unix_now;
use crate::prompt::untrusted;
use crate::stages::findings::file_patch;
use crate::worktree::slugify;

use self::azure::Azure;
use self::github::GitHub;
use self::gitlab::GitLab;

pub mod azure;
pub mod cache;
pub mod cli;
pub mod github;
pub mod gitlab;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum ProviderKind {
    GitHub,
    GitLab,
    Azure,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Column {
    Todo,
    InProgress,
    ReadyToReview,
    InReview,
    OnHold,
    Done,
}

impl Column {
    pub const ALL: [Column; 6] = [
        Column::Todo,
        Column::InProgress,
        Column::ReadyToReview,
        Column::InReview,
        Column::OnHold,
        Column::Done,
    ];

    pub fn title(&self) -> &'static str {
        match self {
            Column::Todo => "todo",
            Column::InProgress => "in progress",
            Column::ReadyToReview => "ready to review",
            Column::InReview => "in review",
            Column::OnHold => "on hold",
            Column::Done => "done",
        }
    }

    pub(crate) fn from_title(title: &str) -> Option<Column> {
        Column::ALL
            .into_iter()
            .find(|column| column.title().eq_ignore_ascii_case(title.trim()))
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Comment {
    pub author: String,
    pub body: String,
    pub created_at: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Label {
    pub name: String,
    pub color: Option<String>,
}

impl Label {
    pub fn is_workflow(&self) -> bool {
        self.name.starts_with(GITLAB_WORKFLOW_SCOPE)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Issue {
    pub id: u64,
    pub title: String,
    pub body: String,
    pub column: Column,
    pub assignees: Vec<String>,
    pub labels: Vec<Label>,
    pub url: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct IssueDetail {
    pub issue: Issue,
    pub comments: Vec<Comment>,
    pub linked_mrs: Vec<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MrState {
    Open,
    Merged,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Pipeline {
    None,
    Pending,
    Running,
    Passed,
    Failed,
    Canceled,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MergeRequest {
    pub number: u64,
    pub title: String,
    pub body: String,
    pub author: String,
    pub source_branch: String,
    pub target_branch: String,
    pub state: MrState,
    pub draft: bool,
    pub pipeline: Pipeline,
    pub approved_by: Vec<String>,
    pub unresolved_threads: usize,
    pub url: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum MrList {
    ReviewRequested,
    Mine,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum DiffSide {
    Old,
    New,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ReviewThread {
    pub id: String,
    pub path: Option<String>,
    pub line: Option<u32>,
    pub side: DiffSide,
    pub resolved: bool,
    pub comments: Vec<Comment>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DraftComment {
    pub path: String,
    pub line: u32,
    #[serde(default)]
    pub old_line: Option<u32>,
    pub side: DiffSide,
    pub body: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ReviewVerdict {
    Approve,
    RequestChanges,
    Comment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReviewOutcome {
    Posted,
    PostedVerdictFailed(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum BoardSetup {
    Ready,
    MissingLabels(Vec<Column>),
}

pub trait Provider: Send + Sync {
    fn kind(&self) -> ProviderKind;
    fn issues(&self) -> Result<Vec<Issue>>;
    fn issue(&self, id: u64) -> Result<IssueDetail>;
    fn create_issue(&self, title: &str, body: &str) -> Result<Issue>;
    fn move_issue(&self, id: u64, column: Column) -> Result<()>;
    fn assign_to_me(&self, id: u64) -> Result<()>;
    fn board_setup(&self) -> Result<BoardSetup>;
    fn create_board_labels(&self) -> Result<()>;
    fn merge_requests(&self, list: MrList) -> Result<Vec<MergeRequest>>;
    fn recently_merged(&self) -> Result<Vec<MergeRequest>>;
    fn merge_request_for_branch(&self, branch: &str) -> Result<Option<MergeRequest>>;
    fn diff(&self, number: u64) -> Result<String>;
    fn threads(&self, number: u64) -> Result<Vec<ReviewThread>>;
    fn submit_review(
        &self,
        number: u64,
        verdict: ReviewVerdict,
        body: &str,
        comments: &[DraftComment],
    ) -> Result<ReviewOutcome>;
    fn head_ref(&self, number: u64) -> String;
}

pub(crate) const RECENT_DAYS: u64 = 14;
const GITLAB_WORKFLOW_SCOPE: &str = "workflow::";

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Remote {
    pub host: String,
    pub path: String,
}

pub(crate) fn parse_remote(url: &str) -> Remote {
    let url = url.trim();
    let (host, path) = match url.split_once("://") {
        Some((_, rest)) => {
            let (authority, path) = rest.split_once('/').unwrap_or((rest, ""));
            let host = authority.rsplit('@').next().unwrap_or(authority);
            (host.split(':').next().unwrap_or(host), path)
        }
        None => {
            let (authority, path) = url.split_once(':').unwrap_or((url, ""));
            (authority.rsplit('@').next().unwrap_or(authority), path)
        }
    };
    let path = path.trim_matches('/');
    Remote {
        host: host.to_ascii_lowercase(),
        path: path.strip_suffix(".git").unwrap_or(path).to_string(),
    }
}

pub(crate) fn owned(args: &[&str]) -> Vec<String> {
    args.iter().map(|arg| arg.to_string()).collect()
}

pub(crate) fn origin(repo: &Path) -> Result<String> {
    let url = Repo::new(repo.to_path_buf()).git(&["remote", "get-url", "origin"])?;
    Ok(url.trim().to_string())
}

pub fn detect(remote_url: &str) -> ProviderKind {
    let host = parse_remote(remote_url).host;
    if host.contains("github") {
        return ProviderKind::GitHub;
    }
    if host.ends_with("dev.azure.com") || host.ends_with("visualstudio.com") {
        return ProviderKind::Azure;
    }
    ProviderKind::GitLab
}

pub fn for_repo(repo: &Path) -> Result<Box<dyn Provider>> {
    let repo_path = repo.to_path_buf();
    Ok(match detect(&origin(repo)?) {
        ProviderKind::GitHub => Box::new(GitHub::new(repo_path)),
        ProviderKind::GitLab => Box::new(GitLab::new(repo_path)),
        ProviderKind::Azure => Box::new(Azure::new(repo_path)),
    })
}

pub fn issue_slug(id: u64, title: &str) -> String {
    let slug = slugify(title);
    if slug.is_empty() {
        return id.to_string();
    }
    format!("{id}-{slug}")
}

pub fn issue_branch(id: u64, title: &str) -> String {
    format!("feat/{}", issue_slug(id, title))
}

pub fn merged_task_branches(
    branches: &[String],
    merged: &[MergeRequest],
    open: &[MergeRequest],
) -> Vec<String> {
    let has_mr = |mrs: &[MergeRequest], state: MrState, branch: &str| {
        mrs.iter()
            .any(|mr| mr.state == state && mr.source_branch == branch)
    };
    branches
        .iter()
        .filter(|branch| {
            has_mr(merged, MrState::Merged, branch) && !has_mr(open, MrState::Open, branch)
        })
        .cloned()
        .collect()
}

pub fn normalize_color(raw: &str) -> Option<String> {
    let hex = raw.strip_prefix('#').unwrap_or(raw);
    if !hex.chars().all(|c| c.is_ascii_hexdigit()) {
        return None;
    }
    let hex = match hex.len() {
        6 => hex.to_string(),
        3 => hex.chars().flat_map(|c| [c, c]).collect(),
        _ => return None,
    };
    Some(format!("#{}", hex.to_ascii_lowercase()))
}

pub fn fill_label_colors(labels: Vec<Label>, known: &[Label]) -> Vec<Label> {
    labels
        .into_iter()
        .map(|label| {
            if label.color.is_some() {
                return label;
            }
            let color = known
                .iter()
                .find(|other| other.name == label.name)
                .and_then(|other| other.color.clone());
            Label { color, ..label }
        })
        .collect()
}

pub fn column_from_gitlab_labels(labels: &[Label], closed: bool) -> Column {
    if closed {
        return Column::Done;
    }
    labels
        .iter()
        .filter_map(|label| label.name.strip_prefix(GITLAB_WORKFLOW_SCOPE))
        .find_map(Column::from_title)
        .unwrap_or(Column::Todo)
}

pub(crate) fn gitlab_workflow_label(column: Column) -> String {
    format!("{GITLAB_WORKFLOW_SCOPE}{}", column.title())
}

pub fn task_prompt_for_threads(mr: &MergeRequest, threads: &[ReviewThread]) -> String {
    let mut prompt = format!(
        "Address the open review comments on !{} \"{}\". Change the code where a comment asks for it.\n",
        mr.number, mr.title
    );
    for (index, thread) in threads.iter().enumerate() {
        let location = match (&thread.path, thread.line) {
            (Some(path), Some(line)) => format!("{path}:{line}"),
            (Some(path), None) => path.clone(),
            _ => "General comment".to_string(),
        };
        prompt.push_str(&format!("\n{}. {location}\n", index + 1));
        for comment in &thread.comments {
            let label = format!("a review comment by {}", comment.author);
            prompt.push_str(&untrusted(&label, &comment.body));
        }
    }
    prompt
}

pub fn fill_context_lines(diff: &str, drafts: &mut [DraftComment]) {
    for draft in drafts
        .iter_mut()
        .filter(|draft| draft.side == DiffSide::New)
    {
        draft.old_line =
            file_patch(diff, &draft.path).and_then(|patch| context_old_line(&patch, draft.line));
    }
}

fn context_old_line(patch: &FilePatch, new_line: u32) -> Option<u32> {
    let found = row_of(patch, Side::New, new_line as usize)?;
    let lines = &patch.hunks[found.hunk].lines;
    if !matches!(lines[found.row], HunkLine::Context(_)) {
        return None;
    }
    let old_before = lines[..found.row]
        .iter()
        .filter(|line| matches!(line, HunkLine::Context(_) | HunkLine::Removed(_)))
        .count();
    u32::try_from(patch.hunks[found.hunk].old_start + old_before).ok()
}

pub(crate) fn verdict_outcome(posted: bool, verdict: Result<()>) -> Result<ReviewOutcome> {
    match verdict {
        Ok(()) => Ok(ReviewOutcome::Posted),
        Err(err) if posted => Ok(ReviewOutcome::PostedVerdictFailed(format!("{err:#}"))),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
pub(crate) fn fixture(provider: &str, name: &str) -> String {
    let path = format!(
        "{}/tests/fixtures/provider/{provider}/{name}",
        env!("CARGO_MANIFEST_DIR")
    );
    std::fs::read_to_string(path).unwrap()
}

pub(crate) fn days_ago(days: u64) -> String {
    let today = (unix_now() / 86_400) as i64;
    civil_date(today - days as i64)
}

fn civil_date(days_since_epoch: i64) -> String {
    let z = days_since_epoch + 719_468;
    let era = z.div_euclid(146_097);
    let day_of_era = z.rem_euclid(146_097);
    let year_of_era =
        (day_of_era - day_of_era / 1460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let mp = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = year_of_era + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn merge_request(number: u64, branch: &str, state: MrState) -> MergeRequest {
        MergeRequest {
            number,
            title: format!("MR {number}"),
            body: String::new(),
            author: "alice".to_string(),
            source_branch: branch.to_string(),
            target_branch: "main".to_string(),
            state,
            draft: false,
            pipeline: Pipeline::None,
            approved_by: Vec::new(),
            unresolved_threads: 0,
            url: String::new(),
        }
    }

    fn comment(author: &str, body: &str) -> Comment {
        Comment {
            author: author.to_string(),
            body: body.to_string(),
            created_at: "2026-11-01T10:00:00Z".to_string(),
        }
    }

    fn thread(
        path: Option<&str>,
        line: Option<u32>,
        resolved: bool,
        comments: Vec<Comment>,
    ) -> ReviewThread {
        ReviewThread {
            id: "t".to_string(),
            path: path.map(str::to_string),
            line,
            side: DiffSide::New,
            resolved,
            comments,
        }
    }

    fn labels(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    fn named(names: &[&str]) -> Vec<Label> {
        names
            .iter()
            .map(|name| Label {
                name: name.to_string(),
                color: None,
            })
            .collect()
    }

    #[test]
    fn label_colors_are_normalized_to_lowercase_hash_rrggbb() {
        assert_eq!(normalize_color("#DC143C").as_deref(), Some("#dc143c"));
        assert_eq!(normalize_color("a2eeef").as_deref(), Some("#a2eeef"));
        assert_eq!(normalize_color("#FfF").as_deref(), Some("#ffffff"));
    }

    #[test]
    fn colors_that_are_not_hex_give_no_color() {
        for raw in ["", "#", "red", "#12345", "#12345g", "#dc143c80"] {
            assert_eq!(normalize_color(raw), None, "{raw}");
        }
    }

    #[test]
    fn labels_without_color_take_the_color_of_the_same_named_known_label() {
        let colored = |name: &str, color: &str| Label {
            name: name.to_string(),
            color: Some(color.to_string()),
        };
        let known = [colored("web", "#0052cc"), colored("api", "#fbca04")];
        let labels = vec![
            named(&["web"]).remove(0),
            colored("api", "#dc143c"),
            named(&["bot"]).remove(0),
        ];

        assert_eq!(
            fill_label_colors(labels, &known),
            [
                colored("web", "#0052cc"),
                colored("api", "#dc143c"),
                named(&["bot"]).remove(0),
            ]
        );
    }

    #[test]
    fn only_workflow_scoped_labels_count_as_workflow() {
        let workflow: Vec<bool> = named(&["workflow::todo", "web", "Workflow", "workflow:x"])
            .iter()
            .map(Label::is_workflow)
            .collect();
        assert_eq!(workflow, [true, false, false, false]);
    }

    #[test]
    fn column_titles_follow_board_order() {
        let titles: Vec<_> = Column::ALL.iter().map(Column::title).collect();
        assert_eq!(
            titles,
            [
                "todo",
                "in progress",
                "ready to review",
                "in review",
                "on hold",
                "done"
            ]
        );
    }

    #[test]
    fn github_com_over_https_and_ssh_is_github() {
        assert_eq!(
            detect("https://github.com/acme/shop.git"),
            ProviderKind::GitHub
        );
        assert_eq!(detect("git@github.com:acme/shop.git"), ProviderKind::GitHub);
        assert_eq!(
            detect("ssh://git@github.com/acme/shop.git"),
            ProviderKind::GitHub
        );
    }

    #[test]
    fn an_ssh_host_alias_containing_github_is_github() {
        assert_eq!(
            detect("git@github-personal:acme/shop.git"),
            ProviderKind::GitHub
        );
    }

    #[test]
    fn dev_azure_and_visualstudio_hosts_are_azure() {
        assert_eq!(
            detect("https://acme@dev.azure.com/acme/Shop/_git/shop"),
            ProviderKind::Azure
        );
        assert_eq!(
            detect("git@ssh.dev.azure.com:v3/acme/Shop/shop"),
            ProviderKind::Azure
        );
        assert_eq!(
            detect("https://acme.visualstudio.com/Shop/_git/shop"),
            ProviderKind::Azure
        );
    }

    #[test]
    fn any_other_host_is_a_self_hosted_gitlab() {
        assert_eq!(
            detect("git@gitlab.example.com:acme/shop.git"),
            ProviderKind::GitLab
        );
        assert_eq!(
            detect("https://gitlab.example.com/acme/shop.git"),
            ProviderKind::GitLab
        );
    }

    #[test]
    fn the_remote_path_drops_the_git_suffix_for_every_url_form() {
        for url in [
            "https://github.com/acme/shop.git",
            "git@github-personal:acme/shop.git",
            "ssh://git@github.com:22/acme/shop",
        ] {
            assert_eq!(parse_remote(url).path, "acme/shop", "{url}");
        }
    }

    #[test]
    fn issue_slug_joins_the_id_and_the_slugified_title() {
        assert_eq!(issue_slug(12, "Add cart!"), "12-add-cart");
    }

    #[test]
    fn issue_slug_of_a_title_without_letters_is_the_id() {
        assert_eq!(issue_slug(7, "!!!"), "7");
    }

    #[test]
    fn issue_branch_is_a_feature_branch_named_after_the_slug() {
        assert_eq!(issue_branch(12, "Add cart!"), "feat/12-add-cart");
    }

    #[test]
    fn merged_task_branches_keeps_only_branches_with_a_merged_mr() {
        let branches = labels(&["feat/1-a", "feat/2-b", "feat/3-c"]);
        let merged = [
            merge_request(1, "feat/1-a", MrState::Merged),
            merge_request(2, "feat/2-b", MrState::Closed),
        ];

        assert_eq!(
            merged_task_branches(&branches, &merged, &[]),
            labels(&["feat/1-a"])
        );
    }

    #[test]
    fn a_branch_with_an_open_mr_is_not_merged_even_if_an_older_mr_was_merged() {
        let branches = labels(&["feat/1-a", "feat/2-b"]);
        let merged = [
            merge_request(1, "feat/1-a", MrState::Merged),
            merge_request(2, "feat/2-b", MrState::Merged),
        ];
        let open = [merge_request(3, "feat/2-b", MrState::Open)];

        assert_eq!(
            merged_task_branches(&branches, &merged, &open),
            labels(&["feat/1-a"])
        );
    }

    fn draft(line: u32) -> DraftComment {
        DraftComment {
            path: "src/a.rs".to_string(),
            line,
            old_line: None,
            side: DiffSide::New,
            body: "Note".to_string(),
        }
    }

    const DIFF: &str = "diff --git a/src/a.rs b/src/a.rs\n\
                        --- a/src/a.rs\n\
                        +++ b/src/a.rs\n\
                        @@ -4,2 +4,3 @@\n \
                        one\n\
                        +two\n \
                        three\n";

    #[test]
    fn a_draft_on_a_context_line_gets_its_old_line_too() {
        let mut drafts = [draft(6)];

        fill_context_lines(DIFF, &mut drafts);

        assert_eq!(drafts[0].old_line, Some(5));
    }

    #[test]
    fn a_draft_on_an_added_line_or_outside_the_diff_gets_no_old_line() {
        let mut drafts = [draft(5), draft(40)];

        fill_context_lines(DIFF, &mut drafts);

        assert_eq!(drafts.map(|draft| draft.old_line), [None, None]);
    }

    #[test]
    fn a_failed_verdict_after_posted_comments_is_a_partial_success() {
        let outcome = verdict_outcome(true, Err(anyhow::anyhow!("approve failed"))).unwrap();

        assert_eq!(
            outcome,
            ReviewOutcome::PostedVerdictFailed("approve failed".to_string())
        );
    }

    #[test]
    fn a_failed_verdict_without_posted_comments_is_an_error() {
        assert!(verdict_outcome(false, Err(anyhow::anyhow!("approve failed"))).is_err());
    }

    #[test]
    fn a_successful_verdict_means_the_review_is_posted() {
        assert_eq!(
            verdict_outcome(true, Ok(())).unwrap(),
            ReviewOutcome::Posted
        );
    }

    #[test]
    fn a_workflow_label_picks_the_gitlab_column() {
        let column = column_from_gitlab_labels(&named(&["Bug", "workflow::in review"]), false);
        assert_eq!(column, Column::InReview);
    }

    #[test]
    fn an_open_gitlab_issue_without_workflow_label_is_todo() {
        assert_eq!(
            column_from_gitlab_labels(&named(&["Bug"]), false),
            Column::Todo
        );
    }

    #[test]
    fn a_closed_gitlab_issue_is_done_whatever_its_label() {
        let column = column_from_gitlab_labels(&named(&["workflow::in progress"]), true);
        assert_eq!(column, Column::Done);
    }

    #[test]
    fn the_thread_prompt_lists_each_thread_with_its_location_and_fenced_comments() {
        let mr = merge_request(12, "feat/12-cart", MrState::Open);
        let threads = [
            thread(
                Some("src/cart.rs"),
                Some(40),
                false,
                vec![comment("bob", "Rename this."), comment("alice", "Why?")],
            ),
            thread(None, None, false, vec![comment("carol", "Add a test.")]),
        ];

        let prompt = task_prompt_for_threads(&mr, &threads);

        assert_eq!(
            prompt,
            format!(
                "Address the open review comments on !12 \"MR 12\". \
                 Change the code where a comment asks for it.\n\n\
                 1. src/cart.rs:40\n{}{}\n\
                 2. General comment\n{}",
                untrusted("a review comment by bob", "Rename this."),
                untrusted("a review comment by alice", "Why?"),
                untrusted("a review comment by carol", "Add a test."),
            )
        );
    }

    #[test]
    fn civil_date_turns_days_since_epoch_into_a_calendar_date() {
        assert_eq!(civil_date(0), "1970-01-01");
        assert_eq!(civil_date(11_016), "2000-02-29");
        assert_eq!(civil_date(20_000), "2024-10-04");
    }
}
