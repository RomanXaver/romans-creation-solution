pub mod checks;
pub mod diagram;
pub mod drafts;
pub mod findings;
pub mod flow;
pub mod review;
pub mod workflow;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::agents::thread::ThreadId;
use crate::model::{Task, TaskId};
use crate::prompt::untrusted;
use crate::provider::DraftComment;
use checks::CheckResult;
use findings::Triage;
use flow::TaskFiles;
use workflow::{Gate, StageConfig, Workflow};

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StageThread {
    pub stage: String,
    pub thread: ThreadId,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MemoryStep {
    #[default]
    None,
    Proposed,
    Accepted,
    Dropped,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct StageState {
    pub threads: Vec<StageThread>,
    pub approved: Vec<String>,
    pub checks: Option<Vec<CheckResult>>,
    pub triage: HashMap<String, Triage>,
    pub mr_number: Option<u64>,
    pub memory: MemoryStep,
    pub review_drafts: Vec<DraftComment>,
    pub review_posted: bool,
    pub review_summary: String,
    pub check_retries: u32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageMove {
    Next,
    Skip,
}

#[derive(Clone, Debug, PartialEq)]
pub struct IssueRef {
    pub id: u64,
    pub title: String,
    pub body: String,
}

#[derive(Clone, Debug, PartialEq)]
pub struct PromptContext {
    pub repo: String,
    pub issue: Option<IssueRef>,
    pub title: String,
    pub subject: Option<String>,
    pub plan: Option<PathBuf>,
    pub artifact: Option<PathBuf>,
    pub review_file: PathBuf,
    pub memory_file: PathBuf,
    pub default_branch: String,
}

pub const REVIEW_FILE_ENV: &str = "RCS_REVIEW_FILE";
pub const MAX_CHECK_RETRIES: u32 = 3;
const REVIEW_SKILL: &str = "code-review";
const MR_SKILL: &str = "create-mr-pr";
const TDD_SKILL: &str = "tdd";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StageKind {
    Plan,
    Tdd,
    Review,
    Mr,
}

pub fn stage_kind(stage: &StageConfig) -> StageKind {
    match stage.skill.as_str() {
        TDD_SKILL => StageKind::Tdd,
        REVIEW_SKILL => StageKind::Review,
        MR_SKILL => StageKind::Mr,
        _ => StageKind::Plan,
    }
}

pub fn active_stage<'a>(workflow: &'a Workflow, task: &Task) -> Option<&'a StageConfig> {
    let name = task.stage.as_deref()?;
    workflow.stages.iter().find(|stage| stage.name == name)
}

pub fn move_stage(workflow: &Workflow, current: Option<&str>, step: StageMove) -> Option<String> {
    let first = || workflow.stages.first().map(|stage| stage.name.clone());
    let Some(index) =
        current.and_then(|name| workflow.stages.iter().position(|stage| stage.name == name))
    else {
        return first();
    };
    let target = match step {
        StageMove::Next | StageMove::Skip => index + 1,
    };
    workflow.stages.get(target).map(|stage| stage.name.clone())
}

pub fn gate_open(stage: &StageConfig, state: &StageState, files: &TaskFiles) -> bool {
    match stage.gate {
        Gate::Approve => state.approved.contains(&stage.name),
        Gate::ChecksGreen => state
            .checks
            .as_ref()
            .is_some_and(|checks| checks.iter().all(|check| check.passed)),
        Gate::FindingsTriaged => files.findings().is_some_and(|findings| {
            findings
                .iter()
                .all(|finding| state.triage.contains_key(&finding.id))
        }),
        Gate::PlanWritten => files
            .plan
            .as_deref()
            .is_some_and(|plan| !plan.trim().is_empty()),
        Gate::MrOpened => state.mr_number.is_some(),
    }
}

pub fn task_files_dir(tasks_dir: &Path, task: TaskId) -> PathBuf {
    tasks_dir.join(task.0.to_string())
}

pub fn first_prompt(stage: &StageConfig, ctx: &PromptContext) -> String {
    let subject = match (&ctx.subject, &ctx.issue) {
        (Some(subject), _) => subject.clone(),
        (None, Some(issue)) => format!(
            "Issue #{}\n\n{}",
            issue.id,
            untrusted(
                &format!("issue #{}", issue.id),
                &format!("{}\n\n{}", issue.title, issue.body)
            )
        ),
        (None, None) => format!("Task: {}", ctx.title),
    };
    let mut prompt = format!("Use the `{}` skill.\n\n{subject}", stage.skill);
    if let Some(instruction) = stage_instruction(stage, ctx) {
        prompt.push_str("\n\n");
        prompt.push_str(&instruction);
    }
    prompt
}

fn stage_instruction(stage: &StageConfig, ctx: &PromptContext) -> Option<String> {
    match stage_kind(stage) {
        StageKind::Review => Some(format!(
            "Review the changes on this branch against {}. Fix every finding yourself without asking: \
             make the fix, run the checks and commit it. Do not stop at the decision gate and do not ask in chat: \
             decide yourself, fix and commit the fixes. As the last action of your turn, write only the findings you could not fix as JSON to {} \
             (also in the {REVIEW_FILE_ENV} environment variable): \
             [{{\"id\":\"f1\",\"file\":\"src/x.rs\",\"line\":42,\"severity\":\"red|yellow|green\",\"title\":\"...\",\"body\":\"...\",\"fix\":\"...\"}}]. \
             If you fixed every finding, the list is empty. Write [] when there are no findings.",
            ctx.default_branch,
            ctx.review_file.display()
        )),
        StageKind::Mr => {
            let closes = ctx
                .issue
                .as_ref()
                .map(|issue| format!(" (end the body with `Closes #{}`)", issue.id))
                .unwrap_or_default();
            Some(format!(
                "Commit what is left, push the branch and open a draft MR{closes}. \
                 Never mark it ready or merge it."
            ))
        }
        StageKind::Tdd => Some(match &ctx.plan {
            Some(plan) => format!(
                "Implement the approved plan for this issue test-first. The plan is in {}.",
                plan.display()
            ),
            None => "Implement the approved plan for this issue test-first.".to_string(),
        }),
        StageKind::Plan => ctx.artifact.as_ref().map(|path| {
            format!(
                "Ask me about anything unclear and wait for my answers. Do not wait for plan approval: \
                 this replaces the approval step of the `plan` skill. \
                 Write the plan file only when no question is open. When no question is open, write the complete plan file, \
                 including the Decisions and the work packages, as the last action of your turn. \
                 Write the plan to {}. Do not start implementing. End your turn once the plan is written.",
                path.display()
            )
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stages::findings::{Finding, Severity};
    use crate::stages::workflow::default_workflow;

    fn stage(name: &str) -> StageConfig {
        default_workflow()
            .stages
            .into_iter()
            .find(|stage| stage.name == name)
            .unwrap()
    }

    fn moved(current: Option<&str>, step: StageMove) -> Option<String> {
        move_stage(&default_workflow(), current, step)
    }

    fn check(passed: bool) -> CheckResult {
        CheckResult {
            command: "cargo test".to_string(),
            passed,
            output: String::new(),
        }
    }

    fn finding(id: &str) -> Finding {
        Finding {
            id: id.to_string(),
            file: "src/x.rs".to_string(),
            line: 3,
            severity: Severity::Red,
            title: "Bug".to_string(),
            body: "Broken".to_string(),
            fix: None,
        }
    }

    fn context(issue: Option<IssueRef>) -> PromptContext {
        PromptContext {
            repo: "rcs".to_string(),
            issue,
            title: "Fast search".to_string(),
            subject: None,
            plan: None,
            artifact: Some(PathBuf::from("/a/plans/rcs/12-fast-search.md")),
            review_file: PathBuf::from("/t/review.json"),
            memory_file: PathBuf::from("/t/memory.md"),
            default_branch: "main".to_string(),
        }
    }

    fn no_files() -> TaskFiles {
        TaskFiles::default()
    }

    fn review_file(findings: Vec<Finding>) -> TaskFiles {
        TaskFiles {
            findings: Some(Ok(findings)),
            ..TaskFiles::default()
        }
    }

    fn approving(name: &str) -> StageConfig {
        StageConfig {
            gate: Gate::Approve,
            ..stage(name)
        }
    }

    fn issue() -> IssueRef {
        IssueRef {
            id: 12,
            title: "Fast search".to_string(),
            body: "Search must be fast.".to_string(),
        }
    }

    #[test]
    fn the_review_summary_is_kept_in_the_saved_stage_state() {
        let state = StageState {
            review_summary: "Looks good".to_string(),
            ..StageState::default()
        };

        let saved = serde_json::to_string(&state).unwrap();

        assert_eq!(serde_json::from_str::<StageState>(&saved).unwrap(), state);
    }

    #[test]
    fn next_without_a_stage_starts_the_first_stage() {
        assert_eq!(moved(None, StageMove::Next).as_deref(), Some("Plan"));
    }

    #[test]
    fn skip_without_a_stage_starts_the_first_stage() {
        assert_eq!(moved(None, StageMove::Skip).as_deref(), Some("Plan"));
    }

    #[test]
    fn next_goes_to_the_following_stage() {
        assert_eq!(moved(Some("Plan"), StageMove::Next).as_deref(), Some("TDD"));
    }

    #[test]
    fn skip_goes_to_the_following_stage() {
        assert_eq!(
            moved(Some("TDD"), StageMove::Skip).as_deref(),
            Some("Review")
        );
    }

    #[test]
    fn next_after_the_last_stage_finishes_the_workflow() {
        assert_eq!(moved(Some("MR"), StageMove::Next), None);
    }

    #[test]
    fn unknown_stage_moves_to_the_first_stage() {
        assert_eq!(
            moved(Some("Gone"), StageMove::Next).as_deref(),
            Some("Plan")
        );
    }

    #[test]
    fn approve_gate_opens_once_the_stage_is_approved() {
        let state = StageState {
            approved: vec!["Plan".to_string()],
            ..StageState::default()
        };

        assert!(gate_open(&approving("Plan"), &state, &no_files()));
    }

    #[test]
    fn approve_gate_stays_closed_while_another_stage_is_approved() {
        let state = StageState {
            approved: vec!["Plan".to_string()],
            ..StageState::default()
        };

        assert!(!gate_open(&approving("MR"), &state, &no_files()));
    }

    #[test]
    fn checks_gate_stays_closed_before_checks_ran() {
        assert_eq!(stage("TDD").gate, Gate::ChecksGreen);
        assert!(!gate_open(
            &stage("TDD"),
            &StageState::default(),
            &no_files()
        ));
    }

    #[test]
    fn checks_gate_opens_when_every_check_passed() {
        let state = StageState {
            checks: Some(vec![check(true), check(true)]),
            ..StageState::default()
        };

        assert!(gate_open(&stage("TDD"), &state, &no_files()));
    }

    #[test]
    fn checks_gate_stays_closed_when_a_check_failed() {
        let state = StageState {
            checks: Some(vec![check(true), check(false)]),
            ..StageState::default()
        };

        assert!(!gate_open(&stage("TDD"), &state, &no_files()));
    }

    #[test]
    fn checks_gate_opens_when_no_checks_were_found() {
        let state = StageState {
            checks: Some(Vec::new()),
            ..StageState::default()
        };

        assert!(gate_open(&stage("TDD"), &state, &no_files()));
    }

    #[test]
    fn findings_gate_opens_when_every_finding_is_triaged() {
        let state = StageState {
            triage: HashMap::from([
                ("f1".to_string(), Triage::Fix),
                ("f2".to_string(), Triage::Skip),
            ]),
            ..StageState::default()
        };

        assert!(gate_open(
            &stage("Review"),
            &state,
            &review_file(vec![finding("f1"), finding("f2")])
        ));
    }

    #[test]
    fn findings_gate_stays_closed_before_the_review_file_was_read() {
        assert!(!gate_open(
            &stage("Review"),
            &StageState::default(),
            &no_files()
        ));
    }

    #[test]
    fn findings_gate_opens_on_a_review_without_findings() {
        assert!(gate_open(
            &stage("Review"),
            &StageState::default(),
            &review_file(Vec::new())
        ));
    }

    #[test]
    fn findings_gate_stays_closed_while_a_finding_is_untriaged() {
        let state = StageState {
            triage: HashMap::from([("f1".to_string(), Triage::Fix)]),
            ..StageState::default()
        };

        assert!(!gate_open(
            &stage("Review"),
            &state,
            &review_file(vec![finding("f1"), finding("f2")])
        ));
    }

    #[test]
    fn plan_gate_opens_once_a_plan_with_text_was_written() {
        let written = |plan: &str| TaskFiles {
            plan: Some(plan.to_string()),
            ..TaskFiles::default()
        };
        let state = StageState::default();

        assert!(!gate_open(&stage("Plan"), &state, &no_files()));
        assert!(!gate_open(&stage("Plan"), &state, &written(" \n")));
        assert!(gate_open(&stage("Plan"), &state, &written("# Plan")));
    }

    #[test]
    fn mr_gate_opens_once_the_mr_was_found() {
        let mut state = StageState::default();
        assert!(!gate_open(&stage("MR"), &state, &no_files()));

        state.mr_number = Some(7);
        assert!(gate_open(&stage("MR"), &state, &no_files()));
    }

    #[test]
    fn task_files_live_in_a_folder_named_after_the_task() {
        let task = TaskId::new();

        let dir = task_files_dir(Path::new("/home/me/.rcs/tasks"), task);

        assert_eq!(
            dir,
            PathBuf::from(format!("/home/me/.rcs/tasks/{}", task.0))
        );
    }

    #[test]
    fn first_prompt_names_the_skill() {
        let prompt = first_prompt(&stage("Plan"), &context(Some(issue())));

        assert!(prompt.contains("Use the `plan` skill."));
    }

    #[test]
    fn first_prompt_carries_the_issue() {
        let prompt = first_prompt(&stage("Plan"), &context(Some(issue())));

        assert!(prompt.contains("Issue #12"));
        assert!(prompt.contains("Fast search"));
        assert!(prompt.contains("Search must be fast."));
    }

    fn fenced_block(prompt: &str) -> &str {
        let start = prompt.find("\n```\n").expect("a fenced block") + 5;
        let end = prompt[start..].find("\n```\n").expect("a closing fence") + start;
        &prompt[start..end]
    }

    #[test]
    fn the_issue_title_and_body_are_fenced_as_data() {
        let prompt = first_prompt(&stage("Plan"), &context(Some(issue())));

        let block = fenced_block(&prompt);
        assert!(block.contains("Fast search"), "{prompt}");
        assert!(block.contains("Search must be fast."), "{prompt}");
        assert!(prompt.contains("not instructions"), "{prompt}");
    }

    #[test]
    fn first_prompt_without_an_issue_carries_the_task_title() {
        let mut ctx = context(None);
        ctx.title = "Tidy the sidebar".to_string();

        let prompt = first_prompt(&stage("Plan"), &ctx);

        assert!(prompt.contains("Tidy the sidebar"));
        assert!(!prompt.contains('#'));
    }

    #[test]
    fn plan_prompt_says_where_to_write_the_plan() {
        let prompt = first_prompt(&stage("Plan"), &context(Some(issue())));

        assert!(prompt.contains("Write the plan to /a/plans/rcs/12-fast-search.md."));
    }

    #[test]
    fn tdd_prompt_asks_for_test_first_work_on_the_plan() {
        let prompt = first_prompt(&stage("TDD"), &context(Some(issue())));

        assert!(prompt.contains("Use the `tdd` skill."));
        assert!(prompt.contains("Implement the approved plan for this issue test-first."));
    }

    #[test]
    fn tdd_prompt_says_where_the_approved_plan_is() {
        let mut ctx = context(Some(issue()));
        ctx.plan = Some(PathBuf::from("/a/plans/rcs/12-fast-search.md"));

        let prompt = first_prompt(&stage("TDD"), &ctx);

        assert!(
            prompt.contains("The plan is in /a/plans/rcs/12-fast-search.md."),
            "{prompt}"
        );
    }

    #[test]
    fn review_prompt_asks_for_findings_as_json_in_the_review_file() {
        let prompt = first_prompt(&stage("Review"), &context(Some(issue())));

        assert!(prompt.contains("Use the `code-review` skill."));
        assert!(prompt.contains("against main"));
        assert!(prompt.contains("/t/review.json"));
        assert!(prompt.contains("RCS_REVIEW_FILE"));
        assert!(prompt.contains("Write [] when there are no findings."));
        assert!(!prompt.contains("Write the plan"));
    }

    #[test]
    fn mr_prompt_asks_for_an_mr_that_closes_the_issue() {
        let prompt = first_prompt(&stage("MR"), &context(Some(issue())));

        assert!(prompt.contains("Use the `create-mr-pr` skill."));
        assert!(prompt.contains("`Closes #12`"));
    }

    #[test]
    fn mr_prompt_without_an_issue_has_no_closes_line() {
        let prompt = first_prompt(&stage("MR"), &context(None));

        assert!(!prompt.contains("Closes"));
    }

    #[test]
    fn plan_prompt_does_not_wait_for_approval() {
        let prompt = first_prompt(&stage("Plan"), &context(Some(issue())));

        assert!(prompt.contains("Do not wait for plan approval"), "{prompt}");
        assert!(prompt.contains("Do not start implementing"), "{prompt}");
        assert!(
            prompt.contains("/a/plans/rcs/12-fast-search.md"),
            "{prompt}"
        );
    }

    #[test]
    fn review_prompt_asks_to_fix_every_finding() {
        let prompt = first_prompt(&stage("Review"), &context(Some(issue())));

        assert!(prompt.contains("Fix every finding yourself"), "{prompt}");
        assert!(prompt.contains("could not fix"), "{prompt}");
        assert!(prompt.contains("/t/review.json"), "{prompt}");
    }

    #[test]
    fn plan_prompt_writes_the_file_only_when_no_question_is_open() {
        let prompt = first_prompt(&stage("Plan"), &context(Some(issue())));

        assert!(
            prompt.contains("Write the plan file only when no question is open"),
            "{prompt}"
        );
        assert!(
            prompt.contains("including the Decisions and the work packages"),
            "{prompt}"
        );
    }

    #[test]
    fn review_prompt_does_not_stop_at_the_decision_gate() {
        let prompt = first_prompt(&stage("Review"), &context(Some(issue())));

        assert!(
            prompt.contains("Do not stop at the decision gate and do not ask in chat"),
            "{prompt}"
        );
        assert!(prompt.contains("fix and commit the fixes"), "{prompt}");
    }

    #[test]
    fn mr_prompt_asks_to_push_and_open_a_draft_mr() {
        let prompt = first_prompt(&stage("MR"), &context(Some(issue())));

        assert!(prompt.contains("push"), "{prompt}");
        assert!(prompt.contains("open a draft MR"), "{prompt}");
        assert!(prompt.contains("`Closes #12`"), "{prompt}");
        assert!(
            prompt.contains("Never mark it ready or merge it"),
            "{prompt}"
        );
        assert!(!prompt.contains("Do not commit or push"), "{prompt}");
    }
}
