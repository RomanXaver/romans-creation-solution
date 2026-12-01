use std::io::ErrorKind;
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result};

use crate::store::{TEMP_SUFFIX, read_dir_optional, write_atomic};

pub fn relative_path(worktree: &Path, path: &Path) -> Option<PathBuf> {
    let relative = path.strip_prefix(worktree).ok()?;
    let normal = relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)));
    (normal && relative.components().next().is_some()).then(|| relative.to_path_buf())
}

pub fn keep(dir: &Path, relative: &Path, text: &str) -> Result<()> {
    write_atomic(&dir.join(relative), text.as_bytes())
}

pub fn list(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    collect(dir, Path::new(""), &mut files)?;
    files.sort();
    Ok(files)
}

fn collect(dir: &Path, prefix: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let folder = dir.join(prefix);
    let Some(entries) = read_dir_optional(&folder)? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", folder.display()))?;
        let relative = prefix.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            collect(dir, &relative, files)?;
        } else if !entry.file_name().to_string_lossy().ends_with(TEMP_SUFFIX) {
            files.push(relative);
        }
    }
    Ok(())
}

pub fn read(dir: &Path, relative: &Path) -> Result<String> {
    let path = dir.join(relative);
    std::fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum KeptOpen {
    Dirty,
    Clean,
    CloseTabFirst,
}

pub fn open_rule(disk_text: &str, kept_text: &str, tab_open: bool) -> KeptOpen {
    if tab_open {
        KeptOpen::CloseTabFirst
    } else if disk_text == kept_text {
        KeptOpen::Clean
    } else {
        KeptOpen::Dirty
    }
}

pub fn open_kept(
    dir: &Path,
    relative: &Path,
    disk_text: &str,
    kept_text: &str,
    tab_open: bool,
) -> KeptOpen {
    let rule = open_rule(disk_text, kept_text, tab_open);
    if rule == KeptOpen::Clean
        && let Err(error) = discard(dir, relative)
    {
        log::error!("could not delete kept edits: {error:#}");
    }
    rule
}

pub fn discard(dir: &Path, relative: &Path) -> Result<()> {
    let path = dir.join(relative);
    match std::fs::remove_file(&path) {
        Err(error) if error.kind() != ErrorKind::NotFound => {
            return Err(error).with_context(|| format!("delete {}", path.display()));
        }
        _ => {}
    }
    for folder in path.ancestors().skip(1) {
        if !folder.starts_with(dir) || std::fs::remove_dir(folder).is_err() {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kept_dir() -> (tempfile::TempDir, PathBuf) {
        let root = tempfile::tempdir().unwrap();
        let dir = root.path().join("unsaved").join("task");
        (root, dir)
    }

    #[test]
    fn a_file_in_the_worktree_maps_to_its_relative_path() {
        let worktree = Path::new("/wt/repo");

        assert_eq!(
            relative_path(worktree, &worktree.join("a.rs")),
            Some(PathBuf::from("a.rs"))
        );
        assert_eq!(
            relative_path(worktree, &worktree.join("b/c/d.rs")),
            Some(PathBuf::from("b/c/d.rs"))
        );
    }

    #[test]
    fn a_file_outside_the_worktree_has_no_relative_path() {
        let worktree = Path::new("/wt/repo");

        assert_eq!(relative_path(worktree, Path::new("/wt/other/a.rs")), None);
        assert_eq!(
            relative_path(worktree, &worktree.join("../other/a.rs")),
            None
        );
        assert_eq!(relative_path(worktree, worktree), None);
    }

    #[test]
    fn kept_files_are_listed_by_their_relative_paths_including_nested_folders() {
        let (_root, dir) = kept_dir();

        keep(&dir, Path::new("b/c.rs"), "nested").unwrap();
        keep(&dir, Path::new("a.rs"), "top").unwrap();

        assert_eq!(
            list(&dir).unwrap(),
            vec![PathBuf::from("a.rs"), PathBuf::from("b/c.rs")]
        );
    }

    #[test]
    fn keeping_again_replaces_the_text_and_leaves_no_temp_file() {
        let (_root, dir) = kept_dir();

        keep(&dir, Path::new("a.rs"), "first").unwrap();
        keep(&dir, Path::new("a.rs"), "second").unwrap();

        assert_eq!(std::fs::read_to_string(dir.join("a.rs")).unwrap(), "second");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
    }

    #[test]
    fn a_task_without_kept_files_lists_nothing() {
        let (_root, dir) = kept_dir();

        assert!(list(&dir).unwrap().is_empty());
    }

    #[test]
    fn a_kept_file_reads_back_its_text() {
        let (_root, dir) = kept_dir();
        keep(&dir, Path::new("b/c/d.rs"), "mine").unwrap();

        assert_eq!(read(&dir, Path::new("b/c/d.rs")).unwrap(), "mine");
    }

    #[test]
    fn discarding_the_last_kept_file_removes_its_empty_folders() {
        let (_root, dir) = kept_dir();
        keep(&dir, Path::new("b/c/d.rs"), "mine").unwrap();

        discard(&dir, Path::new("b/c/d.rs")).unwrap();

        assert!(list(&dir).unwrap().is_empty());
        assert!(!dir.exists());
    }

    #[test]
    fn discarding_a_kept_file_keeps_the_others() {
        let (_root, dir) = kept_dir();
        keep(&dir, Path::new("b/c.rs"), "nested").unwrap();
        keep(&dir, Path::new("b/d.rs"), "sibling").unwrap();

        discard(&dir, Path::new("b/c.rs")).unwrap();

        assert_eq!(list(&dir).unwrap(), vec![PathBuf::from("b/d.rs")]);
    }

    #[test]
    fn kept_edits_open_dirty_when_they_differ_from_the_disk_and_no_tab_is_open() {
        let cases = [
            ("disk", "mine", false, KeptOpen::Dirty),
            ("same", "same", false, KeptOpen::Clean),
            ("disk", "mine", true, KeptOpen::CloseTabFirst),
            ("same", "same", true, KeptOpen::CloseTabFirst),
        ];
        for (disk_text, kept_text, tab_open, expected) in cases {
            assert_eq!(
                open_rule(disk_text, kept_text, tab_open),
                expected,
                "{disk_text:?} / {kept_text:?} / tab open: {tab_open}"
            );
        }
    }

    #[test]
    fn the_kept_copy_stays_until_its_dirty_tab_saves_and_goes_when_it_opens_clean() {
        let (_root, dir) = kept_dir();
        keep(&dir, Path::new("dirty.rs"), "mine").unwrap();
        keep(&dir, Path::new("clean.rs"), "same").unwrap();
        keep(&dir, Path::new("open.rs"), "mine").unwrap();

        assert_eq!(
            open_kept(&dir, Path::new("dirty.rs"), "disk", "mine", false),
            KeptOpen::Dirty
        );
        assert_eq!(
            open_kept(&dir, Path::new("clean.rs"), "same", "same", false),
            KeptOpen::Clean
        );
        assert_eq!(
            open_kept(&dir, Path::new("open.rs"), "disk", "mine", true),
            KeptOpen::CloseTabFirst
        );
        assert_eq!(
            list(&dir).unwrap(),
            vec![PathBuf::from("dirty.rs"), PathBuf::from("open.rs")]
        );

        discard(&dir, Path::new("dirty.rs")).unwrap();

        assert_eq!(list(&dir).unwrap(), vec![PathBuf::from("open.rs")]);
    }

    #[test]
    fn discarding_a_missing_kept_file_succeeds() {
        let (_root, dir) = kept_dir();

        assert!(discard(&dir, Path::new("a.rs")).is_ok());
    }
}
