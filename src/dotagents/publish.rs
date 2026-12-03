use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::{Duration, SystemTime};

use anyhow::{Context, Result, anyhow, bail};

use super::sync::pull_upstream;
use super::{RULES_FILE, lock};
use crate::files::file_name;
use crate::git::Repo;
use crate::model::unix_now;
use crate::provider;
use crate::store::remove_if_present;
use crate::worktree::slugify;

const BRANCH_PREFIX: &str = "rcs/";
const TEMP_PREFIX: &str = "rcs-publish-";
const STALE_TREE: Duration = Duration::from_secs(3600);
const IGNORED_FILE: &str = ".DS_Store";
const BODY: &str = "Published from rcs.";

static TEMP_TREES: AtomicUsize = AtomicUsize::new(0);

pub struct Change {
    pub paths: Vec<PathBuf>,
    pub message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SkillAction {
    Add,
    Update,
    Delete,
}

impl SkillAction {
    fn prefix(self) -> &'static str {
        match self {
            SkillAction::Add => "feat(skills): add",
            SkillAction::Update => "chore(skills): update",
            SkillAction::Delete => "chore(skills): delete",
        }
    }
}

pub fn skill_change(agents_dir: &Path, skill_md: &Path, action: SkillAction) -> Result<Change> {
    let folder = skill_md
        .parent()
        .and_then(|folder| folder.strip_prefix(agents_dir).ok())
        .with_context(|| {
            format!(
                "{} is not a skill in {}",
                skill_md.display(),
                agents_dir.display()
            )
        })?;
    Ok(Change {
        message: format!("{} {}", action.prefix(), file_name(folder)),
        paths: vec![folder.to_path_buf()],
    })
}

pub fn rules_change() -> Change {
    Change {
        paths: vec![PathBuf::from(RULES_FILE)],
        message: format!("chore(rules): update {RULES_FILE}"),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Published {
    Unchanged,
    Merged { url: String },
    Waiting { url: String },
}

pub fn publish(agents_dir: &Path, change: &Change) -> Result<Published> {
    let provider = provider::for_repo(agents_dir)?;
    let repo = Repo::new(agents_dir.to_path_buf());
    let branch = format!("{BRANCH_PREFIX}{}-{}", slugify(&change.message), unix_now());
    let guard = lock();
    let (remote, target) = upstream(&repo)?;
    let Some(commit) = push_change(agents_dir, change, &branch)? else {
        return Ok(Published::Unchanged);
    };
    drop(guard);
    let created = match provider.create_merge_request(&branch, &target, &change.message, BODY) {
        Ok(created) => created,
        Err(error) => {
            if matches!(provider.has_merge_request(&branch), Ok(false)) {
                delete_remote_branch(&repo, &remote, &branch);
            }
            return Err(error);
        }
    };
    provider
        .merge_when_ready(created.number)
        .map_err(|error| anyhow!("could not merge {}: {error:#}", created.url))?;
    let _lock = lock();
    if !is_merged(agents_dir, &commit)? {
        return Ok(Published::Waiting { url: created.url });
    }
    pull_upstream(&repo)?;
    Ok(Published::Merged { url: created.url })
}

fn upstream(repo: &Repo) -> Result<(String, String)> {
    let upstream = repo.git(&["rev-parse", "--abbrev-ref", "--symbolic-full-name", "@{u}"])?;
    let (remote, target) = upstream
        .trim()
        .split_once('/')
        .with_context(|| format!("unexpected upstream {:?}", upstream.trim()))?;
    Ok((remote.to_string(), target.to_string()))
}

fn delete_remote_branch(repo: &Repo, remote: &str, branch: &str) {
    let _lock = lock();
    if let Err(error) = repo.network(&["push", "-q", remote, "--delete", branch]) {
        log::warn!("could not delete the remote branch {branch}: {error:#}");
    }
}

fn push_change(agents_dir: &Path, change: &Change, branch: &str) -> Result<Option<String>> {
    let repo = Repo::new(agents_dir.to_path_buf());
    let (remote, _) = upstream(&repo)?;
    repo.network(&["fetch", "-q"])?;
    let tree = TempTree::add(&repo)?;
    let staged = &tree.repo;
    let changed: Vec<&PathBuf> = change
        .paths
        .iter()
        .filter(|path| exists(&agents_dir.join(path)) || exists(&staged.worktree.join(path)))
        .collect();
    if changed.is_empty() {
        return Ok(None);
    }
    let paths: Vec<&str> = changed
        .iter()
        .map(|path| path.to_str().context("path is not valid UTF-8"))
        .collect::<Result<_>>()?;
    let behind = repo.git(&[&["diff", "--name-only", "HEAD...@{u}", "--"][..], &paths].concat())?;
    if !behind.trim().is_empty() {
        bail!(
            "~/.agents is behind {remote} for {}; run Sync first",
            paths.join(", ")
        );
    }
    for path in &changed {
        replace(&agents_dir.join(path), &staged.worktree.join(path))?;
    }
    staged.git(&[&["add", "-A", "--"][..], &paths].concat())?;
    if staged
        .git(&["diff", "--cached", "--name-only"])?
        .trim()
        .is_empty()
    {
        return Ok(None);
    }
    staged.git(&["commit", "-q", "-m", &change.message])?;
    staged.network(&["push", "-q", &remote, &format!("HEAD:refs/heads/{branch}")])?;
    Ok(Some(staged.git(&["rev-parse", "HEAD"])?.trim().to_string()))
}

fn is_merged(agents_dir: &Path, commit: &str) -> Result<bool> {
    let repo = Repo::new(agents_dir.to_path_buf());
    repo.network(&["fetch", "-q"])?;
    Ok(repo.git(&["merge-base", commit, "@{u}"])?.trim() == commit)
}

fn replace(source: &Path, destination: &Path) -> Result<()> {
    remove(destination)?;
    if !exists(source) {
        return Ok(());
    }
    copy(source, destination)
}

fn exists(path: &Path) -> bool {
    path.symlink_metadata().is_ok()
}

fn remove(path: &Path) -> Result<()> {
    if path.is_dir() {
        return std::fs::remove_dir_all(path).with_context(|| format!("delete {}", path.display()));
    }
    remove_if_present(path)
}

fn copy(source: &Path, destination: &Path) -> Result<()> {
    let kind = source
        .symlink_metadata()
        .with_context(|| format!("read {}", source.display()))?
        .file_type();
    if kind.is_dir() {
        for entry in
            std::fs::read_dir(source).with_context(|| format!("read {}", source.display()))?
        {
            let name = entry
                .with_context(|| format!("read {}", source.display()))?
                .file_name();
            if name == IGNORED_FILE {
                continue;
            }
            copy(&source.join(&name), &destination.join(&name))?;
        }
        return Ok(());
    }
    if let Some(parent) = destination.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if kind.is_symlink() {
        let target =
            std::fs::read_link(source).with_context(|| format!("read {}", source.display()))?;
        std::os::unix::fs::symlink(&target, destination)
            .with_context(|| format!("link {}", destination.display()))?;
        return Ok(());
    }
    std::fs::copy(source, destination).with_context(|| format!("copy {}", source.display()))?;
    Ok(())
}

struct TempTree {
    main: Repo,
    repo: Repo,
}

impl TempTree {
    fn add(main: &Repo) -> Result<Self> {
        let temp = std::env::temp_dir();
        remove_stale_trees(&temp, STALE_TREE);
        if let Err(error) = main.git(&["worktree", "prune"]) {
            log::warn!("could not prune worktrees: {error}");
        }
        let path = temp.join(format!(
            "{TEMP_PREFIX}{}-{}-{}",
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

fn remove_stale_trees(dir: &Path, max_age: Duration) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let stale = entry.file_name().to_string_lossy().starts_with(TEMP_PREFIX)
            && entry
                .metadata()
                .and_then(|meta| meta.modified())
                .ok()
                .and_then(|modified| SystemTime::now().duration_since(modified).ok())
                .is_some_and(|age| age > max_age);
        if stale && let Err(error) = std::fs::remove_dir_all(&path) {
            log::warn!("could not delete {}: {error}", path.display());
        }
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

    #[test]
    fn a_root_level_file_is_pushed_alone() {
        let r = remote();
        r.write("a.txt", "local edit\n");
        r.write("scratch.txt", "untracked\n");

        push_change(&r.clone, &change("a.txt", "chore: update a"), "rcs/test")
            .unwrap()
            .unwrap();

        assert_eq!(run(&r.origin, &["show", "rcs/test:a.txt"]), "local edit\n");
        assert_eq!(
            run(&r.origin, &["show", "--name-only", "--format=", "rcs/test"]),
            "a.txt\n"
        );
    }

    #[test]
    fn a_path_missing_locally_and_upstream_is_unchanged() {
        let r = remote();

        let pushed = push_change(
            &r.clone,
            &change("skills/gone", "chore(skills): delete gone"),
            "rcs/test",
        )
        .unwrap();

        assert_eq!(pushed, None);
        assert_eq!(run(&r.origin, &["branch", "--list", "rcs/test"]), "");
    }

    #[test]
    fn a_symlink_in_a_skill_folder_is_pushed_as_a_symlink() {
        let r = remote();
        r.write("skills/plan/SKILL.md", "plan\n");
        std::os::unix::fs::symlink("SKILL.md", r.clone.join("skills/plan/link.md")).unwrap();
        std::os::unix::fs::symlink(".", r.clone.join("skills/plan/loop")).unwrap();

        push_change(
            &r.clone,
            &change("skills/plan", "feat(skills): add plan"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        let entry = run(&r.origin, &["ls-tree", "rcs/test", "skills/plan/link.md"]);
        assert!(entry.starts_with("120000 "), "{entry}");
        assert_eq!(
            run(
                &r.origin,
                &["cat-file", "-p", "rcs/test:skills/plan/link.md"]
            ),
            "SKILL.md"
        );
    }

    #[test]
    fn a_skill_behind_origin_is_not_pushed() {
        let r = remote();
        r.push_commit("skills/plan/SKILL.md", "old\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.push_commit("skills/plan/SKILL.md", "newer upstream\n");
        r.write("skills/plan/SKILL.md", "local edit of old\n");

        let error = push_change(
            &r.clone,
            &change("skills/plan", "chore(skills): update plan"),
            "rcs/test",
        )
        .unwrap_err();

        assert!(
            error.to_string().contains("behind origin for skills/plan"),
            "{error:#}"
        );
        assert_eq!(run(&r.origin, &["branch", "--list", "rcs/test"]), "");
    }

    #[test]
    fn a_skill_change_names_the_skill_folder_relative_to_the_agents_dir() {
        let agents = Path::new("/home/me/.agents");

        let change = skill_change(
            agents,
            &agents.join("skills/plan/SKILL.md"),
            SkillAction::Update,
        )
        .unwrap();

        assert_eq!(change.paths, [PathBuf::from("skills/plan")]);
        assert_eq!(change.message, "chore(skills): update plan");
    }

    #[test]
    fn a_skill_outside_the_agents_dir_has_no_change() {
        let change = skill_change(
            Path::new("/home/me/.agents"),
            Path::new("/elsewhere/skills/plan/SKILL.md"),
            SkillAction::Add,
        );

        assert!(change.is_err());
    }

    #[test]
    fn the_rules_change_publishes_agents_md() {
        let change = rules_change();

        assert_eq!(change.paths, [PathBuf::from("AGENTS.md")]);
        assert_eq!(change.message, "chore(rules): update AGENTS.md");
    }

    #[test]
    fn each_skill_action_commits_with_its_prefix_and_the_skill_name() {
        let agents = Path::new("/home/me/.agents");
        let skill_md = agents.join("skills/plan/SKILL.md");

        for (action, message) in [
            (SkillAction::Add, "feat(skills): add plan"),
            (SkillAction::Update, "chore(skills): update plan"),
            (SkillAction::Delete, "chore(skills): delete plan"),
        ] {
            assert_eq!(
                skill_change(agents, &skill_md, action).unwrap().message,
                message
            );
        }
    }

    #[test]
    fn publishing_uses_the_remote_of_the_upstream_whatever_its_name() {
        let r = remote();
        run(&r.clone, &["remote", "rename", "origin", "upstream"]);
        r.write("skills/plan/SKILL.md", "new\n");

        let commit = push_change(
            &r.clone,
            &change("skills/plan", "feat(skills): add plan"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert_eq!(run(&r.origin, &["rev-parse", "rcs/test"]).trim(), commit);
        assert_eq!(
            upstream(&Repo::new(r.clone.clone())).unwrap(),
            ("upstream".to_string(), "main".to_string())
        );
    }

    #[test]
    fn ds_store_files_are_not_copied_into_the_commit() {
        let r = remote();
        r.write("skills/plan/SKILL.md", "plan\n");
        r.write("skills/plan/.DS_Store", "junk");
        r.write("skills/plan/sub/.DS_Store", "junk");
        r.write("skills/plan/sub/notes.md", "notes\n");

        push_change(
            &r.clone,
            &change("skills/plan", "feat(skills): add plan"),
            "rcs/test",
        )
        .unwrap()
        .unwrap();

        assert_eq!(
            run(&r.origin, &["ls-tree", "-r", "--name-only", "rcs/test"]),
            "a.txt\nskills/plan/SKILL.md\nskills/plan/sub/notes.md\n"
        );
    }

    #[test]
    fn a_local_commit_to_the_skill_is_not_behind_but_an_upstream_change_is() {
        let r = remote();
        r.push_commit("skills/plan/SKILL.md", "old\n");
        run(&r.clone, &["pull", "-q", "--ff-only"]);
        r.write("skills/plan/SKILL.md", "local\n");
        run(&r.clone, &["commit", "-q", "-am", "local"]);

        let pushed = push_change(
            &r.clone,
            &change("skills/plan", "chore(skills): update plan"),
            "rcs/test",
        );
        assert!(pushed.unwrap().is_some());

        r.push_commit("skills/plan/SKILL.md", "upstream\n");
        let error = push_change(
            &r.clone,
            &change("skills/plan", "chore(skills): update plan"),
            "rcs/test2",
        )
        .unwrap_err();
        assert!(error.to_string().contains("behind origin"), "{error:#}");
    }

    #[test]
    fn only_old_leftover_publish_folders_are_removed() {
        let dir = tempfile::tempdir().unwrap();
        let old = dir.path().join(format!("{TEMP_PREFIX}1-1-0"));
        let other = dir.path().join("other-1");
        let fresh = dir.path().join(format!("{TEMP_PREFIX}2-2-0"));
        for path in [&old, &other, &fresh] {
            std::fs::create_dir(path).unwrap();
        }
        let long_ago = SystemTime::now() - Duration::from_secs(7200);
        for path in [&old, &other] {
            std::fs::File::open(path)
                .unwrap()
                .set_modified(long_ago)
                .unwrap();
        }

        remove_stale_trees(dir.path(), STALE_TREE);

        assert!(!old.exists());
        assert!(other.exists());
        assert!(fresh.exists());
    }
}
