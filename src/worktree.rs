use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};

use crate::git::Repo;

const FORBIDDEN_IN_BRANCH: [char; 7] = ['~', '^', ':', '?', '*', '[', '\\'];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FeatureWorktree {
    NewBranch,
    ExistingBranch,
    ExistingWorktree,
}

impl FeatureWorktree {
    pub fn runs_setup(self) -> bool {
        self == FeatureWorktree::NewBranch
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: Option<String>,
    pub head: String,
}

fn git(repo: &Path, args: &[&str]) -> Result<String> {
    let stdout = Repo::new(repo.to_path_buf()).git(args)?;
    Ok(stdout.trim().to_string())
}

fn canonical(path: &Path) -> PathBuf {
    path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
}

pub fn repo_name(repo: &Path) -> Result<String> {
    let common = git(repo, &["rev-parse", "--git-common-dir"])?;
    let common = canonical(&repo.join(common));
    common
        .parent()
        .and_then(Path::file_name)
        .map(|name| name.to_string_lossy().into_owned())
        .context("repository has no folder name")
}

pub fn slugify(title: &str) -> String {
    let mut slug = String::new();
    for c in title.chars() {
        if c.is_ascii_alphanumeric() {
            slug.push(c.to_ascii_lowercase());
        } else if !slug.ends_with('-') {
            slug.push('-');
        }
    }
    slug.truncate(40);
    slug.trim_matches('-').to_string()
}

pub fn branch_dir_name(branch: &str) -> String {
    branch.replace('/', "-")
}

pub fn feature_worktree_path(root: &Path, repo: &str, branch: &str) -> PathBuf {
    root.join(repo).join(branch_dir_name(branch))
}

pub fn review_worktree_path(root: &Path, repo: &str, number: u64) -> PathBuf {
    root.join(repo).join(format!("review-{number}"))
}

pub fn default_branch(repo: &Path) -> String {
    let head = git(
        repo,
        &["symbolic-ref", "--short", "refs/remotes/origin/HEAD"],
    );
    head.ok()
        .and_then(|head| head.strip_prefix("origin/").map(str::to_string))
        .unwrap_or_else(|| "main".to_string())
}

pub fn check_branch_name(name: &str) -> Result<()> {
    let valid = !name.is_empty()
        && !name.starts_with('-')
        && !name.contains("..")
        && !name.ends_with(".lock")
        && !name.ends_with('/')
        && !name
            .chars()
            .any(|c| c.is_whitespace() || c.is_control() || FORBIDDEN_IN_BRANCH.contains(&c));
    if !valid {
        bail!("invalid branch name {name:?}");
    }
    Ok(())
}

pub fn create_feature_worktree(repo: &Path, branch: &str, path: &Path) -> Result<FeatureWorktree> {
    git(repo, &["worktree", "prune"])?;
    if is_worktree(repo, path)? {
        return Ok(FeatureWorktree::ExistingWorktree);
    }
    let path = path.to_string_lossy();
    if !git(repo, &["branch", "--list", branch])?.is_empty() {
        git(repo, &["worktree", "add", &path, branch])?;
        return Ok(FeatureWorktree::ExistingBranch);
    }
    let base = format!("origin/{}", default_branch(repo));
    git(repo, &["fetch", "origin"])?;
    git(
        repo,
        &["worktree", "add", "--no-track", "-b", branch, &path, &base],
    )?;
    Ok(FeatureWorktree::NewBranch)
}

pub fn create_branch_worktree(repo: &Path, branch: &str, path: &Path) -> Result<()> {
    check_branch_name(branch)?;
    git(repo, &["fetch", "origin", branch])?;
    let path = path.to_string_lossy();
    if git(repo, &["branch", "--list", branch])?.is_empty() {
        let remote = format!("origin/{branch}");
        git(
            repo,
            &["worktree", "add", "--track", "-b", branch, &path, &remote],
        )?;
    } else {
        git(repo, &["worktree", "add", &path, branch])?;
    }
    Ok(())
}

pub fn create_review_worktree(
    repo: &Path,
    head_ref: &str,
    target: &str,
    path: &Path,
) -> Result<()> {
    check_branch_name(target)?;
    git(repo, &["worktree", "prune"])?;
    if is_worktree(repo, path)? {
        git(path, &["fetch", "origin", head_ref, target])?;
        git(path, &["checkout", "--detach", "FETCH_HEAD"])?;
        return Ok(());
    }
    git(repo, &["fetch", "origin", head_ref, target])?;
    git(
        repo,
        &[
            "worktree",
            "add",
            "--detach",
            &path.to_string_lossy(),
            "FETCH_HEAD",
        ],
    )?;
    Ok(())
}

fn is_worktree(repo: &Path, path: &Path) -> Result<bool> {
    let target = canonical(path);
    Ok(list_worktrees(repo)?
        .iter()
        .any(|info| canonical(&info.path) == target))
}

pub fn remove_worktree(repo: &Path, path: &Path, branch: Option<&str>) -> Result<()> {
    remove(repo, path, branch, &[])
}

pub fn force_remove_worktree(repo: &Path, path: &Path, branch: Option<&str>) -> Result<()> {
    remove(repo, path, branch, &["--force"])
}

fn remove(repo: &Path, path: &Path, branch: Option<&str>, flags: &[&str]) -> Result<()> {
    git(repo, &["worktree", "prune"])?;
    if is_worktree(repo, path)? {
        let path = path.to_string_lossy();
        let mut args = vec!["worktree", "remove"];
        args.extend_from_slice(flags);
        args.push(&path);
        git(repo, &args)?;
    }
    if let Some(branch) = branch
        && !git(repo, &["branch", "--list", branch])?.is_empty()
    {
        delete_branch(repo, branch)?;
    }
    Ok(())
}

pub fn delete_branch(repo: &Path, branch: &str) -> Result<()> {
    git(repo, &["branch", "-D", branch])?;
    Ok(())
}

pub fn list_worktrees(repo: &Path) -> Result<Vec<WorktreeInfo>> {
    let listing = git(repo, &["worktree", "list", "--porcelain"])?;
    let mut worktrees = Vec::new();
    for block in listing.split("\n\n") {
        let mut path = None;
        let mut head = String::new();
        let mut branch = None;
        for line in block.lines() {
            if let Some(value) = line.strip_prefix("worktree ") {
                path = Some(PathBuf::from(value));
            } else if let Some(value) = line.strip_prefix("HEAD ") {
                head = value.to_string();
            } else if let Some(value) = line.strip_prefix("branch refs/heads/") {
                branch = Some(value.to_string());
            }
        }
        if let Some(path) = path {
            worktrees.push(WorktreeInfo { path, branch, head });
        }
    }
    Ok(worktrees)
}

pub fn orphaned_worktrees(
    repo: &Path,
    root: &Path,
    known: &[PathBuf],
) -> Result<Vec<WorktreeInfo>> {
    let repo_dir = canonical(&root.join(repo_name(repo)?));
    let known: Vec<PathBuf> = known.iter().map(|path| canonical(path)).collect();
    Ok(list_worktrees(repo)?
        .into_iter()
        .skip(1)
        .filter(|info| {
            let path = canonical(&info.path);
            path.starts_with(&repo_dir) && !known.contains(&path)
        })
        .collect())
}

pub fn stale_branches(repo: &Path, in_use: &[String]) -> Result<Vec<String>> {
    let default = default_branch(repo);
    let merged = git(
        repo,
        &[
            "branch",
            "--merged",
            &format!("origin/{default}"),
            "--format=%(refname:short)",
        ],
    )?;
    let gone = git(
        repo,
        &[
            "for-each-ref",
            "--format=%(refname:short) %(upstream:track)",
            "refs/heads",
        ],
    )?;
    let gone = gone
        .lines()
        .filter(|line| line.ends_with("[gone]"))
        .filter_map(|line| line.split(' ').next());
    let mut stale: Vec<String> = Vec::new();
    for name in merged.lines().chain(gone) {
        let excluded = name == default || in_use.iter().any(|used| used == name);
        if !excluded && !stale.iter().any(|seen| seen == name) {
            stale.push(name.to_string());
        }
    }
    Ok(stale)
}

pub fn setup_script(worktree: &Path) -> Option<PathBuf> {
    let script = worktree.join(".rcs/setup.sh");
    script.is_file().then_some(script)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command;

    use crate::git::remote_fixture::{Remote, remote};
    use crate::git::run;

    const PULL_REF: &str = "refs/pull/7/head";

    fn commit(dir: &Path, file: &str) {
        std::fs::write(dir.join(file), file).unwrap();
        run(dir, &["add", "."]);
        run(dir, &["commit", "-m", file]);
    }

    struct Fixture {
        remote: Remote,
        origin: PathBuf,
        repo: PathBuf,
        root: PathBuf,
    }

    fn fixture() -> Fixture {
        let remote = remote();
        let root = remote.base.join("worktrees");
        std::fs::create_dir_all(&root).unwrap();
        Fixture {
            origin: remote.origin.clone(),
            repo: remote.clone.clone(),
            root,
            remote,
        }
    }

    #[test]
    fn creates_feature_worktree_from_fresh_origin_without_upstream() {
        let f = fixture();
        f.remote.push_commit("b.txt", "b\n");
        let path = feature_worktree_path(&f.root, "shop", "feat/1-cart");
        assert_eq!(path, f.root.join("shop/feat-1-cart"));
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        let head = run(&path, &["rev-parse", "HEAD"]);
        assert_eq!(head, run(&f.origin, &["rev-parse", "main"]));
        assert_eq!(
            run(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "feat/1-cart"
        );
        let upstream = Command::new("git")
            .args(["rev-parse", "--abbrev-ref", "feat/1-cart@{upstream}"])
            .current_dir(&f.repo)
            .output()
            .unwrap();
        assert!(!upstream.status.success());
    }

    #[test]
    fn a_branch_worktree_checks_out_the_fetched_remote_branch_with_its_upstream() {
        let f = fixture();
        let head = f.remote.push_ref("refs/heads/feat/7-fix", "b.txt");
        let path = f.root.join("shop/feat-7-fix");

        create_branch_worktree(&f.repo, "feat/7-fix", &path).unwrap();

        assert_eq!(run(&path, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            run(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "feat/7-fix"
        );
        assert_eq!(
            run(
                &f.repo,
                &["rev-parse", "--abbrev-ref", "feat/7-fix@{upstream}"]
            )
            .trim(),
            "origin/feat/7-fix"
        );
    }

    #[test]
    fn a_branch_worktree_reuses_an_existing_local_branch() {
        let f = fixture();
        f.remote.push_ref("refs/heads/feat/7-fix", "b.txt");
        run(&f.repo, &["fetch", "origin"]);
        run(&f.repo, &["branch", "feat/7-fix", "origin/feat/7-fix"]);
        let path = f.root.join("shop/feat-7-fix");

        create_branch_worktree(&f.repo, "feat/7-fix", &path).unwrap();

        assert_eq!(
            run(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "feat/7-fix"
        );
    }

    #[test]
    fn a_review_worktree_is_a_detached_checkout_of_the_fetched_mr_head() {
        let f = fixture();
        let head = f.remote.push_ref(PULL_REF, "b.txt");
        let path = review_worktree_path(&f.root, "shop", 7);

        create_review_worktree(&f.repo, "pull/7/head", "main", &path).unwrap();

        assert_eq!(run(&path, &["rev-parse", "HEAD"]), head);
        assert_eq!(
            run(&path, &["rev-parse", "--abbrev-ref", "HEAD"]).trim(),
            "HEAD"
        );
    }

    #[test]
    fn an_existing_review_worktree_moves_to_the_new_mr_head() {
        let f = fixture();
        f.remote.push_ref(PULL_REF, "b.txt");
        let path = review_worktree_path(&f.root, "shop", 7);
        create_review_worktree(&f.repo, "pull/7/head", "main", &path).unwrap();
        let head = f.remote.push_ref(PULL_REF, "c.txt");

        create_review_worktree(&f.repo, "pull/7/head", "main", &path).unwrap();

        assert_eq!(run(&path, &["rev-parse", "HEAD"]), head);
        assert_eq!(list_worktrees(&f.repo).unwrap().len(), 2);
    }

    fn origin_main_is_fresh(f: &Fixture) {
        assert_eq!(
            run(&f.repo, &["rev-parse", "origin/main"]),
            run(&f.origin, &["rev-parse", "main"])
        );
    }

    #[test]
    fn a_new_review_worktree_fetches_the_mr_target_branch() {
        let f = fixture();
        f.remote.push_ref(PULL_REF, "b.txt");
        f.remote.push_commit("c.txt", "c\n");
        let path = review_worktree_path(&f.root, "shop", 7);

        create_review_worktree(&f.repo, "pull/7/head", "main", &path).unwrap();

        origin_main_is_fresh(&f);
    }

    #[test]
    fn a_reused_review_worktree_fetches_the_mr_target_branch() {
        let f = fixture();
        let head = f.remote.push_ref(PULL_REF, "b.txt");
        let path = review_worktree_path(&f.root, "shop", 7);
        create_review_worktree(&f.repo, "pull/7/head", "main", &path).unwrap();
        f.remote.push_commit("c.txt", "c\n");

        create_review_worktree(&f.repo, "pull/7/head", "main", &path).unwrap();

        origin_main_is_fresh(&f);
        assert_eq!(run(&path, &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn create_reports_git_stderr() {
        let f = fixture();
        let path = f.root.join("shop/x");
        std::fs::create_dir_all(&path).unwrap();
        std::fs::write(path.join("in-the-way.txt"), "").unwrap();

        let error = create_feature_worktree(&f.repo, "x", &path).unwrap_err();

        assert!(error.to_string().contains("already exists"), "{error}");
    }

    #[test]
    fn a_new_feature_worktree_gets_a_new_branch_and_runs_setup() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");

        let created = create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();

        assert_eq!(created, FeatureWorktree::NewBranch);
        assert!(created.runs_setup());
    }

    #[test]
    fn a_feature_worktree_reuses_an_existing_local_branch_without_setup() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        commit(&path, "work.txt");
        let head = run(&path, &["rev-parse", "HEAD"]);
        run(&f.repo, &["worktree", "remove", path.to_str().unwrap()]);

        let created = create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();

        assert_eq!(created, FeatureWorktree::ExistingBranch);
        assert!(!created.runs_setup());
        assert_eq!(run(&path, &["rev-parse", "HEAD"]), head);
    }

    #[test]
    fn a_feature_worktree_reuses_an_existing_worktree_at_its_path() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();

        let created = create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();

        assert_eq!(created, FeatureWorktree::ExistingWorktree);
        assert!(!created.runs_setup());
        assert_eq!(list_worktrees(&f.repo).unwrap().len(), 2);
    }

    #[test]
    fn ordinary_branch_names_are_valid() {
        for name in ["feat/12-cart", "refs/heads/main", "release-1.2", "fix_x"] {
            assert!(check_branch_name(name).is_ok(), "{name}");
        }
    }

    #[test]
    fn branch_names_that_git_could_misread_are_rejected() {
        for name in [
            "",
            "-b",
            "--upload-pack=x",
            "a..b",
            "a b",
            "a\tb",
            "a\u{7}b",
            "a~1",
            "a^",
            "a:b",
            "a?",
            "a*",
            "a[b",
            "a\\b",
            "main.lock",
            "feat/",
        ] {
            let error = check_branch_name(name).unwrap_err();
            assert!(error.to_string().contains(&format!("{name:?}")), "{error}");
        }
    }

    #[test]
    fn a_branch_worktree_rejects_an_invalid_remote_branch_name() {
        let f = fixture();
        let path = f.root.join("shop/x");

        let error = create_branch_worktree(&f.repo, "--upload-pack=x", &path).unwrap_err();

        assert!(error.to_string().contains("--upload-pack=x"), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn a_review_worktree_rejects_an_invalid_target_branch_name() {
        let f = fixture();
        f.remote.push_ref(PULL_REF, "b.txt");
        let path = review_worktree_path(&f.root, "shop", 7);

        let error = create_review_worktree(&f.repo, "pull/7/head", "-x", &path).unwrap_err();

        assert!(error.to_string().contains("\"-x\""), "{error}");
        assert!(!path.exists());
    }

    #[test]
    fn remove_deletes_folder_and_branch() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        remove_worktree(&f.repo, &path, Some("feat/1-cart")).unwrap();
        assert!(!path.exists());
        assert_eq!(run(&f.repo, &["branch", "--list", "feat/1-cart"]), "");
    }

    #[test]
    fn removing_twice_is_ok() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        remove_worktree(&f.repo, &path, Some("feat/1-cart")).unwrap();

        remove_worktree(&f.repo, &path, Some("feat/1-cart")).unwrap();
    }

    #[test]
    fn remove_finishes_when_the_branch_is_already_gone() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        run(&f.repo, &["worktree", "remove", path.to_str().unwrap()]);
        run(&f.repo, &["branch", "-D", "feat/1-cart"]);

        remove_worktree(&f.repo, &path, Some("feat/1-cart")).unwrap();
    }

    #[test]
    fn remove_prunes_a_worktree_whose_folder_was_deleted() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        std::fs::remove_dir_all(&path).unwrap();

        remove_worktree(&f.repo, &path, Some("feat/1-cart")).unwrap();

        assert_eq!(list_worktrees(&f.repo).unwrap().len(), 1);
        assert_eq!(run(&f.repo, &["branch", "--list", "feat/1-cart"]), "");
    }

    #[test]
    fn remove_refuses_dirty_worktree() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        std::fs::write(path.join("a.txt"), "dirty").unwrap();
        assert!(remove_worktree(&f.repo, &path, Some("feat/1-cart")).is_err());
        assert!(path.exists());
    }

    #[test]
    fn force_remove_deletes_a_dirty_worktree_and_its_unpushed_branch() {
        let f = fixture();
        let path = f.root.join("shop/feat-1-cart");
        create_feature_worktree(&f.repo, "feat/1-cart", &path).unwrap();
        commit(&path, "unpushed.txt");
        std::fs::write(path.join("a.txt"), "changed").unwrap();
        std::fs::write(path.join("new.txt"), "untracked").unwrap();

        force_remove_worktree(&f.repo, &path, Some("feat/1-cart")).unwrap();

        assert!(!path.exists());
        assert_eq!(list_worktrees(&f.repo).unwrap().len(), 1);
        assert_eq!(run(&f.repo, &["branch", "--list", "feat/1-cart"]), "");
    }

    #[test]
    fn lists_only_unknown_worktrees_under_root() {
        let f = fixture();
        let known = f.root.join("shop/known");
        let orphan = f.root.join("shop/orphan");
        let elsewhere = f.root.join("elsewhere");
        create_feature_worktree(&f.repo, "known", &known).unwrap();
        create_feature_worktree(&f.repo, "orphan", &orphan).unwrap();
        create_feature_worktree(&f.repo, "elsewhere", &elsewhere).unwrap();
        let found = orphaned_worktrees(&f.repo, &f.root, &[known]).unwrap();
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].path, orphan);
        assert_eq!(found[0].branch.as_deref(), Some("orphan"));
        assert_eq!(list_worktrees(&f.repo).unwrap().len(), 4);
    }

    #[test]
    fn lists_merged_and_gone_branches_but_not_default_or_in_use() {
        let f = fixture();
        run(&f.repo, &["branch", "merged"]);
        run(&f.repo, &["branch", "in-use"]);
        run(&f.repo, &["checkout", "-b", "gone"]);
        commit(&f.repo, "g.txt");
        run(&f.repo, &["push", "-u", "origin", "gone"]);
        run(&f.repo, &["checkout", "-b", "open"]);
        commit(&f.repo, "o.txt");
        run(&f.repo, &["checkout", "main"]);
        run(&f.origin, &["branch", "-D", "gone"]);
        run(&f.repo, &["fetch", "--prune", "origin"]);
        let mut found = stale_branches(&f.repo, &["in-use".to_string()]).unwrap();
        found.sort();
        assert_eq!(found, ["gone", "merged"]);
    }

    #[test]
    fn names_and_paths() {
        let f = fixture();
        let path = f.root.join("shop/wt");
        create_feature_worktree(&f.repo, "wt", &path).unwrap();
        assert_eq!(repo_name(&path).unwrap(), "shop");
        assert_eq!(repo_name(&f.repo).unwrap(), "shop");
        assert_eq!(slugify("Fix the Cart: empty!"), "fix-the-cart-empty");
        assert_eq!(slugify(&"abcdefghi ".repeat(10)).len(), 39);
        assert_eq!(branch_dir_name("feat/1-x"), "feat-1-x");
        assert_eq!(
            review_worktree_path(&f.root, "shop", 7),
            f.root.join("shop/review-7")
        );
        assert_eq!(default_branch(&f.repo), "main");
        run(&f.repo, &["remote", "set-head", "origin", "-d"]);
        assert_eq!(default_branch(&f.repo), "main");
        assert_eq!(setup_script(&path), None);
        std::fs::create_dir_all(path.join(".rcs")).unwrap();
        std::fs::write(path.join(".rcs/setup.sh"), "").unwrap();
        assert_eq!(setup_script(&path), Some(path.join(".rcs/setup.sh")));
    }
}
