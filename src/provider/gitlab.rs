use std::path::PathBuf;

use anyhow::{Context as _, Result};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::provider::{
    Board, BoardMove, CLOSED_COLUMN, ColumnChange, Comment, CreatedMergeRequest, DiffSide,
    DraftComment, Issue, IssueDetail, Label, MergeRequest, MrState, OPEN_COLUMN, Pipeline,
    Provider, ProviderKind, RECENT_DAYS, ReviewOutcome, ReviewThread, ReviewVerdict, cli,
    column_change, days_ago, matching_column, normalize_color, origin, owned, parse_any_listed,
    parse_created_merge_request, parse_remote, verdict_outcome,
};

const MR_FRAGMENT: &str = r#"fragment mr on MergeRequest { iid title description webUrl state draft conflicts
  sourceProjectId targetProjectId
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
struct BoardJson {
    #[serde(default)]
    hide_backlog_list: bool,
    #[serde(default)]
    hide_closed_list: bool,
    lists: Vec<ListJson>,
}

#[derive(Deserialize)]
struct ListJson {
    label: Option<ListLabel>,
    #[serde(default)]
    position: i64,
}

#[derive(Deserialize)]
struct ListLabel {
    name: String,
}

pub struct BoardLists {
    labels: Vec<String>,
    show_open: bool,
    show_closed: bool,
}

impl BoardLists {
    fn without_board() -> Self {
        Self {
            labels: Vec::new(),
            show_open: true,
            show_closed: true,
        }
    }

    pub fn columns(&self) -> Vec<String> {
        let open = self.show_open.then(|| OPEN_COLUMN.to_string());
        let closed = self.show_closed.then(|| CLOSED_COLUMN.to_string());
        open.into_iter()
            .chain(self.labels.iter().cloned())
            .chain(closed)
            .collect()
    }
}

impl From<BoardJson> for BoardLists {
    fn from(mut board: BoardJson) -> Self {
        board.lists.sort_by_key(|list| list.position);
        Self {
            labels: board
                .lists
                .into_iter()
                .filter_map(|list| list.label.map(|label| label.name))
                .collect(),
            show_open: !board.hide_backlog_list,
            show_closed: !board.hide_closed_list,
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
    #[serde(default)]
    conflicts: bool,
    source_project_id: Option<u64>,
    target_project_id: Option<u64>,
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

pub fn parse_board_lists(json: &str) -> Result<BoardLists> {
    let boards: Vec<BoardJson> = read(json)?;
    Ok(match boards.into_iter().next() {
        Some(board) => board.into(),
        None => BoardLists::without_board(),
    })
}

pub fn board_lists_or_default(fetched: Result<String>) -> Result<BoardLists> {
    match fetched {
        Ok(json) => parse_board_lists(&json),
        Err(err) => {
            log::warn!("could not read the GitLab boards, showing Open and Closed only: {err:#}");
            Ok(BoardLists::without_board())
        }
    }
}

fn column_of(state: &IssueState, labels: &[Label], lists: &BoardLists) -> String {
    if *state == IssueState::Closed {
        return CLOSED_COLUMN.to_string();
    }
    lists
        .labels
        .iter()
        .find(|list| labels.iter().any(|label| &label.name == *list))
        .cloned()
        .unwrap_or_else(|| OPEN_COLUMN.to_string())
}

fn to_issue(json: IssueJson, lists: &BoardLists) -> Issue {
    let labels: Vec<Label> = json.labels.into_iter().map(Label::from).collect();
    Issue {
        id: json.iid,
        title: json.title,
        body: json.description.unwrap_or_default(),
        column: column_of(&json.state, &labels, lists),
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

pub fn parse_issue(json: &str, lists: &BoardLists) -> Result<Issue> {
    Ok(to_issue(read(json)?, lists))
}

pub fn parse_issues(
    open: &str,
    closed: &str,
    closed_since: &str,
    lists: &BoardLists,
) -> Result<Vec<Issue>> {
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
        .map(|issue| to_issue(issue, lists))
        .collect())
}

pub fn parse_issue_detail(
    issue: &str,
    notes: &str,
    related: &str,
    lists: &BoardLists,
) -> Result<IssueDetail> {
    let notes: Vec<NoteJson> = read(notes)?;
    let related: Vec<Iid> = read(related)?;
    Ok(IssueDetail {
        issue: parse_issue(issue, lists)?,
        comments: notes
            .into_iter()
            .filter(|note| !note.system)
            .map(to_comment)
            .collect(),
        linked_mrs: related.into_iter().map(|mr| mr.iid).collect(),
    })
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
        has_conflicts: node.conflicts,
        from_fork: matches!(
            (node.source_project_id, node.target_project_id),
            (Some(source), Some(target)) if source != target
        ),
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

fn update_issue_args(id: u64) -> Vec<String> {
    owned(&["api", "--method", "PUT", &format!("{PROJECT}/issues/{id}")])
}

fn list_label_fields(target: Option<&str>, lists: &BoardLists) -> Vec<String> {
    let mut fields = Vec::new();
    if let Some(target) = target {
        fields.extend(owned(&["-f", &format!("add_labels={target}")]));
    }
    let others: Vec<&str> = lists
        .labels
        .iter()
        .map(String::as_str)
        .filter(|label| Some(*label) != target)
        .collect();
    if !others.is_empty() {
        fields.extend(owned(&[
            "-f",
            &format!("remove_labels={}", others.join(",")),
        ]));
    }
    fields
}

pub fn move_to_column_args(id: u64, change: &ColumnChange, lists: &BoardLists) -> Vec<String> {
    let mut args = update_issue_args(id);
    if change.close {
        args.extend(owned(&["-f", "state_event=close"]));
    }
    if change.reopen {
        args.extend(owned(&["-f", "state_event=reopen"]));
    }
    args.extend(list_label_fields(change.set.as_deref(), lists));
    args
}

pub fn close_merge_request_args(number: u64) -> Vec<String> {
    owned(&["mr", "close", &number.to_string()])
}

pub fn parse_open_merge_request_number(stdout: &str) -> Result<Option<u64>> {
    let listed: Vec<Value> = serde_json::from_str(stdout).context("read the merge request list")?;
    Ok(listed.first().and_then(|entry| entry["iid"].as_u64()))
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

pub fn mark_ready_args(number: u64) -> Vec<String> {
    owned(&["mr", "update", &number.to_string(), "--ready"])
}

pub fn create_merge_request_args(
    source: &str,
    target: &str,
    title: &str,
    body: &str,
) -> Vec<String> {
    owned(&[
        "mr",
        "create",
        "--source-branch",
        source,
        "--target-branch",
        target,
        "--title",
        title,
        "--description",
        body,
        "--remove-source-branch",
        "--yes",
    ])
}

pub fn merge_requests_for_branch_args(source: &str) -> Vec<String> {
    owned(&["mr", "list", "--source-branch", source, "--output", "json"])
}

pub fn merge_when_ready_args(number: u64) -> Vec<String> {
    owned(&[
        "mr",
        "merge",
        &number.to_string(),
        "--auto-merge",
        "--remove-source-branch",
        "--yes",
    ])
}

pub fn squash_merge_args(number: u64) -> Vec<String> {
    owned(&[
        "mr",
        "merge",
        &number.to_string(),
        "--squash",
        "--remove-source-branch",
        "--yes",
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
    let positioned = comments
        .iter()
        .map(|comment| json!({ "note": comment.body, "position": text_position(refs, comment) }));
    general.into_iter().chain(positioned).collect()
}

fn text_position(refs: &DiffRefs, comment: &DraftComment) -> Value {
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
    position
}

fn json_post_args(endpoint: &str) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        endpoint,
        "-H",
        JSON_HEADER,
        "--input",
        "-",
    ])
}

pub fn issue_note_args(id: u64) -> Vec<String> {
    json_post_args(&format!("{PROJECT}/issues/{id}/notes"))
}

pub fn merge_request_note_args(number: u64) -> Vec<String> {
    json_post_args(&format!("{PROJECT}/merge_requests/{number}/notes"))
}

pub fn note_input(body: &str) -> Value {
    json!({ "body": body })
}

pub fn parse_conversation(json: &str) -> Result<Vec<Comment>> {
    let discussions: Vec<DiscussionJson> = read(json)?;
    Ok(discussions
        .into_iter()
        .filter(|discussion| {
            discussion
                .notes
                .first()
                .is_some_and(|first| first.position.is_none())
        })
        .flat_map(|discussion| discussion.notes)
        .filter(|note| !note.system)
        .map(to_comment)
        .collect())
}

pub fn line_discussion_args(number: u64) -> Vec<String> {
    json_post_args(&format!("{PROJECT}/merge_requests/{number}/discussions"))
}

pub fn line_discussion_input(refs: &DiffRefs, comment: &DraftComment) -> Value {
    json!({ "body": comment.body, "position": text_position(refs, comment) })
}

pub fn discussion_note_args(number: u64, discussion_id: &str) -> Vec<String> {
    json_post_args(&format!(
        "{PROJECT}/merge_requests/{number}/discussions/{discussion_id}/notes"
    ))
}

pub fn draft_note_args(number: u64) -> Vec<String> {
    json_post_args(&format!("{PROJECT}/merge_requests/{number}/draft_notes"))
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

    fn glab_with_input(&self, args: &[String], input: &Value) -> Result<String> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli::run_with_input("glab", &args, &self.repo, Some(&input.to_string()))
    }

    fn diff_refs(&self, number: u64) -> Result<DiffRefs> {
        parse_diff_refs(&self.get(&format!("{PROJECT}/merge_requests/{number}"))?)
    }

    fn discussions(&self, number: u64) -> Result<String> {
        self.get(&format!(
            "{PROJECT}/merge_requests/{number}/discussions?per_page=100"
        ))
    }

    fn board_lists(&self) -> Result<BoardLists> {
        board_lists_or_default(self.get(&format!("{PROJECT}/boards")))
    }

    fn move_on_board(&self, id: u64, closed: bool, to: &str, lists: &BoardLists) -> Result<()> {
        let change = column_change(closed, to);
        self.glab(&move_to_column_args(id, &change, lists))
            .map(drop)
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

    fn create_draft(&self, number: u64, note: &Value) -> Result<u64> {
        parse_draft_id(&self.glab_with_input(&draft_note_args(number), note)?)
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

    fn board(&self) -> Result<Board> {
        let lists = self.board_lists()?;
        let since = days_ago(RECENT_DAYS);
        let open = self.get(&format!(
            "{PROJECT}/issues?state=opened&per_page=100&with_labels_details=true"
        ))?;
        let closed = self.get(&format!(
            "{PROJECT}/issues?state=closed&updated_after={since}T00:00:00Z&per_page=100&with_labels_details=true"
        ))?;
        Ok(Board {
            columns: lists.columns(),
            issues: parse_issues(&open, &closed, &since, &lists)?,
        })
    }

    fn issue(&self, id: u64) -> Result<IssueDetail> {
        let issue = self.get(&format!("{PROJECT}/issues/{id}?with_labels_details=true"))?;
        let notes = self.get(&format!(
            "{PROJECT}/issues/{id}/notes?sort=asc&per_page=100"
        ))?;
        let related = self.get(&format!("{PROJECT}/issues/{id}/related_merge_requests"))?;
        parse_issue_detail(&issue, &notes, &related, &self.board_lists()?)
    }

    fn create_issue(&self, title: &str, body: &str) -> Result<Issue> {
        let lists = self.board_lists()?;
        parse_issue(&self.glab(&create_issue_args(title, body))?, &lists)
    }

    fn move_issue(&self, id: u64, to: BoardMove) -> Result<()> {
        let lists = self.board_lists()?;
        let Some(column) = matching_column(&lists.labels, to) else {
            log::info!(
                "not moving issue #{id}: the board has no list for {}",
                to.title()
            );
            return Ok(());
        };
        self.move_on_board(id, false, column, &lists)
    }

    fn assign_to_me(&self, id: u64) -> Result<()> {
        self.glab(&assign_args(id, &self.username()?)).map(drop)
    }

    fn mark_ready(&self, number: u64) -> Result<()> {
        self.glab(&mark_ready_args(number)).map(drop)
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
        parse_threads(&self.discussions(number)?)
    }

    fn submit_review(
        &self,
        number: u64,
        verdict: ReviewVerdict,
        body: &str,
        comments: &[DraftComment],
    ) -> Result<ReviewOutcome> {
        let refs = self.diff_refs(number)?;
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

    fn conversation(&self, number: u64) -> Result<Vec<Comment>> {
        parse_conversation(&self.discussions(number)?)
    }

    fn comments_to_fix(&self, number: u64) -> Result<(Vec<ReviewThread>, Vec<Comment>)> {
        Ok((self.threads(number)?, self.conversation(number)?))
    }

    fn comment_on_merge_request(&self, number: u64, body: &str) -> Result<()> {
        self.glab_with_input(&merge_request_note_args(number), &note_input(body))
            .map(drop)
    }

    fn comment_on_line(&self, number: u64, comment: &DraftComment) -> Result<()> {
        let refs = self.diff_refs(number)?;
        self.glab_with_input(
            &line_discussion_args(number),
            &line_discussion_input(&refs, comment),
        )
        .map(drop)
    }

    fn reply_to_thread(&self, number: u64, thread_id: &str, body: &str) -> Result<()> {
        self.glab_with_input(&discussion_note_args(number, thread_id), &note_input(body))
            .map(drop)
    }

    fn comment_on_issue(&self, id: u64, body: &str) -> Result<()> {
        self.glab_with_input(&issue_note_args(id), &note_input(body))
            .map(drop)
    }

    fn create_merge_request(
        &self,
        source: &str,
        target: &str,
        title: &str,
        body: &str,
    ) -> Result<CreatedMergeRequest> {
        parse_created_merge_request(
            &self.glab(&create_merge_request_args(source, target, title, body))?,
        )
    }

    fn has_merge_request(&self, source: &str) -> Result<bool> {
        parse_any_listed(&self.glab(&merge_requests_for_branch_args(source))?)
    }

    fn move_to_column(&self, id: u64, from: &str, to: &str) -> Result<()> {
        self.move_on_board(id, from == CLOSED_COLUMN, to, &self.board_lists()?)
    }

    fn close_merge_request(&self, number: u64) -> Result<()> {
        self.glab(&close_merge_request_args(number)).map(drop)
    }

    fn open_merge_request_number(&self, source: &str) -> Result<Option<u64>> {
        parse_open_merge_request_number(&self.glab(&merge_requests_for_branch_args(source))?)
    }

    fn merge_when_ready(&self, number: u64) -> Result<()> {
        self.glab(&merge_when_ready_args(number)).map(drop)
    }

    fn merge(&self, number: u64) -> Result<()> {
        self.glab(&squash_merge_args(number)).map(drop)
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

    fn columns(json: &str) -> Vec<String> {
        parse_board_lists(json).unwrap().columns()
    }

    #[test]
    fn columns_are_open_then_the_first_boards_label_lists_by_position_then_closed() {
        assert_eq!(
            columns(&fixture("boards.json")),
            [OPEN_COLUMN, "in progress", "review", CLOSED_COLUMN]
        );
    }

    #[test]
    fn a_hidden_open_list_is_left_out_of_the_columns() {
        let board = r#"[{"hide_backlog_list": true, "hide_closed_list": false,
            "lists": [{"label": {"name": "doing"}, "position": 0, "list_type": "label"}]}]"#;

        assert_eq!(columns(board), ["doing", CLOSED_COLUMN]);
    }

    #[test]
    fn a_hidden_closed_list_is_left_out_of_the_columns() {
        let board = r#"[{"hide_backlog_list": false, "hide_closed_list": true,
            "lists": [{"label": {"name": "doing"}, "position": 0, "list_type": "label"}]}]"#;

        assert_eq!(columns(board), [OPEN_COLUMN, "doing"]);
    }

    #[test]
    fn a_board_without_hide_flags_or_positions_shows_every_list_in_given_order() {
        let board = r#"[{"lists": [{"label": {"name": "doing"}}, {"label": {"name": "review"}}]}]"#;

        assert_eq!(
            columns(board),
            [OPEN_COLUMN, "doing", "review", CLOSED_COLUMN]
        );
    }

    #[test]
    fn a_failed_boards_read_falls_back_to_open_and_closed_columns() {
        let lists = board_lists_or_default(Err(anyhow::anyhow!("403 Forbidden"))).unwrap();

        assert_eq!(lists.columns(), [OPEN_COLUMN, CLOSED_COLUMN]);
    }

    #[test]
    fn a_successful_boards_read_gives_the_board_lists() {
        let lists = board_lists_or_default(Ok(fixture("boards.json"))).unwrap();

        assert_eq!(
            lists.columns(),
            [OPEN_COLUMN, "in progress", "review", CLOSED_COLUMN]
        );
    }

    #[test]
    fn a_project_without_a_board_has_open_and_closed_columns() {
        assert_eq!(columns("[]"), [OPEN_COLUMN, CLOSED_COLUMN]);
    }

    fn board_lists() -> BoardLists {
        parse_board_lists(&fixture("boards.json")).unwrap()
    }

    fn issues(closed_since: &str) -> Vec<Issue> {
        parse_issues(
            &fixture("issues_open.json"),
            &fixture("issues_closed.json"),
            closed_since,
            &board_lists(),
        )
        .unwrap()
    }

    #[test]
    fn an_issue_lands_in_its_board_list_open_without_one_and_closed_when_closed() {
        let columns: Vec<_> = issues("2026-01-01")
            .into_iter()
            .map(|issue| (issue.id, issue.column))
            .collect();

        assert_eq!(
            columns,
            [
                (45, "review".to_string()),
                (43, OPEN_COLUMN.to_string()),
                (40, OPEN_COLUMN.to_string()),
                (46, CLOSED_COLUMN.to_string()),
                (44, CLOSED_COLUMN.to_string()),
                (42, CLOSED_COLUMN.to_string()),
            ]
        );
    }

    #[test]
    fn issues_carry_their_colored_labels_and_url() {
        let issues = issues("2026-01-01");

        assert_eq!(
            issues[0].labels,
            [
                label("review", Some("#428bca")),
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
        let closed: Vec<u64> = issues("2026-08-01")
            .iter()
            .filter(|issue| issue.column == CLOSED_COLUMN)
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

    const PLAIN_ISSUE: &str = r#"{"iid": 47, "title": "Add footer", "description": null,
        "state": "opened", "closed_at": null, "labels": ["web", "in progress"], "assignees": [],
        "web_url": "https://gitlab.example.com/acme/shop/-/issues/47"}"#;

    #[test]
    fn an_issue_with_plain_label_names_has_labels_without_color() {
        let issue = parse_issue(PLAIN_ISSUE, &board_lists()).unwrap();

        assert_eq!(
            issue.labels,
            [label("web", None), label("in progress", None)]
        );
    }

    #[test]
    fn a_single_issue_lands_in_the_board_list_of_its_label() {
        let issue = parse_issue(PLAIN_ISSUE, &board_lists()).unwrap();

        assert_eq!(issue.column, "in progress");
    }

    #[test]
    fn issue_detail_skips_system_notes_and_lists_related_mrs() {
        let detail = parse_issue_detail(
            &fixture("issue.json"),
            &fixture("issue_notes.json"),
            &fixture("issue_mrs.json"),
            &board_lists(),
        )
        .unwrap();

        assert_eq!(detail.issue.id, 41);
        assert_eq!(detail.issue.column, CLOSED_COLUMN);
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
    fn a_merge_request_with_conflicts_is_flagged() {
        let mrs = parse_merge_requests(&fixture("mrs.json")).unwrap();

        assert!(mrs[0].has_conflicts);
    }

    #[test]
    fn a_clean_merge_request_has_no_conflicts() {
        let mrs = parse_merge_requests(&fixture("mrs.json")).unwrap();

        assert!(!mrs[1].has_conflicts);
    }

    #[test]
    fn a_merge_request_without_a_conflicts_field_has_no_conflicts() {
        let mrs = parse_merge_requests(&fixture("mrs.json")).unwrap();

        assert!(!mrs[2].has_conflicts);
    }

    #[test]
    fn a_merge_request_from_another_project_is_flagged_as_from_a_fork() {
        let mrs = parse_merge_requests(&fixture("mrs.json")).unwrap();

        assert!(mrs[0].from_fork);
        assert!(!mrs[1].from_fork);
    }

    #[test]
    fn a_merge_request_without_project_ids_is_not_from_a_fork() {
        let mrs = parse_merge_requests(&fixture("mrs.json")).unwrap();

        assert!(!mrs[2].from_fork);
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

    fn board_move_args(to: BoardMove, lists: &BoardLists) -> Option<Vec<String>> {
        let column = matching_column(&lists.labels, to)?;
        Some(move_to_column_args(7, &column_change(false, column), lists))
    }

    #[test]
    fn moving_adds_the_target_list_label_and_removes_only_the_other_list_labels() {
        assert_eq!(
            board_move_args(BoardMove::ReadyToReview, &board_lists()).unwrap(),
            [
                "api",
                "--method",
                "PUT",
                "projects/:id/issues/7",
                "-f",
                "add_labels=review",
                "-f",
                "remove_labels=in progress",
            ]
        );
    }

    #[test]
    fn moving_on_a_board_with_three_lists_removes_the_other_two_labels() {
        let board = r#"[{"hide_backlog_list": false, "hide_closed_list": false,
            "lists": [{"label": {"name": "todo"}, "position": 0, "list_type": "label"},
                {"label": {"name": "in progress"}, "position": 1, "list_type": "label"},
                {"label": {"name": "review"}, "position": 2, "list_type": "label"}]}]"#;
        let lists = parse_board_lists(board).unwrap();

        assert_eq!(
            board_move_args(BoardMove::ReadyToReview, &lists).unwrap(),
            [
                "api",
                "--method",
                "PUT",
                "projects/:id/issues/7",
                "-f",
                "add_labels=review",
                "-f",
                "remove_labels=todo,in progress",
            ]
        );
    }

    #[test]
    fn moving_on_a_board_with_a_single_list_removes_no_labels() {
        let board = r#"[{"hide_backlog_list": false, "hide_closed_list": false,
            "lists": [{"label": {"name": "Doing"}, "position": 0, "list_type": "label"}]}]"#;
        let lists = parse_board_lists(board).unwrap();

        assert_eq!(
            board_move_args(BoardMove::InProgress, &lists).unwrap(),
            [
                "api",
                "--method",
                "PUT",
                "projects/:id/issues/7",
                "-f",
                "add_labels=Doing"
            ]
        );
    }

    #[test]
    fn a_board_without_a_fitting_list_builds_no_move() {
        assert_eq!(
            board_move_args(BoardMove::InProgress, &parse_board_lists("[]").unwrap()),
            None
        );
        let review_only = r#"[{"hide_backlog_list": false, "hide_closed_list": false,
            "lists": [{"label": {"name": "review"}, "position": 0, "list_type": "label"}]}]"#;
        let lists = parse_board_lists(review_only).unwrap();

        assert_eq!(board_move_args(BoardMove::InProgress, &lists), None);
    }

    fn three_lists() -> BoardLists {
        parse_board_lists(
            r#"[{"hide_backlog_list": false, "hide_closed_list": false,
            "lists": [{"label": {"name": "todo"}, "position": 0, "list_type": "label"},
                {"label": {"name": "in progress"}, "position": 1, "list_type": "label"},
                {"label": {"name": "review"}, "position": 2, "list_type": "label"}]}]"#,
        )
        .unwrap()
    }

    fn put_fields(args: &[String]) -> Vec<String> {
        assert_eq!(
            args[..4],
            ["api", "--method", "PUT", "projects/:id/issues/7"],
            "one PUT on the issue: {args:?}"
        );
        let mut fields: Vec<String> = args[4..]
            .chunks(2)
            .map(|pair| {
                assert_eq!(pair[0], "-f", "every field is passed with -f: {args:?}");
                pair[1].clone()
            })
            .collect();
        fields.sort();
        fields
    }

    #[test]
    fn gitlab_moving_to_a_list_adds_its_label_and_removes_the_other_lists() {
        let change = ColumnChange {
            reopen: false,
            close: false,
            set: Some("in progress".to_string()),
        };

        assert_eq!(
            put_fields(&move_to_column_args(7, &change, &three_lists())),
            ["add_labels=in progress", "remove_labels=todo,review"],
            "add the target list, remove the others"
        );
    }

    #[test]
    fn gitlab_never_sends_an_empty_remove_labels() {
        let single = parse_board_lists(
            r#"[{"hide_backlog_list": false, "hide_closed_list": false,
            "lists": [{"label": {"name": "Doing"}, "position": 0, "list_type": "label"}]}]"#,
        )
        .unwrap();
        let set_doing = ColumnChange {
            reopen: false,
            close: false,
            set: Some("Doing".to_string()),
        };
        let close = ColumnChange {
            reopen: false,
            close: true,
            set: None,
        };

        assert_eq!(
            put_fields(&move_to_column_args(7, &set_doing, &single)),
            ["add_labels=Doing"],
            "the only list is the target"
        );
        assert_eq!(
            put_fields(&move_to_column_args(
                7,
                &close,
                &parse_board_lists("[]").unwrap()
            )),
            ["state_event=close"],
            "no board lists at all"
        );
    }

    #[test]
    fn gitlab_moving_to_closed_closes_and_removes_list_labels() {
        let change = ColumnChange {
            reopen: false,
            close: true,
            set: None,
        };

        assert_eq!(
            put_fields(&move_to_column_args(7, &change, &three_lists())),
            ["remove_labels=todo,in progress,review", "state_event=close"],
            "close and drop every list label"
        );
    }

    #[test]
    fn gitlab_moving_out_of_closed_reopens_and_sets_the_list() {
        let change = ColumnChange {
            reopen: true,
            close: false,
            set: Some("review".to_string()),
        };

        assert_eq!(
            put_fields(&move_to_column_args(7, &change, &three_lists())),
            [
                "add_labels=review",
                "remove_labels=todo,in progress",
                "state_event=reopen"
            ],
            "reopen and set the target list"
        );
    }

    #[test]
    fn close_merge_request_args_close_the_mr() {
        assert_eq!(close_merge_request_args(7), ["mr", "close", "7"]);
    }

    #[test]
    fn mark_ready_takes_the_merge_request_out_of_draft() {
        assert_eq!(mark_ready_args(7), ["mr", "update", "7", "--ready"]);
    }

    #[test]
    fn assigning_adds_me_to_the_assignees() {
        assert_eq!(
            assign_args(7, "alice"),
            ["issue", "update", "7", "--assignee", "+alice"]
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

    const BODY: &str = "Looks good --body \"$(id)\"";

    fn without_body(args: &[String]) -> bool {
        !args.iter().any(|arg| arg.contains(BODY))
    }

    fn json_post(endpoint: &str) -> Vec<String> {
        owned(&[
            "api",
            "--method",
            "POST",
            endpoint,
            "-H",
            "Content-Type: application/json",
            "--input",
            "-",
        ])
    }

    #[test]
    fn issue_comment_posts_a_note_with_the_body() {
        let args = issue_note_args(7);
        let input = note_input(BODY);

        assert_eq!(args, json_post("projects/:id/issues/7/notes"));
        assert_eq!(input, json!({ "body": BODY }));
        assert!(without_body(&args));
    }

    #[test]
    fn conversation_lists_notes_of_discussions_without_a_position() {
        let comments = parse_conversation(&fixture("mr_conversation.json")).unwrap();

        let summary: Vec<_> = comments
            .iter()
            .map(|comment| (comment.author.as_str(), comment.body.as_str()))
            .collect();
        assert_eq!(
            summary,
            [
                ("user10", "Can you add a screenshot?"),
                ("user9", "Should this wait for the release?"),
                ("user10", "No, it can go in now."),
            ]
        );
        assert_eq!(comments[0].created_at, "2026-08-10T15:17:37.655+02:00");
    }

    #[test]
    fn merge_request_comment_posts_the_body_as_input() {
        let args = merge_request_note_args(5);
        let input = note_input(BODY);

        assert_eq!(args, json_post("projects/:id/merge_requests/5/notes"));
        assert_eq!(input, json!({ "body": BODY }));
        assert!(without_body(&args));
    }

    #[test]
    fn line_comment_posts_one_positioned_discussion() {
        let comment = DraftComment {
            path: "src/a.rs".to_string(),
            line: 6,
            old_line: Some(5),
            side: DiffSide::New,
            body: BODY.to_string(),
        };

        let args = line_discussion_args(5);
        let input = line_discussion_input(&refs(), &comment);

        assert_eq!(args, json_post("projects/:id/merge_requests/5/discussions"));
        assert!(
            !args
                .iter()
                .any(|arg| arg.contains("draft_notes") || arg.contains("bulk_publish"))
        );
        assert_eq!(
            input,
            json!({"body": BODY, "position": {
                "position_type": "text", "base_sha": "b", "start_sha": "s", "head_sha": "h",
                "old_path": "src/a.rs", "new_path": "src/a.rs", "new_line": 6, "old_line": 5}})
        );
        assert!(without_body(&args));
    }

    #[test]
    fn thread_reply_posts_to_the_thread() {
        let discussion = "2222222222222222222222222222222222222222";

        let args = discussion_note_args(5, discussion);
        let input = note_input(BODY);

        assert_eq!(
            args,
            json_post(&format!(
                "projects/:id/merge_requests/5/discussions/{discussion}/notes"
            ))
        );
        assert_eq!(input, json!({ "body": BODY }));
        assert!(without_body(&args));
    }

    #[test]
    fn line_comment_on_the_old_side_sets_only_old_line() {
        let comment = DraftComment {
            path: "src/a.rs".to_string(),
            line: 5,
            old_line: None,
            side: DiffSide::Old,
            body: BODY.to_string(),
        };

        let input = line_discussion_input(&refs(), &comment);

        assert_eq!(input["position"]["old_line"], json!(5));
        assert!(input["position"].get("new_line").is_none());
    }

    #[test]
    fn line_comment_on_an_added_line_sets_only_new_line() {
        let comment = DraftComment {
            path: "src/a.rs".to_string(),
            line: 6,
            old_line: None,
            side: DiffSide::New,
            body: BODY.to_string(),
        };

        let input = line_discussion_input(&refs(), &comment);

        assert_eq!(input["position"]["new_line"], json!(6));
        assert!(input["position"].get("old_line").is_none());
    }

    #[test]
    fn create_merge_request_args_name_source_target_title_and_description() {
        assert_eq!(
            create_merge_request_args("rcs/x", "main", "Update plan", "Body"),
            [
                "mr",
                "create",
                "--source-branch",
                "rcs/x",
                "--target-branch",
                "main",
                "--title",
                "Update plan",
                "--description",
                "Body",
                "--remove-source-branch",
                "--yes",
            ]
        );
    }

    #[test]
    fn merge_requests_for_branch_args_list_the_source_branch_as_json() {
        assert_eq!(
            merge_requests_for_branch_args("rcs/x"),
            ["mr", "list", "--source-branch", "rcs/x", "--output", "json"]
        );
    }

    #[test]
    fn merge_when_ready_args_use_auto_merge() {
        assert_eq!(
            merge_when_ready_args(7),
            [
                "mr",
                "merge",
                "7",
                "--auto-merge",
                "--remove-source-branch",
                "--yes"
            ]
        );
    }

    #[test]
    fn squash_merge_args_squash_and_delete_the_branch() {
        assert_eq!(
            squash_merge_args(7),
            [
                "mr",
                "merge",
                "7",
                "--squash",
                "--remove-source-branch",
                "--yes"
            ]
        );
    }

    #[test]
    fn open_merge_request_number_reads_the_listed_mr() {
        assert_eq!(parse_open_merge_request_number("[]").unwrap(), None);
        assert_eq!(
            parse_open_merge_request_number(r#"[{"iid":12}]"#).unwrap(),
            Some(12)
        );
    }

    #[test]
    fn open_merge_request_number_takes_the_first_listed_mr() {
        assert_eq!(
            parse_open_merge_request_number(r#"[{"iid":12},{"iid":34}]"#).unwrap(),
            Some(12)
        );
    }
}
