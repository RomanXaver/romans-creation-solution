use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::frontmatter;
use crate::store::read_dir_optional;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemoryHit {
    pub path: PathBuf,
    pub name: String,
    pub line: String,
}

pub fn search_memory(memory_dir: &Path, query: &str) -> Result<Vec<MemoryHit>> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Ok(Vec::new());
    }
    let matches = |text: &str| text.to_lowercase().contains(&needle);
    let mut files = Vec::new();
    collect_markdown(memory_dir, &mut files)?;
    files.sort();
    let mut hits = Vec::new();
    for path in files {
        let text = match std::fs::read_to_string(&path) {
            Ok(text) => text,
            Err(error) => {
                log::warn!("skip {} in the memory search: {error}", path.display());
                continue;
            }
        };
        let Some(line) = text.lines().find(|line| matches(line)) else {
            continue;
        };
        let front = frontmatter(&text);
        let about = [&front.name, &front.description]
            .into_iter()
            .flatten()
            .any(|value| matches(value));
        let line = line.trim().to_string();
        let name = front.name.unwrap_or_else(|| {
            path.file_stem()
                .map(|stem| stem.to_string_lossy().into_owned())
                .unwrap_or_default()
        });
        hits.push((about, MemoryHit { path, name, line }));
    }
    hits.sort_by_key(|(about, _)| !about);
    Ok(hits.into_iter().map(|(_, hit)| hit).collect())
}

fn collect_markdown(dir: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
    let Some(entries) = read_dir_optional(dir)? else {
        return Ok(());
    };
    for entry in entries {
        let entry = entry.with_context(|| format!("read {}", dir.display()))?;
        let file_type = entry
            .file_type()
            .with_context(|| format!("read {}", entry.path().display()))?;
        let path = entry.path();
        if file_type.is_dir() {
            collect_markdown(&path, files)?;
        } else if path.extension().is_some_and(|extension| extension == "md") {
            files.push(path);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write(dir: &Path, file: &str, text: &str) -> PathBuf {
        let path = dir.join(file);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn one_hit_per_file_with_the_first_matching_line_ignoring_case() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "deep/nested/notes.md",
            "intro\nUse RUST here\nrust again\n",
        );
        write(dir.path(), "other.txt", "rust\n");
        write(dir.path(), "none.md", "python\n");

        let hits = search_memory(dir.path(), "Rust").unwrap();

        assert_eq!(
            hits,
            [MemoryHit {
                path,
                name: "notes".into(),
                line: "Use RUST here".into(),
            }]
        );
    }

    #[test]
    fn files_whose_name_or_description_match_come_first() {
        let dir = tempfile::tempdir().unwrap();
        write(
            dir.path(),
            "a.md",
            "---\nname: misc\n---\nsome deploy notes\n",
        );
        write(
            dir.path(),
            "b.md",
            "---\nname: Release\ndescription: How we deploy\n---\nsteps\n",
        );
        write(dir.path(), "c.md", "---\nname: deploy-keys\n---\nkeys\n");

        let names: Vec<String> = search_memory(dir.path(), "deploy")
            .unwrap()
            .into_iter()
            .map(|hit| hit.name)
            .collect();

        assert_eq!(names, ["Release", "deploy-keys", "misc"]);
    }

    #[test]
    fn a_non_utf8_file_is_skipped_and_the_others_still_match() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("broken.md"), [0xff, 0xfe, b'x']).unwrap();
        write(dir.path(), "good.md", "x marks the spot\n");

        let names: Vec<String> = search_memory(dir.path(), "x")
            .unwrap()
            .into_iter()
            .map(|hit| hit.name)
            .collect();

        assert_eq!(names, ["good"]);
    }

    #[test]
    fn a_symlink_loop_is_not_followed() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "notes/a.md", "loop\n");
        std::os::unix::fs::symlink(dir.path(), dir.path().join("notes/back")).unwrap();

        let hits = search_memory(dir.path(), "loop").unwrap();

        assert_eq!(hits.len(), 1);
    }

    #[test]
    fn an_empty_query_has_no_hits() {
        let dir = tempfile::tempdir().unwrap();
        write(dir.path(), "a.md", "anything\n");

        assert!(search_memory(dir.path(), "  ").unwrap().is_empty());
    }

    #[test]
    fn a_missing_folder_has_no_hits() {
        let dir = tempfile::tempdir().unwrap();

        assert!(
            search_memory(&dir.path().join("missing"), "x")
                .unwrap()
                .is_empty()
        );
    }
}
