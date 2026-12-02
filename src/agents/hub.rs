use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Subscription};

use super::config::{AgentConfig, default_agents, load_agents};
use super::connection::{AgentThread, AgentThreadEvent, probe_settings};
use super::defaults::{Defaults, load_defaults, save_defaults};
use super::queue::SlotQueue;
use super::store::{delete_thread, load_threads};
use super::thread::{
    SessionSetting, SettingKind, ThreadId, ThreadOptions, ThreadRecord, ThreadStatus,
};
use crate::env::task_env;
use crate::model::{Task, TaskId};
use crate::paths;
use crate::usage::{Limits, RateLimit, load_limits, save_limits};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TaskAgentStatus {
    Working,
    WaitingForYou,
    Done,
}

impl TaskAgentStatus {
    pub fn is_active(self) -> bool {
        matches!(self, Self::Working | Self::WaitingForYou)
    }
}

pub fn turn_ended(before: Option<TaskAgentStatus>, after: Option<TaskAgentStatus>) -> bool {
    before == Some(TaskAgentStatus::Working) && after != Some(TaskAgentStatus::Working)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AgentHubEvent {
    Changed,
    TurnEnded { task: TaskId, thread: ThreadId },
}

struct HubThread {
    task: TaskId,
    thread: Entity<AgentThread>,
    _subscription: Subscription,
}

pub struct AgentHub {
    agents: Vec<AgentConfig>,
    config_error: Option<String>,
    threads: Vec<HubThread>,
    detached: Vec<ThreadRecord>,
    queue: SlotQueue,
    threads_dir: PathBuf,
    claude_projects_dir: PathBuf,
    limits: Limits,
    usage_file: PathBuf,
    usage_write: gpui_kit::Task<()>,
    defaults: Defaults,
    defaults_file: PathBuf,
    defaults_write: gpui_kit::Task<()>,
    probes: HashMap<String, gpui_kit::Task<()>>,
}

impl EventEmitter<AgentHubEvent> for AgentHub {}

pub struct HubPaths {
    pub agents_file: PathBuf,
    pub threads_dir: PathBuf,
    pub claude_projects_dir: PathBuf,
    pub usage_file: PathBuf,
    pub defaults_file: PathBuf,
}

impl HubPaths {
    fn real() -> Self {
        Self {
            agents_file: paths::agents_file(),
            threads_dir: paths::threads_dir(),
            claude_projects_dir: paths::claude_projects_dir(),
            usage_file: paths::usage_file(),
            defaults_file: paths::defaults_file(),
        }
    }
}

impl AgentHub {
    pub fn new(_cx: &mut Context<Self>) -> Self {
        Self::with_paths(HubPaths::real())
    }

    pub fn with_paths(paths: HubPaths) -> Self {
        let HubPaths {
            agents_file,
            threads_dir,
            claude_projects_dir,
            usage_file,
            defaults_file,
        } = paths;
        let (agents, config_error) = match load_agents(&agents_file) {
            Ok(agents) => (agents, None),
            Err(error) => (
                default_agents(),
                Some(format!(
                    "Could not load agents.toml, using the default: {error:#}"
                )),
            ),
        };
        let mut detached = load_threads(&threads_dir).unwrap_or_else(|error| {
            log::error!("could not load saved threads: {error:#}");
            Vec::new()
        });
        detached.sort_by_key(|record| record.created_at);
        Self {
            agents,
            config_error,
            threads: Vec::new(),
            detached,
            queue: SlotQueue::default(),
            threads_dir,
            claude_projects_dir,
            limits: load_limits(&usage_file),
            usage_file,
            usage_write: gpui_kit::Task::ready(()),
            defaults: load_defaults(&defaults_file),
            defaults_file,
            defaults_write: gpui_kit::Task::ready(()),
            probes: HashMap::new(),
        }
    }

    pub fn limits(&self) -> &Limits {
        &self.limits
    }

    fn report_limit(&mut self, reported: RateLimit, cx: &mut Context<Self>) {
        if !self.limits.merge(reported) {
            return;
        }
        let limits = self.limits;
        let usage_file = self.usage_file.clone();
        queue_save(
            &mut self.usage_write,
            move || save_limits(&usage_file, &limits).context("could not save the usage limits"),
            cx,
        );
        cx.emit(AgentHubEvent::Changed);
        cx.notify();
    }

    pub fn agents(&self) -> &[AgentConfig] {
        &self.agents
    }

    pub fn config_error(&self) -> Option<&str> {
        self.config_error.as_deref()
    }

    pub fn new_thread(
        &mut self,
        task: &Task,
        repo: &str,
        agent: &str,
        cx: &mut Context<Self>,
    ) -> Entity<AgentThread> {
        self.new_thread_with(task, repo, agent, ThreadOptions::default(), cx)
    }

    pub fn new_thread_with(
        &mut self,
        task: &Task,
        repo: &str,
        agent: &str,
        options: ThreadOptions,
        cx: &mut Context<Self>,
    ) -> Entity<AgentThread> {
        let (record, first_prompt) =
            new_record(&self.defaults, self.config(agent), task.id, agent, options);
        let thread = self.add_thread(record, task, repo, cx);
        if let Some(prompt) = first_prompt {
            thread.update(cx, |thread, cx| thread.send_prompt(prompt, cx));
        }
        cx.emit(AgentHubEvent::Changed);
        cx.notify();
        thread
    }

    pub fn attach_task(&mut self, task: &Task, repo: &str, cx: &mut Context<Self>) {
        let records = take_records(&mut self.detached, task.id);
        if records.is_empty() {
            return;
        }
        for record in records {
            self.add_thread(record, task, repo, cx);
        }
        cx.emit(AgentHubEvent::Changed);
        cx.notify();
    }

    pub fn drop_task(&mut self, task: TaskId, cx: &mut Context<Self>) {
        let (dropped, kept) = std::mem::take(&mut self.threads)
            .into_iter()
            .partition::<Vec<_>, _>(|entry| entry.task == task);
        self.threads = kept;
        if dropped.is_empty() {
            return;
        }
        let released: Vec<(String, ThreadId)> = dropped
            .iter()
            .map(|entry| agent_and_id(&entry.thread, cx))
            .collect();
        for entry in dropped {
            entry.thread.update(cx, |thread, cx| thread.stop(cx));
            self.detached.push(entry.thread.read(cx).record().clone());
        }
        for next in self.queue.release(&released) {
            self.start(next, cx);
        }
        cx.emit(AgentHubEvent::Changed);
        cx.notify();
    }

    pub fn delete_task_threads(
        &mut self,
        task: TaskId,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Task<Result<()>> {
        let records = take_records(&mut self.detached, task);
        let threads_dir = self.threads_dir.clone();
        let claude_projects_dir = self.claude_projects_dir.clone();
        cx.background_spawn(
            async move { delete_threads(&threads_dir, &claude_projects_dir, &records) },
        )
    }

    pub fn delete_thread(
        &mut self,
        id: ThreadId,
        cx: &mut Context<Self>,
    ) -> gpui_kit::Task<Result<()>> {
        let Some(thread) = self
            .thread(id, cx)
            .filter(|thread| !thread.read(cx).is_deleting())
        else {
            return gpui_kit::Task::ready(Ok(()));
        };
        let process = thread.update(cx, |thread, cx| thread.begin_delete(cx));
        let record = thread.read(cx).record().clone();
        if let Some(next) = free_slot(&mut self.queue, &record) {
            self.start(next, cx);
        }
        let threads_dir = self.threads_dir.clone();
        let claude_projects_dir = self.claude_projects_dir.clone();
        let deletion = cx.background_spawn(async move {
            if let Some(process) = process {
                process.terminate().await;
            }
            delete_thread(&threads_dir, &claude_projects_dir, &record)
        });
        cx.spawn(async move |this, cx| {
            let result = deletion.await;
            this.update(cx, |hub, cx| {
                settle_delete(
                    &mut hub.threads,
                    |entry| entry.thread.read(cx).record().id == id,
                    result,
                )
                .inspect_err(|_| thread.update(cx, |thread, cx| thread.delete_failed(cx)))?;
                cx.emit(AgentHubEvent::Changed);
                cx.notify();
                Ok(())
            })?
        })
    }

    pub fn stop_all(&mut self, cx: &mut Context<Self>) {
        self.probes.clear();
        for entry in &self.threads {
            entry.thread.update(cx, |thread, cx| thread.stop(cx));
        }
    }

    pub fn threads_for(&self, task: TaskId) -> Vec<Entity<AgentThread>> {
        self.threads
            .iter()
            .filter(|entry| entry.task == task)
            .map(|entry| entry.thread.clone())
            .collect()
    }

    pub fn task_status(&self, task: TaskId, cx: &App) -> Option<TaskAgentStatus> {
        let attached = self
            .threads
            .iter()
            .map(|entry| entry.thread.read(cx).record());
        status_of(
            attached
                .chain(&self.detached)
                .filter(|record| record.task_id == task),
        )
    }

    fn config(&self, agent: &str) -> Option<&AgentConfig> {
        self.agents.iter().find(|config| config.name == agent)
    }

    fn add_thread(
        &mut self,
        record: ThreadRecord,
        task: &Task,
        repo: &str,
        cx: &mut Context<Self>,
    ) -> Entity<AgentThread> {
        let config = self.config(&record.agent).cloned();
        let threads_dir = self.threads_dir.clone();
        let cwd = task.worktree.clone();
        let env = task_env(repo);
        let thread = cx.new(|_| AgentThread::new(record, config, cwd, env, threads_dir));
        let subscription = cx.subscribe(&thread, |hub, thread, event, cx| match event {
            AgentThreadEvent::Changed => {
                hub.remember_settings(thread, cx);
                cx.emit(AgentHubEvent::Changed);
                cx.notify();
            }
            AgentThreadEvent::TurnRequested => hub.request_turn(thread, cx),
            AgentThreadEvent::TurnEnded => hub.turn_ended(thread, cx),
            AgentThreadEvent::LimitReported(limit) => hub.report_limit(*limit, cx),
            AgentThreadEvent::SettingAccepted(kind, value) => {
                hub.setting_accepted(thread, *kind, value.clone(), cx)
            }
        });
        self.threads.push(HubThread {
            task: task.id,
            thread: thread.clone(),
            _subscription: subscription,
        });
        thread
    }

    fn request_turn(&mut self, thread: Entity<AgentThread>, cx: &mut Context<Self>) {
        if request_slot(&mut self.queue, &self.agents, thread.read(cx).record()) {
            thread.update(cx, |thread, cx| thread.start_turn(cx));
        }
    }

    fn turn_ended(&mut self, thread: Entity<AgentThread>, cx: &mut Context<Self>) {
        let (agent, id) = agent_and_id(&thread, cx);
        let task = thread.read(cx).record().task_id;
        if let Some(next) = self.queue.finish(&agent, id) {
            self.start(next, cx);
        }
        cx.emit(AgentHubEvent::TurnEnded { task, thread: id });
    }

    fn start(&mut self, id: ThreadId, cx: &mut Context<Self>) {
        if let Some(next) = self.thread(id, cx) {
            next.update(cx, |thread, cx| thread.start_turn(cx));
        }
    }

    fn setting_accepted(
        &mut self,
        thread: Entity<AgentThread>,
        kind: SettingKind,
        value: String,
        cx: &mut Context<Self>,
    ) {
        let agent = thread.read(cx).record().agent.clone();
        self.record_default(&agent, kind, value, cx);
    }

    pub fn record_default(
        &mut self,
        agent: &str,
        kind: SettingKind,
        value: String,
        cx: &mut Context<Self>,
    ) {
        self.defaults.record(agent, kind, value);
        self.save_defaults(cx);
        cx.emit(AgentHubEvent::Changed);
        cx.notify();
    }

    pub fn offered(&self, agent: &str) -> BTreeMap<SettingKind, SessionSetting> {
        self.defaults.offered(agent)
    }

    pub fn probe_settings(
        &mut self,
        agent: &str,
        repo_path: &Path,
        repo: &str,
        cx: &mut Context<Self>,
    ) {
        if !needs_probe(&self.defaults, &self.probes, agent) {
            return;
        }
        let Some(config) = self.config(agent).cloned() else {
            return;
        };
        let (agent, cwd, env) = (agent.to_string(), repo_path.to_path_buf(), task_env(repo));
        let probe = cx.spawn({
            let agent = agent.clone();
            async move |hub, cx| {
                let probed = probe_settings(&config, &cwd, &env, cx).await;
                let _ = hub.update(cx, |hub, cx| hub.probe_ended(&agent, probed, cx));
            }
        });
        self.probes.insert(agent, probe);
    }

    fn probe_ended(
        &mut self,
        agent: &str,
        probed: Result<BTreeMap<SettingKind, SessionSetting>, String>,
        cx: &mut Context<Self>,
    ) {
        let settings = match probed {
            Ok(settings) => settings,
            Err(error) => {
                log::warn!("could not read the model list of {agent}: {error}");
                return;
            }
        };
        if !self.defaults.remember_settings(agent, &settings) {
            return;
        }
        self.save_defaults(cx);
        cx.emit(AgentHubEvent::Changed);
        cx.notify();
    }

    fn remember_settings(&mut self, thread: Entity<AgentThread>, cx: &mut Context<Self>) {
        let thread = thread.read(cx);
        if remember_live_settings(&mut self.defaults, thread.record(), thread.is_live()) {
            self.save_defaults(cx);
        }
    }

    fn save_defaults(&mut self, cx: &mut Context<Self>) {
        let defaults = self.defaults.clone();
        let defaults_file = self.defaults_file.clone();
        queue_save(
            &mut self.defaults_write,
            move || save_defaults(&defaults_file, &defaults).context("could not save the defaults"),
            cx,
        );
    }

    fn thread(&self, id: ThreadId, cx: &App) -> Option<Entity<AgentThread>> {
        self.threads
            .iter()
            .find(|entry| entry.thread.read(cx).record().id == id)
            .map(|entry| entry.thread.clone())
    }
}

fn queue_save(
    write: &mut gpui_kit::Task<()>,
    save: impl FnOnce() -> Result<()> + Send + 'static,
    cx: &mut Context<AgentHub>,
) {
    let previous = std::mem::replace(write, gpui_kit::Task::ready(()));
    *write = cx.background_spawn(async move {
        previous.await;
        if let Err(error) = save() {
            log::error!("{error:#}");
        }
    });
}

fn needs_probe(
    defaults: &Defaults,
    probes: &HashMap<String, gpui_kit::Task<()>>,
    agent: &str,
) -> bool {
    !probes.contains_key(agent) && defaults.offered(agent).is_empty()
}

fn remember_live_settings(defaults: &mut Defaults, record: &ThreadRecord, live: bool) -> bool {
    live && defaults.remember_settings(&record.agent, &record.settings)
}

fn new_record(
    defaults: &Defaults,
    config: Option<&AgentConfig>,
    task: TaskId,
    agent: &str,
    options: ThreadOptions,
) -> (ThreadRecord, Option<String>) {
    let options = defaults.resolve(agent, options);
    let title = options
        .title
        .unwrap_or_else(|| config.map_or_else(|| agent.to_string(), |config| config.title.clone()));
    let mut record = ThreadRecord::new(task, agent.to_string(), title);
    record.requested_model = options.model;
    record.requested_effort = options.effort;
    record.extra_env = options.env;
    record.allowed_paths = options.allowed_paths;
    (record, options.first_prompt)
}

fn request_slot(queue: &mut SlotQueue, agents: &[AgentConfig], record: &ThreadRecord) -> bool {
    let limit = agents
        .iter()
        .find(|config| config.name == record.agent)
        .map_or(0, |config| config.max_sessions);
    queue.try_start(&record.agent, record.id, limit)
}

fn free_slot(queue: &mut SlotQueue, record: &ThreadRecord) -> Option<ThreadId> {
    queue.finish(&record.agent, record.id)
}

fn take_records(records: &mut Vec<ThreadRecord>, task: TaskId) -> Vec<ThreadRecord> {
    let (taken, rest) = std::mem::take(records)
        .into_iter()
        .partition(|record| record.task_id == task);
    *records = rest;
    taken
}

fn delete_threads(
    threads_dir: &Path,
    claude_projects_dir: &Path,
    records: &[ThreadRecord],
) -> Result<()> {
    records
        .iter()
        .try_for_each(|record| delete_thread(threads_dir, claude_projects_dir, record))
}

fn settle_delete<T>(
    entries: &mut Vec<T>,
    is_deleted: impl Fn(&T) -> bool,
    result: Result<()>,
) -> Result<()> {
    result?;
    entries.retain(|entry| !is_deleted(entry));
    Ok(())
}

fn agent_and_id(thread: &Entity<AgentThread>, cx: &App) -> (String, ThreadId) {
    let record = thread.read(cx).record();
    (record.agent.clone(), record.id)
}

pub fn status_of<'a>(
    records: impl IntoIterator<Item = &'a ThreadRecord>,
) -> Option<TaskAgentStatus> {
    let records: Vec<&ThreadRecord> = records.into_iter().collect();
    let any = |matches: fn(&ThreadRecord) -> bool| records.iter().any(|record| matches(record));
    if any(|record| record.status == ThreadStatus::WaitingForInput) {
        return Some(TaskAgentStatus::WaitingForYou);
    }
    if any(|record| matches!(record.status, ThreadStatus::Working | ThreadStatus::Queued)) {
        return Some(TaskAgentStatus::Working);
    }
    if any(|record| record.status == ThreadStatus::Done && !record.seen) {
        return Some(TaskAgentStatus::Done);
    }
    None
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt as _;

    use std::cell::RefCell;
    use std::rc::Rc;

    use agent_client_protocol::v1::schema as acp;
    use gpui_kit::TestAppContext;

    use super::*;
    use crate::agents::connection::tests::go_live_with_fake_agent;
    use crate::agents::store::save_thread;
    use crate::agents::thread::SettingChoice;
    use crate::model::Workspace;

    #[test]
    fn a_turn_ends_only_when_working_changes_to_something_else() {
        use TaskAgentStatus::{Done, WaitingForYou, Working};
        let cases = [
            (Some(Working), None, true),
            (Some(Working), Some(WaitingForYou), true),
            (Some(Working), Some(Done), true),
            (Some(Working), Some(Working), false),
            (None, Some(Working), false),
            (None, None, false),
            (Some(Done), None, false),
            (Some(WaitingForYou), Some(Working), false),
        ];
        for (before, after, expected) in cases {
            assert_eq!(
                turn_ended(before, after),
                expected,
                "{before:?} -> {after:?}"
            );
        }
    }

    #[test]
    fn an_agent_that_works_or_waits_for_you_is_active() {
        assert!(TaskAgentStatus::Working.is_active());
        assert!(TaskAgentStatus::WaitingForYou.is_active());
        assert!(!TaskAgentStatus::Done.is_active());
    }

    fn queued(task: TaskId) -> ThreadRecord {
        let mut record = ThreadRecord::new(task, "claude".to_string(), "Claude".to_string());
        record.status = ThreadStatus::Queued;
        record
    }

    #[test]
    fn with_a_limit_of_one_the_second_thread_waits_until_the_first_turn_ends() {
        let mut agents = default_agents();
        agents[0].max_sessions = 1;
        let mut queue = SlotQueue::default();
        let (mut first, mut second) = (queued(TaskId::new()), queued(TaskId::new()));

        if request_slot(&mut queue, &agents, &first) {
            first.status = ThreadStatus::Working;
        }
        if request_slot(&mut queue, &agents, &second) {
            second.status = ThreadStatus::Working;
        }
        assert_eq!(first.status, ThreadStatus::Working);
        assert_eq!(second.status, ThreadStatus::Queued);

        first.finish_turn(acp::StopReason::EndTurn);
        if queue.finish(&first.agent, first.id) == Some(second.id) {
            second.status = ThreadStatus::Working;
        }

        assert_eq!(second.status, ThreadStatus::Working);
    }

    fn queue_of_three() -> (SlotQueue, [ThreadRecord; 3]) {
        let mut agents = default_agents();
        agents[0].max_sessions = 1;
        let mut queue = SlotQueue::default();
        let threads = [
            queued(TaskId::new()),
            queued(TaskId::new()),
            queued(TaskId::new()),
        ];
        for thread in &threads {
            request_slot(&mut queue, &agents, thread);
        }
        (queue, threads)
    }

    #[test]
    fn deleting_the_running_thread_starts_the_next_queued_one() {
        let (mut queue, [running, next, _]) = queue_of_three();

        assert_eq!(free_slot(&mut queue, &running), Some(next.id));
    }

    #[test]
    fn a_deleted_queued_thread_never_starts() {
        let (mut queue, [running, deleted, last]) = queue_of_three();

        assert_eq!(free_slot(&mut queue, &deleted), None);
        assert_eq!(queue.finish(&running.agent, running.id), Some(last.id));
    }

    fn record(status: ThreadStatus, seen: bool) -> ThreadRecord {
        let mut record =
            ThreadRecord::new(TaskId::new(), "claude".to_string(), "Claude".to_string());
        record.status = status;
        record.seen = seen;
        record
    }

    #[test]
    fn waiting_beats_working_and_done() {
        let records = [
            record(ThreadStatus::Done, false),
            record(ThreadStatus::Working, true),
            record(ThreadStatus::WaitingForInput, true),
        ];

        assert_eq!(status_of(&records), Some(TaskAgentStatus::WaitingForYou));
    }

    #[test]
    fn working_or_queued_beats_unseen_done() {
        assert_eq!(
            status_of(&[
                record(ThreadStatus::Done, false),
                record(ThreadStatus::Working, true)
            ]),
            Some(TaskAgentStatus::Working)
        );
        assert_eq!(
            status_of(&[
                record(ThreadStatus::Done, false),
                record(ThreadStatus::Queued, true)
            ]),
            Some(TaskAgentStatus::Working)
        );
    }

    #[test]
    fn unseen_done_shows_done() {
        assert_eq!(
            status_of(&[
                record(ThreadStatus::Idle, true),
                record(ThreadStatus::Done, false)
            ]),
            Some(TaskAgentStatus::Done)
        );
    }

    #[test]
    fn seen_done_and_idle_show_nothing() {
        assert_eq!(
            status_of(&[
                record(ThreadStatus::Done, true),
                record(ThreadStatus::Idle, true)
            ]),
            None
        );
        assert_eq!(status_of(&[]), None);
    }

    fn set_mode(path: &std::path::Path, mode: u32) {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn a_failed_delete_keeps_the_stopped_thread_and_a_retry_frees_no_other_slot() {
        let (mut queue, [mut deleted, next, last]) = queue_of_three();
        deleted.status = ThreadStatus::Working;
        let dir = tempfile::tempdir().unwrap();
        let (threads_dir, projects) = (dir.path().join("threads"), dir.path().join("projects"));
        save_thread(&threads_dir, &deleted).unwrap();
        set_mode(&threads_dir, 0o555);
        let mut hub_threads = vec![deleted.clone(), next.clone()];

        deleted.interrupt();
        assert_eq!(free_slot(&mut queue, &deleted), Some(next.id));
        let failed = settle_delete(
            &mut hub_threads,
            |record| record.id == deleted.id,
            delete_thread(&threads_dir, &projects, &deleted),
        );

        assert!(failed.is_err());
        assert_eq!(hub_threads.len(), 2);
        assert_eq!(deleted.status, ThreadStatus::Idle);

        set_mode(&threads_dir, 0o755);
        assert_eq!(free_slot(&mut queue, &deleted), None);
        settle_delete(
            &mut hub_threads,
            |record| record.id == deleted.id,
            delete_thread(&threads_dir, &projects, &deleted),
        )
        .unwrap();

        assert_eq!(hub_threads, vec![next.clone()]);
        assert!(load_threads(&threads_dir).unwrap().is_empty());
        assert_eq!(queue.finish(&next.agent, next.id), Some(last.id));
    }

    #[test]
    fn deleting_a_task_s_threads_removes_only_its_records_and_files() {
        let dir = tempfile::tempdir().unwrap();
        let (threads_dir, projects) = (dir.path().join("threads"), dir.path().join("projects"));
        let (deleted, kept) = (TaskId::new(), TaskId::new());
        let records = [record_for(deleted), record_for(kept), record_for(deleted)];
        for record in &records {
            save_thread(&threads_dir, record).unwrap();
        }
        let mut detached = records.to_vec();

        let taken = take_records(&mut detached, deleted);
        delete_threads(&threads_dir, &projects, &taken).unwrap();

        assert_eq!(taken, vec![records[0].clone(), records[2].clone()]);
        assert_eq!(detached, vec![records[1].clone()]);
        assert_eq!(
            load_threads(&threads_dir).unwrap(),
            vec![records[1].clone()]
        );
    }

    fn record_for(task: TaskId) -> ThreadRecord {
        ThreadRecord::new(task, "claude".to_string(), "Claude".to_string())
    }

    fn opus_high_for_claude() -> Defaults {
        let mut defaults = Defaults::default();
        defaults.record("claude", SettingKind::Model, "opus".to_string());
        defaults.record("claude", SettingKind::Effort, "high".to_string());
        defaults
    }

    #[test]
    fn a_new_thread_requests_the_saved_default_of_its_agent() {
        let defaults = opus_high_for_claude();

        let (claude, _) = new_record(
            &defaults,
            None,
            TaskId::new(),
            "claude",
            ThreadOptions::default(),
        );
        let (codex, _) = new_record(
            &defaults,
            None,
            TaskId::new(),
            "codex",
            ThreadOptions::default(),
        );

        assert_eq!(claude.requested_model.as_deref(), Some("opus"));
        assert_eq!(claude.requested_effort.as_deref(), Some("high"));
        assert_eq!(codex.requested_model, None);
        assert_eq!(codex.requested_effort, None);
    }

    #[test]
    fn a_new_thread_keeps_the_stage_model_over_the_saved_default() {
        let options = ThreadOptions {
            model: Some("sonnet".to_string()),
            ..ThreadOptions::default()
        };

        let (record, _) = new_record(
            &opus_high_for_claude(),
            None,
            TaskId::new(),
            "claude",
            options,
        );

        assert_eq!(record.requested_model.as_deref(), Some("sonnet"));
        assert_eq!(record.requested_effort.as_deref(), Some("high"));
    }

    fn models() -> BTreeMap<SettingKind, SessionSetting> {
        BTreeMap::from([(
            SettingKind::Model,
            SessionSetting {
                config_id: "model".to_string(),
                current: "default".to_string(),
                choices: vec![SettingChoice {
                    value: "default".to_string(),
                    name: "Default".to_string(),
                }],
            },
        )])
    }

    #[test]
    fn the_reported_list_of_a_live_thread_is_remembered() {
        let mut defaults = Defaults::default();
        let mut record = record_for(TaskId::new());
        record.settings = models();

        assert!(remember_live_settings(&mut defaults, &record, true));
        assert_eq!(defaults.offered("claude"), models());
    }

    #[test]
    fn a_thread_restored_from_disk_that_is_not_live_is_not_remembered() {
        let mut defaults = Defaults::default();
        let mut record = record_for(TaskId::new());
        record.settings = models();

        assert!(!remember_live_settings(&mut defaults, &record, false));
        assert!(defaults.offered("claude").is_empty());
    }

    #[test]
    fn an_agent_without_a_remembered_list_is_probed_once() {
        let mut defaults = Defaults::default();
        let mut probes = HashMap::new();

        assert!(needs_probe(&defaults, &probes, "claude"));
        probes.insert("claude".to_string(), gpui_kit::Task::ready(()));
        assert!(!needs_probe(&defaults, &probes, "claude"));
        assert!(needs_probe(&defaults, &probes, "codex"));

        defaults.remember_settings("codex", &models());
        assert!(!needs_probe(&defaults, &probes, "codex"));
    }

    fn hub_in(dir: &Path) -> HubPaths {
        HubPaths {
            agents_file: dir.join("agents.toml"),
            threads_dir: dir.join("threads"),
            claude_projects_dir: dir.join("projects"),
            usage_file: dir.join("usage.json"),
            defaults_file: dir.join("defaults.json"),
        }
    }

    fn hub_events(
        hub: &Entity<AgentHub>,
        cx: &mut TestAppContext,
    ) -> Rc<RefCell<Vec<AgentHubEvent>>> {
        let events = Rc::new(RefCell::new(Vec::new()));
        let seen = events.clone();
        cx.update(|cx| {
            cx.subscribe(hub, move |_, event, _| seen.borrow_mut().push(*event))
                .detach()
        });
        events
    }

    #[gpui_kit::test]
    fn a_pick_made_before_the_first_message_is_saved_announced_and_requested(
        cx: &mut TestAppContext,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let paths = hub_in(dir.path());
        let defaults_file = paths.defaults_file.clone();
        let hub = cx.new(|_| AgentHub::with_paths(paths));
        let events = hub_events(&hub, cx);

        hub.update(cx, |hub, cx| {
            hub.record_default("claude", SettingKind::Model, "sonnet".to_string(), cx)
        });
        cx.run_until_parked();

        assert_eq!(*events.borrow(), vec![AgentHubEvent::Changed]);
        let saved = load_defaults(&defaults_file).resolve("claude", ThreadOptions::default());
        assert_eq!(saved.model.as_deref(), Some("sonnet"));
        let task = Workspace::new(dir.path().to_path_buf(), "repo".to_string()).tasks[0].clone();
        let thread = hub.update(cx, |hub, cx| hub.new_thread(&task, "repo", "claude", cx));
        let requested = thread.read_with(cx, |thread, _| thread.record().requested_model.clone());
        assert_eq!(requested.as_deref(), Some("sonnet"));
    }

    #[gpui_kit::test]
    fn a_live_thread_s_reported_lists_are_remembered_and_saved(cx: &mut TestAppContext) {
        let dir = tempfile::tempdir().unwrap();
        let paths = hub_in(dir.path());
        let defaults_file = paths.defaults_file.clone();
        let hub = cx.new(|_| AgentHub::with_paths(paths));
        let task = Workspace::new(dir.path().to_path_buf(), "repo".to_string()).tasks[0].clone();
        let thread = hub.update(cx, |hub, cx| hub.new_thread(&task, "repo", "claude", cx));

        go_live_with_fake_agent(&thread, cx);
        cx.run_until_parked();

        let offered = hub.read_with(cx, |hub, _| hub.offered("claude"));
        assert_eq!(offered[&SettingKind::Model].current, "default");
        assert_eq!(load_defaults(&defaults_file).offered("claude"), offered);
    }
}
