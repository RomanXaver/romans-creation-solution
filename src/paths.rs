use std::path::{Path, PathBuf};

const AGENTS_FILE: &str = "agents.toml";
const LINKS_FILE: &str = "links.toml";

pub fn home_dir() -> PathBuf {
    dirs::home_dir().expect("home directory is not set")
}

pub fn rcs_dir() -> PathBuf {
    home_dir().join(".rcs")
}

pub fn state_file() -> PathBuf {
    rcs_dir().join("state.json")
}

pub fn install_file() -> PathBuf {
    rcs_dir().join("install.json")
}

pub fn defaults_file() -> PathBuf {
    rcs_dir().join("defaults.json")
}

pub fn usage_file() -> PathBuf {
    rcs_dir().join("usage.json")
}

pub fn threads_dir() -> PathBuf {
    rcs_dir().join("threads")
}

pub fn unsaved_dir() -> PathBuf {
    rcs_dir().join("unsaved")
}

pub fn worktrees_root() -> PathBuf {
    home_dir().join(".worktrees")
}

pub fn cargo_target_dir(repo: &str) -> PathBuf {
    rcs_dir().join("cache").join(repo).join("target")
}

pub fn agents_dir() -> PathBuf {
    home_dir().join(".agents")
}

pub fn claude_projects_dir() -> PathBuf {
    home_dir().join(".claude").join("projects")
}

pub fn user_themes_dir() -> PathBuf {
    agents_dir().join("rcs").join("themes")
}

pub fn provider_cache_dir(repo: &str) -> PathBuf {
    rcs_dir().join("cache").join(repo).join("provider")
}

pub fn rcs_tasks_dir() -> PathBuf {
    rcs_dir().join("tasks")
}

pub fn memory_dir() -> PathBuf {
    agents_dir().join("memory")
}

pub fn workflow_file() -> PathBuf {
    agents_dir().join("workflow.toml")
}

pub fn agents_file() -> PathBuf {
    agents_dir().join(AGENTS_FILE)
}

pub fn links_file_in(agents_dir: &Path) -> PathBuf {
    agents_dir.join(LINKS_FILE)
}
