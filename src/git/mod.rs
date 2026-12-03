pub mod parse;
pub mod patch;
#[cfg(test)]
pub(crate) mod remote_fixture;

use std::io::Write as _;
use std::os::unix::process::CommandExt as _;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::Duration;

use anyhow::{Context as _, Result, bail};

use crate::process::{terminate_group, wait_with_timeout};

use self::parse::{
    Branch, Change, Commit, FileStatus, Stash, parse_branches, parse_log, parse_stashes,
    parse_status,
};

const NETWORK_TIMEOUT: Duration = Duration::from_secs(120);
const STASH_REF: &str = "stash@{";
const NOT_MERGED: &str = "is not fully merged";
const PLAIN_DIFF: [&str; 2] = ["--no-color", "--no-ext-diff"];
const NON_INTERACTIVE_ENV: [(&str, &str); 2] = [
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_SSH_COMMAND", "ssh -o BatchMode=yes"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BranchDelete {
    Deleted,
    NotMerged,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Repo {
    pub worktree: PathBuf,
}

impl Repo {
    pub fn new(worktree: PathBuf) -> Self {
        Self { worktree }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new("git");
        command
            .args([
                "--no-optional-locks",
                "-c",
                "diff.noprefix=false",
                "-c",
                "diff.mnemonicPrefix=false",
                "-c",
                "core.quotepath=false",
            ])
            .args(args)
            .current_dir(&self.worktree);
        for (name, value) in NON_INTERACTIVE_ENV {
            if std::env::var_os(name).is_none() {
                command.env(name, value);
            }
        }
        command
    }

    pub(crate) fn output(
        &self,
        args: &[&str],
        ok_codes: &[i32],
        stdin: Option<&str>,
    ) -> Result<Vec<u8>> {
        execute(self.command(args), args, ok_codes, stdin, None)
    }

    pub(crate) fn network(&self, args: &[&str]) -> Result<String> {
        let stdout = execute(self.command(args), args, &[0], None, Some(NETWORK_TIMEOUT))?;
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }

    pub(crate) fn git(&self, args: &[&str]) -> Result<String> {
        let stdout = self.output(args, &[0], None)?;
        Ok(String::from_utf8_lossy(&stdout).into_owned())
    }

    pub fn count(&self, range: &str) -> Result<usize> {
        let count = self.git(&["rev-list", "--count", range])?;
        count
            .trim()
            .parse()
            .with_context(|| format!("count commits in {range}"))
    }

    fn has_head(&self) -> bool {
        self.git(&["rev-parse", "--verify", "-q", "HEAD"]).is_ok()
    }

    pub fn status(&self) -> Result<Vec<FileStatus>> {
        let out = self.output(
            &["status", "--porcelain=v2", "-z", "--untracked-files=all"],
            &[0],
            None,
        )?;
        Ok(parse_status(&out))
    }

    pub fn diff(&self, file: &FileStatus, staged: bool) -> Result<String> {
        let base = [&["diff"][..], &PLAIN_DIFF].concat();
        if file.unstaged == Change::Untracked && !staged {
            let args = [&base[..], &["--no-index", "--", "/dev/null", &file.path]].concat();
            let out = self.output(&args, &[0, 1], None)?;
            return Ok(String::from_utf8_lossy(&out).into_owned());
        }
        let mut args = base;
        if staged {
            args.extend(["--cached", "-M"]);
        }
        args.extend(["--", &file.path]);
        if let Some(orig) = file.orig_path.as_deref().filter(|_| staged) {
            args.push(orig);
        }
        self.git(&args)
    }

    pub fn branch_diff(&self, default_branch: &str) -> Result<String> {
        let base = format!("origin/{default_branch}");
        let merge_base = self.git(&["merge-base", &base, "HEAD"])?;
        let args = [&["diff"][..], &PLAIN_DIFF, &[merge_base.trim()]].concat();
        self.git(&args)
    }

    pub fn stage(&self, paths: &[String]) -> Result<()> {
        let args = [&["add", "-A", "--"][..], &as_strs(paths)].concat();
        self.git(&args).map(drop)
    }

    pub fn unstage(&self, paths: &[String]) -> Result<()> {
        let command: &[&str] = if self.has_head() {
            &["reset", "-q", "--"]
        } else {
            &["rm", "--cached", "-q", "-r", "--"]
        };
        let args = [command, &as_strs(paths)].concat();
        self.git(&args).map(drop)
    }

    pub fn stage_all(&self) -> Result<()> {
        self.git(&["add", "-A"]).map(drop)
    }

    pub fn discard(&self, file: &FileStatus) -> Result<()> {
        let is_new = file.unstaged == Change::Untracked
            || file.staged == Change::Added
            || file.unstaged == Change::Added;
        if file.unstaged != Change::Untracked && (is_new || file.orig_path.is_some()) {
            let mut paths = vec![file.path.clone()];
            paths.extend(file.orig_path.clone());
            self.unstage(&paths)?;
        }
        if is_new || file.orig_path.is_some() {
            std::fs::remove_file(self.worktree.join(&file.path))
                .with_context(|| format!("delete {}", file.path))?;
        }
        if is_new {
            return Ok(());
        }
        let path = file.orig_path.as_deref().unwrap_or(&file.path);
        self.git(&["checkout", "HEAD", "--", path]).map(drop)
    }

    pub fn intent_to_add(&self, path: &str) -> Result<()> {
        self.git(&["add", "-N", "--", path]).map(drop)
    }

    pub fn apply_cached(&self, patch: &str, reverse: bool) -> Result<()> {
        let mut args = vec!["apply", "--cached"];
        if reverse {
            args.push("--reverse");
        }
        args.push("-");
        self.output(&args, &[0], Some(patch)).map(drop)
    }

    pub fn commit(&self, message: &str) -> Result<()> {
        self.git(&["commit", "-q", "-m", message]).map(drop)
    }

    pub fn branches(&self) -> Result<Vec<Branch>> {
        let out = self.git(&[
            "for-each-ref",
            "--format=%(HEAD)%1f%(refname:short)%1f%(upstream:short)%1f%(upstream:track,nobracket)",
            "refs/heads",
        ])?;
        Ok(parse_branches(&out))
    }

    pub fn checkout(&self, branch: &str) -> Result<()> {
        self.git(&["switch", branch]).map(drop)
    }

    pub fn create_branch(&self, name: &str) -> Result<()> {
        self.git(&["switch", "-c", name]).map(drop)
    }

    pub fn delete_branch(&self, name: &str) -> Result<BranchDelete> {
        let args = ["branch", "-d", name];
        let mut command = self.command(&args);
        command.env("LC_ALL", "C");
        match execute(command, &args, &[0], None, None) {
            Ok(_) => Ok(BranchDelete::Deleted),
            Err(err) if err.to_string().contains(NOT_MERGED) => Ok(BranchDelete::NotMerged),
            Err(err) => Err(err),
        }
    }

    pub fn force_delete_branch(&self, name: &str) -> Result<()> {
        self.git(&["branch", "-D", name]).map(drop)
    }

    pub fn rename_branch(&self, old: &str, new: &str) -> Result<()> {
        self.git(&["branch", "-m", "--", old, new]).map(drop)
    }

    pub fn merge(&self, branch: &str) -> Result<()> {
        self.git(&["merge", "--no-edit", branch]).map(drop)
    }

    pub fn revert(&self, hash: &str) -> Result<()> {
        let parents = self.git(&["rev-list", "--parents", "-n1", hash])?;
        let mut args = vec!["revert", "--no-edit"];
        if parents.split_whitespace().count() > 2 {
            args.extend(["-m", "1"]);
        }
        args.push(hash);
        self.git(&args).map(drop)
    }

    pub fn pull(&self) -> Result<()> {
        self.git(&["pull", "--no-edit"]).map(drop)
    }

    pub fn push(&self) -> Result<()> {
        if self.has_upstream() {
            return self.git(&["push"]).map(drop);
        }
        let remote = self.push_remote()?;
        self.git(&["push", "-u", &remote, "HEAD"]).map(drop)
    }

    pub fn fetch(&self) -> Result<()> {
        self.git(&["fetch", "--all", "--prune"]).map(drop)
    }

    fn has_upstream(&self) -> bool {
        self.git(&["rev-parse", "--verify", "-q", "@{upstream}"])
            .is_ok()
    }

    fn push_remote(&self) -> Result<String> {
        let remotes = self.git(&["remote"])?;
        let name = remotes
            .lines()
            .find(|name| *name == "origin")
            .or_else(|| remotes.lines().next())
            .context("the repository has no remote")?;
        Ok(name.to_string())
    }

    pub fn log(&self, limit: usize) -> Result<Vec<Commit>> {
        if !self.has_head() {
            return Ok(Vec::new());
        }
        let out = self.git(&[
            "log",
            &format!("-n{limit}"),
            "--format=%H%x1f%h%x1f%an%x1f%at%x1f%s%x1e",
        ])?;
        Ok(parse_log(&out))
    }

    pub fn show(&self, hash: &str) -> Result<String> {
        let show = ["show", "--format=", "--patch", "--diff-merges=first-parent"];
        self.git(&[&show[..], &PLAIN_DIFF, &[hash]].concat())
    }

    pub fn stashes(&self) -> Result<Vec<Stash>> {
        let out = self.git(&["stash", "list", "--format=%gd%x1f%s"])?;
        Ok(parse_stashes(&out))
    }

    pub fn stash_push(&self) -> Result<()> {
        self.git(&["stash", "push", "-q", "--include-untracked"])
            .map(drop)
    }

    pub fn stash_apply(&self, index: usize) -> Result<()> {
        self.git(&["stash", "apply", "-q", &stash_ref(index)])
            .map(drop)
    }

    pub fn stash_pop(&self, index: usize) -> Result<()> {
        self.git(&["stash", "pop", "-q", &stash_ref(index)])
            .map(drop)
    }

    pub fn stash_drop(&self, index: usize) -> Result<()> {
        self.git(&["stash", "drop", "-q", &stash_ref(index)])
            .map(drop)
    }

    pub fn stash_show(&self, index: usize) -> Result<String> {
        let stash = stash_ref(index);
        let show = ["stash", "show", "-p", "--include-untracked"];
        self.git(&[&show[..], &PLAIN_DIFF, &[&stash]].concat())
    }
}

fn execute(
    mut command: Command,
    args: &[&str],
    ok_codes: &[i32],
    stdin: Option<&str>,
    timeout: Option<Duration>,
) -> Result<Vec<u8>> {
    command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    if timeout.is_some() {
        command.process_group(0);
    }
    let mut child = command.spawn().context("run git")?;
    if let (Some(input), Some(mut pipe)) = (stdin, child.stdin.take()) {
        pipe.write_all(input.as_bytes()).context("write to git")?;
    }
    let output = match timeout {
        None => child.wait_with_output().context("run git")?,
        Some(timeout) => match wait_with_timeout(&mut child, timeout).context("run git")? {
            Some(output) => output,
            None => {
                terminate_group(child.id() as libc::pid_t);
                let _ = child.wait();
                bail!("git {} timed out after {timeout:?}", args[0]);
            }
        },
    };
    if !output
        .status
        .code()
        .is_some_and(|code| ok_codes.contains(&code))
    {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let reason = if stderr.trim().is_empty() {
            stdout.trim()
        } else {
            stderr.trim()
        };
        bail!("git {} failed: {reason}", args[0]);
    }
    Ok(output.stdout)
}

fn stash_ref(index: usize) -> String {
    format!("{STASH_REF}{index}}}")
}

fn as_strs(paths: &[String]) -> Vec<&str> {
    paths.iter().map(String::as_str).collect()
}

#[cfg(test)]
pub(crate) fn run(dir: &std::path::Path, args: &[&str]) -> String {
    let output = Command::new("git")
        .args(["-c", "init.defaultBranch=main"])
        .args(args)
        .current_dir(dir)
        .env("GIT_AUTHOR_NAME", "t")
        .env("GIT_AUTHOR_EMAIL", "t@t")
        .env("GIT_COMMITTER_NAME", "t")
        .env("GIT_COMMITTER_EMAIL", "t@t")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

#[cfg(test)]
mod tests {

    use super::parse::Change;
    use super::patch::{RowRef, Side, hunk_patch, lines_patch, parse_patch, row_of};
    use super::*;

    struct Fixture {
        _tmp: tempfile::TempDir,
        dir: PathBuf,
        repo: Repo,
    }

    impl Fixture {
        fn write(&self, file: &str, text: &str) {
            std::fs::write(self.dir.join(file), text).unwrap();
        }

        fn read(&self, file: &str) -> String {
            std::fs::read_to_string(self.dir.join(file)).unwrap()
        }

        fn commit_all(&self, message: &str) {
            run(&self.dir, &["add", "-A"]);
            run(&self.dir, &["commit", "-q", "-m", message]);
        }

        fn git(&self, args: &[&str]) -> String {
            run(&self.dir, args)
        }

        fn file(&self, path: &str) -> FileStatus {
            self.repo
                .status()
                .unwrap()
                .into_iter()
                .find(|file| file.path == path)
                .unwrap()
        }
    }

    const TEN: &str = "1\n2\n3\n4\n5\n6\n7\n8\n9\n10\n11\n12\n13\n14\n15\n16\n17\n18\n19\n20\n";

    fn fixture() -> Fixture {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().canonicalize().unwrap();
        run(&dir, &["-c", "init.defaultBranch=main", "init", "-q"]);
        run(&dir, &["config", "user.name", "t"]);
        run(&dir, &["config", "user.email", "t@t"]);
        let f = Fixture {
            _tmp: tmp,
            repo: Repo::new(dir.clone()),
            dir,
        };
        f.write("a.txt", TEN);
        f.commit_all("first");
        f
    }

    fn two_hunks(f: &Fixture) {
        f.write(
            "a.txt",
            &TEN.replace("2\n", "two\n").replace("19\n", "nineteen\n"),
        );
    }

    fn select(file: &patch::FilePatch, from: (Side, usize), to: (Side, usize)) -> (RowRef, RowRef) {
        (
            row_of(file, from.0, from.1).unwrap(),
            row_of(file, to.0, to.1).unwrap(),
        )
    }

    #[test]
    fn status_reports_modified_and_untracked_files() {
        let f = fixture();
        f.write("a.txt", "changed\n");
        f.write("new.txt", "new\n");

        let files = f.repo.status().unwrap();

        assert_eq!(files.len(), 2);
        assert_eq!(f.file("a.txt").unstaged, Change::Modified);
        assert_eq!(f.file("new.txt").unstaged, Change::Untracked);
    }

    #[test]
    fn staging_the_second_of_two_hunks_leaves_the_first_unstaged() {
        let f = fixture();
        two_hunks(&f);
        let file = parse_patch(&f.repo.diff(&f.file("a.txt"), false).unwrap()).unwrap();

        f.repo.apply_cached(&hunk_patch(&file, 1), false).unwrap();

        let staged = f.git(&["diff", "--cached"]);
        assert!(staged.contains("+nineteen"), "{staged}");
        assert!(!staged.contains("+two"), "{staged}");
        assert!(f.git(&["diff"]).contains("+two"));
    }

    #[test]
    fn unstaging_a_hunk_from_the_staged_diff_works() {
        let f = fixture();
        two_hunks(&f);
        f.repo.stage(&["a.txt".to_string()]).unwrap();
        let file = parse_patch(&f.repo.diff(&f.file("a.txt"), true).unwrap()).unwrap();

        f.repo.apply_cached(&hunk_patch(&file, 0), true).unwrap();

        let staged = f.git(&["diff", "--cached"]);
        assert!(!staged.contains("+two"), "{staged}");
        assert!(staged.contains("+nineteen"), "{staged}");
    }

    #[test]
    fn staging_one_added_and_one_removed_line_stages_exactly_those() {
        let f = fixture();
        f.write("a.txt", &TEN.replace("2\n3\n", "two\nthree\n"));
        let file = parse_patch(&f.repo.diff(&f.file("a.txt"), false).unwrap()).unwrap();
        let (from, to) = select(&file, (Side::Old, 3), (Side::New, 2));

        let patch = lines_patch(&file, from, to, false).unwrap();
        f.repo.apply_cached(&patch, false).unwrap();

        let staged = f.git(&["diff", "--cached", "-U0"]);
        let changes: Vec<&str> = staged
            .lines()
            .filter(|line| {
                line.starts_with(['+', '-']) && !line.starts_with("+++") && !line.starts_with("---")
            })
            .collect();
        assert_eq!(changes, ["-3", "+two"], "{staged}");
    }

    #[test]
    fn reverse_unstages_only_the_selected_lines() {
        let f = fixture();
        f.write("a.txt", &TEN.replace("2\n3\n", "two\nthree\n"));
        f.repo.stage(&["a.txt".to_string()]).unwrap();
        let file = parse_patch(&f.repo.diff(&f.file("a.txt"), true).unwrap()).unwrap();
        let (from, to) = select(&file, (Side::New, 2), (Side::New, 2));

        let patch = lines_patch(&file, from, to, true).unwrap();
        f.repo.apply_cached(&patch, true).unwrap();

        let staged = f.git(&["show", ":a.txt"]);
        assert_eq!(staged, TEN.replace("2\n3\n", "three\n"));
        assert!(f.git(&["diff"]).contains("+two"));
    }

    #[test]
    fn a_new_file_stages_selected_lines_after_intent_to_add() {
        let f = fixture();
        f.write("new.txt", "a\nb\nc\n");
        let file = parse_patch(&f.repo.diff(&f.file("new.txt"), false).unwrap()).unwrap();
        let (from, to) = select(&file, (Side::New, 2), (Side::New, 2));
        let patch = lines_patch(&file, from, to, false).unwrap();

        f.repo.intent_to_add("new.txt").unwrap();
        f.repo.apply_cached(&patch, false).unwrap();

        assert_eq!(f.git(&["show", ":new.txt"]), "b\n");
        assert_eq!(f.read("new.txt"), "a\nb\nc\n");
    }

    #[test]
    fn reverse_unstages_selected_lines_of_a_staged_new_file() {
        let f = fixture();
        f.write("new.txt", "a\nb\nc\n");
        f.repo.stage(&["new.txt".to_string()]).unwrap();
        let file = parse_patch(&f.repo.diff(&f.file("new.txt"), true).unwrap()).unwrap();
        let (from, to) = select(&file, (Side::New, 1), (Side::New, 1));

        let patch = lines_patch(&file, from, to, true).unwrap();
        f.repo.apply_cached(&patch, true).unwrap();

        assert_eq!(f.git(&["show", ":new.txt"]), "b\nc\n");
    }

    #[test]
    fn stage_and_unstage_move_a_file_between_sides() {
        let f = fixture();
        f.write("a.txt", "changed\n");

        f.repo.stage(&["a.txt".to_string()]).unwrap();
        assert_eq!(f.file("a.txt").staged, Change::Modified);
        assert_eq!(f.file("a.txt").unstaged, Change::None);

        f.repo.unstage(&["a.txt".to_string()]).unwrap();
        assert_eq!(f.file("a.txt").staged, Change::None);
        assert_eq!(f.file("a.txt").unstaged, Change::Modified);
    }

    #[test]
    fn stage_all_stages_new_and_changed_files() {
        let f = fixture();
        f.write("a.txt", "changed\n");
        f.write("new.txt", "new\n");

        f.repo.stage_all().unwrap();

        assert_eq!(f.file("a.txt").staged, Change::Modified);
        assert_eq!(f.file("new.txt").staged, Change::Added);
    }

    #[test]
    fn discard_restores_a_tracked_file_to_head() {
        let f = fixture();
        f.write("a.txt", "staged\n");
        f.repo.stage(&["a.txt".to_string()]).unwrap();
        f.write("a.txt", "unstaged\n");

        f.repo.discard(&f.file("a.txt")).unwrap();

        assert_eq!(f.read("a.txt"), TEN);
        assert!(f.repo.status().unwrap().is_empty());
    }

    #[test]
    fn discard_deletes_an_untracked_file() {
        let f = fixture();
        f.write("new.txt", "new\n");

        f.repo.discard(&f.file("new.txt")).unwrap();

        assert!(!f.dir.join("new.txt").exists());
    }

    #[test]
    fn discard_deletes_a_staged_new_file() {
        let f = fixture();
        f.write("new.txt", "new\n");
        f.repo.stage(&["new.txt".to_string()]).unwrap();

        f.repo.discard(&f.file("new.txt")).unwrap();

        assert!(!f.dir.join("new.txt").exists());
        assert!(f.repo.status().unwrap().is_empty());
    }

    #[test]
    fn commit_records_the_staged_changes() {
        let f = fixture();
        f.write("a.txt", "changed\n");
        f.repo.stage(&["a.txt".to_string()]).unwrap();

        f.repo.commit("Change a").unwrap();

        assert_eq!(f.repo.log(1).unwrap()[0].subject, "Change a");
        assert!(f.repo.status().unwrap().is_empty());
    }

    #[test]
    fn create_branch_switches_to_it_and_checkout_switches_back() {
        let f = fixture();

        f.repo.create_branch("feat/x").unwrap();
        let current: Vec<String> = f
            .repo
            .branches()
            .unwrap()
            .into_iter()
            .filter(|branch| branch.current)
            .map(|branch| branch.name)
            .collect();
        assert_eq!(current, ["feat/x"]);

        f.repo.checkout("main").unwrap();
        assert_eq!(f.git(&["branch", "--show-current"]).trim(), "main");
        assert_eq!(f.repo.branches().unwrap().len(), 2);
    }

    #[test]
    fn log_lists_newest_first_up_to_the_limit() {
        let f = fixture();
        f.write("a.txt", "second\n");
        f.commit_all("second");
        f.write("a.txt", "third\n");
        f.commit_all("third");

        let subjects: Vec<String> = f
            .repo
            .log(2)
            .unwrap()
            .into_iter()
            .map(|c| c.subject)
            .collect();

        assert_eq!(subjects, ["third", "second"]);
    }

    #[test]
    fn log_of_a_repo_without_commits_is_empty() {
        let tmp = tempfile::tempdir().unwrap();
        run(tmp.path(), &["init", "-q"]);

        assert!(
            Repo::new(tmp.path().to_path_buf())
                .log(10)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn show_returns_the_patch_of_a_commit() {
        let f = fixture();
        f.write("a.txt", "second\n");
        f.commit_all("second");
        let hash = f.repo.log(1).unwrap()[0].hash.clone();

        let patch = f.repo.show(&hash).unwrap();

        assert!(patch.starts_with("diff --git a/a.txt b/a.txt"), "{patch}");
        assert!(patch.contains("+second"), "{patch}");
    }

    #[test]
    fn stash_push_includes_new_files_and_pop_restores_them() {
        let f = fixture();
        f.write("a.txt", "changed\n");
        f.write("new.txt", "new\n");

        f.repo.stash_push().unwrap();
        assert!(f.repo.status().unwrap().is_empty());
        assert_eq!(f.repo.stashes().unwrap().len(), 1);

        f.repo.stash_pop(0).unwrap();
        assert_eq!(f.read("new.txt"), "new\n");
        assert_eq!(f.read("a.txt"), "changed\n");
        assert!(f.repo.stashes().unwrap().is_empty());
    }

    #[test]
    fn stash_apply_keeps_the_stash_and_drop_removes_it() {
        let f = fixture();
        f.write("a.txt", "changed\n");
        f.repo.stash_push().unwrap();

        f.repo.stash_apply(0).unwrap();
        assert_eq!(f.read("a.txt"), "changed\n");
        assert_eq!(f.repo.stashes().unwrap().len(), 1);

        f.repo.stash_drop(0).unwrap();
        assert!(f.repo.stashes().unwrap().is_empty());
    }

    #[test]
    fn stash_show_includes_the_untracked_part() {
        let f = fixture();
        f.write("a.txt", "changed\n");
        f.write("new.txt", "new\n");
        f.repo.stash_push().unwrap();

        let patch = f.repo.stash_show(0).unwrap();

        assert!(patch.contains("+changed"), "{patch}");
        assert!(patch.contains("b/new.txt"), "{patch}");
    }

    #[test]
    fn status_leaves_the_index_file_untouched() {
        let f = fixture();
        let later = std::time::SystemTime::now() + std::time::Duration::from_secs(60);
        std::fs::File::options()
            .write(true)
            .open(f.dir.join("a.txt"))
            .unwrap()
            .set_modified(later)
            .unwrap();
        let index = std::fs::read(f.dir.join(".git/index")).unwrap();

        f.repo.status().unwrap();

        assert_eq!(std::fs::read(f.dir.join(".git/index")).unwrap(), index);
    }

    #[test]
    fn discard_of_a_staged_rename_restores_the_original() {
        let f = fixture();
        f.git(&["mv", "a.txt", "b.txt"]);

        f.repo.discard(&f.file("b.txt")).unwrap();

        assert_eq!(f.read("a.txt"), TEN);
        assert!(!f.dir.join("b.txt").exists());
        assert!(f.repo.status().unwrap().is_empty());
    }

    #[test]
    fn discard_restores_a_tracked_file_deleted_in_the_worktree() {
        let f = fixture();
        std::fs::remove_file(f.dir.join("a.txt")).unwrap();

        f.repo.discard(&f.file("a.txt")).unwrap();

        assert_eq!(f.read("a.txt"), TEN);
        assert!(f.repo.status().unwrap().is_empty());
    }

    #[test]
    fn unstaging_a_staged_rename_leaves_both_paths_unstaged() {
        let f = fixture();
        f.git(&["mv", "a.txt", "b.txt"]);
        let file = f.file("b.txt");
        let mut paths = vec![file.path];
        paths.extend(file.orig_path);

        f.repo.unstage(&paths).unwrap();

        assert_eq!(f.git(&["diff", "--cached", "--name-only"]), "");
        assert_eq!(f.file("a.txt").unstaged, Change::Deleted);
        assert_eq!(f.file("b.txt").unstaged, Change::Untracked);
        assert_eq!(f.read("b.txt"), TEN);
    }

    #[test]
    fn the_first_hunk_of_a_new_file_stages_and_unstages() {
        let f = fixture();
        f.write("new.txt", "a\nb\nc\n");
        let file = parse_patch(&f.repo.diff(&f.file("new.txt"), false).unwrap()).unwrap();
        f.repo.intent_to_add("new.txt").unwrap();
        f.repo.apply_cached(&hunk_patch(&file, 0), false).unwrap();
        assert_eq!(f.git(&["show", ":new.txt"]), "a\nb\nc\n");
        let staged = parse_patch(&f.repo.diff(&f.file("new.txt"), true).unwrap()).unwrap();

        f.repo.apply_cached(&hunk_patch(&staged, 0), true).unwrap();

        assert_eq!(f.git(&["diff", "--cached", "--name-only"]), "");
        assert_eq!(f.file("new.txt").unstaged, Change::Untracked);
        assert_eq!(f.read("new.txt"), "a\nb\nc\n");
    }

    #[test]
    fn staging_the_last_added_line_before_a_missing_newline_applies() {
        let f = fixture();
        f.write("b.txt", "1\n2\n");
        f.commit_all("b");
        f.write("b.txt", "1\n2\n3\n4");
        let file = parse_patch(&f.repo.diff(&f.file("b.txt"), false).unwrap()).unwrap();
        let (from, to) = select(&file, (Side::New, 4), (Side::New, 4));

        let patch = lines_patch(&file, from, to, false).unwrap();
        f.repo.apply_cached(&patch, false).unwrap();

        assert_eq!(f.git(&["show", ":b.txt"]), "1\n2\n4");
    }

    #[test]
    fn staging_a_line_after_a_last_line_without_newline_applies() {
        let f = fixture();
        f.write("b.txt", "1\n2\n3");
        f.commit_all("b");
        f.write("b.txt", "1\n2\n3\n4");
        let file = parse_patch(&f.repo.diff(&f.file("b.txt"), false).unwrap()).unwrap();
        let (from, to) = select(&file, (Side::New, 4), (Side::New, 4));

        let patch = lines_patch(&file, from, to, false).unwrap();
        f.repo.apply_cached(&patch, false).unwrap();

        assert_eq!(f.git(&["show", ":b.txt"]), "1\n2\n3\n4");
    }

    #[test]
    fn errors_carry_git_stderr() {
        let f = fixture();

        let error = f.repo.checkout("missing").unwrap_err();

        assert!(error.to_string().contains("missing"), "{error}");
    }

    #[test]
    fn branch_diff_shows_local_work_since_the_merge_base_but_not_upstream_commits() {
        let r = crate::git::remote_fixture::remote();
        r.push_commit("upstream.txt", "theirs\n");
        run(&r.clone, &["fetch", "-q"]);
        r.write("local.txt", "mine\n");
        run(&r.clone, &["add", "local.txt"]);
        run(&r.clone, &["commit", "-q", "-m", "local"]);
        r.write("a.txt", "edited\n");

        let diff = Repo::new(r.clone.clone()).branch_diff("main").unwrap();

        assert!(diff.contains("+++ b/local.txt"), "{diff}");
        assert!(diff.contains("+++ b/a.txt"), "{diff}");
        assert!(!diff.contains("upstream.txt"), "{diff}");
    }

    fn branch_names(repo: &Repo) -> Vec<String> {
        repo.branches()
            .unwrap()
            .into_iter()
            .map(|branch| branch.name)
            .collect()
    }

    fn commit_in_clone(r: &crate::git::remote_fixture::Remote, file: &str) {
        r.write(file, file);
        run(&r.clone, &["add", "-A"]);
        run(&r.clone, &["commit", "-q", "-m", file]);
    }

    #[test]
    fn branches_report_ahead_and_behind_their_upstream() {
        let r = crate::git::remote_fixture::remote();
        r.push_commit("upstream.txt", "theirs\n");
        commit_in_clone(&r, "local.txt");
        run(&r.clone, &["fetch", "-q"]);

        let main = Repo::new(r.clone.clone()).branches().unwrap().remove(0);

        assert_eq!((main.ahead, main.behind), (1, 1));
    }

    #[test]
    fn delete_branch_removes_a_merged_branch() {
        let f = fixture();
        f.git(&["branch", "feat"]);

        assert_eq!(f.repo.delete_branch("feat").unwrap(), BranchDelete::Deleted);
        assert_eq!(branch_names(&f.repo), ["main"]);
    }

    #[test]
    fn delete_branch_reports_an_unmerged_branch_and_force_deletes_it() {
        let f = fixture();
        f.repo.create_branch("feat").unwrap();
        f.write("b.txt", "b\n");
        f.commit_all("feat work");
        f.repo.checkout("main").unwrap();

        assert_eq!(
            f.repo.delete_branch("feat").unwrap(),
            BranchDelete::NotMerged
        );
        assert_eq!(branch_names(&f.repo), ["feat", "main"]);

        f.repo.force_delete_branch("feat").unwrap();
        assert_eq!(branch_names(&f.repo), ["main"]);
    }

    #[test]
    fn delete_branch_passes_on_other_errors() {
        let f = fixture();

        assert!(f.repo.delete_branch("missing").is_err());
    }

    #[test]
    fn rename_branch_renames_the_current_branch() {
        let f = fixture();

        f.repo.rename_branch("main", "trunk").unwrap();

        assert_eq!(branch_names(&f.repo), ["trunk"]);
    }

    #[test]
    fn rename_branch_treats_a_dashed_name_as_a_name_not_an_option() {
        let f = fixture();
        f.repo.create_branch("feat").unwrap();

        assert!(f.repo.rename_branch("main", "--force").is_err());

        assert_eq!(branch_names(&f.repo), ["feat", "main"]);
    }

    #[test]
    fn merge_brings_the_branch_commits_into_the_current_branch() {
        let f = fixture();
        f.repo.create_branch("feat").unwrap();
        f.write("b.txt", "b\n");
        f.commit_all("feat work");
        f.repo.checkout("main").unwrap();
        f.write("c.txt", "c\n");
        f.commit_all("main work");

        f.repo.merge("feat").unwrap();

        assert_eq!(f.read("b.txt"), "b\n");
        assert_eq!(f.git(&["branch", "--show-current"]).trim(), "main");
        let parents = f.git(&["rev-list", "--parents", "-n1", "HEAD"]);
        assert_eq!(parents.split_whitespace().count(), 3, "{parents}");
    }

    #[test]
    fn revert_undoes_a_commit_with_a_new_commit() {
        let f = fixture();
        f.write("a.txt", "second\n");
        f.commit_all("second");
        let hash = f.repo.log(1).unwrap()[0].hash.clone();

        f.repo.revert(&hash).unwrap();

        assert_eq!(f.read("a.txt"), TEN);
        assert_eq!(f.repo.log(1).unwrap()[0].subject, "Revert \"second\"");
    }

    #[test]
    fn revert_of_a_merge_commit_undoes_the_merged_branch() {
        let f = fixture();
        f.repo.create_branch("feat").unwrap();
        f.write("b.txt", "b\n");
        f.commit_all("feat work");
        f.repo.checkout("main").unwrap();
        f.git(&["merge", "-q", "--no-ff", "--no-edit", "feat"]);
        let merge = f.repo.log(1).unwrap()[0].hash.clone();

        f.repo.revert(&merge).unwrap();

        assert!(!f.dir.join("b.txt").exists());
        assert_eq!(f.read("a.txt"), TEN);
    }

    #[test]
    fn pull_brings_in_a_remote_commit() {
        let r = crate::git::remote_fixture::remote();
        r.push_commit("upstream.txt", "theirs\n");

        Repo::new(r.clone.clone()).pull().unwrap();

        assert_eq!(
            std::fs::read_to_string(r.clone.join("upstream.txt")).unwrap(),
            "theirs\n"
        );
    }

    #[test]
    fn push_sends_commits_to_the_existing_upstream() {
        let r = crate::git::remote_fixture::remote();
        commit_in_clone(&r, "local.txt");

        Repo::new(r.clone.clone()).push().unwrap();

        assert_eq!(r.origin_subjects()[0], "local.txt");
    }

    #[test]
    fn push_sets_the_upstream_of_a_new_branch() {
        let r = crate::git::remote_fixture::remote();
        let repo = Repo::new(r.clone.clone());
        repo.create_branch("feat").unwrap();
        commit_in_clone(&r, "feat.txt");

        repo.push().unwrap();

        assert_eq!(
            run(&r.origin, &["log", "-1", "--format=%s", "feat"]).trim(),
            "feat.txt"
        );
        let feat = repo.branches().unwrap().into_iter().find(|b| b.current);
        assert_eq!(feat.unwrap().upstream.as_deref(), Some("origin/feat"));
    }

    #[test]
    fn push_uses_the_first_remote_when_there_is_no_origin() {
        let r = crate::git::remote_fixture::remote();
        let repo = Repo::new(r.clone.clone());
        run(&r.clone, &["remote", "rename", "origin", "backup"]);
        repo.create_branch("feat").unwrap();

        repo.push().unwrap();

        let feat = repo.branches().unwrap().into_iter().find(|b| b.current);
        assert_eq!(feat.unwrap().upstream.as_deref(), Some("backup/feat"));
    }

    #[test]
    fn push_without_a_remote_fails() {
        let f = fixture();

        let error = f.repo.push().unwrap_err();

        assert!(error.to_string().contains("no remote"), "{error}");
    }

    #[test]
    fn fetch_updates_remote_branches_and_prunes_deleted_ones() {
        let r = crate::git::remote_fixture::remote();
        let repo = Repo::new(r.clone.clone());
        let head = r.push_ref("refs/heads/feat", "feat.txt");

        repo.fetch().unwrap();
        assert_eq!(run(&r.clone, &["rev-parse", "origin/feat"]), head);

        run(&r.origin, &["branch", "-D", "feat"]);
        repo.fetch().unwrap();
        assert_eq!(
            run(&r.clone, &["for-each-ref", "refs/remotes/origin/feat"]),
            ""
        );
    }

    #[test]
    fn git_commands_never_prompt_for_credentials() {
        let command = Repo::new(PathBuf::from("/")).command(&["fetch"]);

        let envs: Vec<_> = command.get_envs().collect();

        assert!(envs.contains(&("GIT_TERMINAL_PROMPT".as_ref(), Some("0".as_ref()))));
        assert!(envs.contains(&(
            "GIT_SSH_COMMAND".as_ref(),
            Some("ssh -o BatchMode=yes".as_ref())
        )));
    }
}
