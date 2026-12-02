use std::path::Path;

use anyhow::{Result, bail};

use crate::git::Repo;
use crate::git::parse::FileStatus;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncReport {
    pub pulled: usize,
    pub committed: bool,
    pub pushed: bool,
}

const MEMORY: &str = "memory";
const MEMORY_COMMIT: &str = "chore(memory): sync from rcs";
const CONFLICT: &str = "local changes conflict with the pulled changes; resolve in ~/.agents";

pub fn sync(agents_dir: &Path) -> Result<SyncReport> {
    let repo = Repo::new(agents_dir.to_path_buf());
    repo.git(&["fetch", "-q"])?;
    let pulled = repo.count("HEAD..@{u}")?;
    if pulled > 0 {
        rebase_onto_upstream(&repo)?;
    }
    if has_unmerged(&repo)? {
        bail!(CONFLICT);
    }
    let committed = commit_memory(&repo)?;
    let pushed = repo.count("@{u}..HEAD")? > 0;
    if pushed {
        repo.git(&["push", "-q"])?;
    }
    Ok(SyncReport {
        pulled,
        committed,
        pushed,
    })
}

fn rebase_onto_upstream(repo: &Repo) -> Result<()> {
    let stashes = repo.stashes()?.len();
    if let Err(error) = repo.git(&["rebase", "-q", "--autostash", "@{u}"]) {
        repo.git(&["rebase", "--abort"])?;
        return Err(error);
    }
    if repo.stashes()?.len() > stashes {
        bail!(CONFLICT);
    }
    Ok(())
}

fn has_unmerged(repo: &Repo) -> Result<bool> {
    Ok(repo.status()?.iter().any(FileStatus::is_conflicted))
}

fn commit_memory(repo: &Repo) -> Result<bool> {
    let prefix = format!("{MEMORY}/");
    let changed = repo
        .status()?
        .iter()
        .any(|file| file.path.starts_with(&prefix));
    if !changed {
        return Ok(false);
    }
    repo.stage(&[MEMORY.to_string()])?;
    repo.git(&["commit", "-q", "-m", MEMORY_COMMIT, "--", MEMORY])?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::git::remote_fixture::remote;
    use crate::git::run;

    #[test]
    fn a_new_memory_file_is_committed_and_pushed_and_other_changes_stay() {
        let r = remote();
        r.write("memory/new.md", "remember\n");
        r.write("a.txt", "local edit\n");
        r.write("scratch.txt", "untracked\n");

        let report = sync(&r.clone).unwrap();

        assert_eq!(
            report,
            SyncReport {
                pulled: 0,
                committed: true,
                pushed: true,
            }
        );
        assert_eq!(r.origin_subjects()[0], "chore(memory): sync from rcs");
        assert_eq!(r.clone_status(), " M a.txt\n?? scratch.txt\n");
    }

    #[test]
    fn memory_changes_commit_alone_even_with_other_files_staged() {
        let r = remote();
        r.write("memory/new.md", "remember\n");
        r.write("a.txt", "staged edit\n");
        run(&r.clone, &["add", "a.txt"]);

        sync(&r.clone).unwrap();

        let files = run(&r.origin, &["show", "--name-only", "--format=", "main"]);
        assert_eq!(files, "memory/new.md\n");
        assert_eq!(r.clone_status(), "M  a.txt\n");
    }

    #[test]
    fn remote_commits_are_pulled_under_local_changes() {
        let r = remote();
        r.push_commit("b.txt", "b\n");
        r.push_commit("c.txt", "c\n");
        r.write("a.txt", "local edit\n");

        let report = sync(&r.clone).unwrap();

        assert_eq!(
            report,
            SyncReport {
                pulled: 2,
                committed: false,
                pushed: false,
            }
        );
        assert!(r.clone.join("c.txt").exists());
        assert_eq!(r.clone_status(), " M a.txt\n");
    }

    #[test]
    fn a_local_memory_commit_is_rebased_onto_remote_commits_and_pushed() {
        let r = remote();
        r.write("memory/old.md", "older\n");
        run(&r.clone, &["add", "-A"]);
        run(&r.clone, &["commit", "-q", "-m", "local memory"]);
        r.push_commit("b.txt", "b\n");

        let report = sync(&r.clone).unwrap();

        assert_eq!(
            report,
            SyncReport {
                pulled: 1,
                committed: false,
                pushed: true,
            }
        );
        assert_eq!(&r.origin_subjects()[..2], ["local memory", "b.txt"]);
    }

    #[test]
    fn local_memory_changes_conflicting_with_pulled_ones_stop_before_commit_and_push() {
        let r = remote();
        r.push_commit("memory/m.md", "base\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.write("memory/m.md", "mine\n");
        r.push_commit("memory/m.md", "theirs\n");

        let error = sync(&r.clone).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("local changes conflict with the pulled changes; resolve in ~/.agents"),
            "{error}"
        );
        assert_eq!(r.origin_subjects()[0], "memory/m.md");
        assert_eq!(
            run(&r.clone, &["log", "-1", "--format=%s"]),
            "memory/m.md\n"
        );
    }

    #[test]
    fn a_second_sync_over_a_conflicted_tree_stops_before_commit_and_push() {
        let r = remote();
        r.push_commit("memory/m.md", "base\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.write("memory/m.md", "mine\n");
        r.push_commit("memory/m.md", "theirs\n");
        sync(&r.clone).unwrap_err();

        let error = sync(&r.clone).unwrap_err();

        assert!(
            error
                .to_string()
                .contains("local changes conflict with the pulled changes; resolve in ~/.agents"),
            "{error}"
        );
        assert_eq!(r.origin_subjects()[0], "memory/m.md");
        assert_eq!(
            run(&r.clone, &["log", "-1", "--format=%s"]),
            "memory/m.md\n"
        );
    }

    #[test]
    fn a_rebase_conflict_is_undone_and_carries_git_stderr() {
        let r = remote();
        r.write("a.txt", "mine\n");
        run(&r.clone, &["commit", "-q", "-am", "mine"]);
        r.push_commit("a.txt", "theirs\n");

        let error = sync(&r.clone).unwrap_err();

        assert!(error.to_string().contains("could not apply"), "{error}");
        assert!(!r.clone.join(".git/rebase-merge").exists());
        assert_eq!(r.clone_status(), "");
    }

    #[test]
    fn a_new_untracked_skill_does_not_block_the_pull_after_merge() {
        let r = remote();
        r.write("skills/new/SKILL.md", "new skill\n");
        r.push_commit("skills/new/SKILL.md", "new skill\n");

        let pulled = pull(&r.clone).unwrap();

        assert_eq!(pulled, 1);
        assert_eq!(
            std::fs::read_to_string(r.clone.join("skills/new/SKILL.md")).unwrap(),
            "new skill\n"
        );
        assert_eq!(r.clone_status(), "");
    }

    #[test]
    fn an_untracked_file_that_differs_from_main_is_kept() {
        let r = remote();
        r.write("skills/new/SKILL.md", "mine\n");
        r.push_commit("skills/new/SKILL.md", "theirs\n");

        pull(&r.clone).unwrap_err();

        assert_eq!(
            std::fs::read_to_string(r.clone.join("skills/new/SKILL.md")).unwrap(),
            "mine\n"
        );
    }
}
