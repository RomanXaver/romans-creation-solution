use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::highlighter::Diagnostic;
use gpui_kit::component::input::{Editor, EditorState, InputEvent, ShowDocumentHandler, TabSize};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tree::{TreeEvent, TreeState, tree};
use gpui_kit::component::{
    ActiveTheme as _, IconName, Sizable as _, h_flex, h_resizable, resizable_panel, v_flex,
};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::{
    AnyElement, App, AppContext as _, Context, Entity, FocusHandle, Focusable,
    InteractiveElement as _, IntoElement, ParentElement as _, Render, SharedString, Styled as _,
    Subscription, Task, Window, div, px, relative,
};

use crate::actions::{CloseEditorTab, SaveFile};
use crate::agents::hub::{AgentHub, AgentHubEvent, TaskAgentStatus, turn_ended};
use crate::files::{
    DiskAction, SaveAction, file_name, highlighter_language, is_outside, list_files,
    on_disk_change, read_text, save_action,
};
use crate::lsp::position::{lsp_range_to_editor, lsp_to_editor};
use crate::lsp::store::{LspStore, LspStoreEvent};
use crate::lsp::uri_to_path;
use crate::model::TaskId;
use crate::ui::dialogs::open_confirm_dialog;
use crate::ui::notify_error;
use crate::ui::panes::{self, Pane};
use crate::ui::task_view;
use crate::unsaved::KeptOpen;
use crate::{paths, unsaved};

mod file_tree;

const AUTOSAVE_DELAY: Duration = Duration::from_secs(1);
const TAB_SIZE: TabSize = TabSize {
    tab_size: 4,
    hard_tabs: false,
};

struct EditorTab {
    path: PathBuf,
    state: Entity<EditorState>,
    saved_text: String,
    dirty: bool,
    read_only: bool,
    disk_text: Option<String>,
    kept: Option<PathBuf>,
    autosave: Task<()>,
    _subscription: Subscription,
}

pub struct KeptEdits {
    pub dir: PathBuf,
    pub files: Vec<PathBuf>,
}

pub struct EditorView {
    focus_handle: FocusHandle,
    worktree: PathBuf,
    task: TaskId,
    tree: Entity<TreeState>,
    files: Vec<PathBuf>,
    expanded: HashSet<SharedString>,
    tabs: Vec<EditorTab>,
    active: usize,
    lsp: Entity<LspStore>,
    notice: Option<SharedString>,
    kept_dir: PathBuf,
    kept_files: Vec<PathBuf>,
    agent_status: Option<TaskAgentStatus>,
    stale: bool,
    refresh_task: Task<()>,
    _subscriptions: Vec<Subscription>,
}

impl EditorView {
    pub fn new(
        worktree: PathBuf,
        task: TaskId,
        env: HashMap<String, String>,
        hub: Entity<AgentHub>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let worktree = worktree.canonicalize().unwrap_or(worktree);
        let focus_handle = cx.focus_handle();
        let lsp = cx.new(|cx| LspStore::new(worktree.clone(), env, cx));
        let tree = cx.new(|cx| TreeState::new(cx));
        let agent_status = hub.read(cx).task_status(task, cx);
        let subscriptions = vec![
            cx.subscribe_in(&lsp, window, Self::on_lsp_event),
            cx.subscribe(&tree, |this, _, event: &TreeEvent, _| match event {
                TreeEvent::Expanded(id) => {
                    this.expanded.insert(id.clone());
                }
                TreeEvent::Collapsed(id) => {
                    this.expanded.remove(id);
                }
            }),
            cx.subscribe_in(&hub, window, |this, hub, _: &AgentHubEvent, window, cx| {
                let status = hub.read(cx).task_status(this.task, cx);
                if turn_ended(this.agent_status, status) {
                    this.refresh_if_shown(window, cx);
                }
                this.agent_status = status;
            }),
            cx.observe_window_activation(window, |this, window, cx| {
                if window.is_window_active() {
                    this.refresh_if_shown(window, cx);
                } else {
                    this.save_all(window, cx);
                }
            }),
            cx.on_focus_in(&focus_handle, window, |this, window, cx| {
                if this.stale {
                    this.refresh(window, cx);
                }
                if this.focus_handle.is_focused(window) {
                    this.focus_active(window, cx);
                }
            }),
        ];
        let mut view = Self {
            focus_handle,
            worktree,
            task,
            tree,
            files: Vec::new(),
            expanded: HashSet::new(),
            tabs: Vec::new(),
            active: 0,
            lsp,
            notice: None,
            kept_dir: paths::unsaved_dir().join(task.0.to_string()),
            kept_files: Vec::new(),
            agent_status,
            stale: false,
            refresh_task: Task::ready(()),
            _subscriptions: subscriptions,
        };
        view.refresh(window, cx);
        view.load_kept_files(cx);
        view
    }

    pub fn shutdown(&mut self, cx: &mut Context<Self>) -> Option<KeptEdits> {
        for index in 0..self.tabs.len() {
            match self.save_tab(index, cx) {
                Ok(SaveAction::ShowDiskBar) => self.keep_edits(index, cx),
                Ok(SaveAction::Nothing) => self.drop_kept_copy(index),
                Ok(SaveAction::Save) => {}
                Err(error) => log::error!("{error:#}"),
            }
        }
        self.lsp.update(cx, |lsp, cx| lsp.shutdown(cx));
        let files = unsaved::list(&self.kept_dir).unwrap_or_else(|error| {
            log::error!("could not list kept edits: {error:#}");
            Vec::new()
        });
        (!files.is_empty()).then(|| KeptEdits {
            dir: self.kept_dir.clone(),
            files,
        })
    }

    fn keep_edits(&mut self, index: usize, cx: &App) {
        let tab = &mut self.tabs[index];
        let name = file_name(&tab.path);
        let Some(relative) = unsaved::relative_path(&self.worktree, &tab.path) else {
            log::warn!(
                "{name} changed on disk and is outside the worktree, so its edits were not kept"
            );
            return;
        };
        let text = tab.state.read(cx).text().to_string();
        match unsaved::keep(&self.kept_dir, &relative, &text) {
            Ok(()) => {
                log::warn!(
                    "{name} changed on disk, so its edits were kept in {}",
                    self.kept_dir.join(&relative).display()
                );
                tab.kept = Some(relative);
            }
            Err(error) => {
                log::error!("{name} changed on disk and its edits could not be kept: {error:#}")
            }
        }
    }

    fn drop_kept_copy(&mut self, index: usize) {
        let Some(relative) = self.tabs[index].kept.take() else {
            return;
        };
        if let Err(error) = unsaved::discard(&self.kept_dir, &relative) {
            log::error!("could not delete kept edits: {error:#}");
        }
    }

    fn load_kept_files(&mut self, cx: &mut Context<Self>) {
        let kept_dir = self.kept_dir.clone();
        let listing = cx.background_spawn(async move { unsaved::list(&kept_dir) });
        cx.spawn(async move |this, cx| {
            let files = listing.await.unwrap_or_else(|error| {
                log::error!("could not list kept edits: {error:#}");
                Vec::new()
            });
            let _ = this.update(cx, |this, cx| {
                this.kept_files = files;
                cx.notify();
            });
        })
        .detach();
    }

    fn open_kept_files(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for relative in std::mem::take(&mut self.kept_files) {
            self.open_kept_file(relative, window, cx);
        }
        cx.notify();
    }

    fn open_kept_file(&mut self, relative: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.worktree.join(&relative);
        let kept_dir = self.kept_dir.clone();
        let read = cx.background_spawn({
            let (path, relative) = (path.clone(), relative.clone());
            async move { anyhow::Ok((read_text(&path)?, unsaved::read(&kept_dir, &relative)?)) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let result = read.await;
            let _ = this.update_in(cx, |this, window, cx| {
                let result = result.and_then(|(disk_text, kept_text)| {
                    let tab_open = this.tab_index(&path).is_some();
                    match unsaved::open_kept(
                        &this.kept_dir,
                        &relative,
                        &disk_text,
                        &kept_text,
                        tab_open,
                    ) {
                        KeptOpen::CloseTabFirst => Err(anyhow!(
                            "Close {} first, then open its kept edits.",
                            relative.display()
                        )),
                        rule => Ok((rule, disk_text, kept_text)),
                    }
                });
                match result {
                    Ok((rule, disk_text, kept_text)) => {
                        let index = this.add_kept_tab(path, disk_text, kept_text, window, cx);
                        if rule == KeptOpen::Dirty {
                            this.tabs[index].kept = Some(relative);
                        }
                    }
                    Err(error) => {
                        this.kept_files.push(relative);
                        this.kept_files.sort();
                        notify_error(format!("{error:#}"), window, cx);
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    fn add_kept_tab(
        &mut self,
        path: PathBuf,
        disk_text: String,
        kept_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        let dirty = disk_text != kept_text;
        let index = self.add_tab(path, kept_text, false, window, cx);
        let tab = &mut self.tabs[index];
        tab.saved_text = disk_text;
        tab.dirty = dirty;
        if dirty {
            self.schedule_autosave(index, window, cx);
        }
        index
    }

    fn confirm_discard_kept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let names = kept_names(&self.kept_files);
        let view = cx.weak_entity();
        open_confirm_dialog(
            "Discard unsaved edits?".into(),
            format!("The kept edits for {names} will be deleted. This can\u{2019}t be undone."),
            "Discard",
            window,
            cx,
            move |window, cx| {
                let _ = view.update(cx, |this, cx| this.discard_kept(window, cx));
            },
        );
    }

    fn discard_kept(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let files = std::mem::take(&mut self.kept_files);
        let kept_dir = self.kept_dir.clone();
        let discard = cx.background_spawn(async move {
            files
                .into_iter()
                .filter_map(|relative| {
                    let error = unsaved::discard(&kept_dir, &relative).err()?;
                    Some((relative, error))
                })
                .collect::<Vec<_>>()
        });
        cx.spawn_in(window, async move |this, cx| {
            let failed = discard.await;
            if failed.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                for (relative, error) in failed {
                    notify_error(format!("{error:#}"), window, cx);
                    this.kept_files.push(relative);
                }
                this.kept_files.sort();
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn refresh_if_shown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.focus_handle.contains_focused(window, cx) {
            self.refresh(window, cx);
        } else {
            self.stale = true;
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.stale = false;
        let worktree = self.worktree.clone();
        let paths: Vec<PathBuf> = self.tabs.iter().map(|tab| tab.path.clone()).collect();
        let scan = cx.background_spawn(async move {
            let files = list_files(&worktree);
            let disk: Vec<(PathBuf, Option<String>)> = paths
                .into_iter()
                .map(|path| {
                    let text = read_text(&path).ok();
                    (path, text)
                })
                .collect();
            (files, disk)
        });
        self.refresh_task = cx.spawn_in(window, async move |this, cx| {
            let (files, disk) = scan.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.apply_scan(files, disk, window, cx);
            });
        });
    }

    fn apply_scan(
        &mut self,
        files: Result<Vec<PathBuf>>,
        disk: Vec<(PathBuf, Option<String>)>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match files {
            Ok(files) if files != self.files => {
                self.files = files;
                self.rebuild_tree(cx);
            }
            Ok(_) => {}
            Err(error) => log::warn!("could not list files: {error:#}"),
        }
        for (path, text) in disk {
            let (Some(text), Some(index)) = (text, self.tab_index(&path)) else {
                continue;
            };
            self.on_disk_text(index, text, window, cx);
        }
        cx.notify();
    }

    fn rebuild_tree(&mut self, cx: &mut Context<Self>) {
        let items = file_tree::tree_items(&self.files, &self.expanded);
        let selected = self.active_tree_id();
        self.tree.update(cx, |tree, cx| {
            tree.set_items(items, cx);
            let index = selected.and_then(|id| tree.index_of(&id));
            tree.set_selected_index(index, cx);
        });
    }

    fn active_tree_id(&self) -> Option<SharedString> {
        let path = &self.tabs.get(self.active)?.path;
        let relative = path.strip_prefix(&self.worktree).ok()?;
        Some(relative.to_string_lossy().into_owned().into())
    }

    fn on_disk_text(
        &mut self,
        index: usize,
        disk_text: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let tab = &mut self.tabs[index];
        match on_disk_change(&tab.saved_text, tab.dirty, &disk_text) {
            DiskAction::Nothing => tab.disk_text = None,
            DiskAction::Reload => self.reload(index, disk_text, window, cx),
            DiskAction::AskUser => tab.disk_text = Some(disk_text),
        }
    }

    fn reload(&mut self, index: usize, text: String, window: &mut Window, cx: &mut Context<Self>) {
        let tab = &mut self.tabs[index];
        tab.state.update(cx, |state, cx| {
            let selection = state.selected_range();
            let scroll = state.scroll_offset();
            state.set_value(text.clone(), window, cx);
            state.set_selected_range(selection, cx);
            state.set_scroll_offset(scroll, cx);
        });
        tab.dirty = false;
        tab.disk_text = None;
        let path = tab.path.clone();
        self.lsp.update(cx, |lsp, cx| lsp.changed(&path, &text, cx));
        self.tabs[index].saved_text = text;
        self.drop_kept_copy(index);
        cx.notify();
    }

    fn keep_mine(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(tab) = self.tabs.get_mut(index) else {
            return;
        };
        let Some(disk_text) = tab.disk_text.take() else {
            return;
        };
        tab.saved_text = disk_text;
        cx.notify();
    }

    fn reload_from_disk(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = self
            .tabs
            .get_mut(index)
            .and_then(|tab| tab.disk_text.take())
        else {
            return;
        };
        self.reload(index, text, window, cx);
    }

    fn tab_index(&self, path: &Path) -> Option<usize> {
        self.tabs.iter().position(|tab| tab.path == path)
    }

    fn open_tree_item(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.worktree.join(id);
        self.open_path(path, None, window, cx);
    }

    fn open_path(
        &mut self,
        path: PathBuf,
        selection: Option<lsp_types::Range>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(index) = self.tab_index(&path) {
            self.activate(index, window, cx);
            self.select(index, selection, window, cx);
            return;
        }
        let worktree = self.worktree.clone();
        let read = cx.background_spawn({
            let path = path.clone();
            async move { (read_text(&path), is_outside(&worktree, &path)) }
        });
        cx.spawn_in(window, async move |this, cx| {
            let (text, read_only) = read.await;
            let _ = this.update_in(cx, |this, window, cx| match text {
                Ok(text) => {
                    let index = this.add_tab(path, text, read_only, window, cx);
                    this.select(index, selection, window, cx);
                }
                Err(error) => notify_error(error.to_string(), window, cx),
            });
        })
        .detach();
    }

    fn add_tab(
        &mut self,
        path: PathBuf,
        text: String,
        read_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> usize {
        if let Some(index) = self.tab_index(&path) {
            self.activate(index, window, cx);
            return index;
        }
        let state = cx.new(|cx| {
            EditorState::new(window, cx)
                .language(highlighter_language(&path))
                .line_number(true)
                .tab_size(TAB_SIZE)
                .soft_wrap(false)
                .default_value(text.clone())
        });
        let providers = LspStore::providers(&self.lsp, &path);
        let show_document = self.show_document_handler(cx);
        state.update(cx, |state, _| {
            let lsp = state.lsp_mut();
            lsp.show_document = Some(show_document);
            if let Some(providers) = providers {
                lsp.completion_provider = Some(providers.clone());
                lsp.hover_provider = Some(providers.clone());
                lsp.definition_provider = Some(providers);
            }
        });
        self.lsp.update(cx, |lsp, cx| lsp.open(&path, &text, cx));
        let subscription = cx.subscribe_in(&state, window, Self::on_input_event);
        self.tabs.push(EditorTab {
            path,
            state,
            saved_text: text,
            dirty: false,
            read_only,
            disk_text: None,
            kept: None,
            autosave: Task::ready(()),
            _subscription: subscription,
        });
        let index = self.tabs.len() - 1;
        self.activate(index, window, cx);
        index
    }

    fn show_document_handler(&self, cx: &mut Context<Self>) -> ShowDocumentHandler {
        let view = cx.weak_entity();
        Rc::new(move |params, window, cx| {
            let Some(path) = uri_to_path(&params.uri) else {
                return false;
            };
            let selection = params.selection;
            let view = view.clone();
            window.defer(cx, move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    this.open_path(path, selection, window, cx);
                });
            });
            true
        })
    }

    fn select(
        &mut self,
        index: usize,
        selection: Option<lsp_types::Range>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (Some(range), Some(tab)) = (selection, self.tabs.get(index)) else {
            return;
        };
        tab.state.update(cx, |state, cx| {
            let position = lsp_to_editor(state.text(), range.start);
            state.set_cursor_position(position, window, cx);
        });
    }

    fn on_input_event(
        &mut self,
        state: &Entity<EditorState>,
        event: &InputEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !matches!(event, InputEvent::Change) {
            return;
        }
        let Some(index) = self.tabs.iter().position(|tab| tab.state == *state) else {
            return;
        };
        let text = state.read(cx).text().to_string();
        let tab = &mut self.tabs[index];
        tab.dirty = text != tab.saved_text;
        let path = tab.path.clone();
        self.schedule_autosave(index, window, cx);
        self.lsp.update(cx, |lsp, cx| lsp.changed(&path, &text, cx));
        cx.notify();
    }

    fn schedule_autosave(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let path = self.tabs[index].path.clone();
        self.tabs[index].autosave = cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            let _ = this.update_in(cx, |this, window, cx| {
                if let Some(index) = this.tab_index(&path) {
                    this.save_or_report(index, window, cx);
                }
            });
        });
    }

    fn on_lsp_event(
        &mut self,
        _: &Entity<LspStore>,
        event: &LspStoreEvent,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match event {
            LspStoreEvent::Diagnostics { path, diagnostics } => {
                let Some(index) = self.tab_index(path) else {
                    return;
                };
                self.tabs[index].state.update(cx, |state, cx| {
                    let text = state.text().clone();
                    let diagnostics = diagnostics.iter().cloned().map(|diagnostic| {
                        Diagnostic::from(lsp_types::Diagnostic {
                            range: lsp_range_to_editor(&text, diagnostic.range),
                            ..diagnostic
                        })
                    });
                    if let Some(set) = state.diagnostics_mut() {
                        set.clear();
                        set.extend(diagnostics);
                    }
                    cx.notify();
                });
            }
            LspStoreEvent::Notice(notice) => {
                self.notice = Some(notice.clone().into());
                cx.notify();
            }
        }
    }

    fn activate(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        if index != self.active {
            self.save_or_report(self.active, window, cx);
        }
        self.active = index;
        let selected = self.active_tree_id();
        self.tree.update(cx, |tree, cx| {
            let index = selected.and_then(|id| tree.index_of(&id));
            tree.set_selected_index(index, cx);
        });
        self.focus_active(window, cx);
        cx.notify();
    }

    fn focus_active(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(tab) = self.tabs.get(self.active) {
            tab.state.update(cx, |state, cx| state.focus(window, cx));
        }
    }

    fn save(&mut self, _: &SaveFile, window: &mut Window, cx: &mut Context<Self>) {
        if self.save_or_report(self.active, window, cx) == Some(SaveAction::Save) {
            self.refresh(window, cx);
        }
    }

    fn save_all(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        for index in 0..self.tabs.len() {
            let action = self.save_or_report(index, window, cx);
            if action == Some(SaveAction::ShowDiskBar) && index != self.active {
                self.keep_edits(index, cx);
            }
        }
    }

    fn save_or_report(
        &mut self,
        index: usize,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<SaveAction> {
        self.save_tab(index, cx)
            .inspect_err(|error| notify_error(error.to_string(), window, cx))
            .ok()
    }

    fn save_tab(&mut self, index: usize, cx: &mut Context<Self>) -> Result<SaveAction> {
        let Some(tab) = self.tabs.get_mut(index) else {
            return Ok(SaveAction::Nothing);
        };
        let mut disk_text = None;
        let action = save_action(tab.read_only, tab.dirty, || {
            disk_text = read_text(&tab.path).ok();
            disk_text
                .as_ref()
                .is_some_and(|disk| *disk != tab.saved_text)
        });
        match action {
            SaveAction::Nothing => {}
            SaveAction::ShowDiskBar => {
                tab.disk_text = disk_text;
                cx.notify();
            }
            SaveAction::Save => {
                let text = tab.state.read(cx).text().to_string();
                std::fs::write(&tab.path, &text)
                    .map_err(|error| anyhow!("Could not save {}: {error}", file_name(&tab.path)))?;
                tab.saved_text = text;
                tab.dirty = false;
                tab.disk_text = None;
                let path = tab.path.clone();
                self.lsp.update(cx, |lsp, cx| lsp.saved(&path, cx));
                self.drop_kept_copy(index);
                cx.notify();
            }
        }
        Ok(action)
    }

    fn close_active(&mut self, _: &CloseEditorTab, window: &mut Window, cx: &mut Context<Self>) {
        self.close_tab(self.active, window, cx);
    }

    fn close_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        if index >= self.tabs.len() {
            return;
        }
        match self.save_tab(index, cx) {
            Ok(SaveAction::Nothing | SaveAction::Save) => self.remove_tab(index, window, cx),
            Ok(SaveAction::ShowDiskBar) => self.activate(index, window, cx),
            Err(error) => self.confirm_close_unsaved(index, error, window, cx),
        }
    }

    fn confirm_close_unsaved(
        &mut self,
        index: usize,
        error: anyhow::Error,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let path = self.tabs[index].path.clone();
        let view = cx.weak_entity();
        open_confirm_dialog(
            "Close without saving?".into(),
            format!("{error}. Your edits will be lost."),
            "Close without saving",
            window,
            cx,
            move |window, cx| {
                let _ = view.update(cx, |this, cx| {
                    if let Some(index) = this.tab_index(&path) {
                        this.remove_tab(index, window, cx);
                    }
                });
            },
        );
    }

    fn remove_tab(&mut self, index: usize, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self.focus_handle.contains_focused(window, cx);
        self.drop_kept_copy(index);
        let tab = self.tabs.remove(index);
        self.lsp.update(cx, |lsp, cx| lsp.closed(&tab.path, cx));
        self.active = active_after_close(self.active, index, self.tabs.len());
        if had_focus {
            if self.tabs.is_empty() {
                window.focus(&self.focus_handle, cx);
            } else {
                self.activate(self.active, window, cx);
            }
        }
        cx.notify();
    }

    fn render_tree(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let view = cx.weak_entity();
        let tree = tree(&self.tree, move |index, entry, _, _, cx| {
            let item = entry.item();
            let icon = if !entry.is_folder() {
                IconName::File
            } else if entry.is_expanded() {
                IconName::FolderOpen
            } else {
                IconName::Folder
            };
            let folder = entry.is_folder();
            let id = item.id.clone();
            let view = view.clone();
            ListItem::new(index)
                .w_full()
                .rounded(cx.theme().radius)
                .py_0p5()
                .px_2()
                .pl(px(16.) * entry.depth() + px(8.))
                .child(h_flex().gap_2().child(icon).child(item.label.clone()))
                .on_click(move |_, window, cx| {
                    if folder {
                        return;
                    }
                    let _ = view.update(cx, |this, cx| this.open_tree_item(&id, window, cx));
                })
        });
        div()
            .size_full()
            .bg(cx.theme().sidebar)
            .text_color(cx.theme().sidebar_foreground)
            .child(tree.text_sm().p_1().h_full())
    }

    fn render_tab_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        TabBar::new("editor-tabs")
            .selected_index(self.active)
            .on_click(cx.listener(|this, index: &usize, window, cx| {
                this.activate(*index, window, cx);
            }))
            .children(self.tabs.iter().enumerate().map(|(index, tab)| {
                let marker = if tab.dirty { " \u{25cf}" } else { "" };
                let read_only = if tab.read_only { " (read-only)" } else { "" };
                Tab::new()
                    .label(format!("{}{read_only}{marker}", file_name(&tab.path)))
                    .suffix(
                        Button::new(("close-editor-tab", index))
                            .ghost()
                            .xsmall()
                            .icon(IconName::Close)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.close_tab(index, window, cx);
                            })),
                    )
            }))
    }

    fn render_notice(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let notice = self.notice.clone()?;
        Some(
            h_flex()
                .flex_shrink_0()
                .px_3()
                .py_1()
                .gap_2()
                .text_sm()
                .border_b_1()
                .border_color(cx.theme().border)
                .text_color(cx.theme().muted_foreground)
                .child(div().flex_1().truncate().child(notice))
                .child(
                    Button::new("dismiss-notice")
                        .ghost()
                        .xsmall()
                        .icon(IconName::Close)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.notice = None;
                            cx.notify();
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_kept_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.kept_files.is_empty() {
            return None;
        }
        Some(
            h_flex()
                .flex_shrink_0()
                .px_3()
                .py_1()
                .gap_2()
                .text_sm()
                .bg(cx.theme().warning)
                .text_color(cx.theme().warning_foreground)
                .child(div().flex_1().truncate().child(format!(
                    "Unsaved edits kept for: {}",
                    kept_names(&self.kept_files)
                )))
                .child(
                    Button::new("open-kept-edits")
                        .xsmall()
                        .label("Open")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_kept_files(window, cx);
                        })),
                )
                .child(
                    Button::new("discard-kept-edits")
                        .xsmall()
                        .label("Discard")
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.confirm_discard_kept(window, cx);
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_disk_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let index = self.active;
        self.tabs.get(index)?.disk_text.as_ref()?;
        Some(
            h_flex()
                .flex_shrink_0()
                .px_3()
                .py_1()
                .gap_2()
                .text_sm()
                .bg(cx.theme().warning)
                .text_color(cx.theme().warning_foreground)
                .child(div().flex_1().child("This file changed on disk."))
                .child(
                    Button::new("reload-from-disk")
                        .xsmall()
                        .label("Reload")
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.reload_from_disk(index, window, cx);
                        })),
                )
                .child(
                    Button::new("keep-mine")
                        .xsmall()
                        .label("Keep mine")
                        .on_click(cx.listener(move |this, _, _, cx| this.keep_mine(index, cx))),
                )
                .into_any_element(),
        )
    }

    fn render_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(tab) = self.tabs.get(self.active) else {
            return task_view::placeholder("Open a file from the tree", cx);
        };
        Editor::new(&tab.state)
            .readonly(tab.read_only)
            .bordered(false)
            .h(relative(1.))
            .font_family(cx.theme().mono_font_family.clone())
            .text_size(cx.theme().mono_font_size)
            .into_any_element()
    }
}

fn kept_names(files: &[PathBuf]) -> String {
    files
        .iter()
        .map(|file| file.to_string_lossy())
        .collect::<Vec<_>>()
        .join(", ")
}

fn active_after_close(active: usize, closed: usize, remaining: usize) -> usize {
    if closed < active || active >= remaining {
        active.saturating_sub(1)
    } else {
        active
    }
}

impl Focusable for EditorView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for EditorView {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let range = Pane::FileTree.size_range();
        h_flex()
            .key_context("EditorView")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::close_active))
            .size_full()
            .child(
                h_resizable("editor-layout")
                    .on_resize(|state, _, cx| {
                        if let Some(size) = panes::group_size(state.read(cx).sizes(), 0) {
                            panes::set_size(Pane::FileTree, px(size), cx);
                        }
                    })
                    .child(
                        resizable_panel()
                            .size(panes::size(Pane::FileTree, cx))
                            .size_range(px(range.start)..px(range.end))
                            .fixed()
                            .child(self.render_tree(cx)),
                    )
                    .child(
                        resizable_panel().child(
                            v_flex()
                                .size_full()
                                .when(!self.tabs.is_empty(), |this| {
                                    this.child(self.render_tab_bar(cx))
                                })
                                .children(self.render_notice(cx))
                                .children(self.render_kept_bar(cx))
                                .children(self.render_disk_bar(cx))
                                .child(div().flex_1().min_h_0().child(self.render_editor(cx))),
                        ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closing_a_tab_left_of_the_active_one_keeps_the_same_tab_active() {
        assert_eq!(active_after_close(2, 0, 2), 1);
    }

    #[test]
    fn closing_the_active_tab_activates_the_tab_to_its_right() {
        assert_eq!(active_after_close(1, 1, 2), 1);
    }

    #[test]
    fn closing_the_active_last_tab_activates_the_tab_to_its_left() {
        assert_eq!(active_after_close(2, 2, 2), 1);
    }

    #[test]
    fn closing_a_tab_right_of_the_active_one_keeps_the_active_index() {
        assert_eq!(active_after_close(0, 2, 2), 0);
    }

    #[test]
    fn closing_the_only_tab_leaves_index_zero() {
        assert_eq!(active_after_close(0, 0, 0), 0);
    }
}
