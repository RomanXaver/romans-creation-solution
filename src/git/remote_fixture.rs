use std::path::{Path, PathBuf};

use crate::git::run;

pub(crate) struct Remote {
    _tmp: tempfile::TempDir,
    pub(crate) base: PathBuf,
    pub(crate) origin: PathBuf,
    pub(crate) seed: PathBuf,
    pub(crate) clone: PathBuf,
}

pub(crate) fn remote() -> Remote {
    let tmp = tempfile::tempdir().unwrap();
    let base = tmp.path().canonicalize().unwrap();
    let origin = base.join("origin.git");
    let seed = base.join("seed");
    let clone = base.join("work/shop");
    std::fs::create_dir_all(&origin).unwrap();
    std::fs::create_dir_all(&seed).unwrap();
    run(&origin, &["init", "-q", "--bare"]);
    run(&origin, &["symbolic-ref", "HEAD", "refs/heads/main"]);
    run(&seed, &["init", "-q"]);
    let remote = Remote {
        _tmp: tmp,
        base: base.clone(),
        origin,
        seed,
        clone,
    };
    remote.commit_in_seed("a.txt", "a\n");
    run(
        &remote.seed,
        &["remote", "add", "origin", remote.origin.to_str().unwrap()],
    );
    run(&remote.seed, &["push", "-q", "-u", "origin", "main"]);
    run(
        &base,
        &[
            "clone",
            "-q",
            remote.origin.to_str().unwrap(),
            remote.clone.to_str().unwrap(),
        ],
    );
    run(&remote.clone, &["config", "user.name", "t"]);
    run(&remote.clone, &["config", "user.email", "t@t"]);
    remote
}

impl Remote {
    fn commit_in_seed(&self, file: &str, text: &str) {
        write(&self.seed, file, text);
        run(&self.seed, &["add", "-A"]);
        run(&self.seed, &["commit", "-q", "-m", file]);
    }

    pub(crate) fn push_commit(&self, file: &str, text: &str) {
        run(&self.seed, &["pull", "-q", "--ff-only", "origin", "main"]);
        self.commit_in_seed(file, text);
        run(&self.seed, &["push", "-q", "origin", "main"]);
    }

    pub(crate) fn push_ref(&self, target: &str, file: &str) -> String {
        run(&self.seed, &["fetch", "-q", "origin", "main"]);
        run(&self.seed, &["checkout", "-q", "--detach", "origin/main"]);
        self.commit_in_seed(file, file);
        run(
            &self.seed,
            &["push", "-q", "-f", "origin", &format!("HEAD:{target}")],
        );
        let head = run(&self.seed, &["rev-parse", "HEAD"]);
        run(&self.seed, &["checkout", "-q", "main"]);
        head
    }

    pub(crate) fn write(&self, file: &str, text: &str) {
        write(&self.clone, file, text);
    }

    pub(crate) fn origin_subjects(&self) -> Vec<String> {
        run(&self.origin, &["log", "--format=%s", "main"])
            .lines()
            .map(str::to_string)
            .collect()
    }

    pub(crate) fn clone_status(&self) -> String {
        run(&self.clone, &["status", "--porcelain"])
    }
}

fn write(dir: &Path, file: &str, text: &str) {
    let path = dir.join(file);
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, text).unwrap();
}
