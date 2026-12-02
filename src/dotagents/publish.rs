use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use anyhow::{Context, Result, anyhow};

use super::lock;
use super::sync::pull_upstream;
use crate::git::Repo;
use crate::model::unix_now;
use crate::provider;
use crate::store::remove_if_present;
use crate::worktree::slugify;

const BRANCH_PREFIX: &str = "rcs/";
const REMOTE_PREFIX: &str = "origin/";
const BODY: &str = "Published from rcs.";

static TEMP_TREES: AtomicUsize = AtomicUsize::new(0);

pub struct Change {
    pub paths: Vec<PathBuf>,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    Unchanged,
    Merged { url: String },
    Waiting { url: String },
}

pub fn publish(agents_dir: &Path, change: &Change) -> Result<Published> {
    let _lock = lock();
    let provider = provider::for_repo(agents_dir)?;
    let repo = Repo::new(agents_dir.to_path_buf());
    let upstream = repo.git(&["rev-parse", "--abbrev-ref", "@{u}"])?;
    let upstream = upstream.trim();
    let target = upstream.strip_prefix(REMOTE_PREFIX).unwrap_or(upstream);
    let branch = format!("{BRANCH_PREFIX}{}-{}", slugify(&change.message), unix_now());
    let Some(commit) = push_change(agents_dir, change, &branch)? else {
        return Ok(Published::Unchanged);
    };
    let created = provider.create_merge_request(&branch, target, &change.message, BODY)?;
    provider
        .merge_when_ready(created.number)
        .map_err(|error| anyhow!("could not merge {}: {error:#}", created.url))?;
    if !is_merged(agents_dir, &commit)? {
        return Ok(Published::Waiting { url: created.url });
    }
    pull_upstream(&repo)?;
    Ok(Published::Merged { url: created.url })
}

pub fn push_change(agents_dir: &Path, change: &Change, branch: &str) -> Result<Option<String>> {
    let repo = Repo::new(agents_dir.to_path_buf());
    repo.git(&["fetch", "-q"])?;
    let tree = TempTree::add(&repo)?;
    let staged = &tree.repo;
    for path in &change.paths {
        replace(&agents_dir.join(path), &staged.worktree.join(path))?;
    }
    let paths: Vec<&str> = change
        .paths
        .iter()
        .map(|path| path.to_str().context("path is not valid UTF-8"))
        .collect::<Result<_>>()?;
    staged.git(&[&["add", "-A", "--"][..], &paths].concat())?;
    if staged
        .git(&["diff", "--cached", "--name-only"])?
        .trim()
        .is_empty()
    {
        return Ok(None);
    }
    staged.git(&["commit", "-q", "-m", &change.message])?;
    staged.git(&["push", "-q", "origin", &format!("HEAD:refs/heads/{branch}")])?;
    Ok(Some(staged.git(&["rev-parse", "HEAD"])?.trim().to_string()))
}

pub fn is_merged(agents_dir: &Path, commit: &str) -> Result<bool> {
    let repo = Repo::new(agents_dir.to_path_buf());
    repo.git(&["fetch", "-q"])?;
    Ok(repo.git(&["merge-base", commit, "@{u}"])?.trim() == commit)
}

fn replace(source: &Path, destination: &Path) -> Result<()> {
    remove(destination)?;
    if !source.exists() {
        return Ok(());
    }
    copy(source, destination)
}

fn remove(path: &Path) -> Result<()> {
    if path.is_dir() {
        return std::fs::remove_dir_all(path).with_context(|| format!("delete {}", path.display()));
    }
    remove_if_present(path)
}

fn copy(source: &Path, destination: &Path) -> Result<()> {
    if !source.is_dir() {
        if let Some(parent) = destination.parent() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("create {}", parent.display()))?;
        }
        std::fs::copy(source, destination).with_context(|| format!("copy {}", source.display()))?;
        return Ok(());
    }
    for entry in std::fs::read_dir(source).with_context(|| format!("read {}", source.display()))? {
        let name = entry
            .with_context(|| format!("read {}", source.display()))?
            .file_name();
        copy(&source.join(&name), &destination.join(&name))?;
    }
    Ok(())
}

struct TempTree {
    main: Repo,
    repo: Repo,
}

impl TempTree {
    fn add(main: &Repo) -> Result<Self> {
        let path = std::env::temp_dir().join(format!(
            "rcs-publish-{}-{}-{}",
            std::process::id(),
            unix_now(),
            TEMP_TREES.fetch_add(1, Ordering::Relaxed)
        ));
        let path_text = path.to_str().context("temp path is not valid UTF-8")?;
        main.git(&["worktree", "add", "-q", "--detach", path_text, "@{u}"])?;
        Ok(Self {
            main: main.clone(),
            repo: Repo::new(path),
        })
    }
}

impl Drop for TempTree {
    fn drop(&mut self) {
        let path = &self.repo.worktree;
        let Some(path_text) = path.to_str() else {
            return;
        };
        if self.main.git(&["worktree", "remove", path_text]).is_ok() {
            return;
        }
        if let Err(error) = std::fs::remove_dir_all(path) {
            log::warn!("could not delete {}: {error}", path.display());
        }
        if let Err(error) = self.main.git(&["worktree", "prune"]) {
            log::warn!("could not prune worktrees: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::git::remote_fixture::remote;
    use crate::git::run;

    fn change(path: &str, message: &str) -> Change {
        Change {
            paths: vec![PathBuf::from(path)],
            message: message.to_string(),
        }
    }

    #[test]
    fn only_the_changed_skill_is_pushed_on_a_new_branch() {
        let r = remote();
        r.push_commit("skills/plan/SKILL.md", "old\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.write("skills/plan/SKILL.md", "new\n");
        r.write("a.txt", "local edit\n");
        r.write("scratch.txt", "untracked\n");
        let branch = run(&r.clone, &["rev-parse", "--abbrev-ref", "HEAD"]);
        let head = run(&r.clone, &["rev-parse", "HEAD"]);
        let status = r.clone_status();

        let commit = push_change(
            &r.clone,
            &change("skills/plan", "docs(skills): update plan"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            run(&r.origin, &["show", "rcs/test:skills/plan/SKILL.md"]),
            "new\n"
        );
        assert_eq!(run(&r.origin, &["show", "rcs/test:a.txt"]), "a\n");
        assert_eq!(
            run(&r.origin, &["show", "--name-only", "--format=", "rcs/test"]),
            "skills/plan/SKILL.md\n"
        );
        assert_eq!(
            run(&r.origin, &["log", "-1", "--format=%s", "rcs/test"]),
            "docs(skills): update plan\n"
        );
        assert_eq!(run(&r.origin, &["rev-parse", "rcs/test"]).trim(), commit);
        assert_eq!(
            run(&r.clone, &["rev-parse", "--abbrev-ref", "HEAD"]),
            branch
        );
        assert_eq!(run(&r.clone, &["rev-parse", "HEAD"]), head);
        assert_eq!(r.clone_status(), status);
    }

    #[test]
    fn nothing_is_pushed_when_the_skill_matches_main() {
        let r = remote();
        r.push_commit("skills/plan/SKILL.md", "same\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.write("a.txt", "local edit\n");

        let pushed = push_change(
            &r.clone,
            &change("skills/plan", "docs(skills): update plan"),
            "rcs/test",
        )
        .unwrap();

        assert_eq!(pushed, None);
        assert_eq!(run(&r.origin, &["branch", "--list", "rcs/test"]), "");
    }

    #[test]
    fn a_deleted_skill_folder_is_removed_in_the_commit() {
        let r = remote();
        r.push_commit("skills/old/SKILL.md", "old\n");
        r.push_commit("skills/old/notes.md", "notes\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        std::fs::remove_dir_all(r.clone.join("skills/old")).unwrap();

        push_change(
            &r.clone,
            &change("skills/old", "docs(skills): delete old"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            run(&r.origin, &["ls-tree", "-r", "--name-only", "rcs/test"]),
            "a.txt\n"
        );
        assert_eq!(
            run(&r.origin, &["log", "-1", "--format=%s", "rcs/test"]),
            "docs(skills): delete old\n"
        );
    }

    #[test]
    fn is_merged_is_true_once_main_contains_the_commit() {
        let r = remote();
        r.write("skills/plan/SKILL.md", "new\n");
        let commit = push_change(
            &r.clone,
            &change("skills/plan", "docs(skills): add plan"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert!(!is_merged(&r.clone, &commit).unwrap());

        run(
            &r.clone,
            &["push", "-q", "origin", &format!("{commit}:refs/heads/main")],
        );

        assert!(is_merged(&r.clone, &commit).unwrap());
    }
}
