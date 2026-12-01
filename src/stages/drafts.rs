use std::fs::OpenOptions;
use std::io::{ErrorKind, Write as _};
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};

use crate::worktree::slugify;

const FRONTMATTER_FENCE: &str = "---";

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct MrDraft {
    pub commit_message: String,
    pub title: String,
    pub body: String,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum MemoryFolder {
    Projects,
    Decisions,
    Learnings,
}

#[derive(Clone, Debug, PartialEq)]
pub struct MemoryDraft {
    pub folder: MemoryFolder,
    pub slug: String,
    pub text: String,
}

pub fn read_mr_draft(path: &Path) -> Result<MrDraft> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&text).with_context(|| format!("parse {}", path.display()))
}

pub fn open_mr_prompt(draft: &MrDraft) -> String {
    format!(
        "Use the create-mr-pr skill now, with exactly this commit message, MR title and MR body:\n\n\
         Commit message:\n{}\n\nMR title:\n{}\n\nMR body:\n{}",
        draft.commit_message, draft.title, draft.body
    )
}

pub fn memory_prompt(memory_file: &Path) -> String {
    format!(
        "Now propose one memory entry about this work for ~/.agents/memory, following the memory skill's format \
         (frontmatter name, description, type: project|decision|learning, tags, created), and write it to {}. \
         Do not write into ~/.agents/memory yourself.",
        memory_file.display()
    )
}

pub fn read_memory_draft(path: &Path) -> Result<MemoryDraft> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    let (name, kind) = name_and_type(&text).with_context(|| format!("parse {}", path.display()))?;
    let slug = slugify(&name);
    if slug.is_empty() {
        bail!(
            "parse {}: the name {name:?} has no letters or digits",
            path.display()
        );
    }
    Ok(MemoryDraft {
        folder: kind,
        slug,
        text,
    })
}

fn name_and_type(text: &str) -> Result<(String, MemoryFolder)> {
    let mut lines = text.lines();
    if lines.next() != Some(FRONTMATTER_FENCE) {
        bail!("no frontmatter");
    }
    let mut name = None;
    let mut kind = None;
    for line in lines.take_while(|line| *line != FRONTMATTER_FENCE) {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_string();
        match key.trim() {
            "name" => name = Some(value),
            "type" => kind = Some(value),
            _ => {}
        }
    }
    let folder = match kind.as_deref() {
        Some("project") => MemoryFolder::Projects,
        Some("decision") => MemoryFolder::Decisions,
        Some("learning") => MemoryFolder::Learnings,
        other => bail!("type must be project, decision or learning, not {other:?}"),
    };
    Ok((name.context("no name in frontmatter")?, folder))
}

fn folder_name(folder: MemoryFolder) -> &'static str {
    match folder {
        MemoryFolder::Projects => "projects",
        MemoryFolder::Decisions => "decisions",
        MemoryFolder::Learnings => "learnings",
    }
}

pub fn drop_memory(memory_file: &Path) -> Result<()> {
    std::fs::remove_file(memory_file).with_context(|| format!("remove {}", memory_file.display()))
}

pub fn accept_memory(draft: &MemoryDraft, memory_dir: &Path) -> Result<PathBuf> {
    let dir = memory_dir.join(folder_name(draft.folder));
    std::fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
    let mut number = 1;
    loop {
        let name = match number {
            1 => format!("{}.md", draft.slug),
            _ => format!("{}-{number}.md", draft.slug),
        };
        let path = dir.join(name);
        match OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut file) => {
                file.write_all(draft.text.as_bytes())
                    .with_context(|| format!("write {}", path.display()))?;
                return Ok(path);
            }
            Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
            Err(error) => return Err(error).with_context(|| format!("create {}", path.display())),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const DECISION: &str = "---
name: Use pipes for check output
description: Checks write stdout and stderr to one pipe
type: decision
---

Both streams go to one pipe so the order stays right.
";

    fn write(dir: &Path, name: &str, text: &str) -> PathBuf {
        let path = dir.join(name);
        std::fs::write(&path, text).unwrap();
        path
    }

    fn draft() -> MemoryDraft {
        MemoryDraft {
            folder: MemoryFolder::Decisions,
            slug: "use-pipes".to_string(),
            text: DECISION.to_string(),
        }
    }

    #[test]
    fn mr_draft_file_is_read() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "mr.json",
            r#"{"commit_message":"feat(stages): add gates","title":"feat(stages): add gates","body":"Gates.\n\nCloses #12"}"#,
        );

        assert_eq!(
            read_mr_draft(&path).unwrap(),
            MrDraft {
                commit_message: "feat(stages): add gates".to_string(),
                title: "feat(stages): add gates".to_string(),
                body: "Gates.\n\nCloses #12".to_string(),
            }
        );
    }

    #[test]
    fn broken_mr_draft_is_an_error_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "mr.json", r#"{"title":"x"}"#);

        let error = read_mr_draft(&path).unwrap_err();

        assert!(format!("{error:#}").contains("mr.json"));
    }

    #[test]
    fn open_mr_prompt_passes_the_exact_texts() {
        let prompt = open_mr_prompt(&MrDraft {
            commit_message: "feat(stages): add gates".to_string(),
            title: "feat(stages): add the gates".to_string(),
            body: "Gates.\n\nCloses #12".to_string(),
        });

        assert!(prompt.starts_with(
            "Use the create-mr-pr skill now, with exactly this commit message, MR title and MR body:"
        ));
        assert!(prompt.contains("feat(stages): add gates"));
        assert!(prompt.contains("feat(stages): add the gates"));
        assert!(prompt.contains("Gates.\n\nCloses #12"));
    }

    #[test]
    fn the_memory_prompt_names_the_file_and_forbids_writing_memory_directly() {
        let prompt = memory_prompt(Path::new("/t/memory.md"));

        assert!(prompt.contains("write it to /t/memory.md"));
        assert!(prompt.contains("Do not write into ~/.agents/memory yourself."));
    }

    #[test]
    fn memory_draft_takes_folder_from_type_and_slug_from_name() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "memory.md", DECISION);

        assert_eq!(
            read_memory_draft(&path).unwrap(),
            MemoryDraft {
                folder: MemoryFolder::Decisions,
                slug: "use-pipes-for-check-output".to_string(),
                text: DECISION.to_string(),
            }
        );
    }

    #[test]
    fn project_and_learning_types_map_to_their_folders() {
        let dir = tempfile::tempdir().unwrap();
        let project = write(
            dir.path(),
            "project.md",
            "---\nname: rcs\ntype: project\n---\nText\n",
        );
        let learning = write(
            dir.path(),
            "learning.md",
            "---\nname: \"Pipes\"\ntype: learning\n---\nText\n",
        );

        assert_eq!(
            read_memory_draft(&project).unwrap().folder,
            MemoryFolder::Projects
        );
        let learning = read_memory_draft(&learning).unwrap();
        assert_eq!(learning.folder, MemoryFolder::Learnings);
        assert_eq!(learning.slug, "pipes");
    }

    #[test]
    fn memory_draft_without_frontmatter_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "memory.md", "Just text\n");

        assert!(read_memory_draft(&path).is_err());
    }

    #[test]
    fn memory_draft_whose_name_has_no_letters_or_digits_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "memory.md",
            "---\nname: \"!!\"\ntype: learning\n---\nText\n",
        );

        assert!(read_memory_draft(&path).is_err());
    }

    #[test]
    fn memory_draft_with_unknown_type_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(
            dir.path(),
            "memory.md",
            "---\nname: x\ntype: gossip\n---\nText\n",
        );

        assert!(read_memory_draft(&path).is_err());
    }

    #[test]
    fn dropping_the_memory_deletes_the_draft_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = write(dir.path(), "memory.md", DECISION);

        drop_memory(&path).unwrap();

        assert!(!path.exists());
    }

    #[test]
    fn accepted_memory_is_written_into_its_folder() {
        let dir = tempfile::tempdir().unwrap();

        let path = accept_memory(&draft(), dir.path()).unwrap();

        assert_eq!(path, dir.path().join("decisions/use-pipes.md"));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), DECISION);
    }

    #[test]
    fn accepted_memory_with_a_taken_name_gets_a_number() {
        let dir = tempfile::tempdir().unwrap();
        accept_memory(&draft(), dir.path()).unwrap();

        let second = accept_memory(&draft(), dir.path()).unwrap();
        let third = accept_memory(&draft(), dir.path()).unwrap();

        assert_eq!(second, dir.path().join("decisions/use-pipes-2.md"));
        assert_eq!(third, dir.path().join("decisions/use-pipes-3.md"));
    }
}
