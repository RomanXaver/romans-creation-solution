mod harnesses;
mod sync;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{Context as _, Result};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Input, InputEvent, InputState, Textarea, TextareaState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::notification::Notification;
use gpui_kit::component::text::TextView;
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, WindowExt as _,
    h_flex, h_resizable, resizable_panel, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, ElementId, Entity, EventEmitter, FocusHandle,
    Focusable, FontWeight, InteractiveElement as _, IntoElement, ParentElement as _, Render,
    SharedString, StatefulInteractiveElement as _, Styled as _, Subscription, Task, Window, div,
    px,
};

use crate::dotagents::{
    Change, MemoryHit, Published, RULES_FILE, Skill, SkillAction, create_skill, delete_skill,
    list_skills, publish, read_rules, rules_change, search_memory, skill_change, write_rules,
    write_skill,
};
use crate::ui::dialogs::{TextPrompt, open_confirm_dialog, open_text_dialog};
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

type EditorAction = fn(&mut SettingsView, &mut Window, &mut Context<SettingsView>);

struct EditorActions {
    revert: EditorAction,
    save: EditorAction,
    delete: Option<EditorAction>,
}

#[derive(PartialEq)]
enum PublishTarget {
    File(PathBuf),
    Deletion,
}

struct EditorState {
    dirty: bool,
    unpublished: bool,
    publishing: bool,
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
    open_skill: Option<PathBuf>,
    skill_input: Entity<TextareaState>,
    skill_saved: String,
    memory_input: Entity<InputState>,
    memory_hits: Vec<MemoryHit>,
    open_memory: Option<OpenFile>,
    harnesses: Harnesses,
    can_update: bool,
    syncing: bool,
    publishing: usize,
    unpublished: HashSet<PathBuf>,
    memory_search: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl SettingsView {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let rules_input = cx.new(|cx| TextareaState::new(window, cx));
        let skill_input = cx.new(|cx| TextareaState::new(window, cx));
        let memory_input = cx.new(|cx| InputState::new(window, cx).placeholder("Search memory"));
        let mut subscriptions: Vec<Subscription> = [&rules_input, &skill_input]
            .into_iter()
            .map(|input| {
                cx.subscribe(input, |_, _, event, cx| {
                    if matches!(event, InputEvent::Change) {
                        cx.notify();
                    }
                })
            })
            .collect();
        subscriptions.push(
            cx.subscribe_in(&memory_input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.schedule_memory_search(window, cx);
                }
            }),
        );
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
            skill_input,
            skill_saved: String::new(),
            memory_input,
            memory_hits: Vec::new(),
            open_memory: None,
            harnesses: Harnesses::default(),
            can_update: false,
            syncing: false,
            publishing: 0,
            unpublished: HashSet::new(),
            memory_search: Task::ready(()),
            _subscriptions: subscriptions,
        };
        view.reload(window, cx);
        view
    }

    fn rules_dirty(&self, cx: &App) -> bool {
        self.rules_input.read(cx).value() != self.rules_saved.as_str()
    }

    fn skill_dirty(&self, cx: &App) -> bool {
        self.skill_input.read(cx).value() != self.skill_saved.as_str()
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
        if !self.skill_dirty(cx) {
            let file = reopen(self.open_skill.as_deref());
            self.set_skill(file, window, cx);
        }
        self.open_memory = reopen(self.open_memory.as_ref().map(|open| open.path.as_path()));
        self.schedule_memory_search(window, cx);
        cx.notify();
    }

    fn set_rules(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.rules_input
            .update(cx, |input, cx| input.set_value(text.clone(), window, cx));
        self.rules_saved = text;
    }

    fn start_publishing(&mut self, cx: &mut Context<Self>) -> bool {
        if self.publishing > 0 {
            return false;
        }
        self.publishing += 1;
        cx.notify();
        true
    }

    fn stop_publishing(&mut self, cx: &mut Context<Self>) {
        self.publishing -= 1;
        cx.notify();
    }

    fn save_rules(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.start_publishing(cx) {
            return;
        }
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
                    let key = this.agents_dir.join(RULES_FILE);
                    this.publish_change(rules_change(), PublishTarget::File(key), window, cx);
                }
                Err(err) => {
                    this.stop_publishing(cx);
                    notify_error(format!("Could not save the rules: {err:#}"), window, cx)
                }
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

    fn set_skill(&mut self, file: Option<OpenFile>, window: &mut Window, cx: &mut Context<Self>) {
        let text = file
            .as_ref()
            .map(|file| file.text.to_string())
            .unwrap_or_default();
        self.skill_input.update(cx, |input, cx| {
            if input.value() == text {
                return;
            }
            input.set_value(text.clone(), window, cx);
        });
        self.skill_saved = text;
        self.open_skill = file.map(|file| file.path);
    }

    fn skill_name(&self, path: &Path) -> String {
        self.skills
            .iter()
            .find(|skill| skill.path == path)
            .map_or_else(|| path.display().to_string(), |skill| skill.name.clone())
    }

    fn show_skill(&mut self, path: &Path, window: &mut Window, cx: &mut Context<Self>) {
        let Some(file) = Self::open(path, window, cx) else {
            return;
        };
        self.set_skill(Some(file), window, cx);
        cx.notify();
    }

    fn choose_skill(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let Some(open) = self.open_skill.as_deref() else {
            return self.show_skill(&path, window, cx);
        };
        if open == path {
            return;
        }
        if !self.skill_dirty(cx) {
            return self.show_skill(&path, window, cx);
        }
        let view = cx.entity();
        open_confirm_dialog(
            format!("Discard changes to {}?", self.skill_name(open)).into(),
            "Your unsaved edits will be lost.",
            "Discard",
            window,
            cx,
            move |window, cx| view.update(cx, |this, cx| this.show_skill(&path, window, cx)),
        );
    }

    fn save_skill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.open_skill.clone() else {
            return;
        };
        if !self.start_publishing(cx) {
            return;
        }
        let text = self.skill_input.read(cx).value().to_string();
        let write = cx.background_spawn({
            let (path, text) = (path.clone(), text.clone());
            async move { write_skill(&path, &text) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = write.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    if this.open_skill.as_ref() == Some(&path) {
                        this.skill_saved = text;
                    }
                    this.reload(window, cx);
                    this.publish_skill(&path, SkillAction::Update, window, cx);
                }
                Err(err) => {
                    this.stop_publishing(cx);
                    notify_error(format!("Could not save the skill: {err:#}"), window, cx)
                }
            });
        })
        .detach();
    }

    fn revert_skill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.open_skill.clone() else {
            return;
        };
        let read = cx.background_spawn(async move { read_file(&path) });
        cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(file) if this.open_skill.as_ref() == Some(&file.path) => {
                    this.set_skill(Some(file), window, cx);
                    cx.notify();
                }
                Ok(_) => {}
                Err(err) => notify_error(format!("{err:#}"), window, cx),
            });
        })
        .detach();
    }

    fn new_skill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let view = cx.entity();
        let prompt = TextPrompt {
            title: "New skill",
            placeholder: "skill-name",
            action: "Create skill",
        };
        open_text_dialog(prompt, window, cx, move |name, window, cx| {
            view.update(cx, |this, cx| this.add_skill(name, window, cx))
        });
    }

    fn add_skill(&mut self, name: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.start_publishing(cx) {
            return;
        }
        let agents_dir = self.agents_dir.clone();
        let create = cx.background_spawn(async move { create_skill(&agents_dir, &name) });
        cx.spawn_in(window, async move |this, cx| {
            let result = create.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(path) => {
                    this.reload(window, cx);
                    this.choose_skill(path.clone(), window, cx);
                    this.publish_skill(&path, SkillAction::Add, window, cx);
                }
                Err(err) => {
                    this.stop_publishing(cx);
                    notify_error(format!("Could not create the skill: {err:#}"), window, cx)
                }
            });
        })
        .detach();
    }

    fn confirm_delete_skill(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(path) = self.open_skill.clone() else {
            return;
        };
        let view = cx.entity();
        open_confirm_dialog(
            format!("Delete skill {}?", self.skill_name(&path)).into(),
            "The whole skill folder is deleted and the change is published.",
            "Delete",
            window,
            cx,
            move |window, cx| {
                let path = path.clone();
                view.update(cx, |this, cx| this.remove_skill(path, window, cx))
            },
        );
    }

    fn remove_skill(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let change = match skill_change(&self.agents_dir, &path, SkillAction::Delete) {
            Ok(change) => change,
            Err(err) => return notify_error(format!("{err:#}"), window, cx),
        };
        if !self.start_publishing(cx) {
            return;
        }
        let agents_dir = self.agents_dir.clone();
        let delete = cx.background_spawn({
            let path = path.clone();
            async move { delete_skill(&agents_dir, &path) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = delete.await;
            let _ = this.update_in(cx, |this, window, cx| match result {
                Ok(()) => {
                    if this.open_skill.as_ref() == Some(&path) {
                        this.set_skill(None, window, cx);
                    }
                    this.unpublished.remove(&path);
                    this.reload(window, cx);
                    this.publish_change(change, PublishTarget::Deletion, window, cx);
                }
                Err(err) => {
                    this.stop_publishing(cx);
                    notify_error(format!("Could not delete the skill: {err:#}"), window, cx)
                }
            });
        })
        .detach();
    }

    fn publish_skill(
        &mut self,
        skill_md: &Path,
        action: SkillAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match skill_change(&self.agents_dir, skill_md, action) {
            Ok(change) => self.publish_change(
                change,
                PublishTarget::File(skill_md.to_path_buf()),
                window,
                cx,
            ),
            Err(err) => {
                self.stop_publishing(cx);
                notify_error(format!("Could not publish: {err:#}"), window, cx)
            }
        }
    }

    fn publish_change(
        &mut self,
        change: Change,
        target: PublishTarget,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let agents_dir = self.agents_dir.clone();
        let run = cx.background_spawn(async move { publish(&agents_dir, &change) });
        cx.spawn_in(window, async move |this, cx| {
            let result = run.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.publishing -= 1;
                match (&result, &target) {
                    (Ok(_), PublishTarget::File(key)) => {
                        this.unpublished.remove(key);
                    }
                    (Err(_), PublishTarget::File(key)) => {
                        this.unpublished.insert(key.clone());
                    }
                    _ => {}
                }
                match result {
                    Ok(Published::Unchanged) => {}
                    Ok(Published::Merged { url }) => {
                        window
                            .push_notification(Notification::success(format!("Merged: {url}")), cx);
                        this.reload(window, cx);
                    }
                    Ok(Published::Waiting { url }) => window.push_notification(
                        Notification::info(format!("PR waits for checks: {url}")),
                        cx,
                    ),
                    Err(err) if target == PublishTarget::Deletion => notify_error(
                        format!(
                            "Could not publish the deletion: {err:#}. Commit it by hand in ~/.agents."
                        ),
                        window,
                        cx,
                    ),
                    Err(err) => notify_error(format!("Could not publish: {err:#}"), window, cx),
                }
                cx.notify();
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
        let (rules_dirty, skill_dirty) = (self.rules_dirty(cx), self.skill_dirty(cx));
        let items = SECTIONS.into_iter().enumerate().map(|(ix, section)| {
            let label = match section {
                Section::Rules if rules_dirty => "Rules \u{2022}".to_string(),
                Section::Skills if skill_dirty => "Skills \u{2022}".to_string(),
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
        editor(
            "Rules",
            "~/.agents/AGENTS.md",
            &self.rules_input,
            EditorState {
                dirty: self.rules_dirty(cx),
                unpublished: self.unpublished.contains(&self.agents_dir.join(RULES_FILE)),
                publishing: self.publishing > 0,
            },
            EditorActions {
                revert: Self::revert_rules,
                save: Self::save_rules,
                delete: None,
            },
            cx,
        )
    }

    fn skill_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(path) = self.open_skill.as_deref() else {
            return task_view::placeholder("Choose a skill", cx);
        };
        editor(
            self.skill_name(path),
            path.display().to_string(),
            &self.skill_input,
            EditorState {
                dirty: self.skill_dirty(cx),
                unpublished: self.unpublished.contains(path),
                publishing: self.publishing > 0,
            },
            EditorActions {
                revert: Self::revert_skill,
                save: Self::save_skill,
                delete: Some(Self::confirm_delete_skill),
            },
            cx,
        )
    }

    fn skills(&self, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.skills.iter().enumerate().map(|(ix, skill)| {
            let path = skill.path.clone();
            let selected = self.open_skill.as_ref() == Some(&skill.path);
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
                    this.choose_skill(path.clone(), window, cx)
                }))
        });
        let new_skill = div()
            .flex_none()
            .p_2()
            .mb_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .bg(cx.theme().secondary)
            .child(
                Button::new("new-skill")
                    .outline()
                    .small()
                    .w_full()
                    .icon(IconName::Plus)
                    .label("New skill")
                    .disabled(self.publishing > 0)
                    .on_click(cx.listener(|this, _, window, cx| this.new_skill(window, cx))),
            );
        let list = v_flex()
            .size_full()
            .child(new_skill)
            .when(self.skills.is_empty(), |this| {
                this.child(
                    div()
                        .px_3()
                        .child(muted("No skills in ~/.agents/skills", cx)),
                )
            })
            .child(
                div()
                    .id("skills")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .children(rows),
            )
            .into_any_element();
        list_and_detail(list, self.skill_editor(cx), cx)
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

fn reopen(path: Option<&Path>) -> Option<OpenFile> {
    read_file(path?)
        .inspect_err(|err| log::warn!("{err:#}"))
        .ok()
}

fn list_and_detail(list: AnyElement, detail: AnyElement, cx: &App) -> AnyElement {
    h_resizable("settings-list-layout")
        .on_resize(panes::save_on_resize(Pane::SettingsList, 0))
        .child(panes::saved_panel(Pane::SettingsList, cx).child(div().size_full().child(list)))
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

fn editor(
    title_text: impl Into<SharedString>,
    path: impl Into<SharedString>,
    input: &Entity<TextareaState>,
    state: EditorState,
    actions: EditorActions,
    cx: &mut Context<SettingsView>,
) -> AnyElement {
    let EditorState {
        dirty,
        unpublished,
        publishing,
    } = state;
    let EditorActions {
        revert,
        save,
        delete,
    } = actions;
    let header = h_flex()
        .gap_2()
        .child(title(title_text, cx))
        .child(muted(path, cx))
        .when(dirty, |this| {
            this.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().warning)
                    .child("Unsaved changes"),
            )
        })
        .when(unpublished, |this| {
            this.child(
                div()
                    .text_sm()
                    .text_color(cx.theme().warning)
                    .child("Not published"),
            )
        })
        .child(div().flex_1())
        .when(publishing, |this| {
            this.child(muted("Publishing\u{2026}", cx))
        })
        .when_some(delete, |this, delete| {
            this.child(
                Button::new("delete-file")
                    .danger()
                    .small()
                    .label("Delete")
                    .disabled(publishing)
                    .on_click(cx.listener(move |this, _, window, cx| delete(this, window, cx))),
            )
        })
        .child(
            Button::new("revert-file")
                .outline()
                .small()
                .label("Revert")
                .disabled(!dirty)
                .on_click(cx.listener(move |this, _, window, cx| revert(this, window, cx))),
        )
        .child(
            Button::new("save-file")
                .primary()
                .small()
                .label("Save")
                .disabled(!(dirty || unpublished) || publishing)
                .on_click(cx.listener(move |this, _, window, cx| save(this, window, cx))),
        );
    v_flex()
        .size_full()
        .gap_2()
        .child(header)
        .child(Textarea::new(input).flex_1().min_h_0())
        .into_any_element()
}

fn title(text: impl Into<SharedString>, cx: &App) -> gpui_kit::Div {
    div()
        .font_weight(FontWeight::SEMIBOLD)
        .text_color(cx.theme().foreground)
        .child(text.into())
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
        div().track_focus(&self.focus_handle).size_full().child(
            h_resizable("settings-layout")
                .on_resize(panes::save_on_resize(Pane::SettingsNav, 0))
                .child(panes::saved_panel(Pane::SettingsNav, cx).child(self.render_nav(cx)))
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
