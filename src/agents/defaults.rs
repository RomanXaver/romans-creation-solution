use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::thread::{SettingKind, ThreadOptions};
use crate::store::{read_optional, write_json};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentDefaults {
    pub model: Option<String>,
    pub effort: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
#[serde(transparent)]
pub struct Defaults {
    agents: BTreeMap<String, AgentDefaults>,
}

impl Defaults {
    pub fn record(&mut self, agent: &str, kind: SettingKind, value: String) {
        let saved = self.agents.entry(agent.to_string()).or_default();
        match kind {
            SettingKind::Model => saved.model = Some(value),
            SettingKind::Effort => saved.effort = Some(value),
        }
    }

    pub fn resolve(&self, agent: &str, options: ThreadOptions) -> ThreadOptions {
        let Some(saved) = self.agents.get(agent) else {
            return options;
        };
        ThreadOptions {
            model: options.model.or_else(|| saved.model.clone()),
            effort: options.effort.or_else(|| saved.effort.clone()),
            ..options
        }
    }
}

pub fn load_defaults(path: &Path) -> Defaults {
    let text = match read_optional(path) {
        Ok(Some(text)) => text,
        Ok(None) => return Defaults::default(),
        Err(error) => {
            log::warn!("could not read the saved defaults: {error:#}");
            return Defaults::default();
        }
    };
    serde_json::from_str(&text).unwrap_or_else(|error| {
        log::warn!("{} is damaged: {error}", path.display());
        Defaults::default()
    })
}

pub fn save_defaults(path: &Path, defaults: &Defaults) -> Result<()> {
    write_json(path, defaults)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn picked(model: &str, effort: &str) -> Defaults {
        let mut defaults = Defaults::default();
        defaults.record("claude", SettingKind::Model, model.to_string());
        defaults.record("claude", SettingKind::Effort, effort.to_string());
        defaults
    }

    #[test]
    fn a_new_thread_uses_the_saved_default() {
        let defaults = picked("opus", "high");

        let plain = defaults.resolve("claude", ThreadOptions::default());

        assert_eq!(plain.model.as_deref(), Some("opus"));
        assert_eq!(plain.effort.as_deref(), Some("high"));
    }

    #[test]
    fn a_stage_model_wins_over_the_saved_default() {
        let defaults = picked("opus", "high");

        let staged = defaults.resolve(
            "claude",
            ThreadOptions {
                model: Some("sonnet".to_string()),
                ..ThreadOptions::default()
            },
        );

        assert_eq!(staged.model.as_deref(), Some("sonnet"));
        assert_eq!(staged.effort.as_deref(), Some("high"));
    }

    #[test]
    fn another_agent_gets_no_saved_default() {
        let defaults = picked("opus", "high");

        let other = defaults.resolve("codex", ThreadOptions::default());

        assert_eq!(other.model, None);
        assert_eq!(other.effort, None);
    }

    #[test]
    fn a_recorded_pick_is_the_default_of_that_agent_only() {
        let mut defaults = Defaults::default();

        defaults.record("codex", SettingKind::Model, "gpt".to_string());

        assert_eq!(
            defaults
                .resolve("codex", ThreadOptions::default())
                .model
                .as_deref(),
            Some("gpt")
        );
        assert_eq!(
            defaults.resolve("claude", ThreadOptions::default()).model,
            None
        );
    }

    #[test]
    fn the_saved_default_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("defaults.json");
        let defaults = picked("opus", "high");

        save_defaults(&path, &defaults).unwrap();

        assert_eq!(load_defaults(&path), defaults);
    }

    #[test]
    fn a_missing_or_broken_file_gives_no_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("defaults.json");
        assert_eq!(load_defaults(&path), Defaults::default());

        std::fs::write(&path, "{ not json").unwrap();

        assert_eq!(load_defaults(&path), Defaults::default());
    }
}
