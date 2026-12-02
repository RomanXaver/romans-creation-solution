use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

use crate::paths;
use crate::process::{terminate_group, wait_with_timeout};

const MISSING_SCRIPT: &str =
    "Clean-up needs ~/.agents/bin/git-cleanup.sh. Install the agent setup first.";
const REMOVAL_FAILED: &str = "removal failed: ";
const TIMEOUT: Duration = Duration::from_secs(5 * 60);
const TIMED_OUT: &str = "Clean-up took longer than 5 minutes and was stopped.";
const MAY_BE_REMOVED: &str =
    "Some items may already be removed. Run clean-up again to see what is left.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    DryRun,
    Remove,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ItemKind {
    Worktree,
    Branch,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CleanupItem {
    pub kind: ItemKind,
    pub name: String,
    pub reason: String,
}

impl CleanupItem {
    pub fn label(&self) -> String {
        let kind = match self.kind {
            ItemKind::Worktree => "worktree",
            ItemKind::Branch => "branch",
        };
        format!("{kind} {} ({})", self.name, self.reason)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanupReport {
    pub removed: Vec<CleanupItem>,
    pub kept: Vec<CleanupItem>,
    pub summary: String,
}

fn parse_item(line: &str) -> Option<CleanupItem> {
    let (kind, rest) = line.split_once(' ')?;
    let kind = match kind {
        "worktree" => ItemKind::Worktree,
        "branch" => ItemKind::Branch,
        _ => return None,
    };
    let (name, reason) = rest.rsplit_once(" (")?;
    Some(CleanupItem {
        kind,
        name: name.to_string(),
        reason: reason.strip_suffix(')')?.to_string(),
    })
}

fn parse(stdout: &str) -> CleanupReport {
    let mut report = CleanupReport::default();
    for line in stdout.lines() {
        if let Some(rest) = line
            .strip_prefix("would remove ")
            .or_else(|| line.strip_prefix("removed "))
        {
            report.removed.extend(parse_item(rest));
        } else if let Some(rest) = line.strip_prefix("kept ") {
            report.kept.extend(parse_item(rest));
        } else if line.starts_with("Cleanup ") {
            report.summary = line.to_string();
        }
    }
    report
}

pub fn script_path() -> PathBuf {
    paths::agents_dir().join("bin").join("git-cleanup.sh")
}

pub fn run(script: &Path, repo: &Path, mode: Mode) -> Result<CleanupReport> {
    run_with_timeout(script, repo, mode, TIMEOUT)
}

fn run_with_timeout(
    script: &Path,
    repo: &Path,
    mode: Mode,
    timeout: Duration,
) -> Result<CleanupReport> {
    if !script.exists() {
        bail!(MISSING_SCRIPT);
    }
    let mut command = Command::new(script);
    command.arg(repo);
    if mode == Mode::DryRun {
        command.arg("--dry-run");
    }
    let mut child = command
        .process_group(0)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("Could not start {}", script.display()))?;
    let Some(output) = wait_with_timeout(&mut child, timeout)
        .with_context(|| format!("Could not read the output of {}", script.display()))?
    else {
        terminate_group(child.id() as libc::pid_t);
        let _ = child.wait();
        if mode == Mode::Remove {
            bail!("{TIMED_OUT} {MAY_BE_REMOVED}");
        }
        bail!(TIMED_OUT);
    };
    let report = parse(&String::from_utf8_lossy(&output.stdout));
    match output.status.code() {
        Some(0) => Ok(report),
        Some(1) => {
            let failed: Vec<String> = report
                .kept
                .iter()
                .filter(|item| item.reason.starts_with(REMOVAL_FAILED))
                .map(CleanupItem::label)
                .collect();
            if failed.is_empty() {
                bail!("{}", report.summary);
            }
            bail!("{} Not removed: {}", report.summary, failed.join("; "))
        }
        _ => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            let reason = match stderr.trim() {
                "" => output.status.to_string(),
                message => message.to_string(),
            };
            bail!("Clean-up could not run: {reason}")
        }
    }
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use super::*;

    fn fake_script(dir: &Path, body: &str) -> PathBuf {
        let path = dir.join("git-cleanup.sh");
        std::fs::write(&path, format!("#!/usr/bin/env bash\n{body}\n")).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    fn item(kind: ItemKind, name: &str, reason: &str) -> CleanupItem {
        CleanupItem {
            kind,
            name: name.to_string(),
            reason: reason.to_string(),
        }
    }

    #[test]
    fn parses_what_would_be_removed_what_is_kept_and_the_summary() {
        let stdout = "gh failed, MR status unknown\n\
            would remove worktree /wt/shop/feat-1 (MR merged)\n\
            would remove branch feat/1 (MR merged)\n\
            kept worktree /wt/shop/feat-2 (uncommitted changes)\n\
            kept branch feat/2 (removal failed: error: cannot delete branch)\n\
            Cleanup shop: would remove 2, kept 2.\n";

        let report = parse(stdout);

        assert_eq!(
            report,
            CleanupReport {
                removed: vec![
                    item(ItemKind::Worktree, "/wt/shop/feat-1", "MR merged"),
                    item(ItemKind::Branch, "feat/1", "MR merged"),
                ],
                kept: vec![
                    item(ItemKind::Worktree, "/wt/shop/feat-2", "uncommitted changes"),
                    item(
                        ItemKind::Branch,
                        "feat/2",
                        "removal failed: error: cannot delete branch"
                    ),
                ],
                summary: "Cleanup shop: would remove 2, kept 2.".to_string(),
            }
        );
    }

    #[test]
    fn a_dry_run_passes_the_repo_and_the_dry_run_flag() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(
            dir.path(),
            "echo \"would remove branch feat/1 ($*)\"\necho 'Cleanup shop: would remove 1, kept 0.'",
        );

        let report = run(&script, Path::new("/repo/shop"), Mode::DryRun).unwrap();

        assert_eq!(
            report.removed,
            vec![item(ItemKind::Branch, "feat/1", "/repo/shop --dry-run")]
        );
        assert_eq!(report.summary, "Cleanup shop: would remove 1, kept 0.");
    }

    #[test]
    fn a_real_run_passes_only_the_repo() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(
            dir.path(),
            "echo \"removed branch feat/1 ($*)\"\necho 'Cleanup shop: removed 1, kept 0.'",
        );

        let report = run(&script, Path::new("/repo/shop"), Mode::Remove).unwrap();

        assert_eq!(
            report.removed,
            vec![item(ItemKind::Branch, "feat/1", "/repo/shop")]
        );
        assert_eq!(report.summary, "Cleanup shop: removed 1, kept 0.");
    }

    #[test]
    fn a_failed_removal_names_what_was_not_removed() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(
            dir.path(),
            "echo 'removed branch feat/1 (MR merged)'\n\
             echo 'kept worktree /wt/shop/feat-2 (removal failed: fatal: locked)'\n\
             echo 'kept branch feat/3 (open MR)'\n\
             echo 'Cleanup shop: removed 1, kept 2.'\n\
             exit 1",
        );

        let error = run(&script, Path::new("/repo/shop"), Mode::Remove).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Cleanup shop: removed 1, kept 2. Not removed: worktree /wt/shop/feat-2 (removal failed: fatal: locked)"
        );
    }

    #[test]
    fn a_script_that_could_not_run_reports_its_message() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(dir.path(), "echo 'Not a git repo: /repo/shop' >&2\nexit 2");

        let error = run(&script, Path::new("/repo/shop"), Mode::DryRun).unwrap_err();

        assert_eq!(
            error.to_string(),
            "Clean-up could not run: Not a git repo: /repo/shop"
        );
    }

    #[test]
    fn a_missing_script_asks_to_install_the_agent_setup() {
        let dir = tempfile::tempdir().unwrap();

        let error = run(
            &dir.path().join("git-cleanup.sh"),
            Path::new("/repo/shop"),
            Mode::DryRun,
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Clean-up needs ~/.agents/bin/git-cleanup.sh. Install the agent setup first."
        );
    }

    #[test]
    fn a_worktree_path_with_spaces_and_parentheses_keeps_its_full_name() {
        let report = parse("kept worktree /wt/shop/my (old) copy (uncommitted changes)\n");

        assert_eq!(
            report.kept,
            vec![item(
                ItemKind::Worktree,
                "/wt/shop/my (old) copy",
                "uncommitted changes"
            )]
        );
    }

    #[test]
    fn note_lines_are_not_items() {
        let report = parse("gh failed, MR status unknown\nlsof failed, in-use status unknown\n");

        assert_eq!(report, CleanupReport::default());
    }

    #[test]
    fn empty_output_means_nothing_to_remove() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(dir.path(), "exit 0");

        let report = run(&script, Path::new("/repo/shop"), Mode::DryRun).unwrap();

        assert_eq!(report, CleanupReport::default());
    }

    #[test]
    fn a_failed_run_without_failed_items_shows_only_the_summary() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(
            dir.path(),
            "echo 'Cleanup shop: removed 0, kept 0.'\nexit 1",
        );

        let error = run(&script, Path::new("/repo/shop"), Mode::Remove).unwrap_err();

        assert_eq!(error.to_string(), "Cleanup shop: removed 0, kept 0.");
    }

    #[test]
    fn an_unexpected_exit_without_a_message_shows_the_exit_status() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(dir.path(), "exit 3");

        let error = run(&script, Path::new("/repo/shop"), Mode::DryRun).unwrap_err();

        assert_eq!(error.to_string(), "Clean-up could not run: exit status: 3");
    }

    #[test]
    fn a_script_that_cannot_be_started_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let script = dir.path().join("git-cleanup.sh");
        std::fs::write(&script, "#!/usr/bin/env bash\n").unwrap();

        let error = run(&script, Path::new("/repo/shop"), Mode::DryRun).unwrap_err();

        assert!(error.to_string().starts_with("Could not start "), "{error}");
    }

    #[test]
    fn a_script_that_runs_too_long_is_stopped_with_everything_it_started() {
        let dir = tempfile::tempdir().unwrap();
        let pid_file = dir.path().join("pid");
        let script = fake_script(
            dir.path(),
            &format!("sleep 30 &\necho $! > '{}'\nwait", pid_file.display()),
        );
        let started = std::time::Instant::now();

        let error = run_with_timeout(
            &script,
            Path::new("/repo/shop"),
            Mode::DryRun,
            Duration::from_secs(1),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Clean-up took longer than 5 minutes and was stopped."
        );
        assert!(started.elapsed() < Duration::from_secs(3));
        let sleeper: libc::pid_t = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(sleeper, 0) } == 0 {
            assert!(std::time::Instant::now() < deadline, "sleep is still alive");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn a_removal_that_runs_too_long_says_some_items_may_be_gone() {
        let dir = tempfile::tempdir().unwrap();
        let script = fake_script(dir.path(), "sleep 5");

        let error = run_with_timeout(
            &script,
            Path::new("/repo/shop"),
            Mode::Remove,
            Duration::from_millis(100),
        )
        .unwrap_err();

        assert_eq!(
            error.to_string(),
            "Clean-up took longer than 5 minutes and was stopped. Some items may already be removed. Run clean-up again to see what is left."
        );
    }
}
