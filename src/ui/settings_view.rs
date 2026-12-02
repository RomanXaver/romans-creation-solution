mod harnesses;
mod sync;

use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, h_flex,
    h_resizable, resizable_panel, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
    px,
};

use crate::dotagents::{MemoryHit, Skill, list_skills, read_rules, search_memory, write_rules};
use crate::ui::panes::{self, Pane};
use crate::ui::{muted, notify_error, task_view};
use crate::update::load_install;
use crate::{paths, theme};
use harnesses::{Harnesses, load_harnesses};

const SECTION_WIDTH: f32 = 480.;
const SEARCH_DELAY: Duration = Duration::from_millis(300);

#[derive(Debug, Clone, PartialEq)]
pub enum SettingsEvent {
    ThemeChosen(Option<String>),
    Update,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Section {
    Appearance,
    Rules,
    Skills,
    Memory,
    Harnesses,
}

const SECTIONS: [Section; 5] = [
    Section::Appearance,
    Section::Rules,
    Section::Skills,
    Section::Memory,
    Section::Harnesses,
];

impl Section {
    fn title(self) -> &'static str {
        match self {
            Section::Appearance => "Appearance",
            Section::Rules => "Rules",
            Section::Skills => "Skills",
            Section::Memory => "Memory",
            Section::Harnesses => "Harnesses",
        }
    }
}

struct OpenFile {
    path: PathBuf,
    text: SharedString,
}

fn read_file(path: &Path) -> Result<OpenFile> {
    let text = std::fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
    Ok(OpenFile {
        path: path.to_path_buf(),
        text: text.into(),
    })
}

struct SettingsData {
    rules: String,
    skills: Vec<Skill>,
    harnesses: Harnesses,
    can_update: bool,
}

fn load_data(agents_dir: &Path, home: &Path) -> Result<SettingsData> {
    Ok(SettingsData {
        rules: read_rules(agents_dir)?,
        skills: list_skills(agents_dir)?,
        harnesses: load_harnesses(agents_dir, home)?,
        can_update: load_install(&paths::install_file()).is_some(),
    })
}

pub struct SettingsView {
    focus_handle: FocusHandle,
    section: Section,
    agents_dir: PathBuf,
    memory_dir: PathBuf,
    home: PathBuf,
    rules_input: Entity<TextareaState>,
    rules_saved: String,
    skills: Vec<Skill>,
    open_skill: Option<OpenFile>,
    memory_input: Entity<InputState>,
    memory_hits: Vec<MemoryHit>,
    open_memory: Option<OpenFile>,
    harnesses: Harnesses,
    can_update: bool,
    syncing: bool,
    memory_search: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rules_input = cx.new(|cx| TextareaState::new(window, cx));
        let memory_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search memory"));
        let subscriptions = vec![
            cx.subscribe(&rules_input, |_, _, event, cx| {
                if matches!(event, InputEvent::Change) {
                    cx.notify();
                }
            }),
            cx.subscribe_in(&memory_input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.schedule_memory_search(window, cx);
                }
            }),
        ];
        let mut view = Self {
            focus_handle: cx.focus_handle(),
            section: Section::Appearance,
            agents_dir: paths::agents_dir(),
            memory_dir: paths::memory_dir(),
            home: paths::home_dir(),
            rules_input,
            rules_saved: String::new(),
            skills: Vec::new(),
            open_skill: None,
            memory_input,
            memory_hits: Vec::new(),
            open_memory: None,
            harnesses: Harnesses::default(),
            can_update: false,
            syncing: false,
            memory_search: Task::ready(()),
            _subscriptions: subscriptions,
        };
        view.reload(window, cx);
        view
    }

    fn rules_dirty(&self, cx: &App) -> bool {
        self.rules_input.read(cx).value() != self.rules_saved.as_str()
    }

    fn reload(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (agents_dir, home) = (self.agents_dir.clone(), self.home.clone());
        let load = cx.background_spawn(async move { load_data(&agents_dir, &home) });
        cx.spawn_in(window, async move |this, cx| {
            let result = load.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(data) => this.apply_data(data, window, cx),
                Err(err) => notify_error(format!("Could not load ~/.agents: {err:#}"), window, cx),
            });
        })
        .detach();
    }

    fn apply_data(&mut self, data: SettingsData, window: &mut Window, cx: &mut Context<Self>) {
        if !self.rules_dirty(cx) {
            self.set_rules(data.rules, window, cx);
        }
        self.skills = data.skills;
        self.harnesses = data.harnesses;
        self.can_update = data.can_update;
        self.open_skill = reopen(self.open_skill.take());
        self.open_memory = reopen(self.open_memory.take());
        self.schedule_memory_search(window, cx);
        cx.notify();
    }

    fn set_rules(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.rules_input
            .update(cx, |input, cx| input.set_value(text.clone(), window, cx));
        self.rules_saved = text;
    }

    fn save_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.rules_input.read(cx).value().to_string();
        let agents_dir = self.agents_dir.clone();
        let write = cx.background_spawn({
            let text = text.clone();
            async move { write_rules(&agents_dir, &text) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = write.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    this.rules_saved = text;
                    cx.notify();
                }
                Err(err) => notify_error(format!("Could not save the rules: {err:#}"), window, cx),
            });
        })
        .detach();
    }

    fn revert_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let agents_dir = self.agents_dir.clone();
        let read = cx.background_spawn(async move { read_rules(&agents_dir) });
        cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(text) => {
                    this.set_rules(text, window, cx);
                    cx.notify();
                }
                Err(err) => notify_error(format!("Could not read the rules: {err:#}"), window, cx),
            });
        })
        .detach();
    }

    fn schedule_memory_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.memory_input.read(cx).value().to_string();
        let memory_dir = self.memory_dir.clone();
        self.memory_search = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(SEARCH_DELAY).await;
            let result = cx
                .background_executor()
                .spawn(async move { search_memory(&memory_dir, &query) })
                .await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(hits) => {
                    this.memory_hits = hits;
                    cx.notify();
                }
                Err(err) => notify_error(format!("Could not search memory: {err:#}"), window, cx),
            });
        });
    }

    fn open(path: &Path, window: &mut Window, cx: &mut App) -> Option<OpenFile> {
        read_file(path)
            .inspect_err(|err| notify_error(format!("{err:#}"), window, cx))
            .ok()
    }

    fn render_nav(&self, cx: &mut Context<Self>) -> AnyElement {
        let dirty = self.rules_dirty(cx);
        let items = SECTIONS.into_iter().enumerate().map(|(ix, section)| {
            let label = match section {
                Section::Rules if dirty => "Rules \u{2022}".to_string(),
                _ => section.title().to_string(),
            };
            Button::new(("settings-section", ix))
                .ghost()
                .w_full()
                .justify_start()
                .label(label)
                .selected(self.section == section)
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.section = section;
                    cx.notify();
                }))
        });
        v_flex()
            .size_full()
            .p_2()
            .gap_1()
            .children(items)
            .child(div().flex_1())
            .child(
                Button::new("sync-agents")
                    .outline()
                    .w_full()
                    .label("Sync .agents")
                    .loading(self.syncing)
                    .on_click(cx.listener(|this, _, window, cx| this.confirm_sync(window, cx))),
            )
            .child(
                Button::new("update-rcs-settings")
                    .outline()
                    .w_full()
                    .label("Update rcs")
                    .disabled(!self.can_update)
                    .on_click(cx.listener(|_, _, _, cx| cx.emit(SettingsEvent::Update))),
            )
            .when(!self.can_update, |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("No ~/.rcs/install.json. Run install.sh once."),
                )
            })
            .into_any_element()
    }

    fn appearance(&self, cx: &mut Context<Self>) -> AnyElement {
        let current = theme::current_name(cx).to_string();
        let rows = theme::themes(cx).into_iter().enumerate().map(|(ix, name)| {
            let chosen = name == current;
            let choice = theme_choice(&name);
            Button::new(("theme", ix))
                .ghost()
                .w_full()
                .justify_start()
                .label(name)
                .selected(chosen)
                .when(chosen, |button| button.icon(IconName::Check))
                .on_click(cx.listener(move |_, _, _, cx| {
                    cx.emit(SettingsEvent::ThemeChosen(choice.clone()))
                }))
        });
        div()
            .id("appearance")
            .size_full()
            .overflow_y_scroll()
            .child(section("Appearance", cx).children(rows))
            .into_any_element()
    }

    fn rules(&self, cx: &mut Context<Self>) -> AnyElement {
        let dirty = self.rules_dirty(cx);
        let header = h_flex()
            .gap_2()
            .child(title("Rules", cx))
            .child(muted("~/.agents/AGENTS.md", cx))
            .when(dirty, |this| {
                this.child(
                    div()
                        .text_sm()
                        .text_color(cx.theme().warning)
                        .child("Unsaved changes"),
                )
            })
            .child(div().flex_1())
            .child(
                Button::new("revert-rules")
                    .outline()
                    .small()
                    .label("Revert")
                    .on_click(cx.listener(|this, _, window, cx| this.revert_rules(window, cx))),
            )
            .child(
                Button::new("save-rules")
                    .primary()
                    .small()
                    .label("Save")
                    .disabled(!dirty)
                    .on_click(cx.listener(|this, _, window, cx| this.save_rules(window, cx))),
            );
        v_flex()
            .size_full()
            .gap_2()
            .child(header)
            .child(Textarea::new(&self.rules_input).flex_1().min_h_0())
            .into_any_element()
    }

    fn skills(&self, cx: &mut Context<Self>) -> AnyElement {
        if self.skills.is_empty() {
            return task_view::placeholder("No skills in ~/.agents/skills", cx);
        }
        let rows = self.skills.iter().enumerate().map(|(ix, skill)| {
            let path = skill.path.clone();
            let selected = self
                .open_skill
                .as_ref()
                .is_some_and(|open| open.path == skill.path);
            ListItem::new(("skill", ix))
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .selected(selected)
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .child(div().text_sm().truncate().child(skill.name.clone()))
                        .child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(cx.theme().muted_foreground)
                                .child(skill.description.clone()),
                        ),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_skill = Self::open(&path, window, cx);
                    cx.notify();
                }))
        });
        list_and_detail(
            div()
                .id("skills")
                .size_full()
                .overflow_y_scroll()
                .children(rows)
                .into_any_element(),
            file_view(self.open_skill.as_ref(), "Choose a skill", cx),
            cx,
        )
    }

    fn memory(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.memory_hits.iter().enumerate().map(|(ix, hit)| {
            let path = hit.path.clone();
            let relative = hit.path.strip_prefix(&self.memory_dir).unwrap_or(&hit.path);
            let selected = self
                .open_memory
                .as_ref()
                .is_some_and(|open| open.path == hit.path);
            ListItem::new(("memory-hit", ix))
                .px_3()
                .py_1()
                .border_b_1()
                .border_color(cx.theme().border)
                .selected(selected)
                .child(
                    v_flex()
                        .w_full()
                        .min_w_0()
                        .child(div().text_sm().truncate().child(hit.name.clone()))
                        .child(
                            div()
                                .text_xs()
                                .truncate()
                                .text_color(cx.theme().muted_foreground)
                                .child(relative.display().to_string()),
                        )
                        .child(div().text_xs().truncate().child(hit.line.clone())),
                )
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.open_memory = Self::open(&path, window, cx);
                    cx.notify();
                }))
        });
        let list = v_flex()
            .size_full()
            .child(div().p_2().child(Input::new(&self.memory_input).small()))
            .child(
                div()
                    .id("memory-hits")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows),
            )
            .into_any_element();
        list_and_detail(
            list,
            file_view(self.open_memory.as_ref(), "Search and choose a memory", cx),
            cx,
        )
    }
}

fn reopen(open: Option<OpenFile>) -> Option<OpenFile> {
    let path = open?.path;
    read_file(&path)
        .inspect_err(|err| log::warn!("{err:#}"))
        .ok()
}

fn list_and_detail(list: AnyElement, detail: AnyElement, cx: &App) -> AnyElement {
    let range = Pane::SettingsList.size_range();
    h_resizable("settings-list-layout")
        .on_resize(|state, _, cx| {
            if let Some(size) = panes::group_size(state.read(cx).sizes(), 0) {
                panes::set_size(Pane::SettingsList, px(size), cx);
            }
        })
        .child(
            resizable_panel()
                .size(panes::size(Pane::SettingsList, cx))
                .size_range(px(range.start)..px(range.end))
                .fixed()
                .child(div().size_full().child(list)),
        )
        .child(resizable_panel().child(div().size_full().p_4().child(detail)))
        .into_any_element()
}

fn file_view(open: Option<&OpenFile>, empty: &'static str, cx: &App) -> AnyElement {
    let Some(open) = open else {
        return task_view::placeholder(empty, cx);
    };
    let id = ElementId::from(SharedString::from(open.path.to_string_lossy().into_owned()));
    TextView::markdown(id, open.text.clone())
        .scrollable(true)
        .size_full()
        .into_any_element()
}

fn title(text: &'static str, cx: &App) -> gpui_kit::Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().foreground)
        .child(text)
}

fn section(title_text: &'static str, cx: &App) -> gpui_kit::Div {
    v_flex()
        .w(px(SECTION_WIDTH))
        .gap_1()
        .child(title(title_text, cx).pb_1())
}

fn theme_choice(name: &str) -> Option<String> {
    (name != theme::SYSTEM).then(|| name.to_string())
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for SettingsView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let content = match self.section {
            Section::Appearance => self.appearance(cx),
            Section::Rules => self.rules(cx),
            Section::Skills => self.skills(cx),
            Section::Memory => self.memory(cx),
            Section::Harnesses => self.harnesses(cx),
        };
        let padded = matches!(
            self.section,
            Section::Appearance | Section::Rules | Section::Harnesses
        );
        let range = Pane::SettingsNav.size_range();
        div().track_focus(&self.focus_handle).size_full().child(
            h_resizable("settings-layout")
                .on_resize(|state, _, cx| {
                    if let Some(size) = panes::group_size(state.read(cx).sizes(), 0) {
                        panes::set_size(Pane::SettingsNav, px(size), cx);
                    }
                })
                .child(
                    resizable_panel()
                        .size(panes::size(Pane::SettingsNav, cx))
                        .size_range(px(range.start)..px(range.end))
                        .fixed()
                        .child(self.render_nav(cx)),
                )
                .child(
                    resizable_panel().child(
                        div()
                            .size_full()
                            .when(padded, |this| this.p_6())
                            .child(content),
                    ),
                ),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn choosing_system_saves_no_theme_name() {
        assert_eq!(theme_choice(theme::SYSTEM), None);
    }

    #[test]
    fn choosing_another_theme_saves_its_name() {
        assert_eq!(theme_choice("Dune"), Some("Dune".to_string()));
    }
}
