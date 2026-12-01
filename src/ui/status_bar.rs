use std::collections::BTreeMap;
use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::status_bar::StatusBar;
use gpui_kit::component::{ActiveTheme as _, Sizable as _, Theme, h_flex};
use gpui_kit::{
    Anchor, AnyElement, App, Hsla, IntoElement, ParentElement as _, Styled as _, Window, div,
};

use crate::agents::config::AgentConfig;
use crate::agents::thread::{
    ContextUsage, SessionSetting, SettingChoice, SettingKind, ThreadRecord, with_picks,
};
use crate::model::{Task, Workspace};
use crate::stages::workflow::StageConfig;
use crate::usage::{
    BAR_CELLS, Level, LimitStatus, LimitWindow, Limits, RateLimit, age_text, context_percent,
    filled_cells, level, local_clock_text, model_label, percent_text, tokens_text,
};

type OnSetting = Rc<dyn Fn(SettingKind, String, &mut Window, &mut App)>;

pub struct SettingSegments {
    pub model: Option<AnyElement>,
    pub effort: Option<AnyElement>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum UpdateStatus {
    #[default]
    Idle,
    Available(usize),
    Running,
    Installed,
}

pub fn update_text(status: UpdateStatus) -> Option<String> {
    match status {
        UpdateStatus::Idle => None,
        UpdateStatus::Available(1) => Some("Update available (1 commit)".to_string()),
        UpdateStatus::Available(commits) => Some(format!("Update available ({commits} commits)")),
        UpdateStatus::Running => Some("Updating rcs\u{2026}".to_string()),
        UpdateStatus::Installed => {
            Some("Update installed \u{2014} restart rcs when agents are done".to_string())
        }
    }
}

pub fn model_text(record: &ThreadRecord, kind: SettingKind) -> Option<String> {
    record
        .model
        .as_deref()
        .filter(|_| kind == SettingKind::Model)
        .map(model_label)
}

pub fn is_current(setting: &SessionSetting, choice: &SettingChoice) -> bool {
    choice.value == setting.current
}

pub fn shown_agent<'a>(
    thread: Option<&'a ThreadRecord>,
    stage: Option<&'a StageConfig>,
    agents: &'a [AgentConfig],
) -> Option<&'a str> {
    if let Some(record) = thread {
        return Some(&record.agent);
    }
    stage
        .map(|stage| stage.agent.as_str())
        .or_else(|| agents.first().map(|config| config.name.as_str()))
}

pub fn shown_settings(
    thread: Option<&ThreadRecord>,
    remembered: BTreeMap<SettingKind, SessionSetting>,
) -> BTreeMap<SettingKind, SessionSetting> {
    let Some(record) = thread else {
        return remembered;
    };
    if !record.settings.is_empty() {
        return record.settings.clone();
    }
    with_picks(
        remembered,
        record.requested_model.as_deref(),
        record.requested_effort.as_deref(),
    )
}

pub fn setting_segments(
    thread: Option<&ThreadRecord>,
    remembered: BTreeMap<SettingKind, SessionSetting>,
    on_setting: impl Fn(SettingKind, String, &mut Window, &mut App) + 'static,
    cx: &App,
) -> SettingSegments {
    let on_setting: OnSetting = Rc::new(on_setting);
    let settings = shown_settings(thread, remembered);
    let segment = |kind| match settings.get(&kind) {
        Some(setting) => Some(setting_element(setting, kind, &on_setting)),
        None => thread
            .and_then(|record| model_text(record, kind))
            .map(|label| text(label, cx.theme().foreground)),
    };
    SettingSegments {
        model: segment(SettingKind::Model),
        effort: segment(SettingKind::Effort),
    }
}

pub fn render_status_bar(
    task: Option<(&Workspace, &Task)>,
    thread: Option<&ThreadRecord>,
    settings: SettingSegments,
    limits: &Limits,
    now: u64,
    update: Option<AnyElement>,
    cx: &App,
) -> AnyElement {
    let [five_hour, week] = limits.windows().map(|(window, limit)| match limit {
        Some(limit) => limit_segment(limit, now, cx),
        None => empty_limit_segment(window, cx),
    });
    let segments = [
        settings.model,
        settings.effort,
        thread
            .and_then(|thread| thread.context)
            .and_then(|context| context_segment(context, cx)),
        Some(five_hour),
        Some(week),
        task.and_then(|(workspace, task)| branch_segment(workspace, task, cx)),
    ];
    let mut bar = StatusBar::new().flex_shrink_0();
    for (index, segment) in segments.into_iter().flatten().enumerate() {
        if index > 0 {
            bar = bar.left(text("\u{2502}", cx.theme().border));
        }
        bar = bar.left(segment);
    }
    if let Some(segment) = update {
        bar = bar.right(segment);
    }
    bar.into_any_element()
}

pub fn update_segment(
    update: UpdateStatus,
    on_update: impl Fn(&mut Window, &mut App) + 'static,
    cx: &App,
) -> Option<AnyElement> {
    let label = update_text(update)?;
    if update == UpdateStatus::Running {
        return Some(text(label, cx.theme().muted_foreground));
    }
    Some(
        Button::new("update-rcs")
            .ghost()
            .xsmall()
            .label(label)
            .on_click(move |_, window, cx| on_update(window, cx))
            .into_any_element(),
    )
}

fn setting_element(
    setting: &SessionSetting,
    kind: SettingKind,
    on_setting: &OnSetting,
) -> AnyElement {
    let id = match kind {
        SettingKind::Model => "model-setting",
        SettingKind::Effort => "effort-setting",
    };
    let on_setting = on_setting.clone();
    let setting = setting.clone();
    Button::new(id)
        .ghost()
        .xsmall()
        .label(setting.current_name().to_string())
        .dropdown_menu_with_anchor(Anchor::BottomLeft, move |menu, _, _| {
            setting.choices.iter().fold(menu, |menu, choice| {
                let on_setting = on_setting.clone();
                let value = choice.value.clone();
                menu.item(
                    PopupMenuItem::new(choice.name.clone())
                        .checked(is_current(&setting, choice))
                        .on_click(move |_, window, cx| on_setting(kind, value.clone(), window, cx)),
                )
            })
        })
        .into_any_element()
}

fn context_segment(context: ContextUsage, cx: &App) -> Option<AnyElement> {
    let percent = context_percent(context.used, context.size)?;
    let color = level_color(level(percent), cx.theme());
    Some(
        h_flex()
            .gap_1()
            .child(text("ctx", cx.theme().muted_foreground))
            .child(meter(percent, color, cx))
            .child(text(percent_text(percent), color))
            .child(text(
                format!(
                    "{}/{}",
                    tokens_text(context.used),
                    tokens_text(context.size)
                ),
                cx.theme().foreground,
            ))
            .into_any_element(),
    )
}

fn limit_segment(limit: &RateLimit, now: u64, cx: &App) -> AnyElement {
    let theme = cx.theme();
    let rejected = limit.status == LimitStatus::Rejected;
    let tint = |color: Hsla| if rejected { theme.danger } else { color };
    let mut segment = h_flex()
        .gap_1()
        .child(text(limit.window.label(), tint(theme.muted_foreground)));
    if let Some(percent) = limit.percent {
        let color = tint(level_color(level(percent), theme));
        segment = segment
            .child(meter(percent, color, cx))
            .child(text(percent_text(percent), color));
    }
    if limit.percent.is_none() || rejected {
        segment = segment.child(text(limit.status.label(), tint(theme.foreground)));
    }
    if let Some(resets_at) = limit.resets_at {
        segment = segment
            .child(text("resets", tint(theme.muted_foreground)))
            .child(text(local_clock_text(resets_at), tint(theme.foreground)));
    }
    segment
        .child(text(
            format!("({})", age_text(limit.reported_at, now)),
            tint(theme.muted_foreground),
        ))
        .into_any_element()
}

fn empty_limit_segment(window: LimitWindow, cx: &App) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    h_flex()
        .gap_1()
        .child(text(window.label(), muted))
        .child(meter(0, muted, cx))
        .child(text("\u{2013}", muted))
        .into_any_element()
}

fn branch_segment(workspace: &Workspace, task: &Task, cx: &App) -> Option<AnyElement> {
    let worktree = (task.worktree != workspace.repo_path)
        .then(|| task.worktree.file_name())
        .flatten()
        .map(|folder| format!("[wt:{}]", folder.to_string_lossy()));
    if task.branch.is_none() && worktree.is_none() {
        return None;
    }
    Some(
        h_flex()
            .gap_1()
            .children(
                task.branch
                    .clone()
                    .map(|branch| text(branch, cx.theme().foreground)),
            )
            .children(worktree.map(|worktree| text(worktree, cx.theme().muted_foreground)))
            .into_any_element(),
    )
}

fn meter(percent: u8, color: Hsla, cx: &App) -> AnyElement {
    let filled = filled_cells(percent);
    h_flex()
        .child(text("\u{2588}".repeat(filled), color))
        .child(text(
            "\u{2591}".repeat(BAR_CELLS - filled),
            cx.theme().muted_foreground,
        ))
        .into_any_element()
}

fn text(content: impl Into<gpui_kit::SharedString>, color: Hsla) -> AnyElement {
    div()
        .text_color(color)
        .child(content.into())
        .into_any_element()
}

fn level_color(level: Level, theme: &Theme) -> Hsla {
    match level {
        Level::Low => theme.success,
        Level::Medium => theme.warning,
        Level::High => theme.danger,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agents::config::default_agents;
    use crate::model::TaskId;
    use crate::stages::workflow::default_workflow;

    fn record() -> ThreadRecord {
        ThreadRecord::new(
            TaskId::new(),
            "claude".to_string(),
            "Claude Code".to_string(),
        )
    }

    fn setting(current: &str, choices: &[(&str, &str)]) -> SessionSetting {
        SessionSetting {
            config_id: "config".to_string(),
            current: current.to_string(),
            choices: choices
                .iter()
                .map(|(value, name)| SettingChoice {
                    value: value.to_string(),
                    name: name.to_string(),
                })
                .collect(),
        }
    }

    #[test]
    fn only_the_current_choice_is_checked() {
        let setting = setting("opus", &[("default", "Opus"), ("opus", "Default")]);

        let checked: Vec<bool> = setting
            .choices
            .iter()
            .map(|choice| is_current(&setting, choice))
            .collect();

        assert_eq!(checked, vec![false, true]);
    }

    #[test]
    fn a_reported_model_shows_as_text() {
        let mut record = record();
        record.model = Some("claude-opus-4-1-20250805".to_string());

        assert_eq!(
            model_text(&record, SettingKind::Model),
            Some(model_label("claude-opus-4-1-20250805"))
        );
    }

    #[test]
    fn effort_has_no_text_fallback() {
        let mut record = record();
        record.model = Some("claude-opus-4-1-20250805".to_string());
        record
            .settings
            .insert(SettingKind::Model, setting("opus", &[("opus", "Opus")]));

        assert_eq!(model_text(&record, SettingKind::Effort), None);
    }

    #[test]
    fn nothing_known_shows_no_model() {
        assert_eq!(model_text(&record(), SettingKind::Model), None);
    }

    fn models(current: &str) -> BTreeMap<SettingKind, SessionSetting> {
        BTreeMap::from([(
            SettingKind::Model,
            setting(current, &[("opus", "Opus"), ("sonnet", "Sonnet")]),
        )])
    }

    #[test]
    fn live_settings_win_over_remembered_ones() {
        let mut record = record();
        record.settings = models("opus");
        record.requested_model = Some("sonnet".to_string());

        assert_eq!(
            shown_settings(Some(&record), models("sonnet")),
            models("opus")
        );
    }

    #[test]
    fn a_thread_without_live_settings_shows_its_requested_model_in_the_remembered_list() {
        let mut record = record();
        record.requested_model = Some("sonnet".to_string());

        assert_eq!(
            shown_settings(Some(&record), models("opus")),
            models("sonnet")
        );
    }

    #[test]
    fn a_thread_without_a_request_keeps_the_remembered_pick() {
        assert_eq!(
            shown_settings(Some(&record()), models("opus")),
            models("opus")
        );
    }

    #[test]
    fn no_thread_shows_the_remembered_lists_as_given() {
        assert_eq!(shown_settings(None, models("opus")), models("opus"));
    }

    #[test]
    fn nothing_remembered_shows_no_settings() {
        assert!(shown_settings(Some(&record()), BTreeMap::new()).is_empty());
        assert!(shown_settings(None, BTreeMap::new()).is_empty());
    }

    fn agents(names: &[&str]) -> Vec<AgentConfig> {
        names
            .iter()
            .map(|name| AgentConfig {
                name: name.to_string(),
                ..default_agents().remove(0)
            })
            .collect()
    }

    fn stage_run_by(agent: &str) -> StageConfig {
        StageConfig {
            agent: agent.to_string(),
            ..default_workflow().stages.remove(0)
        }
    }

    #[test]
    fn the_list_shown_is_the_thread_s_agent() {
        let mut record = record();
        record.agent = "codex".to_string();

        assert_eq!(
            shown_agent(
                Some(&record),
                Some(&stage_run_by("gemini")),
                &agents(&["claude", "codex"])
            ),
            Some("codex")
        );
    }

    #[test]
    fn without_a_thread_a_stage_waiting_for_start_shows_its_agent() {
        assert_eq!(
            shown_agent(
                None,
                Some(&stage_run_by("codex")),
                &agents(&["claude", "codex"])
            ),
            Some("codex")
        );
    }

    #[test]
    fn without_a_thread_or_stage_the_list_shown_is_the_first_configured_agent() {
        assert_eq!(
            shown_agent(None, None, &agents(&["claude", "codex"])),
            Some("claude")
        );
        assert_eq!(shown_agent(None, None, &[]), None);
    }

    #[test]
    fn an_available_update_names_the_commit_count() {
        assert_eq!(
            update_text(UpdateStatus::Available(3)).as_deref(),
            Some("Update available (3 commits)")
        );
        assert_eq!(
            update_text(UpdateStatus::Available(1)).as_deref(),
            Some("Update available (1 commit)")
        );
    }

    #[test]
    fn a_running_update_says_so() {
        assert_eq!(
            update_text(UpdateStatus::Running).as_deref(),
            Some("Updating rcs\u{2026}")
        );
    }

    #[test]
    fn an_installed_update_asks_for_a_restart() {
        assert_eq!(
            update_text(UpdateStatus::Installed).as_deref(),
            Some("Update installed \u{2014} restart rcs when agents are done")
        );
    }

    #[test]
    fn no_known_update_shows_nothing() {
        assert_eq!(update_text(UpdateStatus::Idle), None);
    }
}
