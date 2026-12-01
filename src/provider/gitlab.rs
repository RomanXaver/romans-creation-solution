use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::provider::{
    BoardSetup, Column, Comment, DiffSide, DraftComment, Issue, IssueDetail, Label, MergeRequest,
    MrState, Pipeline, Provider, ProviderKind, RECENT_DAYS, ReviewOutcome, ReviewThread,
    ReviewVerdict, cli, column_from_gitlab_labels, days_ago, gitlab_workflow_label,
    normalize_color, origin, owned, parse_remote, verdict_outcome,
};

const MR_FRAGMENT: &str = r#"fragment mr on MergeRequest { iid title description webUrl state draft
  sourceBranch targetBranch author { username } headPipeline { status }
  approvedBy { nodes { username } } resolvableDiscussionsCount resolvedDiscussionsCount }"#;

const OPEN_QUERY: &str = r#"query($path: ID!) { project(fullPath: $path) {
  list: mergeRequests(state: opened, first: 100) { nodes { ...mr } } } }"#;

const MERGED_QUERY: &str = r#"query($path: String!) { currentUser {
  list: authoredMergeRequests(projectPath: $path, state: merged, sort: MERGED_AT_DESC, first: 50) { nodes { ...mr } } } }"#;

const BRANCH_QUERY: &str = r#"query($path: ID!, $branch: String!) { project(fullPath: $path) {
  list: mergeRequests(sourceBranches: [$branch], sort: CREATED_DESC, first: 1) { nodes { ...mr } } } }"#;

const PROJECT: &str = "projects/:id";
const JSON_HEADER: &str = "Content-Type: application/json";
const CHANGES_REQUESTED: &str = "Changes requested.";
const NOT_FOUND: &str = "404";

pub struct GitLab {
    pub repo: PathBuf,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum IssueState {
    Opened,
    Closed,
}

#[derive(Deserialize)]
struct User {
    username: String,
}

#[derive(Deserialize)]
struct IssueJson {
    iid: u64,
    title: String,
    description: Option<String>,
    state: IssueState,
    closed_at: Option<String>,
    labels: Vec<LabelJson>,
    assignees: Vec<User>,
    web_url: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum LabelJson {
    Name(String),
    Detail { name: String, color: Option<String> },
}

impl From<LabelJson> for Label {
    fn from(json: LabelJson) -> Self {
        match json {
            LabelJson::Name(name) => Label { name, color: None },
            LabelJson::Detail { name, color } => Label {
                name,
                color: color.as_deref().and_then(normalize_color),
            },
        }
    }
}

#[derive(Deserialize)]
struct NoteJson {
    body: String,
    author: User,
    created_at: String,
    system: bool,
    #[serde(default)]
    resolvable: bool,
    #[serde(default)]
    resolved: bool,
    position: Option<PositionJson>,
}

#[derive(Deserialize)]
struct PositionJson {
    old_path: String,
    new_path: String,
    old_line: Option<u32>,
    new_line: Option<u32>,
}

#[derive(Deserialize)]
struct DiscussionJson {
    id: String,
    notes: Vec<NoteJson>,
}

#[derive(Deserialize)]
struct DraftId {
    id: u64,
}

#[derive(Deserialize)]
struct Iid {
    iid: u64,
}

#[derive(Deserialize)]
struct Name {
    name: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DiffRefs {
    pub base_sha: String,
    pub start_sha: String,
    pub head_sha: String,
}

#[derive(Deserialize)]
struct MrJson {
    diff_refs: DiffRefs,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
#[serde(rename_all = "lowercase")]
enum MrStateJson {
    Opened,
    Closed,
    Locked,
    Merged,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum PipelineStatus {
    Created,
    WaitingForResource,
    Preparing,
    WaitingForCallback,
    Pending,
    Running,
    Failed,
    Success,
    Canceling,
    Canceled,
    Skipped,
    Manual,
    Scheduled,
}

#[derive(Deserialize)]
struct HeadPipeline {
    status: PipelineStatus,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MrNode {
    iid: String,
    title: String,
    description: Option<String>,
    web_url: String,
    state: MrStateJson,
    draft: bool,
    source_branch: String,
    target_branch: String,
    author: User,
    head_pipeline: Option<HeadPipeline>,
    approved_by: Nodes<User>,
    resolvable_discussions_count: usize,
    resolved_discussions_count: usize,
}

#[derive(Deserialize)]
struct MrListJson {
    list: Nodes<MrNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MrData {
    current_user: Option<MrListJson>,
    project: Option<MrListJson>,
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

fn read<T: DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).context("read glab output")
}

fn to_issue(json: IssueJson) -> Issue {
    let labels: Vec<Label> = json.labels.into_iter().map(Label::from).collect();
    let column = column_from_gitlab_labels(&labels, json.state == IssueState::Closed);
    Issue {
        id: json.iid,
        title: json.title,
        body: json.description.unwrap_or_default(),
        column,
        assignees: json.assignees.into_iter().map(|a| a.username).collect(),
        labels,
        url: json.web_url,
    }
}

fn to_comment(note: NoteJson) -> Comment {
    Comment {
        author: note.author.username,
        body: note.body,
        created_at: note.created_at,
    }
}

pub fn parse_issue(json: &str) -> Result<Issue> {
    Ok(to_issue(read(json)?))
}

pub fn parse_issues(open: &str, closed: &str, closed_since: &str) -> Result<Vec<Issue>> {
    let open: Vec<IssueJson> = read(open)?;
    let closed: Vec<IssueJson> = read(closed)?;
    let recently_closed = closed.into_iter().filter(|issue| {
        issue
            .closed_at
            .as_deref()
            .is_some_and(|closed| closed >= closed_since)
    });
    Ok(open
        .into_iter()
        .chain(recently_closed)
        .map(to_issue)
        .collect())
}

pub fn parse_issue_detail(issue: &str, notes: &str, related: &str) -> Result<IssueDetail> {
    let notes: Vec<NoteJson> = read(notes)?;
    let related: Vec<Iid> = read(related)?;
    Ok(IssueDetail {
        issue: parse_issue(issue)?,
        comments: notes
            .into_iter()
            .filter(|note| !note.system)
            .map(to_comment)
            .collect(),
        linked_mrs: related.into_iter().map(|mr| mr.iid).collect(),
    })
}

pub fn missing_workflow_labels(labels: &str) -> Result<Vec<Column>> {
    let labels: Vec<Name> = read(labels)?;
    Ok(Column::ALL
        .into_iter()
        .filter(|column| {
            let wanted = gitlab_workflow_label(*column);
            !labels.iter().any(|label| label.name == wanted)
        })
        .collect())
}

fn pipeline(head: Option<HeadPipeline>) -> Pipeline {
    let Some(head) = head else {
        return Pipeline::None;
    };
    match head.status {
        PipelineStatus::Success => Pipeline::Passed,
        PipelineStatus::Failed => Pipeline::Failed,
        PipelineStatus::Running => Pipeline::Running,
        PipelineStatus::Canceled | PipelineStatus::Canceling => Pipeline::Canceled,
        PipelineStatus::Skipped => Pipeline::None,
        PipelineStatus::Created
        | PipelineStatus::WaitingForResource
        | PipelineStatus::Preparing
        | PipelineStatus::WaitingForCallback
        | PipelineStatus::Pending
        | PipelineStatus::Manual
        | PipelineStatus::Scheduled => Pipeline::Pending,
    }
}

fn to_merge_request(node: MrNode) -> Result<MergeRequest> {
    Ok(MergeRequest {
        number: node
            .iid
            .parse()
            .with_context(|| format!("merge request iid {}", node.iid))?,
        title: node.title,
        body: node.description.unwrap_or_default(),
        author: node.author.username,
        source_branch: node.source_branch,
        target_branch: node.target_branch,
        state: match node.state {
            MrStateJson::Opened => MrState::Open,
            MrStateJson::Merged => MrState::Merged,
            MrStateJson::Closed | MrStateJson::Locked => MrState::Closed,
        },
        draft: node.draft,
        pipeline: pipeline(node.head_pipeline),
        approved_by: node
            .approved_by
            .nodes
            .into_iter()
            .map(|user| user.username)
            .collect(),
        unresolved_threads: node
            .resolvable_discussions_count
            .saturating_sub(node.resolved_discussions_count),
        url: node.web_url,
    })
}

pub fn parse_merge_requests(json: &str) -> Result<Vec<MergeRequest>> {
    let data: Data<MrData> = read(json)?;
    let list = data
        .data
        .current_user
        .or(data.data.project)
        .context("glab returned no merge requests")?;
    list.list.nodes.into_iter().map(to_merge_request).collect()
}

fn to_thread(discussion: DiscussionJson) -> Option<ReviewThread> {
    let first = discussion.notes.first()?;
    if first.system {
        return None;
    }
    let resolvable = first.resolvable;
    let resolved = !resolvable || discussion.notes.iter().all(|note| note.resolved);
    let (path, line, side) = match &first.position {
        Some(position) => match position.new_line {
            Some(line) => (Some(position.new_path.clone()), Some(line), DiffSide::New),
            None => (
                Some(position.old_path.clone()),
                position.old_line,
                DiffSide::Old,
            ),
        },
        None => (None, None, DiffSide::New),
    };
    Some(ReviewThread {
        id: discussion.id,
        path,
        line,
        side,
        resolved,
        comments: discussion.notes.into_iter().map(to_comment).collect(),
    })
}

pub fn parse_threads(json: &str) -> Result<Vec<ReviewThread>> {
    let discussions: Vec<DiscussionJson> = read(json)?;
    Ok(discussions.into_iter().filter_map(to_thread).collect())
}

pub fn parse_diff_refs(json: &str) -> Result<DiffRefs> {
    Ok(read::<MrJson>(json)?.diff_refs)
}

pub fn parse_username(json: &str) -> Result<String> {
    Ok(read::<User>(json)?.username)
}

pub fn create_issue_args(title: &str, body: &str) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("{PROJECT}/issues"),
        "-f",
        &format!("title={title}"),
        "-f",
        &format!("description={body}"),
    ])
}

pub fn move_issue_args(id: u64, column: Column, missing: &[Column]) -> Option<Vec<String>> {
    if missing.contains(&column) {
        return None;
    }
    let others: Vec<String> = Column::ALL
        .into_iter()
        .filter(|other| *other != column)
        .map(gitlab_workflow_label)
        .collect();
    Some(owned(&[
        "api",
        "--method",
        "PUT",
        &format!("{PROJECT}/issues/{id}"),
        "-f",
        &format!("add_labels={}", gitlab_workflow_label(column)),
        "-f",
        &format!("remove_labels={}", others.join(",")),
    ]))
}

pub fn assign_args(id: u64, username: &str) -> Vec<String> {
    owned(&[
        "issue",
        "update",
        &id.to_string(),
        "--assignee",
        &format!("+{username}"),
    ])
}

fn label_color(column: Column) -> &'static str {
    match column {
        Column::Todo => "#6699cc",
        Column::InProgress => "#1f75cb",
        Column::ReadyToReview => "#8fbc8f",
        Column::InReview => "#9e5bd9",
        Column::OnHold => "#e6a23c",
        Column::Done => "#108548",
    }
}

pub fn create_label_args(column: Column) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("{PROJECT}/labels"),
        "-f",
        &format!("name={}", gitlab_workflow_label(column)),
        "-f",
        &format!("color={}", label_color(column)),
    ])
}

pub fn general_note(verdict: ReviewVerdict, body: &str) -> String {
    let body = body.trim();
    if verdict != ReviewVerdict::RequestChanges {
        return body.to_string();
    }
    [CHANGES_REQUESTED, body]
        .into_iter()
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("\n\n")
}

pub fn draft_notes(refs: &DiffRefs, body: &str, comments: &[DraftComment]) -> Vec<Value> {
    let general = (!body.trim().is_empty()).then(|| json!({ "note": body }));
    let positioned = comments.iter().map(|comment| {
        let line_key = match comment.side {
            DiffSide::Old => "old_line",
            DiffSide::New => "new_line",
        };
        let mut position = json!({
            "position_type": "text",
            "base_sha": refs.base_sha,
            "start_sha": refs.start_sha,
            "head_sha": refs.head_sha,
            "old_path": comment.path,
            "new_path": comment.path,
        });
        position[line_key] = json!(comment.line);
        if let Some(old_line) = comment.old_line {
            position["old_line"] = json!(old_line);
        }
        json!({ "note": comment.body, "position": position })
    });
    general.into_iter().chain(positioned).collect()
}

pub fn draft_note_args(number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("{PROJECT}/merge_requests/{number}/draft_notes"),
        "-H",
        JSON_HEADER,
        "--input",
        "-",
    ])
}

pub fn publish_args(number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("{PROJECT}/merge_requests/{number}/draft_notes/bulk_publish"),
    ])
}

pub fn delete_draft_args(number: u64, draft: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "DELETE",
        &format!("{PROJECT}/merge_requests/{number}/draft_notes/{draft}"),
    ])
}

pub fn parse_draft_id(json: &str) -> Result<u64> {
    Ok(read::<DraftId>(json)?.id)
}

pub fn approve_args(number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("{PROJECT}/merge_requests/{number}/approve"),
    ])
}

pub fn unapprove_args(number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("{PROJECT}/merge_requests/{number}/unapprove"),
    ])
}

pub fn verdict_args(number: u64, verdict: ReviewVerdict) -> Option<Vec<String>> {
    match verdict {
        ReviewVerdict::Approve => Some(approve_args(number)),
        ReviewVerdict::RequestChanges => Some(unapprove_args(number)),
        ReviewVerdict::Comment => None,
    }
}

pub fn verdict_result(verdict: ReviewVerdict, result: Result<String>) -> Result<()> {
    match result {
        Ok(_) => Ok(()),
        Err(err)
            if verdict == ReviewVerdict::RequestChanges && err.to_string().contains(NOT_FOUND) =>
        {
            log::info!("nothing to unapprove: {err:#}");
            Ok(())
        }
        Err(err) => Err(err),
    }
}

pub fn post_drafts(
    notes: &[Value],
    mut post: impl FnMut(&Value) -> Result<u64>,
    mut delete: impl FnMut(u64),
) -> Result<Vec<u64>> {
    let mut created = Vec::new();
    for note in notes {
        match post(note) {
            Ok(id) => created.push(id),
            Err(err) => {
                created.into_iter().for_each(&mut delete);
                return Err(err);
            }
        }
    }
    Ok(created)
}

impl GitLab {
    pub fn new(repo: PathBuf) -> Self {
        Self { repo }
    }

    fn glab(&self, args: &[String]) -> Result<String> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli::run("glab", &args, &self.repo)
    }

    fn get(&self, endpoint: &str) -> Result<String> {
        self.glab(&owned(&["api", "--paginate", endpoint]))
    }

    fn graphql(&self, query: &str, extra: &[(&str, &str)]) -> Result<Vec<MergeRequest>> {
        let path = parse_remote(&origin(&self.repo)?).path;
        let mut args = owned(&[
            "api",
            "graphql",
            "-f",
            &format!("query={query}\n{MR_FRAGMENT}"),
            "-f",
            &format!("path={path}"),
        ]);
        for (name, value) in extra {
            args.extend(owned(&["-f", &format!("{name}={value}")]));
        }
        parse_merge_requests(&self.glab(&args)?)
    }

    fn username(&self) -> Result<String> {
        parse_username(&self.glab(&owned(&["api", "user"]))?)
    }

    fn missing_labels(&self) -> Result<Vec<Column>> {
        missing_workflow_labels(
            &self.get(&format!("{PROJECT}/labels?per_page=100&search=workflow"))?,
        )
    }

    fn create_draft(&self, number: u64, note: &Value) -> Result<u64> {
        let args = draft_note_args(number);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        parse_draft_id(&cli::run_with_input(
            "glab",
            &args,
            &self.repo,
            Some(&note.to_string()),
        )?)
    }

    fn delete_draft(&self, number: u64, draft: u64) {
        if let Err(err) = self.glab(&delete_draft_args(number, draft)) {
            log::warn!("could not delete draft note {draft} on !{number}: {err:#}");
        }
    }
}

impl Provider for GitLab {
    fn kind(&self) -> ProviderKind {
        ProviderKind::GitLab
    }

    fn issues(&self) -> Result<Vec<Issue>> {
        let since = days_ago(RECENT_DAYS);
        let open = self.get(&format!(
            "{PROJECT}/issues?state=opened&per_page=100&with_labels_details=true"
        ))?;
        let closed = self.get(&format!(
            "{PROJECT}/issues?state=closed&updated_after={since}T00:00:00Z&per_page=100&with_labels_details=true"
        ))?;
        parse_issues(&open, &closed, &since)
    }

    fn issue(&self, id: u64) -> Result<IssueDetail> {
        let issue = self.get(&format!("{PROJECT}/issues/{id}?with_labels_details=true"))?;
        let notes = self.get(&format!(
            "{PROJECT}/issues/{id}/notes?sort=asc&per_page=100"
        ))?;
        let related = self.get(&format!("{PROJECT}/issues/{id}/related_merge_requests"))?;
        parse_issue_detail(&issue, &notes, &related)
    }

    fn create_issue(&self, title: &str, body: &str) -> Result<Issue> {
        parse_issue(&self.glab(&create_issue_args(title, body))?)
    }

    fn move_issue(&self, id: u64, column: Column) -> Result<()> {
        let Some(args) = move_issue_args(id, column, &self.missing_labels()?) else {
            log::info!(
                "not moving issue #{id}: the project has no label {}",
                gitlab_workflow_label(column)
            );
            return Ok(());
        };
        self.glab(&args).map(drop)
    }

    fn assign_to_me(&self, id: u64) -> Result<()> {
        self.glab(&assign_args(id, &self.username()?)).map(drop)
    }

    fn board_setup(&self) -> Result<BoardSetup> {
        let missing = self.missing_labels()?;
        if missing.is_empty() {
            return Ok(BoardSetup::Ready);
        }
        Ok(BoardSetup::MissingLabels(missing))
    }

    fn create_board_labels(&self) -> Result<()> {
        let BoardSetup::MissingLabels(missing) = self.board_setup()? else {
            return Ok(());
        };
        for column in missing {
            self.glab(&create_label_args(column))?;
        }
        Ok(())
    }

    fn merge_requests(&self) -> Result<Vec<MergeRequest>> {
        self.graphql(OPEN_QUERY, &[])
    }

    fn recently_merged(&self) -> Result<Vec<MergeRequest>> {
        self.graphql(MERGED_QUERY, &[])
    }

    fn merge_request_for_branch(&self, branch: &str) -> Result<Option<MergeRequest>> {
        Ok(self
            .graphql(BRANCH_QUERY, &[("branch", branch)])?
            .into_iter()
            .next())
    }

    fn diff(&self, number: u64) -> Result<String> {
        self.glab(&owned(&["mr", "diff", &number.to_string(), "--raw"]))
    }

    fn threads(&self, number: u64) -> Result<Vec<ReviewThread>> {
        parse_threads(&self.get(&format!(
            "{PROJECT}/merge_requests/{number}/discussions?per_page=100"
        ))?)
    }

    fn submit_review(
        &self,
        number: u64,
        verdict: ReviewVerdict,
        body: &str,
        comments: &[DraftComment],
    ) -> Result<ReviewOutcome> {
        let refs = parse_diff_refs(&self.get(&format!("{PROJECT}/merge_requests/{number}"))?)?;
        let notes = draft_notes(&refs, &general_note(verdict, body), comments);
        let created = post_drafts(
            &notes,
            |note| self.create_draft(number, note),
            |draft| self.delete_draft(number, draft),
        )?;
        if !created.is_empty()
            && let Err(err) = self.glab(&publish_args(number))
        {
            for draft in created {
                self.delete_draft(number, draft);
            }
            return Err(err);
        }
        let result = match verdict_args(number, verdict) {
            Some(args) => verdict_result(verdict, self.glab(&args)),
            None => Ok(()),
        };
        verdict_outcome(!created.is_empty(), result)
    }

    fn head_ref(&self, number: u64) -> String {
        format!("merge-requests/{number}/head")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        crate::provider::fixture("gitlab", name)
    }

    fn refs() -> DiffRefs {
        DiffRefs {
            base_sha: "b".to_string(),
            start_sha: "s".to_string(),
            head_sha: "h".to_string(),
        }
    }

    #[test]
    fn issues_take_their_column_from_workflow_labels() {
        let issues = parse_issues(
            &fixture("issues_open.json"),
            &fixture("issues_closed.json"),
            "2026-01-01",
        )
        .unwrap();

        let columns: Vec<_> = issues
            .iter()
            .map(|issue| (issue.id, issue.column))
            .collect();
        assert_eq!(
            columns,
            [
                (45, Column::InProgress),
                (43, Column::Todo),
                (40, Column::OnHold),
                (46, Column::Done),
                (44, Column::Done),
                (42, Column::Done),
            ]
        );
        assert_eq!(
            issues[0].labels,
            [
                label("workflow::in progress", Some("#428bca")),
                label("Performance", Some("#dc143c")),
            ]
        );
        assert_eq!(
            issues[0].url,
            "https://gitlab.example.com/acme/shop/-/issues/45"
        );
    }

    #[test]
    fn issues_closed_before_the_cutoff_are_left_out() {
        let issues = parse_issues(
            &fixture("issues_open.json"),
            &fixture("issues_closed.json"),
            "2026-08-01",
        )
        .unwrap();

        let closed: Vec<u64> = issues
            .iter()
            .filter(|issue| issue.column == Column::Done)
            .map(|issue| issue.id)
            .collect();
        assert_eq!(closed, [46, 42]);
    }

    fn label(name: &str, color: Option<&str>) -> Label {
        Label {
            name: name.to_string(),
            color: color.map(str::to_string),
        }
    }

    #[test]
    fn an_issue_with_plain_label_names_has_labels_without_color() {
        let issue = parse_issue(
            r#"{"iid": 47, "title": "Add footer", "description": null, "state": "opened",
                "closed_at": null, "labels": ["web", "workflow::in progress"], "assignees": [],
                "web_url": "https://gitlab.example.com/acme/shop/-/issues/47"}"#,
        )
        .unwrap();

        assert_eq!(
            issue.labels,
            [label("web", None), label("workflow::in progress", None)]
        );
        assert_eq!(issue.column, Column::InProgress);
    }

    #[test]
    fn issue_detail_skips_system_notes_and_lists_related_mrs() {
        let detail = parse_issue_detail(
            &fixture("issue.json"),
            &fixture("issue_notes.json"),
            &fixture("issue_mrs.json"),
        )
        .unwrap();

        assert_eq!(detail.issue.id, 41);
        assert_eq!(detail.issue.column, Column::Done);
        assert_eq!(detail.issue.labels[2], label("UI/UX", Some("#ffecdb")));
        assert_eq!(detail.comments.len(), 1);
        assert_eq!(detail.comments[0].body, "Looks good to me.");
        assert_eq!(detail.linked_mrs, [14]);
    }

    #[test]
    fn merge_requests_carry_pipeline_approvals_and_open_threads() {
        let mrs = parse_merge_requests(&fixture("mrs.json")).unwrap();

        let summary: Vec<_> = mrs
            .iter()
            .map(|mr| (mr.number, mr.pipeline, mr.draft, mr.unresolved_threads))
            .collect();
        assert_eq!(
            summary,
            [
                (20, Pipeline::Running, false, 2),
                (19, Pipeline::Failed, true, 0),
                (18, Pipeline::Passed, false, 0),
                (17, Pipeline::Canceled, false, 0),
            ]
        );
        assert_eq!(mrs[0].approved_by, ["bob"]);
        assert_eq!(mrs[0].source_branch, "feat/20-cart-totals");
        assert_eq!(mrs[0].state, MrState::Open);
    }

    #[test]
    fn merged_merge_requests_parse_as_merged() {
        let mrs = parse_merge_requests(&fixture("merged.json")).unwrap();

        assert_eq!(mrs.len(), 2);
        assert!(mrs.iter().all(|mr| mr.state == MrState::Merged));
        assert!(mrs.iter().all(|mr| mr.pipeline == Pipeline::None));
    }

    #[test]
    fn the_open_query_targets_the_project_not_the_current_user() {
        assert!(OPEN_QUERY.contains("project(fullPath: $path)"));
        assert!(!OPEN_QUERY.contains("currentUser"));
    }

    #[test]
    fn the_open_query_answer_lists_every_open_merge_request_with_drafts_and_threads() {
        let mrs = parse_merge_requests(&fixture("open_mrs.json")).unwrap();

        let summary: Vec<_> = mrs
            .iter()
            .map(|mr| {
                (
                    mr.number,
                    mr.author.as_str(),
                    mr.state,
                    mr.draft,
                    mr.unresolved_threads,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (21, "carol", MrState::Open, false, 2),
                (22, "dave", MrState::Open, true, 0),
            ]
        );
    }

    #[test]
    fn the_branch_query_reads_the_project_list() {
        let mrs = parse_merge_requests(&fixture("mr_for_branch.json")).unwrap();

        assert_eq!(mrs.len(), 1);
        assert_eq!(mrs[0].source_branch, "feat/18-checkout-page");
    }

    #[test]
    fn threads_skip_system_notes_and_read_positions() {
        let threads = parse_threads(&fixture("discussions.json")).unwrap();

        let summary: Vec<_> = threads
            .iter()
            .map(|thread| {
                (
                    thread.path.as_deref(),
                    thread.line,
                    thread.side,
                    thread.resolved,
                )
            })
            .collect();
        assert_eq!(
            summary,
            [
                (None, None, DiffSide::New, true),
                (Some("src/cart.rs"), Some(329), DiffSide::New, false),
                (Some("src/cart.rs"), Some(12), DiffSide::Old, true),
                (Some("src/checkout.rs"), Some(833), DiffSide::New, false),
            ]
        );
        assert_eq!(threads[1].comments[0].body, "Please add a test for this.");
    }

    #[test]
    fn missing_workflow_labels_are_listed_in_board_order() {
        let missing = missing_workflow_labels(&fixture("labels.json")).unwrap();

        assert_eq!(
            missing,
            [
                Column::InProgress,
                Column::ReadyToReview,
                Column::InReview,
                Column::OnHold,
            ]
        );
    }

    #[test]
    fn diff_refs_come_from_the_merge_request() {
        let refs = parse_diff_refs(&fixture("mr.json")).unwrap();
        assert_eq!(refs.head_sha, "9999999999999999999999999999999999999999");
    }

    #[test]
    fn create_issue_posts_title_and_description() {
        assert_eq!(
            create_issue_args("Add cart", "Body"),
            [
                "api",
                "--method",
                "POST",
                "projects/:id/issues",
                "-f",
                "title=Add cart",
                "-f",
                "description=Body"
            ]
        );
    }

    #[test]
    fn moving_swaps_the_workflow_label_only() {
        assert_eq!(
            move_issue_args(7, Column::Done, &[]).unwrap(),
            [
                "api",
                "--method",
                "PUT",
                "projects/:id/issues/7",
                "-f",
                "add_labels=workflow::done",
                "-f",
                "remove_labels=workflow::todo,workflow::in progress,workflow::ready to review,\
                 workflow::in review,workflow::on hold"
            ]
        );
    }

    #[test]
    fn moving_to_a_column_without_a_project_label_does_nothing() {
        assert_eq!(move_issue_args(7, Column::OnHold, &[Column::OnHold]), None);
    }

    #[test]
    fn assigning_adds_me_to_the_assignees() {
        assert_eq!(
            assign_args(7, "alice"),
            ["issue", "update", "7", "--assignee", "+alice"]
        );
    }

    #[test]
    fn creating_a_label_posts_its_name_and_color() {
        assert_eq!(
            create_label_args(Column::OnHold),
            [
                "api",
                "--method",
                "POST",
                "projects/:id/labels",
                "-f",
                "name=workflow::on hold",
                "-f",
                "color=#e6a23c"
            ]
        );
    }

    #[test]
    fn draft_notes_hold_the_body_and_positioned_comments() {
        let comments = [
            DraftComment {
                path: "src/a.rs".to_string(),
                line: 3,
                old_line: None,
                side: DiffSide::New,
                body: "Rename.".to_string(),
            },
            DraftComment {
                path: "src/b.rs".to_string(),
                line: 9,
                old_line: None,
                side: DiffSide::Old,
                body: "Why removed?".to_string(),
            },
        ];

        let notes = draft_notes(&refs(), "Please fix.", &comments);

        assert_eq!(
            notes,
            [
                json!({"note": "Please fix."}),
                json!({"note": "Rename.", "position": {
                    "position_type": "text", "base_sha": "b", "start_sha": "s", "head_sha": "h",
                    "old_path": "src/a.rs", "new_path": "src/a.rs", "new_line": 3}}),
                json!({"note": "Why removed?", "position": {
                    "position_type": "text", "base_sha": "b", "start_sha": "s", "head_sha": "h",
                    "old_path": "src/b.rs", "new_path": "src/b.rs", "old_line": 9}}),
            ]
        );
    }

    #[test]
    fn a_comment_on_a_context_line_sends_its_old_and_new_line() {
        let comment = DraftComment {
            path: "src/a.rs".to_string(),
            line: 6,
            old_line: Some(5),
            side: DiffSide::New,
            body: "Rename.".to_string(),
        };

        let notes = draft_notes(&refs(), "", &[comment]);

        assert_eq!(notes[0]["position"]["new_line"], 6);
        assert_eq!(notes[0]["position"]["old_line"], 5);
    }

    #[test]
    fn requesting_changes_adds_a_general_note_before_the_body() {
        assert_eq!(
            general_note(ReviewVerdict::RequestChanges, "Fix the tests."),
            "Changes requested.\n\nFix the tests."
        );
        assert_eq!(
            general_note(ReviewVerdict::RequestChanges, " "),
            "Changes requested."
        );
    }

    #[test]
    fn approving_or_commenting_keeps_the_body_as_the_general_note() {
        assert_eq!(general_note(ReviewVerdict::Approve, "Nice."), "Nice.");
        assert_eq!(general_note(ReviewVerdict::Comment, ""), "");
    }

    #[test]
    fn each_verdict_maps_to_its_approval_call() {
        assert_eq!(
            verdict_args(5, ReviewVerdict::Approve),
            Some(approve_args(5))
        );
        assert_eq!(
            verdict_args(5, ReviewVerdict::RequestChanges),
            Some(unapprove_args(5))
        );
        assert_eq!(verdict_args(5, ReviewVerdict::Comment), None);
        assert_eq!(
            unapprove_args(5)[3],
            "projects/:id/merge_requests/5/unapprove"
        );
    }

    #[test]
    fn unapproving_a_merge_request_i_had_not_approved_is_fine() {
        let not_approved = Err(anyhow::anyhow!("glab api failed: 404 Not Found"));

        assert!(verdict_result(ReviewVerdict::RequestChanges, not_approved).is_ok());
    }

    #[test]
    fn a_failed_approval_stays_an_error() {
        let failed = Err(anyhow::anyhow!("glab api failed: 404 Not Found"));

        assert!(verdict_result(ReviewVerdict::Approve, failed).is_err());
    }

    #[test]
    fn a_failed_draft_deletes_the_drafts_created_before_it() {
        let notes = [
            json!({"note": "a"}),
            json!({"note": "b"}),
            json!({"note": "c"}),
        ];
        let mut next_id = 10;
        let mut deleted = Vec::new();

        let result = post_drafts(
            &notes,
            |note| {
                if note["note"] == "c" {
                    anyhow::bail!("rate limited");
                }
                next_id += 1;
                Ok(next_id)
            },
            |id| deleted.push(id),
        );

        assert_eq!(result.unwrap_err().to_string(), "rate limited");
        assert_eq!(deleted, [11, 12]);
    }

    #[test]
    fn drafts_that_all_post_are_kept() {
        let notes = [json!({"note": "a"}), json!({"note": "b"})];
        let mut deleted = Vec::new();

        let created = post_drafts(&notes, |_| Ok(1), |id| deleted.push(id)).unwrap();

        assert_eq!(created, [1, 1]);
        assert!(deleted.is_empty());
    }

    #[test]
    fn a_created_draft_is_read_from_the_post_response_and_deleted_by_id() {
        assert_eq!(parse_draft_id(r#"{"id": 31, "note": "a"}"#).unwrap(), 31);
        assert_eq!(
            delete_draft_args(5, 31)[..4],
            [
                "api",
                "--method",
                "DELETE",
                "projects/:id/merge_requests/5/draft_notes/31"
            ]
        );
    }

    #[test]
    fn an_empty_review_body_adds_no_general_note() {
        assert!(draft_notes(&refs(), "  ", &[]).is_empty());
    }

    #[test]
    fn review_calls_target_draft_notes_publish_and_approve() {
        assert_eq!(
            draft_note_args(5),
            [
                "api",
                "--method",
                "POST",
                "projects/:id/merge_requests/5/draft_notes",
                "-H",
                "Content-Type: application/json",
                "--input",
                "-"
            ]
        );
        assert_eq!(
            publish_args(5)[3],
            "projects/:id/merge_requests/5/draft_notes/bulk_publish"
        );
        assert_eq!(approve_args(5)[3], "projects/:id/merge_requests/5/approve");
    }

    #[test]
    fn head_ref_is_the_merge_request_head() {
        assert_eq!(
            GitLab::new(PathBuf::new()).head_ref(12),
            "merge-requests/12/head"
        );
    }
}
