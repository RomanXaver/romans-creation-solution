use std::path::PathBuf;
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context as _, Result, anyhow, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::provider::{
    Board, BoardMove, CLOSED_COLUMN, Comment, CreatedMergeRequest, DiffSide, DraftComment, Issue,
    IssueDetail, Label, MergeRequest, MrState, NO_STATUS_COLUMN, OPEN_COLUMN, Pipeline, Provider,
    ProviderKind, RECENT_DAYS, ReviewOutcome, ReviewThread, ReviewVerdict, cli, column_change,
    days_ago, matching_column, normalize_color, origin, owned, parse_any_listed,
    parse_created_merge_request, parse_created_number, parse_remote,
};

const ISSUE_FRAGMENT: &str = r#"fragment issue on Issue { number title body url state closedAt
  assignees(first: 10) { nodes { login } }
  labels(first: 20) { nodes { name color } }
  projectItems(first: 10) { nodes { project { id }
    fieldValueByName(name: "Status") { ... on ProjectV2ItemFieldSingleSelectValue { name } } } } }"#;

const PROJECT_FRAGMENT: &str = r#"fragment project on ProjectV2 { id
  field(name: "Status") { ... on ProjectV2SingleSelectField { id options { id name } } } }"#;

const ISSUES_QUERY: &str = r#"query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    projectsV2(first: 1) { nodes { ...project } }
    open: issues(first: 100, states: OPEN, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { ...issue } }
    closed: issues(first: 50, states: CLOSED, orderBy: {field: UPDATED_AT, direction: DESC}) { nodes { ...issue } } } }"#;

const ISSUE_QUERY: &str = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    projectsV2(first: 1) { nodes { ...project } }
    issue(number: $number) { ...issue
      comments(first: 100) { nodes { author { login } body createdAt } }
      closedByPullRequestsReferences(first: 10) { nodes { number } } } } }"#;

const MOVE_TARGET_QUERY: &str = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    projectsV2(first: 1) { nodes { ...project } }
    issue(number: $number) { id state projectItems(first: 20) { nodes { id project { id } } } } } }"#;

const ADD_ITEM_MUTATION: &str = r#"mutation($project: ID!, $content: ID!) {
  addProjectV2ItemById(input: {projectId: $project, contentId: $content}) { item { id } } }"#;

const SET_STATUS_MUTATION: &str = r#"mutation($project: ID!, $item: ID!, $field: ID!, $option: String!) {
  updateProjectV2ItemFieldValue(input: {projectId: $project, itemId: $item, fieldId: $field,
    value: {singleSelectOptionId: $option}}) { projectV2Item { id } } }"#;

const CLEAR_STATUS_MUTATION: &str = r#"mutation($project: ID!, $item: ID!, $field: ID!) {
  clearProjectV2ItemFieldValue(input: {projectId: $project, itemId: $item, fieldId: $field}) {
    projectV2Item { id } } }"#;

const PULL_REQUESTS_QUERY: &str = r#"query($q: String!, $first: Int!) {
  search(query: $q, type: ISSUE, first: $first) { nodes { ... on PullRequest {
    number title body url state isDraft headRefName baseRefName author { login } mergeable isCrossRepository
    commits(last: 1) { nodes { commit { statusCheckRollup { state } } } }
    latestReviews(first: 20) { nodes { state author { login } } }
    reviewThreads(first: 100) { nodes { isResolved } } } } } }"#;

const THREADS_QUERY: &str = r#"query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) { pullRequest(number: $number) {
    reviewThreads(first: 100) { nodes { id isResolved path line originalLine diffSide
      comments(first: 100) { nodes { author { login } body createdAt } } } } } } }"#;

const THREAD_REPLY_MUTATION: &str = r#"mutation($threadId: ID!, $body: String!) {
  addPullRequestReviewThreadReply(input: {pullRequestReviewThreadId: $threadId, body: $body}) { comment { id } } }"#;

const SCOPE_HINT: &str = "Run `gh auth refresh -s project` once so gh can read GitHub Projects.";
const GHOST: &str = "ghost";
const MERGED_LIMIT: u64 = 50;
const BRANCH_SEARCH_LIMIT: u64 = 20;
const OPEN_LIMIT: u64 = 100;
const OPEN_FILTER: &str = "is:open";
const CONVERSATION_PAGE_SIZE: u64 = 100;
const CHECKS_GRACE: Duration = Duration::from_secs(15);
const CHECKS_INTERVAL: Duration = Duration::from_secs(10);
const CHECKS_CAP: Duration = Duration::from_secs(30 * 60);
const NO_CHECKS: &str = "no checks reported";

pub struct GitHub {
    pub repo: PathBuf,
}

#[derive(Deserialize)]
struct Data<T> {
    data: T,
}

#[derive(Deserialize)]
struct RepositoryData<T> {
    repository: T,
}

#[derive(Deserialize)]
struct Nodes<T> {
    nodes: Vec<T>,
}

#[derive(Deserialize)]
struct Login {
    login: String,
}

#[derive(Deserialize)]
struct Id {
    id: String,
}

#[derive(Deserialize)]
struct Number {
    number: u64,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum IssueState {
    Open,
    Closed,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct HeadBranch {
    head_ref_name: String,
    is_cross_repository: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusValue {
    name: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ProjectItem {
    project: Id,
    field_value_by_name: Option<StatusValue>,
}

#[derive(Deserialize)]
struct LabelNode {
    name: String,
    color: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueNode {
    number: u64,
    title: String,
    body: String,
    url: String,
    state: IssueState,
    closed_at: Option<String>,
    assignees: Nodes<Login>,
    labels: Nodes<LabelNode>,
    project_items: Nodes<ProjectItem>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssuesRepository {
    projects_v2: Nodes<ProjectWithField>,
    open: Nodes<IssueNode>,
    closed: Nodes<IssueNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommentNode {
    author: Option<Login>,
    body: String,
    created_at: String,
}

#[derive(Deserialize)]
struct ReviewJson {
    user: Option<Login>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    submitted_at: Option<String>,
}

#[derive(Deserialize)]
struct IssueCommentJson {
    user: Option<Login>,
    body: String,
    created_at: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueDetailNode {
    #[serde(flatten)]
    issue: IssueNode,
    comments: Nodes<CommentNode>,
    closed_by_pull_requests_references: Nodes<Number>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueRepository {
    projects_v2: Nodes<ProjectWithField>,
    issue: IssueDetailNode,
}

#[derive(Deserialize)]
struct StatusField {
    id: String,
    options: Vec<StatusOption>,
}

#[derive(Deserialize)]
struct StatusOption {
    id: String,
    name: String,
}

#[derive(Deserialize)]
struct ProjectWithField {
    id: String,
    field: Option<StatusField>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct IssueItems {
    id: String,
    state: Option<IssueState>,
    project_items: Nodes<ItemNode>,
}

#[derive(Deserialize)]
struct ItemNode {
    id: String,
    project: Id,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MoveTargetRepository {
    projects_v2: Nodes<ProjectWithField>,
    issue: IssueItems,
}

#[derive(Debug, PartialEq, Eq)]
pub struct MoveTarget {
    pub project_id: String,
    pub field_id: String,
    pub option_id: Option<String>,
    pub issue_id: String,
    pub item_id: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum PrState {
    Open,
    Closed,
    Merged,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum RollupState {
    Expected,
    Error,
    Failure,
    Pending,
    Success,
}

#[derive(Deserialize)]
struct Rollup {
    state: RollupState,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitStatus {
    status_check_rollup: Option<Rollup>,
}

#[derive(Deserialize)]
struct CommitNode {
    commit: CommitStatus,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum ReviewState {
    Pending,
    Commented,
    Approved,
    ChangesRequested,
    Dismissed,
}

#[derive(Deserialize)]
struct ReviewNode {
    state: ReviewState,
    author: Option<Login>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Resolved {
    is_resolved: bool,
}

#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum MergeState {
    Mergeable,
    Conflicting,
    #[default]
    #[serde(other)]
    Unknown,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestNode {
    number: u64,
    title: String,
    body: String,
    url: String,
    state: PrState,
    is_draft: bool,
    head_ref_name: String,
    base_ref_name: String,
    author: Option<Login>,
    #[serde(default)]
    mergeable: MergeState,
    #[serde(default)]
    is_cross_repository: bool,
    commits: Nodes<CommitNode>,
    latest_reviews: Nodes<ReviewNode>,
    review_threads: Nodes<Resolved>,
}

#[derive(Deserialize)]
struct Search {
    search: Nodes<PullRequestNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
enum Side {
    Left,
    Right,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadNode {
    id: String,
    is_resolved: bool,
    path: String,
    line: Option<u32>,
    original_line: Option<u32>,
    diff_side: Side,
    comments: Nodes<CommentNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadsPullRequest {
    review_threads: Nodes<ThreadNode>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadsRepository {
    pull_request: ThreadsPullRequest,
}

fn parse<T: DeserializeOwned>(json: &str) -> Result<T> {
    let response: Data<T> = serde_json::from_str(json).context("read gh output")?;
    Ok(response.data)
}

fn parse_repository<T: DeserializeOwned>(json: &str) -> Result<T> {
    Ok(parse::<RepositoryData<T>>(json)?.repository)
}

fn login(author: Option<Login>) -> String {
    author.map_or_else(|| GHOST.to_string(), |author| author.login)
}

fn status_names(project: &ProjectWithField) -> impl Iterator<Item = &str> {
    project
        .field
        .iter()
        .flat_map(|field| &field.options)
        .map(|option| option.name.as_str())
}

fn issue_column<'a>(issue: &'a IssueNode, project: Option<&ProjectWithField>) -> &'a str {
    let Some(project) = project else {
        return match issue.state {
            IssueState::Open => OPEN_COLUMN,
            IssueState::Closed => CLOSED_COLUMN,
        };
    };
    let status = issue
        .project_items
        .nodes
        .iter()
        .find(|item| item.project.id == project.id)
        .and_then(|item| item.field_value_by_name.as_ref()?.name.as_deref())
        .filter(|status| status_names(project).any(|name| name == *status));
    if let Some(status) = status {
        return status;
    }
    match issue.state {
        IssueState::Open => NO_STATUS_COLUMN,
        IssueState::Closed => CLOSED_COLUMN,
    }
}

fn to_issue(node: IssueNode, project: Option<&ProjectWithField>) -> Issue {
    let column = issue_column(&node, project).to_string();
    Issue {
        id: node.number,
        title: node.title,
        body: node.body,
        column,
        assignees: node.assignees.nodes.into_iter().map(|a| a.login).collect(),
        labels: node
            .labels
            .nodes
            .into_iter()
            .map(|label| Label {
                color: normalize_color(&label.color),
                name: label.name,
            })
            .collect(),
        url: node.url,
    }
}

fn to_comment(node: CommentNode) -> Comment {
    Comment {
        author: login(node.author),
        body: node.body,
        created_at: node.created_at,
    }
}

fn board_columns(project: Option<&ProjectWithField>, issues: &[Issue]) -> Vec<String> {
    let Some(project) = project else {
        return vec![OPEN_COLUMN.to_string(), CLOSED_COLUMN.to_string()];
    };
    let closed = issues
        .iter()
        .any(|issue| issue.column == CLOSED_COLUMN)
        .then_some(CLOSED_COLUMN);
    std::iter::once(NO_STATUS_COLUMN)
        .chain(status_names(project))
        .chain(closed)
        .map(str::to_string)
        .collect()
}

pub fn parse_board(json: &str, closed_since: &str) -> Result<Board> {
    let repository: IssuesRepository = parse_repository(json)?;
    let project = repository.projects_v2.nodes.first();
    let recently_closed = repository.closed.nodes.into_iter().filter(|issue| {
        issue
            .closed_at
            .as_deref()
            .is_some_and(|closed| closed >= closed_since)
    });
    let issues: Vec<Issue> = repository
        .open
        .nodes
        .into_iter()
        .chain(recently_closed)
        .map(|node| to_issue(node, project))
        .collect();
    Ok(Board {
        columns: board_columns(project, &issues),
        issues,
    })
}

pub fn parse_issue_detail(json: &str) -> Result<IssueDetail> {
    let repository: IssueRepository = parse_repository(json)?;
    let project = repository.projects_v2.nodes.first();
    let node = repository.issue;
    Ok(IssueDetail {
        issue: to_issue(node.issue, project),
        comments: node.comments.nodes.into_iter().map(to_comment).collect(),
        linked_mrs: node
            .closed_by_pull_requests_references
            .nodes
            .into_iter()
            .map(|pr| pr.number)
            .collect(),
    })
}

pub fn parse_issue_closed(json: &str) -> Result<bool> {
    let repository: MoveTargetRepository = parse_repository(json)?;
    Ok(repository.issue.state == Some(IssueState::Closed))
}

fn column_target(repository: MoveTargetRepository, column: Option<&str>) -> Option<MoveTarget> {
    let project = repository.projects_v2.nodes.into_iter().next()?;
    let field = project.field?;
    let option_id = match column {
        Some(name) => Some(
            field
                .options
                .into_iter()
                .find(|option| option.name == name)?
                .id,
        ),
        None => None,
    };
    let item_id = repository
        .issue
        .project_items
        .nodes
        .into_iter()
        .find(|item| item.project.id == project.id)
        .map(|item| item.id);
    Some(MoveTarget {
        project_id: project.id,
        field_id: field.id,
        option_id,
        issue_id: repository.issue.id,
        item_id,
    })
}

pub fn parse_column_target(json: &str, column: Option<&str>) -> Result<Option<MoveTarget>> {
    Ok(column_target(parse_repository(json)?, column))
}

pub fn parse_target_for(json: &str, closed: bool, to: &str) -> Result<Option<MoveTarget>> {
    if to != CLOSED_COLUMN
        && let Some(target) = parse_column_target(json, Some(to))?
    {
        return Ok(Some(target));
    }
    parse_column_target(json, column_change(closed, to).set.as_deref())
}

#[derive(Debug, PartialEq, Eq)]
pub struct GitHubMove {
    pub target: Option<MoveTarget>,
    pub steps: Vec<GitHubStep>,
}

pub fn column_move(json: &str, closed: bool, to: &str) -> Result<GitHubMove> {
    let target = parse_target_for(json, closed, to)?;
    let steps = github_move_steps(closed, to, target.as_ref());
    Ok(GitHubMove { target, steps })
}

pub fn board_move_steps(json: &str, to: BoardMove) -> Result<Option<GitHubMove>> {
    let Some(column) = parse_status_column(json, to)? else {
        return Ok(None);
    };
    column_move(json, false, &column).map(Some)
}

pub fn parse_status_column(json: &str, to: BoardMove) -> Result<Option<String>> {
    let repository: MoveTargetRepository = parse_repository(json)?;
    let names: Vec<String> = repository
        .projects_v2
        .nodes
        .first()
        .map(|project| status_names(project).map(str::to_string).collect())
        .unwrap_or_default();
    Ok(matching_column(&names, to).map(str::to_string))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GitHubStep {
    Close,
    Reopen,
    AddItem,
    SetStatus,
    ClearStatus,
}

pub fn github_move_steps(closed: bool, to: &str, target: Option<&MoveTarget>) -> Vec<GitHubStep> {
    let change = column_change(closed, to);
    let mut steps = Vec::new();
    if change.close {
        steps.push(GitHubStep::Close);
    }
    if change.reopen {
        steps.push(GitHubStep::Reopen);
    }
    let Some(target) = target else {
        return steps;
    };
    if target.option_id.is_some() {
        if target.item_id.is_none() {
            steps.push(GitHubStep::AddItem);
        }
        steps.push(GitHubStep::SetStatus);
    } else if target.item_id.is_some() {
        steps.push(GitHubStep::ClearStatus);
    }
    steps
}

fn pipeline(commits: &Nodes<CommitNode>) -> Pipeline {
    let Some(rollup) = commits
        .nodes
        .last()
        .and_then(|node| node.commit.status_check_rollup.as_ref())
    else {
        return Pipeline::None;
    };
    match rollup.state {
        RollupState::Expected => Pipeline::Pending,
        RollupState::Pending => Pipeline::Running,
        RollupState::Success => Pipeline::Passed,
        RollupState::Failure | RollupState::Error => Pipeline::Failed,
    }
}

fn to_merge_request(node: PullRequestNode) -> MergeRequest {
    MergeRequest {
        number: node.number,
        title: node.title,
        body: node.body,
        author: login(node.author),
        source_branch: node.head_ref_name,
        target_branch: node.base_ref_name,
        state: match node.state {
            PrState::Open => MrState::Open,
            PrState::Closed => MrState::Closed,
            PrState::Merged => MrState::Merged,
        },
        draft: node.is_draft,
        pipeline: pipeline(&node.commits),
        approved_by: node
            .latest_reviews
            .nodes
            .into_iter()
            .filter(|review| review.state == ReviewState::Approved)
            .map(|review| login(review.author))
            .collect(),
        unresolved_threads: node
            .review_threads
            .nodes
            .iter()
            .filter(|thread| !thread.is_resolved)
            .count(),
        url: node.url,
        has_conflicts: node.mergeable == MergeState::Conflicting,
        from_fork: node.is_cross_repository,
    }
}

pub fn parse_pull_requests(json: &str) -> Result<Vec<MergeRequest>> {
    let search: Search = parse(json)?;
    Ok(search
        .search
        .nodes
        .into_iter()
        .map(to_merge_request)
        .collect())
}

pub fn parse_threads(json: &str) -> Result<Vec<ReviewThread>> {
    let repository: ThreadsRepository = parse_repository(json)?;
    Ok(repository
        .pull_request
        .review_threads
        .nodes
        .into_iter()
        .map(|node| ReviewThread {
            id: node.id,
            path: Some(node.path),
            line: node.line.or(node.original_line),
            side: match node.diff_side {
                Side::Left => DiffSide::Old,
                Side::Right => DiffSide::New,
            },
            resolved: node.is_resolved,
            comments: node.comments.nodes.into_iter().map(to_comment).collect(),
        })
        .collect())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Checks {
    None,
    Pending,
    Passed,
    Failed,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Bucket {
    Pass,
    Fail,
    Pending,
    Skipping,
    Cancel,
}

#[derive(Deserialize)]
struct Check {
    bucket: Bucket,
}

pub fn parse_checks(stdout: &str) -> Result<Checks> {
    let checks: Vec<Check> = serde_json::from_str(stdout).context("read gh pr checks output")?;
    let has = |bucket: Bucket| checks.iter().any(|check| check.bucket == bucket);
    if checks.is_empty() {
        return Ok(Checks::None);
    }
    if has(Bucket::Fail) || has(Bucket::Cancel) {
        return Ok(Checks::Failed);
    }
    if has(Bucket::Pending) {
        return Ok(Checks::Pending);
    }
    Ok(Checks::Passed)
}

fn checks_from(result: Result<String>) -> Result<Checks> {
    match result {
        Ok(stdout) => parse_checks(&stdout),
        Err(error) if error.to_string().contains(NO_CHECKS) => Ok(Checks::None),
        Err(error) => Err(error),
    }
}

pub fn with_scope_hint(error: anyhow::Error) -> anyhow::Error {
    if !error.to_string().contains("scope") {
        return error;
    }
    anyhow!("{error}\n{SCOPE_HINT}")
}

fn graphql_args(query: &str, vars: &[(&str, Value)]) -> Vec<String> {
    let mut args = owned(&["api", "graphql", "-f", &format!("query={query}")]);
    for (name, value) in vars {
        match value {
            Value::String(text) => args.extend(owned(&["-f", &format!("{name}={text}")])),
            other => args.extend(owned(&["-F", &format!("{name}={other}")])),
        }
    }
    args
}

pub fn create_issue_args(title: &str, body: &str) -> Vec<String> {
    owned(&["issue", "create", "--title", title, "--body", body])
}

pub fn assign_to_me_args(id: u64) -> Vec<String> {
    owned(&["issue", "edit", &id.to_string(), "--add-assignee", "@me"])
}

pub fn mark_ready_args(number: u64) -> Vec<String> {
    owned(&["pr", "ready", &number.to_string()])
}

pub fn create_pull_request_args(
    source: &str,
    target: &str,
    title: &str,
    body: &str,
) -> Vec<String> {
    owned(&[
        "pr", "create", "--head", source, "--base", target, "--title", title, "--body", body,
    ])
}

pub fn pull_requests_for_branch_args(source: &str) -> Vec<String> {
    owned(&[
        "pr", "list", "--head", source, "--state", "open", "--json", "number",
    ])
}

pub fn merge_pull_request_args(number: u64) -> Vec<String> {
    owned(&[
        "pr",
        "merge",
        &number.to_string(),
        "--merge",
        "--delete-branch",
    ])
}

pub fn squash_merge_args(number: u64) -> Vec<String> {
    owned(&["pr", "merge", &number.to_string(), "--squash"])
}

pub fn head_branch_args(number: u64) -> Vec<String> {
    owned(&[
        "pr",
        "view",
        &number.to_string(),
        "--json",
        "headRefName,isCrossRepository",
    ])
}

fn branch_to_delete(head_branch_json: &str) -> Result<Option<String>> {
    let head: HeadBranch =
        serde_json::from_str(head_branch_json).context("read the head branch of the PR")?;
    if head.is_cross_repository {
        return Ok(None);
    }
    Ok(Some(head.head_ref_name))
}

pub fn delete_remote_branch_args(branch: &str) -> Vec<String> {
    owned(&[
        "api",
        "-X",
        "DELETE",
        &format!("repos/{{owner}}/{{repo}}/git/refs/heads/{branch}"),
    ])
}

pub fn pr_checks_args(number: u64) -> Vec<String> {
    owned(&["pr", "checks", &number.to_string(), "--json", "bucket"])
}

pub fn add_item_args(target: &MoveTarget) -> Vec<String> {
    graphql_args(
        ADD_ITEM_MUTATION,
        &[
            ("project", json!(target.project_id)),
            ("content", json!(target.issue_id)),
        ],
    )
}

pub fn set_status_args(target: &MoveTarget, item_id: &str) -> Vec<String> {
    graphql_args(
        SET_STATUS_MUTATION,
        &[
            ("project", json!(target.project_id)),
            ("item", json!(item_id)),
            ("field", json!(target.field_id)),
            ("option", json!(target.option_id)),
        ],
    )
}

pub fn clear_status_args(target: &MoveTarget, item_id: &str) -> Vec<String> {
    graphql_args(
        CLEAR_STATUS_MUTATION,
        &[
            ("project", json!(target.project_id)),
            ("item", json!(item_id)),
            ("field", json!(target.field_id)),
        ],
    )
}

pub fn close_issue_args(id: u64) -> Vec<String> {
    owned(&["issue", "close", &id.to_string()])
}

pub fn reopen_issue_args(id: u64) -> Vec<String> {
    owned(&["issue", "reopen", &id.to_string()])
}

pub fn close_merge_request_args(number: u64) -> Vec<String> {
    owned(&["pr", "close", &number.to_string()])
}

pub fn parse_open_merge_request_number(stdout: &str) -> Result<Option<u64>> {
    let listed: Vec<Value> = serde_json::from_str(stdout).context("read the merge request list")?;
    Ok(listed.first().and_then(|entry| entry["number"].as_u64()))
}

pub fn review_args(owner_repo: &str, number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("repos/{owner_repo}/pulls/{number}/reviews"),
        "--input",
        "-",
    ])
}

pub fn review_body(verdict: ReviewVerdict, body: &str, comments: &[DraftComment]) -> Value {
    let event = match verdict {
        ReviewVerdict::Approve => "APPROVE",
        ReviewVerdict::RequestChanges => "REQUEST_CHANGES",
        ReviewVerdict::Comment => "COMMENT",
    };
    let comments: Vec<Value> = comments
        .iter()
        .map(|comment| {
            json!({
                "path": comment.path,
                "line": comment.line,
                "side": review_side(comment.side),
                "body": comment.body,
            })
        })
        .collect();
    json!({ "event": event, "body": body, "comments": comments })
}

pub fn issue_comment_args(owner_repo: &str, number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("repos/{owner_repo}/issues/{number}/comments"),
        "--input",
        "-",
    ])
}

pub fn comment_input(body: &str) -> Value {
    json!({ "body": body })
}

pub fn conversation_args(owner_repo: &str, number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--paginate",
        &format!("repos/{owner_repo}/issues/{number}/comments?per_page={CONVERSATION_PAGE_SIZE}"),
    ])
}

pub fn parse_conversation(json: &str) -> Result<Vec<Comment>> {
    let mut comments = Vec::new();
    for page in serde_json::Deserializer::from_str(json).into_iter::<Vec<IssueCommentJson>>() {
        comments.extend(page.context("read gh output")?);
    }
    Ok(comments
        .into_iter()
        .map(|comment| Comment {
            author: login(comment.user),
            body: comment.body,
            created_at: comment.created_at,
        })
        .collect())
}

pub fn reviews_args(owner_repo: &str, number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--paginate",
        &format!("repos/{owner_repo}/pulls/{number}/reviews?per_page={CONVERSATION_PAGE_SIZE}"),
    ])
}

pub fn parse_reviews(json: &str) -> Result<Vec<Comment>> {
    let mut reviews = Vec::new();
    for page in serde_json::Deserializer::from_str(json).into_iter::<Vec<ReviewJson>>() {
        reviews.extend(page.context("read gh output")?);
    }
    Ok(reviews
        .into_iter()
        .filter_map(|review| {
            let body = review.body.filter(|body| !body.trim().is_empty())?;
            Some(Comment {
                author: login(review.user),
                body,
                created_at: review.submitted_at?,
            })
        })
        .collect())
}

pub fn join_by_time(comments: Vec<Comment>, reviews: Vec<Comment>) -> Vec<Comment> {
    let mut joined = comments;
    joined.extend(reviews);
    joined.sort_by(|a, b| a.created_at.cmp(&b.created_at));
    joined
}

fn with_reviews(comments: Vec<Comment>, reviews: Result<Vec<Comment>>) -> Vec<Comment> {
    match reviews {
        Ok(reviews) => join_by_time(comments, reviews),
        Err(err) => {
            log::warn!("could not load the review summaries: {err:#}");
            comments
        }
    }
}

pub fn line_comment_args(owner_repo: &str, number: u64) -> Vec<String> {
    owned(&[
        "api",
        "--method",
        "POST",
        &format!("repos/{owner_repo}/pulls/{number}/comments"),
        "--input",
        "-",
    ])
}

pub fn line_comment_input(comment: &DraftComment, commit_id: &str) -> Value {
    json!({
        "body": comment.body,
        "commit_id": commit_id,
        "path": comment.path,
        "line": comment.line,
        "side": review_side(comment.side),
    })
}

pub fn thread_reply_args() -> Vec<String> {
    owned(&["api", "graphql", "--input", "-"])
}

pub fn thread_reply_input(thread_id: &str, body: &str) -> Value {
    json!({
        "query": THREAD_REPLY_MUTATION,
        "variables": { "threadId": thread_id, "body": body },
    })
}

pub fn head_commit_args(number: u64) -> Vec<String> {
    owned(&[
        "pr",
        "view",
        &number.to_string(),
        "--json",
        "headRefOid",
        "--jq",
        ".headRefOid",
    ])
}

fn review_side(side: DiffSide) -> &'static str {
    match side {
        DiffSide::Old => "LEFT",
        DiffSide::New => "RIGHT",
    }
}

fn search_query(owner_repo: &str, filter: &str) -> String {
    format!("repo:{owner_repo} is:pr {filter}")
}

impl GitHub {
    pub fn new(repo: PathBuf) -> Self {
        Self { repo }
    }

    fn owner_repo(&self) -> Result<String> {
        Ok(parse_remote(&origin(&self.repo)?).path)
    }

    fn repo_vars(&self) -> Result<Vec<(&'static str, Value)>> {
        let owner_repo = self.owner_repo()?;
        let (owner, name) = owner_repo
            .split_once('/')
            .with_context(|| format!("origin is not a GitHub repository: {owner_repo}"))?;
        Ok(vec![("owner", json!(owner)), ("name", json!(name))])
    }

    fn gh(&self, args: &[String]) -> Result<String> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli::run("gh", &args, &self.repo).map_err(with_scope_hint)
    }

    fn gh_with_input(&self, args: &[String], input: &Value) -> Result<String> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli::run_with_input("gh", &args, &self.repo, Some(&input.to_string()))
            .map_err(with_scope_hint)
    }

    fn graphql(&self, query: &str, extra: &[(&'static str, Value)]) -> Result<String> {
        let mut vars = self.repo_vars()?;
        vars.extend_from_slice(extra);
        self.gh(&graphql_args(query, &vars))
    }

    fn move_target_json(&self, id: u64) -> Result<String> {
        let query = format!("{MOVE_TARGET_QUERY}\n{PROJECT_FRAGMENT}");
        self.graphql(&query, &[("number", json!(id))])
    }

    fn add_item(&self, target: &MoveTarget) -> Result<String> {
        let added: Value = parse(&self.gh(&add_item_args(target))?)?;
        Ok(added["addProjectV2ItemById"]["item"]["id"]
            .as_str()
            .context("gh returned no project item")?
            .to_string())
    }

    fn run_move(&self, id: u64, planned: GitHubMove) -> Result<()> {
        let GitHubMove { target, steps } = planned;
        let mut item_id = target.as_ref().and_then(|target| target.item_id.clone());
        for step in steps {
            match (step, target.as_ref(), item_id.as_deref()) {
                (GitHubStep::Close, _, _) => drop(self.gh(&close_issue_args(id))?),
                (GitHubStep::Reopen, _, _) => drop(self.gh(&reopen_issue_args(id))?),
                (GitHubStep::AddItem, Some(target), _) => item_id = Some(self.add_item(target)?),
                (GitHubStep::SetStatus, Some(target), Some(item)) => {
                    drop(self.gh(&set_status_args(target, item))?)
                }
                (GitHubStep::ClearStatus, Some(target), Some(item)) => {
                    drop(self.gh(&clear_status_args(target, item))?)
                }
                _ => {}
            }
        }
        Ok(())
    }

    fn checks(&self, number: u64) -> Result<Checks> {
        checks_from(self.gh(&pr_checks_args(number)))
    }

    fn settled_checks(&self, number: u64) -> Result<Checks> {
        sleep(CHECKS_GRACE);
        let started = Instant::now();
        loop {
            let checks = self.checks(number)?;
            if checks != Checks::Pending || started.elapsed() >= CHECKS_CAP {
                return Ok(checks);
            }
            sleep(CHECKS_INTERVAL);
        }
    }

    fn issue_comments(&self, number: u64) -> Result<Vec<Comment>> {
        parse_conversation(&self.gh(&conversation_args(&self.owner_repo()?, number))?)
    }

    fn reviews(&self, number: u64) -> Result<Vec<Comment>> {
        parse_reviews(&self.gh(&reviews_args(&self.owner_repo()?, number))?)
    }

    fn search(&self, filter: &str, first: u64) -> Result<Vec<MergeRequest>> {
        let query = search_query(&self.owner_repo()?, filter);
        let args = graphql_args(
            PULL_REQUESTS_QUERY,
            &[("q", json!(query)), ("first", json!(first))],
        );
        parse_pull_requests(&self.gh(&args)?)
    }
}

impl Provider for GitHub {
    fn kind(&self) -> ProviderKind {
        ProviderKind::GitHub
    }

    fn board(&self) -> Result<Board> {
        let query = format!("{ISSUES_QUERY}\n{ISSUE_FRAGMENT}\n{PROJECT_FRAGMENT}");
        parse_board(&self.graphql(&query, &[])?, &days_ago(RECENT_DAYS))
    }

    fn issue(&self, id: u64) -> Result<IssueDetail> {
        let query = format!("{ISSUE_QUERY}\n{ISSUE_FRAGMENT}\n{PROJECT_FRAGMENT}");
        parse_issue_detail(&self.graphql(&query, &[("number", json!(id))])?)
    }

    fn create_issue(&self, title: &str, body: &str) -> Result<Issue> {
        let number = parse_created_number(&self.gh(&create_issue_args(title, body))?)?;
        Ok(self.issue(number)?.issue)
    }

    fn move_issue(&self, id: u64, to: BoardMove) -> Result<()> {
        let Some(planned) = board_move_steps(&self.move_target_json(id)?, to)? else {
            log::info!(
                "not moving issue #{id}: no linked GitHub Project has a status for {}",
                to.title()
            );
            return Ok(());
        };
        self.run_move(id, planned)
    }

    fn assign_to_me(&self, id: u64) -> Result<()> {
        self.gh(&assign_to_me_args(id)).map(drop)
    }

    fn mark_ready(&self, number: u64) -> Result<()> {
        self.gh(&mark_ready_args(number)).map(drop)
    }

    fn merge_requests(&self) -> Result<Vec<MergeRequest>> {
        self.search(OPEN_FILTER, OPEN_LIMIT)
    }

    fn recently_merged(&self) -> Result<Vec<MergeRequest>> {
        self.search("is:merged author:@me sort:updated-desc", MERGED_LIMIT)
    }

    fn merge_request_for_branch(&self, branch: &str) -> Result<Option<MergeRequest>> {
        let filter = format!("head:{branch} sort:created-desc");
        Ok(self
            .search(&filter, BRANCH_SEARCH_LIMIT)?
            .into_iter()
            .find(|mr| mr.source_branch == branch))
    }

    fn diff(&self, number: u64) -> Result<String> {
        let number = number.to_string();
        cli::run(
            "gh",
            &["pr", "diff", &number, "--color", "never"],
            &self.repo,
        )
    }

    fn threads(&self, number: u64) -> Result<Vec<ReviewThread>> {
        parse_threads(&self.graphql(THREADS_QUERY, &[("number", json!(number))])?)
    }

    fn submit_review(
        &self,
        number: u64,
        verdict: ReviewVerdict,
        body: &str,
        comments: &[DraftComment],
    ) -> Result<ReviewOutcome> {
        let args = review_args(&self.owner_repo()?, number);
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let input = review_body(verdict, body, comments).to_string();
        cli::run_with_input("gh", &args, &self.repo, Some(&input))?;
        Ok(ReviewOutcome::Posted)
    }

    fn head_ref(&self, number: u64) -> String {
        format!("pull/{number}/head")
    }

    fn conversation(&self, number: u64) -> Result<Vec<Comment>> {
        Ok(with_reviews(
            self.issue_comments(number)?,
            self.reviews(number),
        ))
    }

    fn comments_to_fix(&self, number: u64) -> Result<(Vec<ReviewThread>, Vec<Comment>)> {
        let comments = join_by_time(self.issue_comments(number)?, self.reviews(number)?);
        Ok((self.threads(number)?, comments))
    }

    fn comment_on_merge_request(&self, number: u64, body: &str) -> Result<()> {
        let args = issue_comment_args(&self.owner_repo()?, number);
        self.gh_with_input(&args, &comment_input(body)).map(drop)
    }

    fn comment_on_line(&self, number: u64, comment: &DraftComment) -> Result<()> {
        let commit_id = self.gh(&head_commit_args(number))?;
        let args = line_comment_args(&self.owner_repo()?, number);
        self.gh_with_input(&args, &line_comment_input(comment, commit_id.trim()))
            .map(drop)
    }

    fn reply_to_thread(&self, _number: u64, thread_id: &str, body: &str) -> Result<()> {
        self.gh_with_input(&thread_reply_args(), &thread_reply_input(thread_id, body))
            .map(drop)
    }

    fn comment_on_issue(&self, id: u64, body: &str) -> Result<()> {
        let args = issue_comment_args(&self.owner_repo()?, id);
        self.gh_with_input(&args, &comment_input(body)).map(drop)
    }

    fn create_merge_request(
        &self,
        source: &str,
        target: &str,
        title: &str,
        body: &str,
    ) -> Result<CreatedMergeRequest> {
        parse_created_merge_request(
            &self.gh(&create_pull_request_args(source, target, title, body))?,
        )
    }

    fn has_merge_request(&self, source: &str) -> Result<bool> {
        parse_any_listed(&self.gh(&pull_requests_for_branch_args(source))?)
    }

    fn move_to_column(&self, id: u64, _from: &str, to: &str) -> Result<()> {
        let json = self.move_target_json(id)?;
        let planned = column_move(&json, parse_issue_closed(&json)?, to)?;
        if planned.target.is_none() {
            log::info!("not setting a status on issue #{id}: no linked GitHub Project has {to}");
        }
        self.run_move(id, planned)
    }

    fn close_merge_request(&self, number: u64) -> Result<()> {
        self.gh(&close_merge_request_args(number)).map(drop)
    }

    fn open_merge_request_number(&self, source: &str) -> Result<Option<u64>> {
        parse_open_merge_request_number(&self.gh(&pull_requests_for_branch_args(source))?)
    }

    fn merge_when_ready(&self, number: u64) -> Result<()> {
        match self.settled_checks(number)? {
            Checks::Failed => bail!("checks failed"),
            Checks::Pending => {
                log::info!("checks on #{number} still pending; not merging");
                Ok(())
            }
            Checks::None | Checks::Passed => self.gh(&merge_pull_request_args(number)).map(drop),
        }
    }

    fn merge(&self, number: u64) -> Result<()> {
        let branch = branch_to_delete(&self.gh(&head_branch_args(number))?)?;
        self.gh(&squash_merge_args(number))?;
        let Some(branch) = branch else {
            return Ok(());
        };
        if let Err(err) = self.gh(&delete_remote_branch_args(&branch)) {
            log::warn!("merged #{number} but could not delete its branch: {err:#}");
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        crate::provider::fixture("github", name)
    }

    fn columns(issues: &[Issue]) -> Vec<(u64, &str)> {
        issues
            .iter()
            .map(|issue| (issue.id, issue.column.as_str()))
            .collect()
    }

    fn label(name: &str, color: &str) -> Label {
        Label {
            name: name.to_string(),
            color: Some(color.to_string()),
        }
    }

    #[test]
    fn the_project_status_options_become_the_columns_after_no_status() {
        let board = parse_board(&fixture("issues.json"), "2026-12-01").unwrap();

        assert_eq!(
            board.columns,
            [NO_STATUS_COLUMN, "Todo", "In Progress", "Done"]
        );
    }

    #[test]
    fn closed_issues_without_a_status_add_a_closed_column_at_the_end() {
        let board = parse_board(&fixture("issues.json"), "2026-11-01").unwrap();

        assert_eq!(
            board.columns,
            [
                NO_STATUS_COLUMN,
                "Todo",
                "In Progress",
                "Done",
                CLOSED_COLUMN
            ]
        );
    }

    #[test]
    fn issue_labels_carry_their_color_as_hash_rrggbb() {
        let board = parse_board(&fixture("issues.json"), "2026-11-01").unwrap();

        let wish_list = board.issues.iter().find(|issue| issue.id == 188).unwrap();
        assert_eq!(
            wish_list.labels,
            [label("enhancement", "#a2eeef"), label("support", "#fbca04")]
        );
    }

    #[test]
    fn issues_take_their_status_in_the_linked_project_as_column_or_no_status_or_closed() {
        let board = parse_board(&fixture("issues.json"), "2026-11-01").unwrap();

        assert_eq!(
            columns(&board.issues)[..6],
            [
                (178, NO_STATUS_COLUMN),
                (187, "Todo"),
                (119, "In Progress"),
                (126, "Todo"),
                (188, CLOSED_COLUMN),
                (182, "Done"),
            ]
        );
    }

    #[test]
    fn a_closed_issue_whose_status_is_no_project_option_is_closed() {
        let board = parse_board(&fixture("issues.json"), "2026-11-01").unwrap();

        let unknown = board.issues.iter().find(|issue| issue.id == 133).unwrap();
        assert_eq!(unknown.column, CLOSED_COLUMN);
    }

    #[test]
    fn issues_carry_assignees_labels_and_url() {
        let issues = parse_board(&fixture("issues.json"), "2026-11-01")
            .unwrap()
            .issues;

        assert_eq!(issues[1].assignees, ["user1"]);
        assert_eq!(issues[0].labels, [label("documentation", "#0075ca")]);
        assert_eq!(issues[0].url, "https://github.com/acme/shop/issues/178");
    }

    #[test]
    fn issues_closed_before_the_cutoff_are_left_out() {
        let board = parse_board(&fixture("issues.json"), "2026-11-10").unwrap();

        let ids: Vec<u64> = board.issues.iter().map(|issue| issue.id).collect();
        assert_eq!(ids, [178, 187, 119, 126, 188]);
    }

    #[test]
    fn a_repo_without_a_project_has_open_and_closed_columns() {
        let board = parse_board(&fixture("issues_no_project.json"), "2026-11-01").unwrap();

        assert_eq!(board.columns, [OPEN_COLUMN, CLOSED_COLUMN]);
        assert_eq!(
            columns(&board.issues),
            [
                (178, OPEN_COLUMN),
                (187, OPEN_COLUMN),
                (119, OPEN_COLUMN),
                (126, OPEN_COLUMN),
                (188, CLOSED_COLUMN),
                (182, CLOSED_COLUMN),
                (133, CLOSED_COLUMN),
            ]
        );
    }

    #[test]
    fn issue_detail_takes_its_status_in_the_linked_project_as_column() {
        let detail = parse_issue_detail(&fixture("issue.json")).unwrap();

        assert_eq!(detail.issue.column, "Todo");
    }

    #[test]
    fn issue_detail_has_comments_and_closing_pull_requests() {
        let detail = parse_issue_detail(&fixture("issue.json")).unwrap();

        assert_eq!(detail.issue.id, 187);
        assert_eq!(
            detail.comments,
            [Comment {
                author: "bob".to_string(),
                body: "Should the cart keep items after logout?".to_string(),
                created_at: "2026-11-20T09:00:00Z".to_string(),
            }]
        );
        assert_eq!(detail.linked_mrs, [190]);
    }

    fn status_target(json: &str, to: BoardMove) -> Option<MoveTarget> {
        let column = parse_status_column(json, to).unwrap()?;
        parse_column_target(json, Some(&column)).unwrap()
    }

    #[test]
    fn move_target_is_the_status_option_matching_in_progress() {
        let target = status_target(&fixture("move_target.json"), BoardMove::InProgress);

        assert_eq!(
            target,
            Some(MoveTarget {
                project_id: "PVT_project1".to_string(),
                field_id: "PVTSSF_status1".to_string(),
                option_id: Some("opt_progress".to_string()),
                issue_id: "I_issue187".to_string(),
                item_id: Some("PVTI_item187".to_string()),
            })
        );
    }

    #[test]
    fn moving_to_a_status_the_project_lacks_has_no_target() {
        let target = status_target(&fixture("move_target.json"), BoardMove::ReadyToReview);
        assert_eq!(target, None);
    }

    #[test]
    fn moving_without_a_linked_project_has_no_target() {
        let json = r#"{"data":{"repository":{"projectsV2":{"nodes":[]},
            "issue":{"id":"I_1","projectItems":{"nodes":[]}}}}}"#;

        assert_eq!(status_target(json, BoardMove::InProgress), None);
    }

    #[test]
    fn moving_in_a_project_without_a_status_field_has_no_target() {
        let json = r#"{"data":{"repository":{"projectsV2":{"nodes":[{"id":"P","field":null}]},
            "issue":{"id":"I_1","projectItems":{"nodes":[]}}}}}"#;

        assert_eq!(status_target(json, BoardMove::InProgress), None);
    }

    #[test]
    fn moving_an_issue_not_yet_in_the_project_targets_it_without_an_item() {
        let json = r#"{"data":{"repository":{"projectsV2":{"nodes":[{"id":"P",
            "field":{"id":"F","options":[{"id":"O","name":"In Progress"}]}}]},
            "issue":{"id":"I","projectItems":{"nodes":[{"id":"ITEM","project":{"id":"OTHER"}}]}}}}}"#;

        assert_eq!(
            status_target(json, BoardMove::InProgress),
            Some(target(None))
        );
    }

    fn fixture_target(option_id: Option<&str>) -> MoveTarget {
        MoveTarget {
            project_id: "PVT_project1".to_string(),
            field_id: "PVTSSF_status1".to_string(),
            option_id: option_id.map(str::to_string),
            issue_id: "I_issue187".to_string(),
            item_id: Some("PVTI_item187".to_string()),
        }
    }

    #[test]
    fn github_column_target_finds_the_status_option_by_name() {
        let json = fixture("move_target.json");
        let no_project = r#"{"data":{"repository":{"projectsV2":{"nodes":[]},
            "issue":{"id":"I_1","state":"OPEN","projectItems":{"nodes":[]}}}}}"#;

        assert_eq!(
            parse_column_target(&json, Some("Done")).unwrap(),
            Some(fixture_target(Some("opt_done"))),
            "the option named Done"
        );
        assert_eq!(
            parse_column_target(&json, Some("Todo")).unwrap(),
            Some(fixture_target(Some("opt_todo"))),
            "the option named Todo"
        );
        assert_eq!(
            parse_column_target(&json, Some("done")).unwrap(),
            None,
            "the name must match exactly"
        );
        assert_eq!(
            parse_column_target(&json, Some("Review")).unwrap(),
            None,
            "no option named Review"
        );
        assert_eq!(
            parse_column_target(no_project, Some("Done")).unwrap(),
            None,
            "no linked project"
        );
    }

    #[test]
    fn github_no_status_gives_a_clearing_target() {
        assert_eq!(
            parse_column_target(&fixture("move_target.json"), None).unwrap(),
            Some(fixture_target(None)),
            "no option means clear the status"
        );
    }

    #[test]
    fn github_reads_whether_the_issue_is_closed() {
        let with_state = |state: &str| {
            format!(
                r#"{{"data":{{"repository":{{"projectsV2":{{"nodes":[]}},
                "issue":{{"id":"I_1","state":"{state}","projectItems":{{"nodes":[]}}}}}}}}}}"#
            )
        };

        assert!(
            parse_issue_closed(&with_state("CLOSED")).unwrap(),
            "a CLOSED issue is closed"
        );
        assert!(
            !parse_issue_closed(&with_state("OPEN")).unwrap(),
            "an OPEN issue is not closed"
        );
        assert!(
            !parse_issue_closed(&fixture("move_target.json")).unwrap(),
            "the fixture issue is open"
        );
    }

    #[test]
    fn github_clear_status_args_clear_the_status_field() {
        let mut clearing = target(Some("ITEM"));
        clearing.option_id = None;

        let args = clear_status_args(&clearing, "ITEM");

        assert_eq!(args[..3], ["api", "graphql", "-f"], "a graphql call");
        assert!(
            args[3].starts_with("query=mutation")
                && args[3].contains("clearProjectV2ItemFieldValue"),
            "clears the field value: {}",
            args[3]
        );
        for field in ["project=P", "item=ITEM", "field=F"] {
            assert!(
                args[4..].contains(&field.to_string()),
                "passes {field}: {args:?}"
            );
        }
        assert!(
            !args[4..].iter().any(|arg| arg.starts_with("option=")),
            "passes no option: {args:?}"
        );
    }

    #[test]
    fn github_close_and_reopen_issue_args() {
        assert_eq!(close_issue_args(7), ["issue", "close", "7"]);
        assert_eq!(reopen_issue_args(7), ["issue", "reopen", "7"]);
    }

    fn clearing_target(item_id: Option<&str>) -> MoveTarget {
        MoveTarget {
            option_id: None,
            ..target(item_id)
        }
    }

    #[test]
    fn github_move_steps_close_or_reopen_before_setting_or_clearing_the_status() {
        assert_eq!(
            github_move_steps(true, "Todo", Some(&target(Some("ITEM")))),
            [GitHubStep::Reopen, GitHubStep::SetStatus],
            "a closed issue to a status column"
        );
        assert_eq!(
            github_move_steps(true, "Todo", Some(&target(None))),
            [
                GitHubStep::Reopen,
                GitHubStep::AddItem,
                GitHubStep::SetStatus
            ],
            "a closed issue not yet in the project"
        );
        assert_eq!(
            github_move_steps(false, CLOSED_COLUMN, Some(&clearing_target(Some("ITEM")))),
            [GitHubStep::Close, GitHubStep::ClearStatus],
            "an open issue to Closed"
        );
    }

    #[test]
    fn github_a_status_named_open_is_set_not_cleared() {
        let json = r#"{"data":{"repository":{"projectsV2":{"nodes":[{"id":"P",
            "field":{"id":"F","options":[{"id":"O_open","name":"Open"}]}}]},
            "issue":{"id":"I","state":"CLOSED","projectItems":{"nodes":[{"id":"ITEM","project":{"id":"P"}}]}}}}}"#;

        let open = parse_target_for(json, true, OPEN_COLUMN).unwrap();

        assert_eq!(
            open,
            Some(MoveTarget {
                option_id: Some("O_open".to_string()),
                ..target(Some("ITEM"))
            }),
            "the option named Open"
        );
        assert_eq!(
            github_move_steps(true, OPEN_COLUMN, open.as_ref()),
            [GitHubStep::Reopen, GitHubStep::SetStatus],
            "reopen, then set the Open status"
        );
        assert_eq!(
            parse_target_for(json, false, CLOSED_COLUMN).unwrap(),
            Some(clearing_target(Some("ITEM"))),
            "Closed still clears"
        );
    }

    #[test]
    fn github_move_issue_never_reopens_a_closed_issue() {
        let closed_issue = |status: &str, item_project: &str| {
            format!(
                r#"{{"data":{{"repository":{{"projectsV2":{{"nodes":[{{"id":"P",
                "field":{{"id":"F","options":[{{"id":"O","name":"{status}"}}]}}}}]}},
                "issue":{{"id":"I","state":"CLOSED","projectItems":{{"nodes":[
                {{"id":"ITEM","project":{{"id":"{item_project}"}}}}]}}}}}}}}}}"#
            )
        };
        let in_project = closed_issue("In Progress", "P");
        assert!(
            parse_issue_closed(&in_project).unwrap(),
            "the issue is closed"
        );

        assert_eq!(
            board_move_steps(&in_project, BoardMove::InProgress).unwrap(),
            Some(GitHubMove {
                target: Some(target(Some("ITEM"))),
                steps: vec![GitHubStep::SetStatus],
            }),
            "only the status is set"
        );
        assert_eq!(
            board_move_steps(&closed_issue("In Progress", "OTHER"), BoardMove::InProgress)
                .unwrap()
                .map(|planned| planned.steps),
            Some(vec![GitHubStep::AddItem, GitHubStep::SetStatus]),
            "added to the project, then the status is set"
        );
        assert_eq!(
            board_move_steps(&closed_issue("Backlog", "P"), BoardMove::InProgress).unwrap(),
            None,
            "no status matches in progress"
        );
    }

    #[test]
    fn github_move_steps_clear_nothing_without_a_project_item() {
        assert_eq!(
            github_move_steps(false, CLOSED_COLUMN, Some(&clearing_target(None))),
            [GitHubStep::Close],
            "to Closed"
        );
        assert_eq!(
            github_move_steps(true, OPEN_COLUMN, Some(&clearing_target(None))),
            [GitHubStep::Reopen],
            "to Open"
        );
    }

    #[test]
    fn github_move_steps_without_a_status_option_only_close_or_reopen() {
        let json = fixture("move_target.json");
        let missing = parse_column_target(&json, Some("Review")).unwrap();

        assert_eq!(
            github_move_steps(true, "Review", missing.as_ref()),
            [GitHubStep::Reopen],
            "a closed issue"
        );
        assert_eq!(
            github_move_steps(false, "Review", missing.as_ref()),
            [],
            "an open issue"
        );
    }

    #[test]
    fn close_merge_request_args_close_the_mr() {
        assert_eq!(close_merge_request_args(7), ["pr", "close", "7"]);
    }

    #[test]
    fn pull_requests_carry_pipeline_approvals_and_open_threads() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        let summary: Vec<_> = prs
            .iter()
            .map(|pr| (pr.number, pr.pipeline, pr.unresolved_threads, pr.state))
            .collect();
        assert_eq!(
            summary,
            [
                (13982, Pipeline::None, 14, MrState::Open),
                (13899, Pipeline::Passed, 0, MrState::Open),
                (13506, Pipeline::None, 4, MrState::Open),
                (13400, Pipeline::None, 4, MrState::Open),
            ]
        );
        assert_eq!(
            prs[1].source_branch,
            "fix/13804-gh-issue-create-errors-after-successful"
        );
        assert_eq!(prs[1].target_branch, "trunk");
    }

    #[test]
    fn a_conflicting_pull_request_is_flagged() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert!(prs[0].has_conflicts);
    }

    #[test]
    fn a_mergeable_pull_request_has_no_conflicts() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert!(!prs[1].has_conflicts);
    }

    #[test]
    fn a_pull_request_without_a_mergeable_state_has_no_conflicts() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert!(!prs[2].has_conflicts);
    }

    #[test]
    fn an_unknown_mergeable_state_has_no_conflicts() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert_eq!(prs[3].number, 13400);
        assert!(!prs[3].has_conflicts);
    }

    #[test]
    fn a_cross_repository_pull_request_is_flagged_as_from_a_fork() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert!(prs[0].from_fork);
        assert!(!prs[1].from_fork);
    }

    #[test]
    fn merged_pull_requests_list_their_approvers() {
        let prs = parse_pull_requests(&fixture("merged.json")).unwrap();

        assert!(prs.iter().all(|pr| pr.state == MrState::Merged));
        assert_eq!(prs[0].approved_by.len(), 1);
        assert_eq!(prs[0].pipeline, Pipeline::Passed);
    }

    #[test]
    fn rollup_states_map_to_pipeline_states() {
        let cases = [
            ("EXPECTED", Pipeline::Pending),
            ("PENDING", Pipeline::Running),
            ("SUCCESS", Pipeline::Passed),
            ("FAILURE", Pipeline::Failed),
            ("ERROR", Pipeline::Failed),
        ];
        for (state, expected) in cases {
            let commits: Nodes<CommitNode> = serde_json::from_str(&format!(
                r#"{{"nodes":[{{"commit":{{"statusCheckRollup":{{"state":"{state}"}}}}}}]}}"#
            ))
            .unwrap();
            assert_eq!(pipeline(&commits), expected, "{state}");
        }
    }

    #[test]
    fn threads_have_file_line_side_and_resolved_flag() {
        let threads = parse_threads(&fixture("threads.json")).unwrap();

        assert_eq!(threads.len(), 7);
        let first = &threads[0];
        assert_eq!(first.path.as_deref(), Some("script/gen-winres.ps1"));
        assert_eq!(first.line, Some(36));
        assert_eq!(first.side, DiffSide::New);
        assert!(first.resolved);
        assert_eq!(first.comments.len(), 2);
        assert_eq!(threads.iter().filter(|thread| !thread.resolved).count(), 4);
    }

    #[test]
    fn the_created_issue_number_comes_from_the_printed_link() {
        let stdout = "Creating issue in acme/shop\n\nhttps://github.com/acme/shop/issues/42\n";
        assert_eq!(parse_created_number(stdout).unwrap(), 42);
    }

    #[test]
    fn a_missing_scope_error_gets_the_refresh_hint() {
        let error = with_scope_hint(anyhow!(
            "gh api graphql failed: requires the 'read:project' scope"
        ));
        assert!(error.to_string().contains("gh auth refresh -s project"));
    }

    #[test]
    fn other_errors_get_no_hint() {
        let error = with_scope_hint(anyhow!("gh api graphql failed: not found"));
        assert_eq!(error.to_string(), "gh api graphql failed: not found");
    }

    #[test]
    fn create_issue_passes_title_and_body() {
        assert_eq!(
            create_issue_args("Add cart", "Body"),
            ["issue", "create", "--title", "Add cart", "--body", "Body"]
        );
    }

    #[test]
    fn mark_ready_takes_the_pull_request_out_of_draft() {
        assert_eq!(mark_ready_args(7), ["pr", "ready", "7"]);
    }

    #[test]
    fn assign_to_me_adds_the_current_user() {
        assert_eq!(
            assign_to_me_args(7),
            ["issue", "edit", "7", "--add-assignee", "@me"]
        );
    }

    fn target(item_id: Option<&str>) -> MoveTarget {
        MoveTarget {
            project_id: "P".to_string(),
            field_id: "F".to_string(),
            option_id: Some("O".to_string()),
            issue_id: "I".to_string(),
            item_id: item_id.map(str::to_string),
        }
    }

    #[test]
    fn set_status_sends_project_item_field_and_option() {
        let args = set_status_args(&target(Some("ITEM")), "ITEM");

        assert_eq!(args[..3], ["api", "graphql", "-f"]);
        assert!(args[3].starts_with("query=mutation"));
        assert_eq!(
            args[4..],
            [
                "-f",
                "project=P",
                "-f",
                "item=ITEM",
                "-f",
                "field=F",
                "-f",
                "option=O"
            ]
        );
    }

    #[test]
    fn add_item_puts_the_issue_into_the_project() {
        let args = add_item_args(&target(None));

        assert!(args[3].contains("addProjectV2ItemById"));
        assert_eq!(args[4..], ["-f", "project=P", "-f", "content=I"]);
    }

    #[test]
    fn graphql_numbers_are_typed_fields() {
        let args = graphql_args("q", &[("number", json!(12))]);
        assert_eq!(args[4..], ["-F", "number=12"]);
    }

    #[test]
    fn a_review_is_one_post_with_event_body_and_positioned_comments() {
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

        let body = review_body(ReviewVerdict::RequestChanges, "Please fix.", &comments);

        assert_eq!(
            body,
            json!({
                "event": "REQUEST_CHANGES",
                "body": "Please fix.",
                "comments": [
                    {"path": "src/a.rs", "line": 3, "side": "RIGHT", "body": "Rename."},
                    {"path": "src/b.rs", "line": 9, "side": "LEFT", "body": "Why removed?"},
                ],
            })
        );
        assert_eq!(
            review_args("acme/shop", 12),
            [
                "api",
                "--method",
                "POST",
                "repos/acme/shop/pulls/12/reviews",
                "--input",
                "-"
            ]
        );
    }

    #[test]
    fn approve_and_comment_verdicts_map_to_review_events() {
        assert_eq!(
            review_body(ReviewVerdict::Approve, "", &[])["event"],
            "APPROVE"
        );
        assert_eq!(
            review_body(ReviewVerdict::Comment, "", &[])["event"],
            "COMMENT"
        );
    }

    #[test]
    fn search_queries_are_scoped_to_pull_requests_of_the_repo() {
        assert_eq!(
            search_query("acme/shop", "is:open author:@me"),
            "repo:acme/shop is:pr is:open author:@me"
        );
    }

    #[test]
    fn the_open_search_lists_every_open_pull_request_of_the_repo() {
        assert_eq!(
            search_query("acme/shop", OPEN_FILTER),
            "repo:acme/shop is:pr is:open"
        );
    }

    #[test]
    fn head_ref_is_the_pull_head() {
        assert_eq!(GitHub::new(PathBuf::new()).head_ref(12), "pull/12/head");
    }

    const BODY: &str = "Looks good --body \"$(id)\"";

    fn without_body(args: &[String]) -> bool {
        !args.iter().any(|arg| arg.contains(BODY))
    }

    #[test]
    fn issue_comment_posts_the_body_as_input() {
        let args = issue_comment_args("acme/shop", 7);
        let input = comment_input(BODY);

        assert_eq!(
            args,
            [
                "api",
                "--method",
                "POST",
                "repos/acme/shop/issues/7/comments",
                "--input",
                "-"
            ]
        );
        assert_eq!(input, json!({ "body": BODY }));
        assert!(without_body(&args));
    }

    #[test]
    fn conversation_lists_issue_comments_oldest_first() {
        let args = conversation_args("acme/shop", 12);
        let comments = parse_conversation(&fixture("pr_comments.json")).unwrap();

        assert_eq!(args[0], "api");
        assert!(
            args.iter()
                .any(|arg| arg.starts_with("repos/acme/shop/issues/12/comments"))
        );
        assert_eq!(
            comments,
            [
                Comment {
                    author: "bob".to_string(),
                    body: "Can you add a screenshot?".to_string(),
                    created_at: "2026-11-20T09:00:00Z".to_string(),
                },
                Comment {
                    author: "alice".to_string(),
                    body: "Added one to the description.".to_string(),
                    created_at: "2026-11-20T10:30:00Z".to_string(),
                },
                Comment {
                    author: "carol".to_string(),
                    body: "Thanks, looks good.".to_string(),
                    created_at: "2026-11-21T08:15:00Z".to_string(),
                },
            ]
        );
    }

    #[test]
    fn merge_request_comment_posts_the_body_as_input() {
        let args = issue_comment_args("acme/shop", 12);
        let input = comment_input(BODY);

        assert_eq!(
            args,
            [
                "api",
                "--method",
                "POST",
                "repos/acme/shop/issues/12/comments",
                "--input",
                "-"
            ]
        );
        assert_eq!(input, json!({ "body": BODY }));
        assert!(without_body(&args));
    }

    #[test]
    fn line_comment_posts_a_review_comment_with_the_body_as_input() {
        let comment = DraftComment {
            path: "src/cart.rs".to_string(),
            line: 40,
            old_line: None,
            side: DiffSide::New,
            body: BODY.to_string(),
        };

        let args = line_comment_args("acme/shop", 12);
        let input = line_comment_input(&comment, "abc123");

        assert_eq!(
            args,
            [
                "api",
                "--method",
                "POST",
                "repos/acme/shop/pulls/12/comments",
                "--input",
                "-"
            ]
        );
        assert_eq!(
            input,
            json!({
                "body": BODY,
                "commit_id": "abc123",
                "path": "src/cart.rs",
                "line": 40,
                "side": "RIGHT",
            })
        );
        assert!(without_body(&args));
    }

    #[test]
    fn thread_reply_posts_to_the_thread() {
        let args = thread_reply_args();
        let input = thread_reply_input("PRRT_kwDOA1", BODY);

        assert_eq!(args, ["api", "graphql", "--input", "-"]);
        assert!(
            input["query"]
                .as_str()
                .unwrap()
                .contains("addPullRequestReviewThreadReply")
        );
        assert_eq!(
            input["variables"],
            json!({ "threadId": "PRRT_kwDOA1", "body": BODY })
        );
        assert!(without_body(&args));
    }

    #[test]
    fn line_comment_on_the_old_side_posts_left() {
        let comment = DraftComment {
            path: "src/cart.rs".to_string(),
            line: 38,
            old_line: None,
            side: DiffSide::Old,
            body: BODY.to_string(),
        };

        let input = line_comment_input(&comment, "abc123");

        assert_eq!(input["side"], json!("LEFT"));
        assert_eq!(input["line"], json!(38));
    }

    #[test]
    fn thread_reply_keeps_the_body_out_of_the_query() {
        let input = thread_reply_input("PRRT_kwDOA1", BODY);

        assert!(!input["query"].as_str().unwrap().contains(BODY));
        assert_eq!(input["variables"]["body"], json!(BODY));
    }

    #[test]
    fn head_commit_reads_the_pr_head_oid() {
        let args = head_commit_args(12);

        assert_eq!(
            args,
            [
                "pr",
                "view",
                "12",
                "--json",
                "headRefOid",
                "--jq",
                ".headRefOid"
            ]
        );
    }

    #[test]
    fn conversation_reads_every_page() {
        let args = conversation_args("acme/shop", 12);
        let comments = parse_conversation(&fixture("pr_comments_pages.json")).unwrap();

        assert!(args.iter().any(|arg| arg == "--paginate"));
        assert_eq!(
            comments
                .iter()
                .map(|comment| comment.author.as_str())
                .collect::<Vec<_>>(),
            ["bob", "alice", "carol"]
        );
    }

    #[test]
    fn reviews_keep_submitted_summaries_and_drop_empty_ones() {
        let json = r#"[
            {"user":{"login":"bob"},"body":"Please add tests","submitted_at":"2026-11-01T11:00:00Z","state":"CHANGES_REQUESTED"},
            {"user":{"login":"alice"},"body":"","submitted_at":"2026-11-01T11:05:00Z","state":"APPROVED"}
        ][
            {"user":{"login":"carol"},"body":null,"submitted_at":"2026-11-01T11:10:00Z","state":"COMMENTED"},
            {"user":{"login":"dave"},"body":"draft","submitted_at":null,"state":"PENDING"},
            {"user":null,"body":"Old","submitted_at":"2026-11-01T09:00:00Z","state":"DISMISSED"}
        ]"#;

        let reviews = parse_reviews(json).unwrap();

        assert_eq!(
            reviews,
            [
                Comment {
                    author: "bob".to_string(),
                    body: "Please add tests".to_string(),
                    created_at: "2026-11-01T11:00:00Z".to_string(),
                },
                Comment {
                    author: "ghost".to_string(),
                    body: "Old".to_string(),
                    created_at: "2026-11-01T09:00:00Z".to_string(),
                },
            ]
        );
    }

    #[test]
    fn reviews_args_list_every_page_of_the_pull_request_reviews() {
        assert_eq!(
            reviews_args("acme/shop", 12),
            [
                "api",
                "--paginate",
                &format!("repos/acme/shop/pulls/12/reviews?per_page={CONVERSATION_PAGE_SIZE}")
            ]
        );
    }

    #[test]
    fn reviews_drop_bodies_with_only_whitespace() {
        let json = r#"[
            {"user":{"login":"bob"},"body":"  \n","submitted_at":"2026-11-01T11:00:00Z","state":"COMMENTED"}
        ]"#;

        assert!(parse_reviews(json).unwrap().is_empty());
    }

    #[test]
    fn conversation_puts_review_summaries_in_time_order_with_comments() {
        let at = |author: &str, time: &str| Comment {
            author: author.to_string(),
            body: String::new(),
            created_at: format!("2026-11-01T{time}:00Z"),
        };

        let joined = join_by_time(
            vec![at("first", "10:00"), at("third", "12:00")],
            vec![at("second", "11:00")],
        );

        assert_eq!(
            joined
                .iter()
                .map(|comment| comment.author.as_str())
                .collect::<Vec<_>>(),
            ["first", "second", "third"]
        );
    }

    #[test]
    fn a_failed_reviews_request_still_returns_the_comments() {
        let comments = vec![Comment {
            author: "bob".to_string(),
            body: "Looks good.".to_string(),
            created_at: "2026-11-01T10:00:00Z".to_string(),
        }];

        let joined = with_reviews(comments.clone(), Err(anyhow!("gh failed")));

        assert_eq!(joined, comments);
    }

    #[test]
    fn pull_requests_for_branch_args_list_open_numbers_of_the_head() {
        assert_eq!(
            pull_requests_for_branch_args("rcs/x"),
            [
                "pr", "list", "--head", "rcs/x", "--state", "open", "--json", "number"
            ]
        );
    }

    #[test]
    fn create_pull_request_args_name_head_base_title_and_body() {
        assert_eq!(
            create_pull_request_args("rcs/x", "main", "Update plan", "Body"),
            [
                "pr",
                "create",
                "--head",
                "rcs/x",
                "--base",
                "main",
                "--title",
                "Update plan",
                "--body",
                "Body",
            ]
        );
    }

    #[test]
    fn merge_pull_request_args_use_a_merge_commit_and_delete_the_branch() {
        assert_eq!(
            merge_pull_request_args(7),
            ["pr", "merge", "7", "--merge", "--delete-branch"]
        );
    }

    #[test]
    fn checks_are_read_as_none_pending_passed_or_failed() {
        assert_eq!(parse_checks("[]").unwrap(), Checks::None);
        assert_eq!(
            parse_checks(r#"[{"bucket":"pass"},{"bucket":"pending"}]"#).unwrap(),
            Checks::Pending
        );
        assert_eq!(
            parse_checks(r#"[{"bucket":"pass"},{"bucket":"skipping"}]"#).unwrap(),
            Checks::Passed
        );
        assert_eq!(
            parse_checks(r#"[{"bucket":"pass"},{"bucket":"fail"}]"#).unwrap(),
            Checks::Failed
        );
        assert_eq!(
            parse_checks(r#"[{"bucket":"cancel"},{"bucket":"pass"}]"#).unwrap(),
            Checks::Failed
        );
    }

    #[test]
    fn a_gh_error_without_checks_reported_is_no_checks() {
        let result = Err(anyhow!(
            "gh failed: no checks reported on the 'rcs/x' branch"
        ));

        assert_eq!(checks_from(result).unwrap(), Checks::None);
    }

    #[test]
    fn any_other_gh_error_stays_an_error() {
        let result = Err(anyhow!("gh failed: not logged in"));

        assert!(checks_from(result).is_err());
    }

    #[test]
    fn checks_output_with_a_failure_is_failed() {
        let result = Ok(r#"[{"bucket":"pass"},{"bucket":"fail"}]"#.to_string());

        assert_eq!(checks_from(result).unwrap(), Checks::Failed);
    }

    #[test]
    fn squash_merge_args_squash_without_touching_the_local_branch() {
        assert_eq!(squash_merge_args(7), ["pr", "merge", "7", "--squash"]);
    }

    #[test]
    fn head_branch_args_read_the_head_ref_name() {
        assert_eq!(
            head_branch_args(7),
            ["pr", "view", "7", "--json", "headRefName,isCrossRepository"]
        );
    }

    #[test]
    fn the_branch_of_a_same_repo_pr_is_deleted() {
        let json = r#"{"headRefName":"feat/12-cart","isCrossRepository":false}"#;

        assert_eq!(
            branch_to_delete(json).unwrap().as_deref(),
            Some("feat/12-cart")
        );
    }

    #[test]
    fn the_branch_of_a_fork_pr_is_not_deleted() {
        let json = r#"{"headRefName":"develop","isCrossRepository":true}"#;

        assert_eq!(branch_to_delete(json).unwrap(), None);
    }

    #[test]
    fn delete_remote_branch_args_delete_the_ref_through_the_api() {
        assert_eq!(
            delete_remote_branch_args("feat/12-cart"),
            [
                "api",
                "-X",
                "DELETE",
                "repos/{owner}/{repo}/git/refs/heads/feat/12-cart"
            ]
        );
    }

    #[test]
    fn open_merge_request_number_reads_the_listed_mr() {
        assert_eq!(parse_open_merge_request_number("[]").unwrap(), None);
        assert_eq!(
            parse_open_merge_request_number(r#"[{"number":12}]"#).unwrap(),
            Some(12)
        );
    }

    #[test]
    fn open_merge_request_number_takes_the_first_listed_mr() {
        assert_eq!(
            parse_open_merge_request_number(r#"[{"number":12},{"number":34}]"#).unwrap(),
            Some(12)
        );
    }
}
