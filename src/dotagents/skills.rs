use std::path::{Path, PathBuf};

use anyhow::{Context, Result};

use super::frontmatter;
use crate::files::file_name;
use crate::store::{read_dir_optional, read_optional, write_atomic};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

pub fn list_skills(agents_dir: &Path) -> Result<Vec<Skill>> {
    let dir = agents_dir.join("skills");
    let Some(entries) = read_dir_optional(&dir)? else {
        return Ok(Vec::new());
    };
    let mut skills = Vec::new();
    for entry in entries {
        let folder = entry
            .with_context(|| format!("read {}", dir.display()))?
            .path();
        if !folder.is_dir() {
            continue;
        }
        let path = folder.join("SKILL.md");
        let Some(text) = read_optional(&path)? else {
            continue;
        };
        let front = frontmatter(&text);
        skills.push(Skill {
            name: front.name.unwrap_or_else(|| file_name(&folder)),
            description: front.description.unwrap_or_default(),
            path,
        });
    }
    skills.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(skills)
}

pub fn write_skill(path: &Path, text: &str) -> Result<()> {
    write_atomic(path, text.as_bytes())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn create_skill(agents_dir: &Path, folder: &str, text: &str) -> PathBuf {
        let path = agents_dir.join("skills").join(folder).join("SKILL.md");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        path
    }

    #[test]
    fn skills_are_sorted_by_name_from_the_frontmatter() {
        let dir = tempfile::tempdir().unwrap();
        let tdd = create_skill(
            dir.path(),
            "a-folder",
            "---\nname: tdd\ndescription: Test first.\n---\n# TDD\n",
        );
        let plan = create_skill(
            dir.path(),
            "z-folder",
            "---\nname: plan\ndescription: \"Plan a feature: two parts.\"\n---\n",
        );

        let skills = list_skills(dir.path()).unwrap();

        assert_eq!(
            skills,
            [
                Skill {
                    name: "plan".into(),
                    description: "Plan a feature: two parts.".into(),
                    path: plan,
                },
                Skill {
                    name: "tdd".into(),
                    description: "Test first.".into(),
                    path: tdd,
                },
            ]
        );
    }

    #[test]
    fn a_skill_without_frontmatter_uses_its_folder_name_and_no_description() {
        let dir = tempfile::tempdir().unwrap();
        create_skill(dir.path(), "notes", "# Notes\n");

        let skills = list_skills(dir.path()).unwrap();

        assert_eq!(skills.len(), 1);
        assert_eq!(skills[0].name, "notes");
        assert_eq!(skills[0].description, "");
    }

    #[test]
    fn folders_without_skill_md_and_loose_files_are_skipped() {
        let dir = tempfile::tempdir().unwrap();
        create_skill(dir.path(), "real", "---\nname: real\n---\n");
        std::fs::create_dir_all(dir.path().join("skills/empty")).unwrap();
        std::fs::write(dir.path().join("skills/README.md"), "x").unwrap();

        let names: Vec<String> = list_skills(dir.path())
            .unwrap()
            .into_iter()
            .map(|skill| skill.name)
            .collect();

        assert_eq!(names, ["real"]);
    }

    #[test]
    fn a_missing_skills_folder_lists_nothing() {
        let dir = tempfile::tempdir().unwrap();

        assert!(list_skills(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn a_saved_skill_reads_back_with_its_new_name_and_description() {
        let dir = tempfile::tempdir().unwrap();
        let path = create_skill(
            dir.path(),
            "plan",
            "---\nname: plan\ndescription: Old.\n---\n",
        );
        let text = "---\nname: planner\ndescription: New.\n---\n# Body\n";

        write_skill(&path, text).unwrap();

        assert_eq!(std::fs::read_to_string(&path).unwrap(), text);
        assert_eq!(
            list_skills(dir.path()).unwrap(),
            [Skill {
                name: "planner".into(),
                description: "New.".into(),
                path,
            }]
        );
    }
}
