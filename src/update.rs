use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use anyhow::Result;
use serde::{Deserialize, Serialize};

use crate::git::Repo;
use crate::store::{read_optional, write_json};

const FAILURE_LINES: usize = 8;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstallInfo {
    pub repo: PathBuf,
    pub branch: String,
}

pub fn load_install(path: &Path) -> Option<InstallInfo> {
    let text = read_optional(path)
        .inspect_err(|error| log::warn!("{error:#}"))
        .ok()??;
    let info: InstallInfo = serde_json::from_str(&text)
        .inspect_err(|error| log::warn!("{} is broken: {error}", path.display()))
        .ok()?;
    if info.branch.is_empty() || info.branch.starts_with('-') || info.branch == "HEAD" {
        log::warn!(
            "{} names the unusable branch {:?}",
            path.display(),
            info.branch
        );
        return None;
    }
    Some(info)
}

pub fn save_install(path: &Path, info: &InstallInfo) -> Result<()> {
    write_json(path, info)
}

pub fn commits_behind(info: &InstallInfo) -> Result<usize> {
    let repo = Repo::new(info.repo.clone());
    repo.git(&["fetch", "-q", "origin", &info.branch])?;
    repo.count(&format!("HEAD..origin/{}", info.branch))
}

pub fn update_failure(output: &Output) -> Option<String> {
    if output.status.success() {
        return None;
    }
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let lines: Vec<&str> = text.lines().collect();
    let tail = &lines[lines.len().saturating_sub(FAILURE_LINES)..];
    Some(format!("Update failed:\n{}", tail.join("\n")))
}

pub fn update_command(info: &InstallInfo) -> Command {
    let mut command = Command::new(info.repo.join("install.sh"));
    command.current_dir(&info.repo);
    command
}

#[cfg(test)]
mod tests {
    use std::os::unix::process::ExitStatusExt as _;
    use std::process::ExitStatus;

    use super::*;
    use crate::git::remote_fixture::remote;

    fn output(code: i32, stdout: &str, stderr: &str) -> Output {
        Output {
            status: ExitStatus::from_raw(code << 8),
            stdout: stdout.as_bytes().to_vec(),
            stderr: stderr.as_bytes().to_vec(),
        }
    }

    #[test]
    fn a_successful_update_has_no_failure() {
        assert_eq!(update_failure(&output(0, "built\n", "")), None);
    }

    #[test]
    fn a_failed_update_shows_the_last_lines_of_its_output() {
        let stderr: String = (1..=20).map(|n| format!("line {n}\n")).collect();

        let message = update_failure(&output(1, "pulled\n", &stderr)).unwrap();

        let expected: String = (13..=20).map(|n| format!("\nline {n}")).collect();
        assert_eq!(message, format!("Update failed:{expected}"));
    }

    fn info(repo: &Path) -> InstallInfo {
        InstallInfo {
            repo: repo.to_path_buf(),
            branch: "main".into(),
        }
    }

    #[test]
    fn saved_install_info_loads_back() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rcs/install.json");

        save_install(&path, &info(Path::new("/src/rcs"))).unwrap();

        assert_eq!(load_install(&path), Some(info(Path::new("/src/rcs"))));
    }

    #[test]
    fn missing_or_broken_install_info_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install.json");
        assert_eq!(load_install(&path), None);

        std::fs::write(&path, "{ broken").unwrap();
        assert_eq!(load_install(&path), None);
    }

    #[test]
    fn install_info_written_by_install_sh_loads() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install.json");
        std::fs::write(&path, r#"{"repo": "/src/rcs", "branch": "main"}"#).unwrap();

        assert_eq!(load_install(&path), Some(info(Path::new("/src/rcs"))));
    }

    #[test]
    fn install_info_with_an_unusable_branch_is_none() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("install.json");
        for branch in ["", "-x", "--upload-pack=evil", "HEAD"] {
            let info = InstallInfo {
                repo: PathBuf::from("/src/rcs"),
                branch: branch.into(),
            };
            save_install(&path, &info).unwrap();

            assert_eq!(load_install(&path), None, "{branch:?}");
        }
    }

    #[test]
    fn counts_the_commits_the_remote_is_ahead() {
        let r = remote();
        r.push_commit("b.txt", "b\n");
        r.push_commit("c.txt", "c\n");

        assert_eq!(commits_behind(&info(&r.clone)).unwrap(), 2);
    }

    #[test]
    fn an_up_to_date_install_is_zero_behind() {
        let r = remote();

        assert_eq!(commits_behind(&info(&r.clone)).unwrap(), 0);
    }

    #[test]
    fn the_update_command_runs_install_sh_in_the_repo() {
        let repo = Path::new("/src/rcs");

        let command = update_command(&info(repo));

        assert_eq!(command.get_program(), repo.join("install.sh"));
        assert_eq!(command.get_args().count(), 0);
        assert_eq!(command.get_current_dir(), Some(repo));
    }
}
