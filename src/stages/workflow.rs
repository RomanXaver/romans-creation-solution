use std::collections::HashSet;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::store;

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Gate {
    Approve,
    ChecksGreen,
    FindingsTriaged,
    PlanWritten,
    MrOpened,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct StageConfig {
    pub name: String,
    pub skill: String,
    #[serde(default = "default_agent")]
    pub agent: String,
    pub model: Option<String>,
    pub artifact: Option<String>,
    pub gate: Gate,
    #[serde(default)]
    pub fresh: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct Workflow {
    pub stages: Vec<StageConfig>,
}

#[derive(Deserialize)]
struct WorkflowFile {
    stages: Option<Vec<StageConfig>>,
}

fn default_agent() -> String {
    "claude".to_string()
}

fn stage(
    name: &str,
    skill: &str,
    model: &str,
    artifact: Option<&str>,
    gate: Gate,
    fresh: bool,
) -> StageConfig {
    StageConfig {
        name: name.to_string(),
        skill: skill.to_string(),
        agent: default_agent(),
        model: Some(model.to_string()),
        artifact: artifact.map(str::to_string),
        gate,
        fresh,
    }
}

pub fn default_workflow() -> Workflow {
    Workflow {
        stages: vec![
            stage(
                "Plan",
                "plan",
                "fable",
                Some("plans/{repo}/{issue}.md"),
                Gate::PlanWritten,
                false,
            ),
            stage("TDD", "tdd", "opus", None, Gate::ChecksGreen, false),
            stage(
                "Review",
                "code-review",
                "opus",
                Some("plans/{repo}/{issue}.review.json"),
                Gate::FindingsTriaged,
                true,
            ),
            stage("MR", "create-mr-pr", "sonnet", None, Gate::MrOpened, false),
        ],
    }
}

pub fn load_workflow(path: &Path) -> Result<Workflow> {
    let Some(text) = store::read_optional(path)? else {
        return Ok(default_workflow());
    };
    let file: WorkflowFile =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    let Some(stages) = file.stages else {
        return Ok(default_workflow());
    };
    let stages = checked(stages).with_context(|| format!("check {}", path.display()))?;
    Ok(Workflow { stages })
}

fn checked(stages: Vec<StageConfig>) -> Result<Vec<StageConfig>> {
    if stages.is_empty() {
        bail!("the workflow has no stages");
    }
    let mut names = HashSet::new();
    for stage in &stages {
        if stage.name.trim().is_empty() {
            bail!("a stage has an empty name");
        }
        if !names.insert(stage.name.as_str()) {
            bail!("two stages are named {:?}", stage.name);
        }
    }
    Ok(stages
        .into_iter()
        .map(|stage| StageConfig {
            model: stage.model.filter(|model| !model.trim().is_empty()),
            ..stage
        })
        .collect())
}

pub fn artifact_path(
    agents_dir: &Path,
    stage: &StageConfig,
    repo: &str,
    issue_slug: &str,
) -> Option<PathBuf> {
    let artifact = stage.artifact.as_ref()?;
    Some(
        agents_dir.join(
            artifact
                .replace("{repo}", repo)
                .replace("{issue}", issue_slug),
        ),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stage_named<'a>(workflow: &'a Workflow, name: &str) -> &'a StageConfig {
        workflow
            .stages
            .iter()
            .find(|stage| stage.name == name)
            .unwrap()
    }

    #[test]
    fn default_workflow_runs_plan_tdd_review_mr_in_order() {
        let names: Vec<_> = default_workflow()
            .stages
            .into_iter()
            .map(|stage| stage.name)
            .collect();

        assert_eq!(names, ["Plan", "TDD", "Review", "MR"]);
    }

    #[test]
    fn default_plan_stage_moves_on_once_the_plan_is_written() {
        let workflow = default_workflow();
        let plan = stage_named(&workflow, "Plan");

        assert_eq!(plan.skill, "plan");
        assert_eq!(plan.agent, "claude");
        assert_eq!(plan.model.as_deref(), Some("fable"));
        assert_eq!(plan.artifact.as_deref(), Some("plans/{repo}/{issue}.md"));
        assert_eq!(plan.gate, Gate::PlanWritten);
    }

    #[test]
    fn default_tdd_stage_waits_for_green_checks() {
        let workflow = default_workflow();
        let tdd = stage_named(&workflow, "TDD");

        assert_eq!(tdd.skill, "tdd");
        assert_eq!(tdd.model.as_deref(), Some("opus"));
        assert_eq!(tdd.gate, Gate::ChecksGreen);
    }

    #[test]
    fn default_review_stage_runs_fresh_and_waits_for_triage() {
        let workflow = default_workflow();
        let review = stage_named(&workflow, "Review");

        assert_eq!(review.skill, "code-review");
        assert_eq!(review.model.as_deref(), Some("opus"));
        assert!(review.fresh);
        assert_eq!(
            review.artifact.as_deref(),
            Some("plans/{repo}/{issue}.review.json")
        );
        assert_eq!(review.gate, Gate::FindingsTriaged);
    }

    #[test]
    fn default_mr_stage_waits_until_the_mr_is_opened() {
        let workflow = default_workflow();
        let mr = stage_named(&workflow, "MR");

        assert_eq!(mr.skill, "create-mr-pr");
        assert_eq!(mr.model.as_deref(), Some("sonnet"));
        assert_eq!(mr.gate, Gate::MrOpened);
    }

    #[test]
    fn missing_workflow_file_gives_the_default_workflow() {
        let dir = tempfile::tempdir().unwrap();

        let workflow = load_workflow(&dir.path().join("workflow.toml")).unwrap();

        assert_eq!(workflow, default_workflow());
    }

    #[test]
    fn workflow_file_lists_its_own_stages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.toml");
        std::fs::write(
            &path,
            r#"
[[stages]]
name = "Build"
skill = "tdd"
agent = "codex"
model = "gpt"
gate = "checks_green"
fresh = true
"#,
        )
        .unwrap();

        let workflow = load_workflow(&path).unwrap();

        assert_eq!(
            workflow.stages,
            [StageConfig {
                name: "Build".to_string(),
                skill: "tdd".to_string(),
                agent: "codex".to_string(),
                model: Some("gpt".to_string()),
                artifact: None,
                gate: Gate::ChecksGreen,
                fresh: true,
            }]
        );
    }

    #[test]
    fn board_table_in_the_workflow_file_is_ignored() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.toml");
        std::fs::write(
            &path,
            r#"
[board]
columns = ["Todo", "Done"]

[[stages]]
name = "Plan"
skill = "plan"
gate = "approve"
"#,
        )
        .unwrap();

        let workflow = load_workflow(&path).unwrap();

        assert_eq!(workflow.stages.len(), 1);
        assert_eq!(workflow.stages[0].name, "Plan");
    }

    #[test]
    fn workflow_file_with_only_a_board_table_gives_the_default_stages() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.toml");
        std::fs::write(&path, "[board]\ncolumns = [\"Todo\"]\n").unwrap();

        let workflow = load_workflow(&path).unwrap();

        assert_eq!(workflow, default_workflow());
    }

    #[test]
    fn stage_without_agent_runs_on_claude() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.toml");
        std::fs::write(
            &path,
            "[[stages]]\nname = \"Plan\"\nskill = \"plan\"\ngate = \"approve\"\n",
        )
        .unwrap();

        let workflow = load_workflow(&path).unwrap();

        assert_eq!(workflow.stages[0].agent, "claude");
    }

    fn load_text(text: &str) -> Result<Workflow> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.toml");
        std::fs::write(&path, text).unwrap();
        load_workflow(&path)
    }

    const PLAN_STAGE: &str = "[[stages]]\nname = \"Plan\"\nskill = \"plan\"\ngate = \"approve\"\n";

    #[test]
    fn an_explicit_empty_stage_list_is_an_error() {
        let error = load_text("stages = []\n").unwrap_err();

        assert!(format!("{error:#}").contains("no stages"), "{error:#}");
    }

    #[test]
    fn two_stages_with_the_same_name_are_an_error() {
        let error = load_text(&PLAN_STAGE.repeat(2)).unwrap_err();

        assert!(format!("{error:#}").contains("\"Plan\""), "{error:#}");
    }

    #[test]
    fn a_stage_without_a_name_is_an_error() {
        let error = load_text("[[stages]]\nname = \" \"\nskill = \"plan\"\ngate = \"approve\"\n")
            .unwrap_err();

        assert!(format!("{error:#}").contains("empty name"), "{error:#}");
    }

    #[test]
    fn an_empty_model_means_the_agent_default() {
        let workflow = load_text(&format!("{PLAN_STAGE}model = \"\"\n")).unwrap();

        assert_eq!(workflow.stages[0].model, None);
    }

    #[test]
    fn broken_workflow_file_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workflow.toml");
        std::fs::write(&path, "[[stages]]\nname = \"Plan\"\ngate = \"maybe\"\n").unwrap();

        let error = load_workflow(&path).unwrap_err();

        assert!(format!("{error:#}").contains(&path.display().to_string()));
    }

    #[test]
    fn artifact_path_fills_repo_and_issue_under_the_agents_dir() {
        let workflow = default_workflow();

        let path = artifact_path(
            Path::new("/home/me/.agents"),
            stage_named(&workflow, "Plan"),
            "rcs",
            "12-fast-search",
        );

        assert_eq!(
            path,
            Some(PathBuf::from(
                "/home/me/.agents/plans/rcs/12-fast-search.md"
            ))
        );
    }

    #[test]
    fn stage_without_artifact_has_no_artifact_path() {
        let workflow = default_workflow();

        let path = artifact_path(
            Path::new("/home/me/.agents"),
            stage_named(&workflow, "TDD"),
            "rcs",
            "12-fast-search",
        );

        assert_eq!(path, None);
    }
}
