use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail, ensure};

use super::frontmatter;
use crate::files::file_name;
use crate::store::{read_dir_optional, read_optional, write_atomic};

const SKILLS: &str = "skills";
const SKILL_FILE: &str = "SKILL.md";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skill {
    pub name: String,
    pub description: String,
    pub path: PathBuf,
}

pub fn list_skills(agents_dir: &Path) -> Result<Vec<Skill>> {
    let dir = agents_dir.join(SKILLS);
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
        let path = folder.join(SKILL_FILE);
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

pub fn create_skill(agents_dir: &Path, name: &str) -> Result<PathBuf> {
    ensure!(
        is_skill_name(name),
        "a skill name uses only a-z, 0-9 and '-', and does not start or end with '-': {name:?}"
    );
    let folder = agents_dir.join(SKILLS).join(name);
    if folder.exists() {
        bail!("a skill named {name} already exists");
    }
    let path = folder.join(SKILL_FILE);
    write_atomic(
        &path,
        format!("---\nname: {name}\ndescription: \n---\n\n# {name}\n").as_bytes(),
    )?;
    Ok(path)
}

pub fn delete_skill(agents_dir: &Path, skill_md: &Path) -> Result<()> {
    let folder = skill_md
        .parent()
        .filter(|folder| {
            folder.file_name().is_some()
                && skill_md.is_file()
                && skill_md.file_name().is_some_and(|name| name == SKILL_FILE)
                && folder.parent() == Some(&agents_dir.join(SKILLS))
        })
        .with_context(|| {
            format!(
                "{} is not a skill in {}",
                skill_md.display(),
                agents_dir.display()
            )
        })?;
    std::fs::remove_dir_all(folder).with_context(|| format!("delete {}", folder.display()))
}

fn is_skill_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('-')
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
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

    #[test]
    fn a_new_skill_gets_its_folder_and_starter_text() {
        let dir = tempfile::tempdir().unwrap();

        let path = super::create_skill(dir.path(), "plan").unwrap();

        assert_eq!(path, dir.path().join("skills/plan/SKILL.md"));
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "---\nname: plan\ndescription: \n---\n\n# plan\n"
        );
        assert_eq!(
            list_skills(dir.path()).unwrap(),
            [Skill {
                name: "plan".into(),
                description: "".into(),
                path,
            }]
        );
    }

    #[test]
    fn lowercase_digit_and_inner_dash_names_are_accepted() {
        for name in ["a--b", "x1", "a", "0"] {
            assert!(is_skill_name(name), "{name:?} was refused");
        }
    }

    #[test]
    fn only_a_skill_md_directly_in_the_skills_folder_is_deleted() {
        let dir = tempfile::tempdir().unwrap();
        create_skill(dir.path(), "plan", "---\nname: plan\n---\n");
        let nested = dir.path().join("skills/plan/sub");
        std::fs::create_dir_all(&nested).unwrap();
        std::fs::write(nested.join("SKILL.md"), "x").unwrap();
        std::fs::write(dir.path().join("skills/plan/notes.md"), "x").unwrap();
        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::write(elsewhere.path().join("SKILL.md"), "x").unwrap();
        std::fs::write(dir.path().join("SKILL.md"), "x").unwrap();

        for path in [
            nested.join("SKILL.md"),
            dir.path().join("skills/plan/notes.md"),
            dir.path().join("skills/SKILL.md"),
            dir.path().join("SKILL.md"),
            elsewhere.path().join("SKILL.md"),
            dir.path().join("skills/../SKILL.md"),
        ] {
            assert!(delete_skill(dir.path(), &path).is_err(), "{path:?}");
        }
        assert!(dir.path().join("skills/plan/SKILL.md").exists());
        assert!(nested.join("SKILL.md").exists());
        assert!(elsewhere.path().join("SKILL.md").exists());
    }

    #[test]
    fn a_skill_name_with_spaces_slashes_or_capitals_is_refused() {
        let dir = tempfile::tempdir().unwrap();

        for name in ["my skill", "a/b", "Plan", "", "-x", "x-", ".."] {
            assert!(
                super::create_skill(dir.path(), name).is_err(),
                "{name:?} was accepted"
            );
        }
        assert!(list_skills(dir.path()).unwrap().is_empty());
        assert!(!dir.path().join("skills/a").exists());
    }

    #[test]
    fn an_existing_skill_name_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let path = create_skill(dir.path(), "plan", "---\nname: plan\n---\nMine.\n");

        assert!(super::create_skill(dir.path(), "plan").is_err());

        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "---\nname: plan\n---\nMine.\n"
        );
    }

    #[test]
    fn deleting_a_skill_removes_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let path = create_skill(dir.path(), "plan", "---\nname: plan\n---\n");
        std::fs::write(dir.path().join("skills/plan/notes.md"), "notes\n").unwrap();
        create_skill(dir.path(), "tdd", "---\nname: tdd\n---\n");

        delete_skill(dir.path(), &path).unwrap();

        assert!(!dir.path().join("skills/plan").exists());
        let names: Vec<String> = list_skills(dir.path())
            .unwrap()
            .into_iter()
            .map(|skill| skill.name)
            .collect();
        assert_eq!(names, ["tdd"]);
    }
}
