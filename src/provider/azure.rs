use std::path::PathBuf;

use anyhow::{Context as _, Result, bail};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use crate::git::Repo;
use crate::provider::{
    Board, BoardMove, Comment, DiffSide, DraftComment, Issue, IssueDetail, Label, MergeRequest,
    MrState, Pipeline, Provider, ProviderKind, RECENT_DAYS, ReviewOutcome, ReviewThread,
    ReviewVerdict, cli, matching_column, origin, owned, parse_remote, verdict_outcome,
};
use crate::worktree::check_branch_name;

const OPEN_STATES: [&str; 9] = [
    "New",
    "To Do",
    "Proposed",
    "Approved",
    "Committed",
    "Active",
    "Doing",
    "In Progress",
    "Resolved",
];
const CLOSED_STATES: [&str; 3] = ["Closed", "Done", "Completed"];

const API_VERSION: &str = "7.1";
const COMMENTS_API_VERSION: &str = "7.1-preview.4";
const NEW_WORK_ITEM_TYPE: &str = "Task";
const MERGED_LIMIT: &str = "50";
const APPROVED_VOTE: i32 = 5;
const BUILD_POLICY: &str = "Build";
const PULL_REQUEST_LINK: &str = "vstfs:///Git/PullRequestId/";
const HEADS: &str = "refs/heads/";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AzureRepo {
    pub organization: String,
    pub project: String,
    pub repository: String,
}

pub struct Azure {
    pub repo: PathBuf,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Identity {
    display_name: String,
}

#[derive(Deserialize)]
struct WorkItemFields {
    #[serde(rename = "System.Title")]
    title: String,
    #[serde(rename = "System.State")]
    state: String,
    #[serde(rename = "System.Description", default)]
    description: Option<String>,
    #[serde(rename = "System.Tags", default)]
    tags: Option<String>,
    #[serde(rename = "System.AssignedTo", default)]
    assigned_to: Option<Identity>,
}

#[derive(Deserialize)]
struct Relation {
    rel: String,
    url: String,
}

#[derive(Deserialize)]
struct WorkItem {
    id: u64,
    fields: WorkItemFields,
    #[serde(default)]
    relations: Option<Vec<Relation>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WorkItemComment {
    text: String,
    created_by: Identity,
    created_date: String,
}

#[derive(Deserialize)]
struct WorkItemComments {
    comments: Vec<WorkItemComment>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum PrStatus {
    Active,
    Completed,
    Abandoned,
    NotSet,
    All,
}

#[derive(Deserialize, Default, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum MergeStatus {
    Conflicts,
    #[default]
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct Reviewer {
    #[serde(rename = "displayName")]
    display_name: String,
    vote: i32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct RepositoryJson {
    web_url: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestJson {
    pull_request_id: u64,
    title: String,
    #[serde(default)]
    description: Option<String>,
    created_by: Identity,
    source_ref_name: String,
    target_ref_name: String,
    status: PrStatus,
    #[serde(default)]
    merge_status: MergeStatus,
    fork_source: Option<Value>,
    #[serde(default)]
    is_draft: bool,
    #[serde(default)]
    reviewers: Vec<Reviewer>,
    repository: RepositoryJson,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CommitRef {
    commit_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PullRequestCommits {
    source_ref_name: String,
    target_ref_name: String,
    last_merge_source_commit: CommitRef,
    last_merge_target_commit: CommitRef,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicyType {
    display_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PolicyConfiguration {
    #[serde(rename = "type")]
    type_: PolicyType,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
enum PolicyStatus {
    Queued,
    Running,
    Approved,
    Rejected,
    NotApplicable,
    Broken,
}

#[derive(Deserialize)]
struct Policy {
    configuration: PolicyConfiguration,
    status: PolicyStatus,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum CommentType {
    Unknown,
    Text,
    CodeChange,
    System,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadComment {
    author: Identity,
    #[serde(default)]
    content: String,
    published_date: String,
    comment_type: CommentType,
}

#[derive(Deserialize)]
struct FilePosition {
    line: u32,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadContext {
    file_path: String,
    right_file_start: Option<FilePosition>,
    left_file_start: Option<FilePosition>,
}

#[derive(Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum ThreadStatus {
    Unknown,
    Active,
    Fixed,
    WontFix,
    Closed,
    ByDesign,
    Pending,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ThreadJson {
    id: u64,
    #[serde(default)]
    status: Option<ThreadStatus>,
    #[serde(default)]
    thread_context: Option<ThreadContext>,
    comments: Vec<ThreadComment>,
    #[serde(default)]
    is_deleted: bool,
}

#[derive(Deserialize)]
struct Threads {
    value: Vec<ThreadJson>,
}

fn read<T: DeserializeOwned>(json: &str) -> Result<T> {
    serde_json::from_str(json).context("read az output")
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut decoded = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|hex| std::str::from_utf8(hex).ok())
            .and_then(|hex| u8::from_str_radix(hex, 16).ok());
        match (bytes[index], hex) {
            (b'%', Some(byte)) => {
                decoded.push(byte);
                index += 3;
            }
            (byte, _) => {
                decoded.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8_lossy(&decoded).into_owned()
}

pub fn parse_azure_remote(url: &str) -> Result<AzureRepo> {
    let remote = parse_remote(url);
    let segments: Vec<String> = remote.path.split('/').map(percent_decode).collect();
    if let [version, organization, project, repository] = segments.as_slice()
        && version == "v3"
    {
        return Ok(AzureRepo {
            organization: format!("https://dev.azure.com/{organization}"),
            project: project.clone(),
            repository: repository.clone(),
        });
    }
    let Some(git) = segments.iter().position(|segment| segment == "_git") else {
        bail!("origin is not an Azure DevOps repository: {url}");
    };
    let (Some(project), Some(repository)) = (
        git.checked_sub(1).and_then(|index| segments.get(index)),
        segments.get(git + 1),
    ) else {
        bail!("origin is not an Azure DevOps repository: {url}");
    };
    let organization = if remote.host == "dev.azure.com" {
        format!("https://dev.azure.com/{}", segments[0])
    } else {
        format!("https://{}", remote.host)
    };
    Ok(AzureRepo {
        organization,
        project: project.clone(),
        repository: repository.clone(),
    })
}

fn state_rank(state: &str) -> (usize, usize) {
    if let Some(position) = OPEN_STATES.iter().position(|known| *known == state) {
        return (0, position);
    }
    match CLOSED_STATES.iter().position(|known| *known == state) {
        Some(position) => (2, position),
        None => (1, 0),
    }
}

pub fn board_columns(issues: &[Issue]) -> Vec<String> {
    let mut columns: Vec<String> = Vec::new();
    for issue in issues {
        if !columns.contains(&issue.column) {
            columns.push(issue.column.clone());
        }
    }
    columns.sort_by_key(|state| state_rank(state));
    columns
}

fn to_issue(item: WorkItem, repo: &AzureRepo) -> Option<Issue> {
    if item.fields.state == "Removed" {
        return None;
    }
    Some(Issue {
        id: item.id,
        title: item.fields.title,
        body: item.fields.description.unwrap_or_default(),
        column: item.fields.state,
        assignees: item
            .fields
            .assigned_to
            .into_iter()
            .map(|identity| identity.display_name)
            .collect(),
        labels: item
            .fields
            .tags
            .unwrap_or_default()
            .split(';')
            .map(str::trim)
            .filter(|tag| !tag.is_empty())
            .map(|tag| Label {
                name: tag.to_string(),
                color: None,
            })
            .collect(),
        url: format!(
            "{}/{}/_workitems/edit/{}",
            repo.organization, repo.project, item.id
        ),
    })
}

pub fn parse_work_items(json: &str, repo: &AzureRepo) -> Result<Vec<Issue>> {
    let items: Vec<WorkItem> = read(json)?;
    Ok(items
        .into_iter()
        .filter_map(|item| to_issue(item, repo))
        .collect())
}

pub fn parse_work_item(json: &str, repo: &AzureRepo) -> Result<Issue> {
    to_issue(read(json)?, repo).context("the work item was removed")
}

pub fn parse_work_item_detail(item: &str, comments: &str, repo: &AzureRepo) -> Result<IssueDetail> {
    let work_item: WorkItem = read(item)?;
    let comments: WorkItemComments = read(comments)?;
    let linked_mrs = work_item
        .relations
        .iter()
        .flatten()
        .filter(|relation| relation.rel == "ArtifactLink")
        .filter_map(|relation| relation.url.strip_prefix(PULL_REQUEST_LINK))
        .filter_map(|ids| ids.rsplit("%2F").next()?.parse().ok())
        .collect();
    Ok(IssueDetail {
        issue: to_issue(work_item, repo).context("the work item was removed")?,
        comments: comments
            .comments
            .into_iter()
            .map(|comment| Comment {
                author: comment.created_by.display_name,
                body: comment.text,
                created_at: comment.created_date,
            })
            .collect(),
        linked_mrs,
    })
}

fn branch_name(reference: String) -> String {
    reference
        .strip_prefix(HEADS)
        .map(str::to_string)
        .unwrap_or(reference)
}

fn to_merge_request(pr: PullRequestJson) -> MergeRequest {
    MergeRequest {
        number: pr.pull_request_id,
        title: pr.title,
        body: pr.description.unwrap_or_default(),
        author: pr.created_by.display_name,
        source_branch: branch_name(pr.source_ref_name),
        target_branch: branch_name(pr.target_ref_name),
        state: match pr.status {
            PrStatus::Completed => MrState::Merged,
            PrStatus::Abandoned => MrState::Closed,
            PrStatus::Active | PrStatus::NotSet | PrStatus::All => MrState::Open,
        },
        draft: pr.is_draft,
        pipeline: Pipeline::None,
        approved_by: pr
            .reviewers
            .into_iter()
            .filter(|reviewer| reviewer.vote >= APPROVED_VOTE)
            .map(|reviewer| reviewer.display_name)
            .collect(),
        unresolved_threads: 0,
        url: format!(
            "{}/pullrequest/{}",
            pr.repository.web_url, pr.pull_request_id
        ),
        has_conflicts: pr.merge_status == MergeStatus::Conflicts,
        from_fork: pr.fork_source.is_some(),
    }
}

pub fn parse_pull_requests(json: &str) -> Result<Vec<MergeRequest>> {
    let prs: Vec<PullRequestJson> = read(json)?;
    Ok(prs.into_iter().map(to_merge_request).collect())
}

pub fn parse_pipeline(json: &str) -> Result<Pipeline> {
    let policies: Vec<Policy> = read(json)?;
    let Some(build) = policies
        .into_iter()
        .find(|policy| policy.configuration.type_.display_name == BUILD_POLICY)
    else {
        return Ok(Pipeline::None);
    };
    Ok(match build.status {
        PolicyStatus::Queued => Pipeline::Pending,
        PolicyStatus::Running => Pipeline::Running,
        PolicyStatus::Approved => Pipeline::Passed,
        PolicyStatus::Rejected | PolicyStatus::Broken => Pipeline::Failed,
        PolicyStatus::NotApplicable => Pipeline::None,
    })
}

fn to_thread(thread: ThreadJson) -> Option<ReviewThread> {
    if thread.is_deleted
        || thread
            .comments
            .first()
            .is_none_or(|comment| comment.comment_type == CommentType::System)
    {
        return None;
    }
    let resolved = !matches!(
        thread.status,
        Some(ThreadStatus::Active | ThreadStatus::Pending)
    );
    let (path, line, side) = match thread.thread_context {
        Some(context) => {
            let path = context.file_path.trim_start_matches('/').to_string();
            match (context.right_file_start, context.left_file_start) {
                (Some(right), _) => (Some(path), Some(right.line), DiffSide::New),
                (None, Some(left)) => (Some(path), Some(left.line), DiffSide::Old),
                (None, None) => (Some(path), None, DiffSide::New),
            }
        }
        None => (None, None, DiffSide::New),
    };
    Some(ReviewThread {
        id: thread.id.to_string(),
        path,
        line,
        side,
        resolved,
        comments: thread
            .comments
            .into_iter()
            .filter(|comment| comment.comment_type != CommentType::System)
            .map(|comment| Comment {
                author: comment.author.display_name,
                body: comment.content,
                created_at: comment.published_date,
            })
            .collect(),
    })
}

pub fn parse_threads(json: &str) -> Result<Vec<ReviewThread>> {
    let threads: Threads = read(json)?;
    Ok(threads.value.into_iter().filter_map(to_thread).collect())
}

fn scoped(mut args: Vec<String>, repo: &AzureRepo, with_project: bool) -> Vec<String> {
    args.extend(owned(&["--org", &repo.organization]));
    if with_project {
        args.extend(owned(&["--project", &repo.project]));
    }
    args.extend(owned(&["--output", "json"]));
    args
}

pub fn wiql() -> String {
    format!(
        "SELECT [System.Id], [System.Title], [System.State], [System.AssignedTo], \
         [System.Tags], [System.Description] FROM WorkItems \
         WHERE [System.TeamProject] = @project AND [System.State] <> 'Removed' \
         AND ([System.State] NOT IN ('Closed', 'Done', 'Completed') \
         OR [Microsoft.VSTS.Common.ClosedDate] >= @today - {RECENT_DAYS}) \
         ORDER BY [System.ChangedDate] DESC"
    )
}

pub fn create_issue_args(repo: &AzureRepo, title: &str, body: &str) -> Vec<String> {
    scoped(
        owned(&[
            "boards",
            "work-item",
            "create",
            "--type",
            NEW_WORK_ITEM_TYPE,
            "--title",
            title,
            "--description",
            body,
        ]),
        repo,
        true,
    )
}

pub fn move_issue_args(
    repo: &AzureRepo,
    id: u64,
    columns: &[String],
    to: BoardMove,
) -> Option<Vec<String>> {
    let state = matching_column(columns, to)?;
    Some(scoped(
        owned(&[
            "boards",
            "work-item",
            "update",
            "--id",
            &id.to_string(),
            "--state",
            state,
        ]),
        repo,
        false,
    ))
}

pub fn assign_args(repo: &AzureRepo, id: u64, user: &str) -> Vec<String> {
    scoped(
        owned(&[
            "boards",
            "work-item",
            "update",
            "--id",
            &id.to_string(),
            "--assigned-to",
            user,
        ]),
        repo,
        false,
    )
}

pub fn mark_ready_args(repo: &AzureRepo, number: u64) -> Vec<String> {
    scoped(
        owned(&[
            "repos",
            "pr",
            "update",
            "--id",
            &number.to_string(),
            "--draft",
            "false",
        ]),
        repo,
        false,
    )
}

fn threads_route(repo: &AzureRepo, number: u64) -> Vec<String> {
    owned(&[
        "devops",
        "invoke",
        "--area",
        "git",
        "--resource",
        "pullRequestThreads",
        "--route-parameters",
        &format!("project={}", repo.project),
        &format!("repositoryId={}", repo.repository),
        &format!("pullRequestId={number}"),
        "--api-version",
        API_VERSION,
    ])
}

pub fn post_thread_args(repo: &AzureRepo, number: u64, file: &str) -> Vec<String> {
    let mut args = threads_route(repo, number);
    args.extend(owned(&["--http-method", "POST", "--in-file", file]));
    scoped(args, repo, false)
}

fn failed_thread_outcome(
    posted: usize,
    total: usize,
    error: anyhow::Error,
) -> Result<ReviewOutcome> {
    if posted == 0 {
        return Err(error);
    }
    Ok(ReviewOutcome::PostedVerdictFailed(format!(
        "only {posted} of {total} comments posted; the vote was not set: {error:#}"
    )))
}

pub fn thread_bodies(body: &str, comments: &[DraftComment]) -> Vec<Value> {
    let thread = |content: &str| {
        json!({
            "comments": [{ "parentCommentId": 0, "content": content, "commentType": 1 }],
            "status": 1,
        })
    };
    let general = (!body.trim().is_empty()).then(|| thread(body));
    let positioned = comments.iter().map(|comment| {
        let (start, end) = match comment.side {
            DiffSide::Old => ("leftFileStart", "leftFileEnd"),
            DiffSide::New => ("rightFileStart", "rightFileEnd"),
        };
        let position = json!({ "line": comment.line, "offset": 1 });
        let mut value = thread(&comment.body);
        value["threadContext"] = json!({
            "filePath": format!("/{}", comment.path),
            start: position,
            end: position,
        });
        value
    });
    general.into_iter().chain(positioned).collect()
}

pub fn vote_args(repo: &AzureRepo, number: u64, verdict: ReviewVerdict) -> Vec<String> {
    let vote = match verdict {
        ReviewVerdict::Approve => "approve",
        ReviewVerdict::RequestChanges => "reject",
        ReviewVerdict::Comment => "reset",
    };
    scoped(
        owned(&[
            "repos",
            "pr",
            "set-vote",
            "--id",
            &number.to_string(),
            "--vote",
            vote,
        ]),
        repo,
        false,
    )
}

fn open_filters() -> [&'static str; 2] {
    ["--status", "active"]
}

impl Azure {
    pub fn new(repo: PathBuf) -> Self {
        Self { repo }
    }

    fn remote(&self) -> Result<AzureRepo> {
        parse_azure_remote(&origin(&self.repo)?)
    }

    fn az(&self, args: &[String]) -> Result<String> {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        cli::run("az", &args, &self.repo)
    }

    fn me(&self) -> Result<String> {
        let user = self.az(&owned(&[
            "account",
            "show",
            "--query",
            "user.name",
            "--output",
            "tsv",
        ]))?;
        Ok(user.trim().to_string())
    }

    fn pull_requests(&self, repo: &AzureRepo, filters: &[&str]) -> Result<Vec<MergeRequest>> {
        let mut args = owned(&["repos", "pr", "list", "--repository", &repo.repository]);
        args.extend(owned(filters));
        parse_pull_requests(&self.az(&scoped(args, repo, true))?)
    }

    fn with_review_state(&self, repo: &AzureRepo, mut mr: MergeRequest) -> Result<MergeRequest> {
        let policies = self.az(&scoped(
            owned(&[
                "repos",
                "pr",
                "policy",
                "list",
                "--id",
                &mr.number.to_string(),
            ]),
            repo,
            false,
        ))?;
        mr.pipeline = parse_pipeline(&policies)?;
        mr.unresolved_threads = self
            .threads(mr.number)?
            .iter()
            .filter(|thread| !thread.resolved)
            .count();
        Ok(mr)
    }
}

impl Provider for Azure {
    fn kind(&self) -> ProviderKind {
        ProviderKind::Azure
    }

    fn board(&self) -> Result<Board> {
        let repo = self.remote()?;
        let args = scoped(owned(&["boards", "query", "--wiql", &wiql()]), &repo, true);
        let issues = parse_work_items(&self.az(&args)?, &repo)?;
        Ok(Board {
            columns: board_columns(&issues),
            issues,
        })
    }

    fn issue(&self, id: u64) -> Result<IssueDetail> {
        let repo = self.remote()?;
        let id_text = id.to_string();
        let item = self.az(&scoped(
            owned(&[
                "boards",
                "work-item",
                "show",
                "--id",
                &id_text,
                "--expand",
                "all",
            ]),
            &repo,
            false,
        ))?;
        let comments = self.az(&scoped(
            owned(&[
                "devops",
                "invoke",
                "--area",
                "wit",
                "--resource",
                "comments",
                "--route-parameters",
                &format!("project={}", repo.project),
                &format!("workItemId={id}"),
                "--api-version",
                COMMENTS_API_VERSION,
            ]),
            &repo,
            false,
        ))?;
        parse_work_item_detail(&item, &comments, &repo)
    }

    fn create_issue(&self, title: &str, body: &str) -> Result<Issue> {
        let repo = self.remote()?;
        parse_work_item(&self.az(&create_issue_args(&repo, title, body))?, &repo)
    }

    fn move_issue(&self, id: u64, to: BoardMove) -> Result<()> {
        let repo = self.remote()?;
        let board = self.board()?;
        let Some(args) = move_issue_args(&repo, id, &board.columns, to) else {
            log::info!(
                "not moving work item #{id}: no board state fits {}",
                to.title()
            );
            return Ok(());
        };
        self.az(&args).map(drop)
    }

    fn assign_to_me(&self, id: u64) -> Result<()> {
        let repo = self.remote()?;
        self.az(&assign_args(&repo, id, &self.me()?)).map(drop)
    }

    fn mark_ready(&self, number: u64) -> Result<()> {
        self.az(&mark_ready_args(&self.remote()?, number)).map(drop)
    }

    fn merge_requests(&self) -> Result<Vec<MergeRequest>> {
        let repo = self.remote()?;
        self.pull_requests(&repo, &open_filters())?
            .into_iter()
            .map(|mr| self.with_review_state(&repo, mr))
            .collect()
    }

    fn recently_merged(&self) -> Result<Vec<MergeRequest>> {
        let repo = self.remote()?;
        let me = self.me()?;
        self.pull_requests(
            &repo,
            &[
                "--status",
                "completed",
                "--creator",
                &me,
                "--top",
                MERGED_LIMIT,
            ],
        )
    }

    fn merge_request_for_branch(&self, branch: &str) -> Result<Option<MergeRequest>> {
        let repo = self.remote()?;
        Ok(self
            .pull_requests(
                &repo,
                &["--status", "all", "--source-branch", branch, "--top", "1"],
            )?
            .into_iter()
            .next())
    }

    fn diff(&self, number: u64) -> Result<String> {
        let repo = self.remote()?;
        let pr = self.az(&scoped(
            owned(&["repos", "pr", "show", "--id", &number.to_string()]),
            &repo,
            false,
        ))?;
        let pr: PullRequestCommits = read(&pr)?;
        check_branch_name(&pr.source_ref_name)?;
        check_branch_name(&pr.target_ref_name)?;
        let git = Repo::new(self.repo.clone());
        git.git(&["fetch", "origin", &pr.source_ref_name, &pr.target_ref_name])?;
        let range = format!(
            "{}...{}",
            pr.last_merge_target_commit.commit_id, pr.last_merge_source_commit.commit_id
        );
        git.git(&["diff", "--no-color", "--no-ext-diff", &range])
    }

    fn threads(&self, number: u64) -> Result<Vec<ReviewThread>> {
        let repo = self.remote()?;
        parse_threads(&self.az(&scoped(threads_route(&repo, number), &repo, false))?)
    }

    fn submit_review(
        &self,
        number: u64,
        verdict: ReviewVerdict,
        body: &str,
        comments: &[DraftComment],
    ) -> Result<ReviewOutcome> {
        let repo = self.remote()?;
        let file = std::env::temp_dir().join(format!("rcs-thread-{}.json", uuid::Uuid::new_v4()));
        let file_text = file.to_string_lossy().into_owned();
        let threads = thread_bodies(body, comments);
        let total = threads.len();
        for (index, thread) in threads.into_iter().enumerate() {
            std::fs::write(&file, thread.to_string())
                .with_context(|| format!("write {}", file.display()))?;
            let posted = self.az(&post_thread_args(&repo, number, &file_text));
            std::fs::remove_file(&file).with_context(|| format!("delete {}", file.display()))?;
            if let Err(error) = posted {
                return failed_thread_outcome(index, total, error);
            }
        }
        let vote = self.az(&vote_args(&repo, number, verdict)).map(drop);
        verdict_outcome(total > 0, vote)
    }

    fn head_ref(&self, number: u64) -> String {
        format!("pull/{number}/merge")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture(name: &str) -> String {
        crate::provider::fixture("azure", name)
    }

    fn repo() -> AzureRepo {
        AzureRepo {
            organization: "https://dev.azure.com/acme".to_string(),
            project: "Shop".to_string(),
            repository: "shop".to_string(),
        }
    }

    #[test]
    fn https_remotes_give_organization_project_and_repository() {
        assert_eq!(
            parse_azure_remote("https://acme@dev.azure.com/acme/Shop/_git/shop").unwrap(),
            repo()
        );
    }

    #[test]
    fn ssh_remotes_give_organization_project_and_repository() {
        assert_eq!(
            parse_azure_remote("git@ssh.dev.azure.com:v3/acme/Shop/shop").unwrap(),
            repo()
        );
    }

    #[test]
    fn visualstudio_remotes_keep_their_host_as_organization() {
        let parsed =
            parse_azure_remote("https://acme.visualstudio.com/My%20Shop/_git/shop").unwrap();

        assert_eq!(parsed.organization, "https://acme.visualstudio.com");
        assert_eq!(parsed.project, "My Shop");
        assert_eq!(parsed.repository, "shop");
    }

    #[test]
    fn the_raw_work_item_state_is_the_column_and_removed_is_hidden() {
        let issues = parse_work_items(&fixture("work_items.json"), &repo()).unwrap();

        let columns: Vec<_> = issues
            .iter()
            .map(|issue| (issue.id, issue.column.as_str()))
            .collect();
        assert_eq!(
            columns,
            [
                (12, "Active"),
                (13, "New"),
                (14, "Resolved"),
                (15, "Closed"),
            ]
        );
        let labels: Vec<_> = issues[0]
            .labels
            .iter()
            .map(|label| (label.name.as_str(), label.color.as_deref()))
            .collect();
        assert_eq!(labels, [("shop", None), ("frontend", None)]);
        assert_eq!(issues[0].assignees, ["Alice Example"]);
        assert_eq!(
            issues[0].url,
            "https://dev.azure.com/acme/Shop/_workitems/edit/12"
        );
        assert!(issues[1].labels.is_empty());
    }

    fn issue_in(column: &str) -> Issue {
        Issue {
            id: 1,
            title: String::new(),
            body: String::new(),
            column: column.to_string(),
            assignees: Vec::new(),
            labels: Vec::new(),
            url: String::new(),
        }
    }

    fn columns_of(states: &[&str]) -> Vec<String> {
        let issues: Vec<_> = states.iter().map(|state| issue_in(state)).collect();
        board_columns(&issues)
    }

    #[test]
    fn columns_run_from_new_to_resolved_in_state_rank_order() {
        assert_eq!(
            columns_of(&["Resolved", "New", "Active", "New"]),
            ["New", "Active", "Resolved"]
        );
    }

    #[test]
    fn unknown_states_sit_before_the_closed_group_in_first_seen_order() {
        assert_eq!(
            columns_of(&["Closed", "Review", "New", "Blocked", "Done"]),
            ["New", "Review", "Blocked", "Closed", "Done"]
        );
    }

    #[test]
    fn work_item_detail_has_comments_and_linked_pull_requests() {
        let detail = parse_work_item_detail(
            &fixture("work_item.json"),
            &fixture("comments.json"),
            &repo(),
        )
        .unwrap();

        assert_eq!(detail.issue.id, 12);
        assert_eq!(detail.linked_mrs, [42]);
        assert_eq!(
            detail.comments,
            [Comment {
                author: "Bob Example".to_string(),
                body: "Should the cart survive a logout?".to_string(),
                created_at: "2026-11-20T09:00:00.000Z".to_string(),
            }]
        );
    }

    #[test]
    fn the_open_filters_list_every_active_pull_request() {
        assert_eq!(open_filters(), ["--status", "active"]);
    }

    #[test]
    fn a_pull_request_with_merge_conflicts_is_flagged() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert!(prs[0].has_conflicts);
    }

    #[test]
    fn a_pull_request_with_a_clean_merge_has_no_conflicts() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert!(!prs[1].has_conflicts);
    }

    #[test]
    fn a_pull_request_from_a_fork_is_flagged() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert!(prs[0].from_fork);
        assert!(!prs[1].from_fork);
    }

    #[test]
    fn a_queued_merge_status_has_no_conflicts() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert_eq!(prs[2].number, 40);
        assert!(!prs[2].has_conflicts);
    }

    #[test]
    fn a_pull_request_without_a_merge_status_has_no_conflicts() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert_eq!(prs[3].number, 39);
        assert!(!prs[3].has_conflicts);
    }

    #[test]
    fn pull_requests_list_branches_state_and_approvers() {
        let prs = parse_pull_requests(&fixture("prs.json")).unwrap();

        assert_eq!(prs[0].number, 42);
        assert_eq!(prs[0].source_branch, "feat/12-add-cart");
        assert_eq!(prs[0].target_branch, "main");
        assert_eq!(prs[0].state, MrState::Open);
        assert_eq!(prs[0].approved_by, ["Bob Example", "Carol Example"]);
        assert_eq!(
            prs[0].url,
            "https://dev.azure.com/acme/Shop/_git/shop/pullrequest/42"
        );
        assert_eq!(prs[1].state, MrState::Merged);
        assert!(prs[1].draft);
        assert_eq!(prs[1].body, "");
    }

    #[test]
    fn the_build_policy_gives_the_pipeline_state() {
        assert_eq!(
            parse_pipeline(&fixture("policies.json")).unwrap(),
            Pipeline::Running
        );
        assert_eq!(parse_pipeline("[]").unwrap(), Pipeline::None);
    }

    #[test]
    fn threads_skip_system_threads_and_read_file_positions() {
        let threads = parse_threads(&fixture("threads.json")).unwrap();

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
                (Some("src/cart.rs"), Some(40), DiffSide::New, false),
                (Some("src/old.rs"), Some(12), DiffSide::Old, true),
                (None, None, DiffSide::New, false),
            ]
        );
        assert_eq!(threads[0].comments.len(), 2);
        assert_eq!(threads[0].id, "7");
    }

    fn states(names: &[&str]) -> Vec<String> {
        names.iter().map(|name| name.to_string()).collect()
    }

    #[test]
    fn a_board_without_a_fitting_state_gets_no_move() {
        let columns = states(&["New", "Approved", "Committed", "Done"]);

        assert_eq!(
            move_issue_args(&repo(), 12, &columns, BoardMove::InProgress),
            None
        );
        assert_eq!(
            move_issue_args(&repo(), 12, &columns, BoardMove::ReadyToReview),
            None
        );
    }

    #[test]
    fn moving_in_progress_on_a_basic_board_sets_the_doing_state() {
        let columns = states(&["To Do", "Doing", "Done"]);

        let args = move_issue_args(&repo(), 12, &columns, BoardMove::InProgress).unwrap();

        assert_eq!(args[5..7], ["--state", "Doing"]);
    }

    #[test]
    fn moving_ready_to_review_on_an_agile_board_sets_the_resolved_state() {
        let columns = states(&["New", "Active", "Resolved", "Closed"]);

        assert_eq!(
            move_issue_args(&repo(), 12, &columns, BoardMove::ReadyToReview).unwrap(),
            [
                "boards",
                "work-item",
                "update",
                "--id",
                "12",
                "--state",
                "Resolved",
                "--org",
                "https://dev.azure.com/acme",
                "--output",
                "json"
            ]
        );
    }

    #[test]
    fn creating_makes_a_task_in_the_project() {
        assert_eq!(
            create_issue_args(&repo(), "Add cart", "Body"),
            [
                "boards",
                "work-item",
                "create",
                "--type",
                "Task",
                "--title",
                "Add cart",
                "--description",
                "Body",
                "--org",
                "https://dev.azure.com/acme",
                "--project",
                "Shop",
                "--output",
                "json"
            ]
        );
    }

    #[test]
    fn mark_ready_publishes_the_draft_pull_request() {
        assert_eq!(
            mark_ready_args(&repo(), 12),
            [
                "repos",
                "pr",
                "update",
                "--id",
                "12",
                "--draft",
                "false",
                "--org",
                &repo().organization,
                "--output",
                "json"
            ]
        );
    }

    #[test]
    fn assigning_sets_the_assigned_user() {
        let args = assign_args(&repo(), 12, "alice@example.com");
        assert_eq!(args[5..7], ["--assigned-to", "alice@example.com"]);
    }

    #[test]
    fn review_threads_carry_body_and_file_positions() {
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

        let bodies = thread_bodies("Please fix.", &comments);

        let comment =
            |content: &str| json!([{ "parentCommentId": 0, "content": content, "commentType": 1 }]);
        assert_eq!(
            bodies,
            [
                json!({ "comments": comment("Please fix."), "status": 1 }),
                json!({ "comments": comment("Rename."), "status": 1, "threadContext": {
                    "filePath": "/src/a.rs",
                    "rightFileStart": { "line": 3, "offset": 1 },
                    "rightFileEnd": { "line": 3, "offset": 1 } } }),
                json!({ "comments": comment("Why removed?"), "status": 1, "threadContext": {
                    "filePath": "/src/b.rs",
                    "leftFileStart": { "line": 9, "offset": 1 },
                    "leftFileEnd": { "line": 9, "offset": 1 } } }),
            ]
        );
    }

    #[test]
    fn posting_a_thread_invokes_the_threads_api_with_the_file() {
        assert_eq!(
            post_thread_args(&repo(), 42, "/tmp/t.json"),
            [
                "devops",
                "invoke",
                "--area",
                "git",
                "--resource",
                "pullRequestThreads",
                "--route-parameters",
                "project=Shop",
                "repositoryId=shop",
                "pullRequestId=42",
                "--api-version",
                "7.1",
                "--http-method",
                "POST",
                "--in-file",
                "/tmp/t.json",
                "--org",
                "https://dev.azure.com/acme",
                "--output",
                "json"
            ]
        );
    }

    #[test]
    fn a_failed_thread_after_posted_ones_is_a_partial_success_without_a_vote() {
        let outcome = failed_thread_outcome(2, 5, anyhow::anyhow!("az failed")).unwrap();

        assert_eq!(
            outcome,
            ReviewOutcome::PostedVerdictFailed(
                "only 2 of 5 comments posted; the vote was not set: az failed".to_string()
            )
        );
    }

    #[test]
    fn a_failed_first_thread_is_an_error() {
        let error = failed_thread_outcome(0, 5, anyhow::anyhow!("az failed")).unwrap_err();

        assert_eq!(error.to_string(), "az failed");
    }

    #[test]
    fn verdicts_map_to_votes() {
        let vote = |verdict| vote_args(&repo(), 42, verdict)[6].clone();
        assert_eq!(vote(ReviewVerdict::Approve), "approve");
        assert_eq!(vote(ReviewVerdict::RequestChanges), "reject");
        assert_eq!(vote(ReviewVerdict::Comment), "reset");
    }

    #[test]
    fn the_query_keeps_recently_closed_items() {
        assert!(wiql().contains("[Microsoft.VSTS.Common.ClosedDate] >= @today - 14"));
    }

    #[test]
    fn the_query_treats_done_and_completed_like_closed() {
        assert!(
            wiql().contains(
                "([System.State] NOT IN ('Closed', 'Done', 'Completed') \
                 OR [Microsoft.VSTS.Common.ClosedDate] >= @today - 14)"
            ),
            "{}",
            wiql()
        );
    }

    #[test]
    fn head_ref_is_the_pull_merge_ref() {
        assert_eq!(Azure::new(PathBuf::new()).head_ref(42), "pull/42/merge");
    }
}
