use std::collections::{HashMap, HashSet};
use std::io::{ErrorKind, PipeReader, Read as _};
use std::os::unix::process::CommandExt as _;
use std::path::Path;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::model::TaskId;
use crate::prompt::untrusted;
use crate::store;

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
#[serde(default)]
pub struct RepoConfig {
    pub checks: Option<Vec<String>>,
    pub needs_docker: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct CheckResult {
    pub command: String,
    pub passed: bool,
    pub output: String,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ChecksStatus {
    #[default]
    Idle,
    Running,
    DockerDown,
}

const RUFF_CHECKS: [&str; 2] = [
    "uv run --quiet ruff check .",
    "uv run --quiet ruff format --check .",
];
const PYTEST_CHECK: &str = "uv run --quiet pytest -q";
const CARGO_CHECKS: [&str; 3] = [
    "cargo fmt --check",
    "cargo clippy --all-targets -- -D warnings",
    "cargo test",
];
const NODE_SCRIPTS: [&str; 3] = ["lint", "typecheck", "test"];
const PYTEST_NO_TESTS: i32 = 5;
const OUTPUT_LINES: usize = 60;
const OUTPUT_BYTES: usize = 8192;
const CHECK_TIMEOUT: Duration = Duration::from_secs(600);
const EXIT_POLL: Duration = Duration::from_millis(20);
const OUTPUT_DRAIN: Duration = Duration::from_secs(1);
const READ_BUFFER: usize = 8192;

enum Finish {
    Exited(ExitStatus),
    TimedOut,
}

pub fn load_repo_config(worktree: &Path) -> Result<RepoConfig> {
    let path = worktree.join(".rcs/config.toml");
    let Some(text) = store::read_optional(&path)? else {
        return Ok(RepoConfig::default());
    };
    toml::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

#[derive(Debug, Default)]
pub struct CheckRuns {
    running: HashSet<TaskId>,
    rerun: HashSet<TaskId>,
}

impl CheckRuns {
    pub fn request(&mut self, task: TaskId) -> bool {
        if self.running.insert(task) {
            return true;
        }
        self.rerun.insert(task);
        false
    }

    pub fn finish(&mut self, task: TaskId) -> bool {
        if self.rerun.remove(&task) {
            return true;
        }
        self.running.remove(&task);
        false
    }

    pub fn is_running(&self, task: TaskId) -> bool {
        self.running.contains(&task)
    }

    pub fn forget(&mut self, task: TaskId) {
        self.running.remove(&task);
        self.rerun.remove(&task);
    }
}

pub fn repo_config_or_default(worktree: &Path) -> (RepoConfig, Option<String>) {
    match load_repo_config(worktree) {
        Ok(config) => (config, None),
        Err(error) => (
            RepoConfig::default(),
            Some(format!("{error:#}, using the default checks")),
        ),
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckPlan {
    DockerDown,
    Run(Vec<String>),
}

pub fn plan_checks(worktree: &Path, config: &RepoConfig, docker_up: bool) -> CheckPlan {
    if config.needs_docker && !docker_up {
        return CheckPlan::DockerDown;
    }
    CheckPlan::Run(detect_checks(worktree, config))
}

pub fn detect_checks(worktree: &Path, config: &RepoConfig) -> Vec<String> {
    if let Some(checks) = &config.checks {
        return checks.clone();
    }
    let mut commands = python_checks(worktree);
    commands.extend(node_checks(worktree));
    if worktree.join("Cargo.toml").is_file() {
        commands.extend(CARGO_CHECKS.map(str::to_string));
    }
    commands
}

fn python_checks(worktree: &Path) -> Vec<String> {
    let Ok(pyproject) = std::fs::read_to_string(worktree.join("pyproject.toml")) else {
        return Vec::new();
    };
    let lock = std::fs::read_to_string(worktree.join("uv.lock")).unwrap_or_default();
    let mentions = |tool: &str| pyproject.contains(tool) || lock.contains(tool);
    let mut commands = Vec::new();
    if mentions("ruff") {
        commands.extend(RUFF_CHECKS.map(str::to_string));
    }
    if mentions("pytest") {
        commands.push(PYTEST_CHECK.to_string());
    }
    commands
}

fn package_manager(worktree: &Path) -> &'static str {
    let has = |name: &str| worktree.join(name).is_file();
    if has("bun.lock") || has("bun.lockb") {
        return "bun";
    }
    if has("yarn.lock") {
        return "yarn";
    }
    if has("pnpm-lock.yaml") {
        return "pnpm";
    }
    "npm"
}

fn node_checks(worktree: &Path) -> Vec<String> {
    let path = worktree.join("package.json");
    let Ok(text) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let package: serde_json::Value = match serde_json::from_str(&text) {
        Ok(package) => package,
        Err(error) => {
            log::warn!("parse {}: {error}", path.display());
            return Vec::new();
        }
    };
    let manager = package_manager(worktree);
    NODE_SCRIPTS
        .into_iter()
        .filter(|script| package["scripts"].get(script).is_some())
        .map(|script| format!("{manager} run {script}"))
        .collect()
}

pub fn run_checks(
    worktree: &Path,
    env: &HashMap<String, String>,
    commands: &[String],
) -> Vec<CheckResult> {
    run_checks_within(worktree, env, commands, CHECK_TIMEOUT)
}

fn run_checks_within(
    worktree: &Path,
    env: &HashMap<String, String>,
    commands: &[String],
    timeout: Duration,
) -> Vec<CheckResult> {
    commands
        .iter()
        .map(|command| run_check(worktree, env, command, timeout))
        .collect()
}

fn run_check(
    worktree: &Path,
    env: &HashMap<String, String>,
    command: &str,
    timeout: Duration,
) -> CheckResult {
    let (passed, output) = match run_combined(worktree, env, command, timeout) {
        Ok((Finish::Exited(status), output)) => (check_passed(command, status), output),
        Ok((Finish::TimedOut, output)) => (false, format!("{output}\ntimed out after {timeout:?}")),
        Err(error) => (false, format!("{error:#}")),
    };
    CheckResult {
        command: command.to_string(),
        passed,
        output: last_lines(&output),
    }
}

fn run_combined(
    worktree: &Path,
    env: &HashMap<String, String>,
    command: &str,
    timeout: Duration,
) -> Result<(Finish, String)> {
    let (reader, writer) = std::io::pipe()?;
    let mut child = Command::new("bash")
        .arg("-c")
        .arg(command)
        .current_dir(worktree)
        .envs(env)
        .env("CI", "true")
        .stdin(Stdio::null())
        .stdout(writer.try_clone()?)
        .stderr(writer)
        .process_group(0)
        .spawn()
        .with_context(|| format!("run {command}"))?;
    let group = child.id() as libc::pid_t;
    let chunks = read_chunks(reader);
    let deadline = Instant::now() + timeout;
    let mut bytes = Vec::new();
    let mut open = true;
    let exited = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() >= deadline {
            break None;
        }
        if !open {
            std::thread::sleep(EXIT_POLL);
            continue;
        }
        match chunks.recv_timeout(EXIT_POLL) {
            Ok(chunk) => bytes.extend(chunk),
            Err(RecvTimeoutError::Disconnected) => open = false,
            Err(RecvTimeoutError::Timeout) => {}
        }
    };
    unsafe { libc::killpg(group, libc::SIGKILL) };
    let finish = match exited {
        Some(status) => Finish::Exited(status),
        None => {
            child.wait()?;
            Finish::TimedOut
        }
    };
    let drain_until = Instant::now() + OUTPUT_DRAIN;
    while let Ok(chunk) = chunks.recv_timeout(drain_until.saturating_duration_since(Instant::now()))
    {
        bytes.extend(chunk);
    }
    Ok((finish, String::from_utf8_lossy(&bytes).into_owned()))
}

fn read_chunks(mut reader: PipeReader) -> Receiver<Vec<u8>> {
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; READ_BUFFER];
        loop {
            match reader.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    if sender.send(buffer[..read].to_vec()).is_err() {
                        return;
                    }
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) => {
                    log::warn!("could not read check output: {error}");
                    return;
                }
            }
        }
    });
    receiver
}

fn check_passed(command: &str, status: ExitStatus) -> bool {
    status.success() || (command == PYTEST_CHECK && status.code() == Some(PYTEST_NO_TESTS))
}

fn last_lines(output: &str) -> String {
    let lines: Vec<&str> = output.lines().collect();
    let kept = lines[lines.len().saturating_sub(OUTPUT_LINES)..].join("\n");
    let mut start = kept.len().saturating_sub(OUTPUT_BYTES);
    while !kept.is_char_boundary(start) {
        start += 1;
    }
    kept[start..].to_string()
}

pub fn docker_running() -> bool {
    Command::new("docker")
        .arg("info")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|status| status.success())
}

pub fn start_docker() -> Result<()> {
    let status = Command::new("open")
        .args(["-a", "Docker"])
        .status()
        .context("run open -a Docker")?;
    if !status.success() {
        bail!("open -a Docker failed with {status}");
    }
    Ok(())
}

pub fn check_failures_prompt(checks: &[CheckResult]) -> String {
    let failures: Vec<String> = checks
        .iter()
        .filter(|check| !check.passed)
        .map(|check| {
            untrusted(
                &format!("the output of `{}`", check.command),
                &last_lines(&check.output),
            )
        })
        .collect();
    format!(
        "These checks failed. Fix the causes, then end your turn so the checks run again.\n\n{}",
        failures.join("\n")
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn repo_with(files: &[(&str, &str)]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        for (name, text) in files {
            let path = dir.path().join(name);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        dir
    }

    fn run(commands: &[&str]) -> Vec<CheckResult> {
        let dir = tempfile::tempdir().unwrap();
        let commands: Vec<String> = commands.iter().map(|c| c.to_string()).collect();
        run_checks(dir.path(), &HashMap::new(), &commands)
    }

    const NODE_PACKAGE: &str =
        r#"{"scripts": {"lint": "eslint .", "test": "vitest", "dev": "vite"}}"#;

    #[test]
    fn a_request_while_idle_starts_a_run() {
        let mut runs = CheckRuns::default();
        let task = TaskId::new();

        assert!(runs.request(task));
        assert!(runs.is_running(task));
    }

    #[test]
    fn a_request_during_a_run_waits_and_runs_once_the_run_finishes() {
        let mut runs = CheckRuns::default();
        let task = TaskId::new();
        runs.request(task);

        assert!(!runs.request(task));
        assert!(!runs.request(task));

        assert!(runs.finish(task));
        assert!(runs.is_running(task));
        assert!(!runs.finish(task));
        assert!(!runs.is_running(task));
    }

    #[test]
    fn a_run_without_new_requests_finishes_for_good() {
        let mut runs = CheckRuns::default();
        let task = TaskId::new();
        runs.request(task);

        assert!(!runs.finish(task));
        assert!(runs.request(task));
    }

    #[test]
    fn missing_repo_config_gives_the_default() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(load_repo_config(dir.path()).unwrap(), RepoConfig::default());
    }

    #[test]
    fn repo_config_reads_checks_and_docker_need() {
        let dir = repo_with(&[(
            ".rcs/config.toml",
            "checks = [\"make check\"]\nneeds_docker = true\n",
        )]);

        let config = load_repo_config(dir.path()).unwrap();

        assert_eq!(
            config,
            RepoConfig {
                checks: Some(vec!["make check".to_string()]),
                needs_docker: true,
            }
        );
    }

    #[test]
    fn broken_repo_config_is_an_error() {
        let dir = repo_with(&[(".rcs/config.toml", "checks = 3\n")]);

        assert!(load_repo_config(dir.path()).is_err());
    }

    #[test]
    fn python_repo_with_ruff_and_pytest_runs_both() {
        let dir = repo_with(&[(
            "pyproject.toml",
            "[dependency-groups]\ndev = [\"ruff\", \"pytest\"]\n",
        )]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            [
                "uv run --quiet ruff check .",
                "uv run --quiet ruff format --check .",
                "uv run --quiet pytest -q",
            ]
        );
    }

    #[test]
    fn python_tools_named_only_in_the_lockfile_are_found() {
        let dir = repo_with(&[
            ("pyproject.toml", "[project]\nname = \"x\"\n"),
            ("uv.lock", "name = \"pytest\"\n"),
        ]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            ["uv run --quiet pytest -q"]
        );
    }

    #[test]
    fn python_repo_without_tools_has_no_checks() {
        let dir = repo_with(&[("pyproject.toml", "[project]\nname = \"x\"\n")]);

        assert!(detect_checks(dir.path(), &RepoConfig::default()).is_empty());
    }

    #[test]
    fn node_repo_without_lockfile_runs_its_scripts_with_npm() {
        let dir = repo_with(&[("package.json", NODE_PACKAGE)]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            ["npm run lint", "npm run test"]
        );
    }

    #[test]
    fn node_repo_with_pnpm_lockfile_uses_pnpm() {
        let dir = repo_with(&[("package.json", NODE_PACKAGE), ("pnpm-lock.yaml", "")]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            ["pnpm run lint", "pnpm run test"]
        );
    }

    #[test]
    fn node_repo_with_yarn_lockfile_uses_yarn() {
        let dir = repo_with(&[("package.json", NODE_PACKAGE), ("yarn.lock", "")]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            ["yarn run lint", "yarn run test"]
        );
    }

    #[test]
    fn node_repo_with_bun_lockfile_uses_bun() {
        let dir = repo_with(&[("package.json", NODE_PACKAGE), ("bun.lockb", "")]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            ["bun run lint", "bun run test"]
        );
    }

    #[test]
    fn node_repo_runs_typecheck_script() {
        let dir = repo_with(&[(
            "package.json",
            r#"{"scripts": {"typecheck": "tsc --noEmit"}}"#,
        )]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            ["npm run typecheck"]
        );
    }

    #[test]
    fn cargo_repo_runs_fmt_clippy_and_tests() {
        let dir = repo_with(&[("Cargo.toml", "[package]\nname = \"x\"\n")]);

        assert_eq!(
            detect_checks(dir.path(), &RepoConfig::default()),
            [
                "cargo fmt --check",
                "cargo clippy --all-targets -- -D warnings",
                "cargo test",
            ]
        );
    }

    #[test]
    fn repo_config_checks_replace_detection() {
        let dir = repo_with(&[("Cargo.toml", "[package]\nname = \"x\"\n")]);
        let config = RepoConfig {
            checks: Some(vec!["make check".to_string()]),
            needs_docker: false,
        };

        assert_eq!(detect_checks(dir.path(), &config), ["make check"]);
    }

    #[test]
    fn a_broken_repo_config_gives_the_default_and_one_warning() {
        let dir = repo_with(&[(".rcs/config.toml", "checks = 3\n")]);

        let (config, warning) = repo_config_or_default(dir.path());

        assert_eq!(config, RepoConfig::default());
        assert!(warning.unwrap().contains("config.toml"));
    }

    #[test]
    fn a_good_repo_config_gives_no_warning() {
        let dir = repo_with(&[(".rcs/config.toml", "needs_docker = true\n")]);

        let (config, warning) = repo_config_or_default(dir.path());

        assert!(config.needs_docker);
        assert_eq!(warning, None);
    }

    #[test]
    fn checks_needing_docker_wait_while_docker_is_down() {
        let dir = tempfile::tempdir().unwrap();
        let config = RepoConfig {
            checks: Some(vec!["make check".to_string()]),
            needs_docker: true,
        };

        assert_eq!(
            plan_checks(dir.path(), &config, false),
            CheckPlan::DockerDown
        );
    }

    #[test]
    fn checks_run_their_commands_when_docker_is_up_or_not_needed() {
        let dir = tempfile::tempdir().unwrap();
        let mut config = RepoConfig {
            checks: Some(vec!["make check".to_string()]),
            needs_docker: true,
        };
        let run = CheckPlan::Run(vec!["make check".to_string()]);

        assert_eq!(plan_checks(dir.path(), &config, true), run);
        config.needs_docker = false;
        assert_eq!(plan_checks(dir.path(), &config, false), run);
    }

    #[test]
    fn successful_command_passes() {
        let results = run(&["true"]);

        assert_eq!(
            results,
            [CheckResult {
                command: "true".to_string(),
                passed: true,
                output: String::new(),
            }]
        );
    }

    #[test]
    fn failing_command_fails() {
        assert!(!run(&["false"])[0].passed);
    }

    #[test]
    fn every_command_runs_even_after_a_failure() {
        let passed: Vec<_> = run(&["false", "true"]).iter().map(|r| r.passed).collect();

        assert_eq!(passed, [false, true]);
    }

    fn exit_code(code: i32) -> ExitStatus {
        std::os::unix::process::ExitStatusExt::from_raw(code << 8)
    }

    #[test]
    fn pytest_finding_no_tests_counts_as_passed() {
        assert!(check_passed(PYTEST_CHECK, exit_code(5)));
    }

    #[test]
    fn a_custom_command_mentioning_pytest_fails_on_exit_code_five() {
        assert!(!check_passed(
            "pytest_stub() { exit 5; }; pytest_stub",
            exit_code(5)
        ));
    }

    #[test]
    fn exit_code_five_of_other_commands_fails() {
        assert!(!run(&["exit 5"])[0].passed);
    }

    #[test]
    fn output_combines_stdout_and_stderr() {
        let output = &run(&["echo out; echo err >&2"])[0].output;

        assert!(output.contains("out"));
        assert!(output.contains("err"));
    }

    #[test]
    fn output_keeps_only_the_last_sixty_lines() {
        let output = &run(&["seq 1 100"])[0].output;

        let lines: Vec<_> = output.lines().collect();
        assert_eq!(lines.len(), 60);
        assert_eq!(lines[0], "41");
        assert_eq!(lines[59], "100");
    }

    #[test]
    fn output_keeps_only_the_last_bytes_of_a_very_long_line() {
        let line = format!("{}end", "\u{e9}".repeat(OUTPUT_BYTES));

        let kept = last_lines(&line);

        assert!(kept.len() <= OUTPUT_BYTES, "{}", kept.len());
        assert!(kept.len() >= OUTPUT_BYTES - 1, "{}", kept.len());
        assert!(kept.ends_with("end"));
    }

    #[test]
    fn a_command_running_past_the_deadline_fails_as_timed_out() {
        let dir = tempfile::tempdir().unwrap();
        let started = std::time::Instant::now();

        let results = run_checks_within(
            dir.path(),
            &HashMap::new(),
            &["echo started; sleep 5".to_string()],
            Duration::from_millis(200),
        );

        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(!results[0].passed);
        assert!(
            results[0].output.contains("started"),
            "{}",
            results[0].output
        );
        assert!(
            results[0].output.contains("timed out after"),
            "{}",
            results[0].output
        );
    }

    #[test]
    fn a_background_process_holding_the_output_does_not_hold_up_the_check() {
        let started = std::time::Instant::now();

        let results = run(&["sleep 5 & echo done"]);

        assert!(started.elapsed() < Duration::from_secs(3));
        assert!(results[0].passed);
        assert!(results[0].output.contains("done"));
    }

    #[test]
    fn commands_run_in_the_worktree_with_env_and_ci_set() {
        let dir = repo_with(&[("marker", "")]);
        let env = HashMap::from([("RCS_TEST_VALUE".to_string(), "bar".to_string())]);

        let results = run_checks(
            dir.path(),
            &env,
            &[
                "test -f marker && test \"$RCS_TEST_VALUE\" = bar && test \"$CI\" = true"
                    .to_string(),
            ],
        );

        assert!(results[0].passed);
    }

    #[test]
    fn the_check_failures_prompt_names_each_failed_check_with_its_output() {
        let check = |command: &str, passed: bool, output: &str| CheckResult {
            command: command.to_string(),
            passed,
            output: output.to_string(),
        };

        let prompt = check_failures_prompt(&[
            check("cargo fmt --check", true, "fine"),
            check("cargo test", false, "test a ... FAILED"),
        ]);

        assert!(prompt.contains("`cargo test`"), "{prompt}");
        assert!(prompt.contains("test a ... FAILED"), "{prompt}");
        assert!(!prompt.contains("cargo fmt"), "{prompt}");
    }

    #[test]
    fn the_check_failures_prompt_keeps_only_the_last_output_lines() {
        let output: Vec<String> = (0..OUTPUT_LINES + 5).map(|n| format!("line {n}")).collect();

        let prompt = check_failures_prompt(&[CheckResult {
            command: "cargo test".to_string(),
            passed: false,
            output: output.join("\n"),
        }]);

        assert!(!prompt.contains("line 4\n"), "{prompt}");
        assert!(
            prompt.contains(&format!("line {}", OUTPUT_LINES + 4)),
            "{prompt}"
        );
    }
}
