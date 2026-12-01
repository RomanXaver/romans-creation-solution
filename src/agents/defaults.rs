use std::collections::BTreeMap;
use std::path::Path;

use anyhow::Result;
use serde::{Deserialize, Serialize};

use super::thread::{SessionSetting, SettingKind, ThreadOptions, with_picks};
use crate::store::{read_optional, write_json};

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct AgentDefaults {
    pub model: Option<String>,
    pub effort: Option<String>,
    #[serde(default)]
    pub settings: BTreeMap<SettingKind, SessionSetting>,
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

    pub fn remember_settings(
        &mut self,
        agent: &str,
        settings: &BTreeMap<SettingKind, SessionSetting>,
    ) -> bool {
        if settings.is_empty() {
            return false;
        }
        let saved = self.agents.entry(agent.to_string()).or_default();
        if same_lists(&saved.settings, settings) {
            return false;
        }
        saved.settings = settings.clone();
        true
    }

    pub fn offered(&self, agent: &str) -> BTreeMap<SettingKind, SessionSetting> {
        let Some(saved) = self.agents.get(agent) else {
            return BTreeMap::new();
        };
        with_picks(
            saved.settings.clone(),
            saved.model.as_deref(),
            saved.effort.as_deref(),
        )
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

fn same_lists(
    saved: &BTreeMap<SettingKind, SessionSetting>,
    reported: &BTreeMap<SettingKind, SessionSetting>,
) -> bool {
    saved.len() == reported.len()
        && saved
            .iter()
            .zip(reported)
            .all(|((saved_kind, saved), (kind, reported))| {
                saved_kind == kind
                    && saved.config_id == reported.config_id
                    && saved.choices == reported.choices
            })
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
    use crate::agents::thread::SettingChoice;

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

    fn models(current: &str) -> BTreeMap<SettingKind, SessionSetting> {
        BTreeMap::from([(
            SettingKind::Model,
            SessionSetting {
                config_id: "model".to_string(),
                current: current.to_string(),
                choices: ["opus", "sonnet"]
                    .map(|value| SettingChoice {
                        value: value.to_string(),
                        name: value.to_uppercase(),
                    })
                    .to_vec(),
            },
        )])
    }

    #[test]
    fn a_reported_list_is_saved_per_agent_and_survives_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("defaults.json");
        let mut defaults = Defaults::default();

        assert!(defaults.remember_settings("claude", &models("opus")));
        assert!(!defaults.remember_settings("claude", &models("opus")));
        assert!(!defaults.remember_settings("claude", &BTreeMap::new()));
        save_defaults(&path, &defaults).unwrap();
        let loaded = load_defaults(&path);

        assert_eq!(loaded, defaults);
        assert_eq!(loaded.offered("claude"), models("opus"));
        assert!(loaded.offered("codex").is_empty());
    }

    #[test]
    fn a_changed_current_value_alone_is_not_a_change() {
        let mut defaults = Defaults::default();
        defaults.remember_settings("claude", &models("opus"));

        assert!(!defaults.remember_settings("claude", &models("sonnet")));
        assert_eq!(defaults.offered("claude"), models("opus"));
    }

    #[test]
    fn a_changed_list_replaces_the_remembered_one() {
        let mut defaults = Defaults::default();
        defaults.remember_settings("claude", &models("opus"));
        let mut changed = models("sonnet");
        changed.get_mut(&SettingKind::Model).unwrap().choices.pop();

        assert!(defaults.remember_settings("claude", &changed));
        assert_eq!(defaults.offered("claude"), changed);
    }

    #[test]
    fn defaults_saved_without_lists_still_load() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("defaults.json");
        std::fs::write(&path, r#"{"claude":{"model":"opus","effort":"high"}}"#).unwrap();

        assert_eq!(load_defaults(&path), picked("opus", "high"));
    }

    #[test]
    fn the_offered_list_ticks_the_saved_pick() {
        let mut defaults = Defaults::default();
        defaults.remember_settings("claude", &models("opus"));

        defaults.record("claude", SettingKind::Model, "sonnet".to_string());

        assert_eq!(defaults.offered("claude"), models("sonnet"));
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
