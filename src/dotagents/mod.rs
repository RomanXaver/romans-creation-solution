mod links;
mod memory;
mod publish;
mod skills;
mod sync;

use std::path::Path;
use std::sync::{Mutex, MutexGuard, PoisonError};

use anyhow::Result;

use crate::store::{read_optional, write_atomic};

pub use links::{Link, LinkState, check_link, fix_link, load_links};
pub use memory::{MemoryHit, search_memory};
pub use publish::{
    Change, Published, SkillAction, is_merged, publish, push_change, rules_change, skill_change,
};
pub use skills::{Skill, create_skill, delete_skill, list_skills, write_skill};
pub use sync::{SyncReport, pull, sync};

pub const RULES_FILE: &str = "AGENTS.md";

static LOCK: Mutex<()> = Mutex::new(());

fn lock() -> MutexGuard<'static, ()> {
    LOCK.lock().unwrap_or_else(PoisonError::into_inner)
}

pub fn read_rules(agents_dir: &Path) -> Result<String> {
    Ok(read_optional(&agents_dir.join(RULES_FILE))?.unwrap_or_default())
}

pub fn write_rules(agents_dir: &Path, text: &str) -> Result<()> {
    write_atomic(&agents_dir.join(RULES_FILE), text.as_bytes())
}

#[derive(Debug, Default)]
struct Frontmatter {
    name: Option<String>,
    description: Option<String>,
}

fn frontmatter(text: &str) -> Frontmatter {
    let mut lines = text.lines();
    let mut front = Frontmatter::default();
    if lines.next().map(str::trim_end) != Some("---") {
        return front;
    }
    let Some(end) = lines.clone().position(|line| line.trim_end() == "---") else {
        return front;
    };
    for line in lines.take(end) {
        let Some((key, value)) = line.split_once(':') else {
            continue;
        };
        let value = value.trim().trim_matches('"').to_string();
        match key.trim() {
            "name" => front.name = Some(value),
            "description" => front.description = Some(value),
            _ => {}
        }
    }
    front
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn written_rules_read_back_without_a_temp_file_left() {
        let dir = tempfile::tempdir().unwrap();

        write_rules(dir.path(), "# Rules\n").unwrap();

        assert_eq!(read_rules(dir.path()).unwrap(), "# Rules\n");
        let names: Vec<_> = std::fs::read_dir(dir.path()).unwrap().collect();
        assert_eq!(names.len(), 1);
    }

    #[test]
    fn an_unclosed_frontmatter_is_no_frontmatter() {
        let front = frontmatter("---\nname: notes\nbody text\n");

        assert_eq!(front.name, None);
    }

    #[test]
    fn missing_rules_read_as_empty() {
        let dir = tempfile::tempdir().unwrap();

        assert_eq!(read_rules(dir.path()).unwrap(), "");
    }
}
