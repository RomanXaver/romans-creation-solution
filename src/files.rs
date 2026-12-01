use std::path::{Path, PathBuf};

use anyhow::{Result, anyhow};

use crate::git::Repo;

pub const MAX_FILE_BYTES: u64 = 5 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DiskAction {
    Nothing,
    Reload,
    AskUser,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveAction {
    Nothing,
    Save,
    ShowDiskBar,
}

pub fn list_files(worktree: &Path) -> Result<Vec<PathBuf>> {
    let stdout = Repo::new(worktree.to_path_buf()).output(
        &[
            "ls-files",
            "-z",
            "--cached",
            "--others",
            "--exclude-standard",
        ],
        &[0],
        None,
    )?;
    let mut files: Vec<PathBuf> = stdout
        .split(|byte| *byte == 0)
        .filter(|entry| !entry.is_empty())
        .map(|entry| PathBuf::from(String::from_utf8_lossy(entry).into_owned()))
        .filter(|path| worktree.join(path).is_file())
        .collect();
    files.sort();
    files.dedup();
    Ok(files)
}

pub fn highlighter_language(path: &Path) -> &'static str {
    let extension = path.extension().and_then(|ext| ext.to_str()).unwrap_or("");
    match extension {
        "rs" => "rust",
        "py" | "pyi" => "python",
        "ts" | "mts" | "cts" => "typescript",
        "tsx" => "tsx",
        "js" | "jsx" | "mjs" | "cjs" => "javascript",
        "json" => "json",
        "toml" => "toml",
        "yml" | "yaml" => "yaml",
        "md" | "markdown" => "markdown",
        "sh" | "bash" | "zsh" => "bash",
        _ => "text",
    }
}

pub fn on_disk_change(saved_text: &str, dirty: bool, disk_text: &str) -> DiskAction {
    if saved_text == disk_text {
        DiskAction::Nothing
    } else if dirty {
        DiskAction::AskUser
    } else {
        DiskAction::Reload
    }
}

pub fn save_action(
    read_only: bool,
    dirty: bool,
    disk_changed: impl FnOnce() -> bool,
) -> SaveAction {
    if read_only || !dirty {
        SaveAction::Nothing
    } else if disk_changed() {
        SaveAction::ShowDiskBar
    } else {
        SaveAction::Save
    }
}

pub fn read_text(path: &Path) -> Result<String> {
    let name = file_name(path);
    let too_large = std::fs::metadata(path)
        .map_err(|error| anyhow!("Could not open {name}: {error}"))?
        .len()
        > MAX_FILE_BYTES;
    if too_large {
        return Err(anyhow!("{name} is too large to open (over 5 MB)."));
    }
    let bytes = std::fs::read(path).map_err(|error| anyhow!("Could not open {name}: {error}"))?;
    String::from_utf8(bytes)
        .map_err(|_| anyhow!("{name} is not a text file (it is not valid UTF-8)."))
}

pub fn is_outside(worktree: &Path, path: &Path) -> bool {
    !path
        .canonicalize()
        .is_ok_and(|path| path.starts_with(worktree))
}

pub fn file_name(path: &Path) -> String {
    path.file_name().map_or_else(
        || path.display().to_string(),
        |name| name.to_string_lossy().into_owned(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn git(dir: &Path, args: &[&str]) {
        crate::git::run(dir, args);
    }

    fn write(dir: &Path, path: &str, text: &str) {
        let path = dir.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    #[test]
    fn list_files_hides_ignored_files_and_git_and_shows_untracked_ones() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init"]);
        write(dir, ".gitignore", "target/\n*.log\n");
        write(dir, "src/main.rs", "fn main() {}");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "init"]);
        write(dir, "notes.md", "untracked");
        write(dir, "debug.log", "ignored");
        write(dir, "target/out", "ignored");

        let files = list_files(dir).unwrap();

        assert_eq!(
            files,
            vec![
                PathBuf::from(".gitignore"),
                PathBuf::from("notes.md"),
                PathBuf::from("src/main.rs"),
            ]
        );
    }

    #[test]
    fn list_files_leaves_out_deleted_files() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        git(dir, &["init"]);
        write(dir, "a.txt", "a");
        write(dir, "b.txt", "b");
        git(dir, &["add", "."]);
        git(dir, &["commit", "-m", "init"]);
        std::fs::remove_file(dir.join("a.txt")).unwrap();

        let files = list_files(dir).unwrap();

        assert_eq!(files, vec![PathBuf::from("b.txt")]);
    }

    #[test]
    fn highlighter_language_names_match_gpui_kit() {
        let cases = [
            ("src/main.rs", "rust"),
            ("app.py", "python"),
            ("index.ts", "typescript"),
            ("view.tsx", "tsx"),
            ("script.js", "javascript"),
            ("component.jsx", "javascript"),
            ("package.json", "json"),
            ("Cargo.toml", "toml"),
            ("ci.yml", "yaml"),
            ("ci.yaml", "yaml"),
            ("README.md", "markdown"),
            ("install.sh", "bash"),
            ("Makefile", "text"),
            ("image.png", "text"),
        ];

        for (path, language) in cases {
            assert_eq!(highlighter_language(Path::new(path)), language, "{path}");
        }
    }

    #[test]
    fn same_text_on_disk_needs_nothing() {
        assert_eq!(on_disk_change("a", true, "a"), DiskAction::Nothing);
    }

    #[test]
    fn changed_text_reloads_a_clean_tab() {
        assert_eq!(on_disk_change("a", false, "b"), DiskAction::Reload);
    }

    #[test]
    fn changed_text_asks_the_user_for_a_dirty_tab() {
        assert_eq!(on_disk_change("a", true, "b"), DiskAction::AskUser);
    }

    #[test]
    fn saving_follows_read_only_dirty_and_disk_state() {
        let cases = [
            (false, true, false, SaveAction::Save),
            (false, true, true, SaveAction::ShowDiskBar),
            (false, false, false, SaveAction::Nothing),
            (false, false, true, SaveAction::Nothing),
            (true, true, false, SaveAction::Nothing),
            (true, true, true, SaveAction::Nothing),
        ];

        for (read_only, dirty, disk_changed, action) in cases {
            assert_eq!(
                save_action(read_only, dirty, || disk_changed),
                action,
                "read_only {read_only}, dirty {dirty}, disk_changed {disk_changed}"
            );
        }
    }

    #[test]
    fn reading_a_text_file_gives_its_text() {
        let tmp = tempfile::tempdir().unwrap();
        write(tmp.path(), "main.rs", "fn main() {}");

        let text = read_text(&tmp.path().join("main.rs")).unwrap();

        assert_eq!(text, "fn main() {}");
    }

    #[test]
    fn reading_a_file_that_is_not_utf8_fails_with_a_note() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("image.png");
        std::fs::write(&path, [0xff, 0xfe, 0x00]).unwrap();

        let error = read_text(&path).unwrap_err();

        assert_eq!(
            error.to_string(),
            "image.png is not a text file (it is not valid UTF-8)."
        );
    }

    #[test]
    fn reading_a_file_over_the_size_cap_fails_with_a_note() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_FILE_BYTES + 1).unwrap();

        let error = read_text(&path).unwrap_err();

        assert_eq!(
            error.to_string(),
            "big.log is too large to open (over 5 MB)."
        );
    }

    #[test]
    fn a_file_of_exactly_the_size_cap_opens() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("big.log");
        let file = std::fs::File::create(&path).unwrap();
        file.set_len(MAX_FILE_BYTES).unwrap();

        assert_eq!(read_text(&path).unwrap().len() as u64, MAX_FILE_BYTES);
    }

    #[test]
    fn files_in_the_worktree_are_inside_and_others_are_outside() {
        let tmp = tempfile::tempdir().unwrap();
        let root = tmp.path().canonicalize().unwrap();
        let worktree = root.join("worktree");
        write(&worktree, "src/main.rs", "");
        write(&root, "outside.rs", "");
        std::os::unix::fs::symlink(root.join("outside.rs"), worktree.join("link.rs")).unwrap();

        assert!(!is_outside(&worktree, &worktree.join("src/main.rs")));
        assert!(is_outside(&worktree, &root.join("outside.rs")));
        assert!(is_outside(&worktree, &worktree.join("link.rs")));
        assert!(is_outside(&worktree, &worktree.join("missing.rs")));
    }
}
