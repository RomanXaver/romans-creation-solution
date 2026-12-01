use std::collections::HashMap;
use std::path::Path;

use anyhow::{Context, Result};
use serde::Deserialize;

use crate::store;

#[derive(Deserialize, Clone, Debug, PartialEq)]
pub struct AgentConfig {
    pub name: String,
    pub title: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: HashMap<String, String>,
    #[serde(default)]
    pub max_sessions: u32,
}

#[derive(Deserialize)]
struct AgentsFile {
    #[serde(default)]
    agent: Vec<AgentConfig>,
}

pub fn default_agents() -> Vec<AgentConfig> {
    vec![AgentConfig {
        name: "claude".to_string(),
        title: "Claude Code".to_string(),
        command: "npx".to_string(),
        args: vec![
            "--yes".to_string(),
            "@agentclientprotocol/claude-agent-acp@0.113.0".to_string(),
        ],
        env: HashMap::from([("ANTHROPIC_API_KEY".to_string(), String::new())]),
        max_sessions: 0,
    }]
}

pub fn load_agents(path: &Path) -> Result<Vec<AgentConfig>> {
    let Some(text) = store::read_optional(path)? else {
        return Ok(default_agents());
    };
    let file: AgentsFile =
        toml::from_str(&text).with_context(|| format!("parse {}", path.display()))?;
    Ok(file.agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_every_field_of_an_agent() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.toml");
        std::fs::write(
            &path,
            r#"
[[agent]]
name = "claude"
title = "Claude Code"
command = "npx"
args = ["--yes", "pkg"]
max_sessions = 2
env = { ANTHROPIC_API_KEY = "" }
"#,
        )
        .unwrap();

        let agents = load_agents(&path).unwrap();

        assert_eq!(
            agents,
            vec![AgentConfig {
                name: "claude".to_string(),
                title: "Claude Code".to_string(),
                command: "npx".to_string(),
                args: vec!["--yes".to_string(), "pkg".to_string()],
                env: HashMap::from([("ANTHROPIC_API_KEY".to_string(), String::new())]),
                max_sessions: 2,
            }]
        );
    }

    #[test]
    fn missing_limit_and_env_get_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("agents.toml");
        std::fs::write(
            &path,
            "[[agent]]\nname = \"pi\"\ntitle = \"Pi\"\ncommand = \"pi\"\nargs = [\"--acp\"]\n",
        )
        .unwrap();

        let agents = load_agents(&path).unwrap();

        assert_eq!(agents.len(), 1);
        assert_eq!(agents[0].max_sessions, 0);
        assert!(agents[0].env.is_empty());
    }

    #[test]
    fn missing_file_gives_the_default_claude_entry() {
        let dir = tempfile::tempdir().unwrap();

        let agents = load_agents(&dir.path().join("agents.toml")).unwrap();

        assert_eq!(agents.len(), 1);
        let claude = &agents[0];
        assert_eq!(claude.name, "claude");
        assert_eq!(claude.title, "Claude Code");
        assert_eq!(claude.command, "npx");
        assert_eq!(
            claude.args,
            ["--yes", "@agentclientprotocol/claude-agent-acp@0.113.0"]
        );
        assert_eq!(
            claude.env.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("")
        );
        assert_eq!(claude.max_sessions, 0);
    }
}
