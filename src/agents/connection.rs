use std::collections::{BTreeMap, HashMap};
use std::io;
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::v1::{self, schema as acp};
use agent_client_protocol::{Agent, ByteStreams, Client, ConnectTo, ErrorCode};
use async_process::ChildStderr;
use futures::channel::{mpsc, oneshot};
use futures::future::Either;
use futures::io::BufReader;
use futures::{AsyncBufReadExt as _, StreamExt as _};
use gpui_kit::{AppContext as _, AsyncApp, Context, EventEmitter, Task, WeakEntity};
use uuid::Uuid;

use super::config::AgentConfig;
use super::store::save_thread;
use super::thread::{
    Entry, SessionSetting, SettingKind, ThreadRecord, ThreadStatus, apply_update, session_settings,
};
use crate::model::unix_now;
use crate::process::GroupProcess;
use crate::usage::{RateLimit, reported_limit};

const SAVE_DELAY: Duration = Duration::from_secs(1);
const PROBE_TIMEOUT: Duration = Duration::from_secs(30);
const ALLOW_FILE_ACCESS: &str = "allow";
const REJECT_FILE_ACCESS: &str = "reject";

pub enum AgentThreadEvent {
    Changed,
    TurnRequested,
    TurnEnded,
    LimitReported(RateLimit),
    SettingAccepted(SettingKind, String),
}

pub(crate) type PermissionResponder = v1::Responder<acp::RequestPermissionResponse>;

pub(crate) enum AgentEvent {
    ReplayStarted,
    ReplayFinished,
    Update(acp::SessionUpdate),
    Permission {
        request: acp::RequestPermissionRequest,
        responder: PermissionResponder,
    },
    FileAccess(FileAccess),
}

pub(crate) enum FileAccess {
    Read {
        request: acp::ReadTextFileRequest,
        responder: v1::Responder<acp::ReadTextFileResponse>,
    },
    Write {
        request: acp::WriteTextFileRequest,
        responder: v1::Responder<acp::WriteTextFileResponse>,
    },
}

impl FileAccess {
    fn path(&self) -> &Path {
        match self {
            Self::Read { request, .. } => &request.path,
            Self::Write { request, .. } => &request.path,
        }
    }

    pub(crate) fn tool_call(&self, id: &str) -> acp::ToolCallUpdate {
        let (verb, kind) = match self {
            Self::Read { .. } => ("Read", acp::ToolKind::Read),
            Self::Write { .. } => ("Write", acp::ToolKind::Edit),
        };
        let title = format!("{verb} {} (outside the worktree)", self.path().display());
        acp::ToolCallUpdate::new(
            id.to_string(),
            acp::ToolCallUpdateFields::new()
                .title(title)
                .kind(kind)
                .status(acp::ToolCallStatus::Pending),
        )
    }

    pub(crate) fn allow(self) -> bool {
        let (done, sent) = match self {
            Self::Read { request, responder } => {
                let result = read_text_file(&request).map(acp::ReadTextFileResponse::new);
                let done = result.is_ok();
                let sent = responder.respond_with_result(
                    result.map_err(agent_client_protocol::Error::into_internal_error),
                );
                (done, sent)
            }
            Self::Write { request, responder } => {
                let result = write_text_file(&request).map(|()| acp::WriteTextFileResponse::new());
                let done = result.is_ok();
                let sent = responder.respond_with_result(
                    result.map_err(agent_client_protocol::Error::into_internal_error),
                );
                (done, sent)
            }
        };
        if let Err(error) = sent {
            log::warn!("could not answer a file request: {error}");
        }
        done
    }

    pub(crate) fn deny(self) {
        let error = agent_client_protocol::Error::new(
            ErrorCode::INTERNAL_ERROR,
            format!("The user denied access to {}", self.path().display()),
        );
        let sent = match self {
            Self::Read { responder, .. } => responder.respond_with_error(error),
            Self::Write { responder, .. } => responder.respond_with_error(error),
        };
        if let Err(error) = sent {
            log::warn!("could not deny a file request: {error}");
        }
    }
}

pub(crate) fn file_access_options() -> Vec<acp::PermissionOption> {
    vec![
        acp::PermissionOption::new(
            ALLOW_FILE_ACCESS,
            "Allow",
            acp::PermissionOptionKind::AllowOnce,
        ),
        acp::PermissionOption::new(
            REJECT_FILE_ACCESS,
            "Reject",
            acp::PermissionOptionKind::RejectOnce,
        ),
    ]
}

type Session = (v1::ConnectionTo<Agent>, acp::SessionId);

enum Received {
    Nothing,
    Streamed(Option<RateLimit>),
    Changed,
}

enum Pick {
    Accepted,
    Held,
    Ask(
        v1::ConnectionTo<Agent>,
        Box<acp::SetSessionConfigOptionRequest>,
    ),
}

struct Live {
    connection: v1::ConnectionTo<Agent>,
    session_id: acp::SessionId,
    process: GroupProcess,
    _io: Task<()>,
}

pub struct AgentThread {
    record: ThreadRecord,
    config: Option<AgentConfig>,
    cwd: PathBuf,
    env: HashMap<String, String>,
    threads_dir: PathBuf,
    live: Option<Live>,
    pending_prompt: Option<String>,
    permissions: HashMap<String, PermissionResponder>,
    file_requests: HashMap<String, FileAccess>,
    replaying: bool,
    turn: Option<Task<()>>,
    pending_save: Option<Task<()>>,
    deleting: bool,
    connecting: bool,
    held_picks: BTreeMap<SettingKind, String>,
}

impl EventEmitter<AgentThreadEvent> for AgentThread {}

impl AgentThread {
    pub(crate) fn new(
        record: ThreadRecord,
        config: Option<AgentConfig>,
        cwd: PathBuf,
        env: HashMap<String, String>,
        threads_dir: PathBuf,
    ) -> Self {
        Self {
            record,
            config,
            cwd,
            env,
            threads_dir,
            live: None,
            pending_prompt: None,
            permissions: HashMap::new(),
            file_requests: HashMap::new(),
            replaying: false,
            turn: None,
            pending_save: None,
            deleting: false,
            connecting: false,
            held_picks: BTreeMap::new(),
        }
    }

    pub fn record(&self) -> &ThreadRecord {
        &self.record
    }

    pub fn is_live(&self) -> bool {
        self.live.is_some()
    }

    pub fn set_setting(&mut self, kind: SettingKind, value: String, cx: &mut Context<Self>) {
        let (connection, request) = match self.pick_setting(kind, value.clone()) {
            Pick::Accepted => return self.setting_accepted(kind, value, cx),
            Pick::Held => return self.changed(cx),
            Pick::Ask(connection, request) => (connection, request),
        };
        cx.spawn(async move |this, cx| {
            let answer = change_setting(&connection, *request).await;
            let _ = this.update(cx, |thread, cx| {
                if thread.settle_setting(kind, value.clone(), answer) {
                    thread.setting_accepted(kind, value, cx);
                }
            });
        })
        .detach();
    }

    fn setting_accepted(&mut self, kind: SettingKind, value: String, cx: &mut Context<Self>) {
        self.changed(cx);
        cx.emit(AgentThreadEvent::SettingAccepted(kind, value));
    }

    fn pick_setting(&mut self, kind: SettingKind, value: String) -> Pick {
        match (&self.live, self.record.settings.get_mut(&kind)) {
            (Some(live), Some(setting)) => {
                let request = acp::SetSessionConfigOptionRequest::new(
                    live.session_id.clone(),
                    setting.config_id.clone(),
                    acp::SessionConfigOptionValue::value_id(value),
                );
                return Pick::Ask(live.connection.clone(), Box::new(request));
            }
            (Some(_), None) => log::warn!(
                "the agent offers no {kind:?} setting, keeping {value:?} for the next start"
            ),
            (None, Some(setting)) => setting.current = value.clone(),
            (None, None) => {}
        }
        if self.connecting {
            self.held_picks.insert(kind, value);
            return Pick::Held;
        }
        *requested_mut(&mut self.record, kind) = Some(value);
        Pick::Accepted
    }

    fn connect_ended(&mut self, cx: &mut Context<Self>) {
        for (kind, value) in self.finish_connecting() {
            self.set_setting(kind, value, cx);
        }
    }

    fn finish_connecting(&mut self) -> BTreeMap<SettingKind, String> {
        self.connecting = false;
        std::mem::take(&mut self.held_picks)
    }

    fn settle_setting(
        &mut self,
        kind: SettingKind,
        value: String,
        answer: Option<BTreeMap<SettingKind, SessionSetting>>,
    ) -> bool {
        let Some(settings) = answer else {
            return false;
        };
        self.record.settings = settings;
        *requested_mut(&mut self.record, kind) = Some(value);
        true
    }

    pub fn is_deleting(&self) -> bool {
        self.deleting
    }

    pub fn send_prompt(&mut self, text: String, cx: &mut Context<Self>) {
        if !self.queue_prompt(text) {
            return;
        }
        self.changed(cx);
        cx.emit(AgentThreadEvent::TurnRequested);
    }

    fn queue_prompt(&mut self, text: String) -> bool {
        if self.deleting {
            log::debug!(
                "ignoring a prompt while thread {:?} is deleted",
                self.record.id
            );
            return false;
        }
        if self.record.is_busy() {
            log::debug!(
                "ignoring a prompt while thread {:?} is busy",
                self.record.id
            );
            return false;
        }
        self.record.entries.push(Entry::User { text: text.clone() });
        self.record.status = ThreadStatus::Queued;
        self.pending_prompt = Some(text);
        true
    }

    pub fn cancel(&mut self, cx: &mut Context<Self>) {
        match self.record.status {
            ThreadStatus::Queued => {
                self.pending_prompt = None;
                self.record.status = ThreadStatus::Idle;
                self.changed(cx);
                cx.emit(AgentThreadEvent::TurnEnded);
            }
            ThreadStatus::Working | ThreadStatus::WaitingForInput => {
                self.close_requests();
                self.record.cancel_turn();
                match &self.live {
                    Some(live) => {
                        if let Err(error) =
                            live.connection
                                .send_notification(acp::CancelNotification::new(
                                    live.session_id.clone(),
                                ))
                        {
                            log::warn!("could not send the cancel notification: {error}");
                        }
                    }
                    None => {
                        self.turn = None;
                        self.record.interrupt();
                        self.connect_ended(cx);
                        cx.emit(AgentThreadEvent::TurnEnded);
                    }
                }
                self.changed(cx);
            }
            _ => {}
        }
    }

    pub(crate) fn stop(&mut self, cx: &mut Context<Self>) {
        self.stop_and_take_process(cx);
    }

    pub(crate) fn begin_delete(&mut self, cx: &mut Context<Self>) -> Option<GroupProcess> {
        self.deleting = true;
        self.stop_and_take_process(cx)
    }

    pub(crate) fn delete_failed(&mut self, cx: &mut Context<Self>) {
        self.deleting = false;
        self.changed(cx);
    }

    pub(crate) fn stop_and_take_process(&mut self, cx: &mut Context<Self>) -> Option<GroupProcess> {
        self.pending_prompt = None;
        self.turn = None;
        self.close_requests();
        let process = self.live.take().map(|live| live.process);
        self.replaying = false;
        if self.record.is_busy() {
            self.record.interrupt();
        }
        self.connect_ended(cx);
        self.changed(cx);
        process
    }

    pub fn answer_permission(
        &mut self,
        tool_call_id: &str,
        option_id: &str,
        cx: &mut Context<Self>,
    ) {
        if !self.record.answer_permission(tool_call_id, option_id) {
            return;
        }
        if let Some(responder) = self.permissions.remove(tool_call_id) {
            select_option(responder, option_id);
        }
        if let Some(access) = self.file_requests.remove(tool_call_id) {
            self.answer_file_access(tool_call_id, access, option_id == ALLOW_FILE_ACCESS);
        }
        self.changed(cx);
    }

    fn answer_file_access(&mut self, tool_call_id: &str, access: FileAccess, allowed: bool) {
        if !allowed {
            access.deny();
            return;
        }
        let status = if access.allow() {
            acp::ToolCallStatus::Completed
        } else {
            acp::ToolCallStatus::Failed
        };
        apply_update(
            &mut self.record,
            acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                tool_call_id.to_string(),
                acp::ToolCallUpdateFields::new().status(status),
            )),
        );
    }

    pub fn mark_seen(&mut self, cx: &mut Context<Self>) {
        if self.record.seen {
            return;
        }
        self.record.seen = true;
        self.changed(cx);
    }

    pub(crate) fn start_turn(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.take_prompt() else {
            return;
        };
        self.changed(cx);
        let Some(config) = self.config.clone() else {
            let message = format!("The agent `{}` is not in agents.toml", self.record.agent);
            self.end_turn(Err(message), cx);
            return;
        };
        let session = self
            .live
            .as_ref()
            .map(|live| (live.connection.clone(), live.session_id.clone()));
        self.connecting = session.is_none();
        self.turn = Some(cx.spawn(async move |this, cx| {
            let session = match session {
                Some(session) => Ok(session),
                None => connect(&this, &config, cx).await,
            };
            let result = match session {
                Ok((connection, session_id)) => prompt(&connection, session_id, text)
                    .await
                    .map_err(|error| describe_error(&config, &error)),
                Err(message) => Err(message),
            };
            let _ = this.update(cx, |thread, cx| thread.end_turn(result, cx));
        }));
    }

    fn take_prompt(&mut self) -> Option<String> {
        if self.deleting {
            return None;
        }
        let text = self.pending_prompt.take()?;
        self.record.status = ThreadStatus::Working;
        Some(text)
    }

    fn end_turn(&mut self, result: Result<acp::PromptResponse, String>, cx: &mut Context<Self>) {
        self.settle_turn(result);
        self.connect_ended(cx);
        self.changed(cx);
        cx.emit(AgentThreadEvent::TurnEnded);
    }

    fn settle_turn(&mut self, result: Result<acp::PromptResponse, String>) {
        self.turn = None;
        self.close_requests();
        match result {
            Ok(response) => self.record.finish_turn(response.stop_reason),
            Err(message) => self.record.fail_turn(message),
        }
    }

    fn close_requests(&mut self) {
        for (_, responder) in self.permissions.drain() {
            respond_cancelled(responder);
        }
        for (_, access) in self.file_requests.drain() {
            access.deny();
        }
    }

    fn handle_event(&mut self, event: AgentEvent, cx: &mut Context<Self>) {
        match self.receive(event) {
            Received::Nothing => {}
            Received::Streamed(limit) => {
                if let Some(limit) = limit {
                    cx.emit(AgentThreadEvent::LimitReported(limit));
                }
                self.streamed(cx);
            }
            Received::Changed => self.changed(cx),
        }
    }

    fn receive(&mut self, event: AgentEvent) -> Received {
        match event {
            AgentEvent::ReplayStarted => self.replaying = true,
            AgentEvent::ReplayFinished => self.replaying = false,
            AgentEvent::Update(_) if self.replaying => {}
            AgentEvent::Update(update) => {
                let limit = reported_limit(&update, unix_now());
                apply_update(&mut self.record, update);
                return Received::Streamed(limit);
            }
            AgentEvent::Permission { request, responder } => {
                let id = request.tool_call.tool_call_id.to_string();
                self.record
                    .request_permission(request.tool_call, request.options);
                self.permissions.insert(id, responder);
                return Received::Changed;
            }
            AgentEvent::FileAccess(access) => {
                let id = format!("rcs-fs-{}", Uuid::new_v4());
                self.record
                    .request_permission(access.tool_call(&id), file_access_options());
                self.file_requests.insert(id, access);
                return Received::Changed;
            }
        }
        Received::Nothing
    }

    fn disconnected(&mut self, cx: &mut Context<Self>) {
        self.live = None;
        self.permissions.clear();
        for (_, access) in self.file_requests.drain() {
            access.deny();
        }
        self.replaying = false;
        if self.pending_save.is_some() {
            self.save();
        }
        cx.notify();
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.save();
        cx.emit(AgentThreadEvent::Changed);
        cx.notify();
    }

    fn streamed(&mut self, cx: &mut Context<Self>) {
        if self.pending_save.is_none() {
            self.pending_save = Some(cx.spawn(async move |this, cx| {
                cx.background_executor().timer(SAVE_DELAY).await;
                let _ = this.update(cx, |thread, _| thread.save());
            }));
        }
        cx.emit(AgentThreadEvent::Changed);
        cx.notify();
    }

    fn save(&mut self) {
        self.pending_save = None;
        if self.deleting {
            return;
        }
        if let Err(error) = save_thread(&self.threads_dir, &self.record) {
            log::error!("could not save thread {:?}: {error:#}", self.record.id);
        }
    }
}

async fn connect(
    this: &WeakEntity<AgentThread>,
    config: &AgentConfig,
    cx: &mut AsyncApp,
) -> Result<Session, String> {
    let (cwd, env, record) = this
        .read_with(cx, |thread, _| {
            (
                thread.cwd.clone(),
                thread.env.clone(),
                thread.record.clone(),
            )
        })
        .map_err(|error| error.to_string())?;
    let root = cwd
        .canonicalize()
        .map_err(|error| format!("Could not open {}: {error}", cwd.display()))?;
    let roots = file_roots(root, &record.allowed_paths);
    let mut process = spawn_agent(config, &cwd, &env, &record.extra_env)
        .map_err(|error| format!("Could not start {}: {error}", config.title))?;
    let stdin = process.child.stdin.take().expect("stdin is piped");
    let stdout = process.child.stdout.take().expect("stdout is piped");
    let stderr = process.child.stderr.take().expect("stderr is piped");
    cx.background_spawn(log_stderr(stderr)).detach();

    let (events, mut incoming) = mpsc::unbounded();
    let (connected_tx, connected_rx) = oneshot::channel();
    let io = cx.background_spawn({
        let events = events.clone();
        async move {
            if let Err(error) =
                run_client(ByteStreams::new(stdin, stdout), roots, events, connected_tx).await
            {
                log::warn!("agent connection ended: {error}");
            }
        }
    });
    cx.spawn({
        let this = this.clone();
        async move |cx| {
            while let Some(event) = incoming.next().await {
                if this
                    .update(cx, |thread, cx| thread.handle_event(event, cx))
                    .is_err()
                {
                    return;
                }
            }
            let _ = this.update(cx, |thread, cx| thread.disconnected(cx));
        }
    })
    .detach();

    let (model, effort) = requested(&record);
    let started = match connected_rx.await {
        Ok(connection) => start_session(
            &connection,
            &cwd,
            record.session_id.clone(),
            model,
            effort,
            &events,
        )
        .await
        .map(|session_id| (connection, session_id)),
        Err(_) => Err(agent_client_protocol::Error::internal_error()),
    };
    let (connection, session_id) = started.map_err(|error| match process.child.try_status() {
        Ok(Some(status)) => format!(
            "{} stopped while starting ({status}). Its output is in the log.",
            config.title
        ),
        _ => describe_error(config, &error),
    })?;
    this.update(cx, |thread, cx| {
        thread.record.session_id = Some(session_id.to_string());
        thread.live = Some(Live {
            connection: connection.clone(),
            session_id: session_id.clone(),
            process,
            _io: io,
        });
        thread.changed(cx);
        thread.connect_ended(cx);
    })
    .map_err(|error| error.to_string())?;
    Ok((connection, session_id))
}

fn requested(record: &ThreadRecord) -> (Option<&str>, Option<&str>) {
    (
        record.requested_model.as_deref(),
        record.requested_effort.as_deref(),
    )
}

fn requested_mut(record: &mut ThreadRecord, kind: SettingKind) -> &mut Option<String> {
    match kind {
        SettingKind::Model => &mut record.requested_model,
        SettingKind::Effort => &mut record.requested_effort,
    }
}

fn spawn_agent(
    config: &AgentConfig,
    cwd: &Path,
    env: &HashMap<String, String>,
    extra_env: &HashMap<String, String>,
) -> io::Result<GroupProcess> {
    let mut command = std::process::Command::new(&config.command);
    command
        .args(&config.args)
        .current_dir(cwd)
        .envs(env)
        .envs(&config.env)
        .envs(extra_env);
    GroupProcess::spawn(command)
}

async fn log_stderr(stderr: ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Some(Ok(line)) = lines.next().await {
        log::debug!("agent stderr: {line}");
    }
}

fn describe_error(config: &AgentConfig, error: &agent_client_protocol::Error) -> String {
    if error.code == ErrorCode::AUTH_REQUIRED {
        return format!(
            "{} needs a login: run `{}` in a terminal once",
            config.title, config.name
        );
    }
    format!("{} failed: {error}", config.title)
}

fn respond_cancelled(responder: PermissionResponder) {
    let outcome = acp::RequestPermissionOutcome::Cancelled;
    if let Err(error) = responder.respond(acp::RequestPermissionResponse::new(outcome)) {
        log::warn!("could not cancel a permission request: {error}");
    }
}

pub(crate) fn select_option(responder: PermissionResponder, option_id: &str) {
    let outcome = acp::RequestPermissionOutcome::Selected(acp::SelectedPermissionOutcome::new(
        acp::PermissionOptionId::new(option_id),
    ));
    if let Err(error) = responder.respond(acp::RequestPermissionResponse::new(outcome)) {
        log::warn!("could not answer a permission request: {error}");
    }
}

pub(crate) async fn run_client(
    transport: impl ConnectTo<Client> + 'static,
    roots: Vec<PathBuf>,
    events: mpsc::UnboundedSender<AgentEvent>,
    connected: oneshot::Sender<v1::ConnectionTo<Agent>>,
) -> agent_client_protocol::Result<()> {
    let updates = events.clone();
    let permissions = events.clone();
    let (read_roots, read_events) = (roots.clone(), events.clone());
    let (write_roots, write_events) = (roots, events);
    Client
        .v1()
        .name("rcs")
        .on_receive_notification(
            async move |notification: acp::SessionNotification, _connection| {
                let _ = updates.unbounded_send(AgentEvent::Update(notification.update));
                Ok(())
            },
            agent_client_protocol::on_receive_notification!(),
        )
        .on_receive_request(
            async move |request: acp::RequestPermissionRequest, responder, _connection| {
                let _ = permissions.unbounded_send(AgentEvent::Permission { request, responder });
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::ReadTextFileRequest, responder, _connection| {
                let access = FileAccess::Read { request, responder };
                route_file_access(&read_roots, access, &read_events);
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .on_receive_request(
            async move |request: acp::WriteTextFileRequest, responder, _connection| {
                let access = FileAccess::Write { request, responder };
                route_file_access(&write_roots, access, &write_events);
                Ok(())
            },
            agent_client_protocol::on_receive_request!(),
        )
        .connect_with(
            transport,
            async move |connection: v1::ConnectionTo<Agent>| {
                if connected.send(connection.clone()).is_err() {
                    return Ok(());
                }
                connection.incoming_closed().await;
                Ok(())
            },
        )
        .await
}

pub(crate) async fn probe_settings(
    config: &AgentConfig,
    cwd: &Path,
    env: &HashMap<String, String>,
    cx: &AsyncApp,
) -> Result<BTreeMap<SettingKind, SessionSetting>, String> {
    let mut process = spawn_agent(config, cwd, env, &HashMap::new())
        .map_err(|error| format!("Could not start {}: {error}", config.title))?;
    let stdin = process.child.stdin.take().expect("stdin is piped");
    let stdout = process.child.stdout.take().expect("stdout is piped");
    let stderr = process.child.stderr.take().expect("stderr is piped");
    cx.background_spawn(log_stderr(stderr)).detach();
    let deadline = cx.background_executor().timer(PROBE_TIMEOUT);
    match probe_over(ByteStreams::new(stdin, stdout), cwd, deadline).await {
        Some(probed) => probed.map_err(|error| describe_error(config, &error)),
        None => Err(format!(
            "{} did not answer within {PROBE_TIMEOUT:?}",
            config.title
        )),
    }
}

async fn probe_over(
    transport: impl ConnectTo<Client> + 'static,
    cwd: &Path,
    deadline: impl Future<Output = ()>,
) -> Option<agent_client_protocol::Result<BTreeMap<SettingKind, SessionSetting>>> {
    let (events, _) = mpsc::unbounded();
    let (connected_tx, connected_rx) = oneshot::channel();
    let client = run_client(transport, Vec::new(), events, connected_tx);
    let probe = async {
        let connection = connected_rx
            .await
            .map_err(|_| agent_client_protocol::Error::internal_error())?;
        initialize(&connection).await?;
        let session = connection
            .send_request(acp::NewSessionRequest::new(cwd))
            .block_task()
            .await?;
        Ok(session_settings(
            &session.config_options.unwrap_or_default(),
        ))
    };
    let answered = async {
        futures::pin_mut!(client, probe);
        match futures::future::select(client, probe).await {
            Either::Left((ended, _)) => {
                ended?;
                Err(agent_client_protocol::Error::internal_error())
            }
            Either::Right((settings, _)) => settings,
        }
    };
    futures::pin_mut!(answered, deadline);
    match futures::future::select(answered, deadline).await {
        Either::Left((settings, _)) => Some(settings),
        Either::Right(((), _)) => None,
    }
}

async fn initialize(
    connection: &v1::ConnectionTo<Agent>,
) -> agent_client_protocol::Result<acp::InitializeResponse> {
    let initialize = acp::InitializeRequest::new(ProtocolVersion::V1)
        .client_capabilities(
            acp::ClientCapabilities::new()
                .fs(acp::FileSystemCapabilities::new()
                    .read_text_file(true)
                    .write_text_file(true))
                .terminal(false),
        )
        .client_info(acp::Implementation::new("rcs", env!("CARGO_PKG_VERSION")));
    connection.send_request(initialize).block_task().await
}

pub(crate) async fn start_session(
    connection: &v1::ConnectionTo<Agent>,
    cwd: &Path,
    resume: Option<String>,
    model: Option<&str>,
    effort: Option<&str>,
    events: &mpsc::UnboundedSender<AgentEvent>,
) -> agent_client_protocol::Result<acp::SessionId> {
    let response = initialize(connection).await?;
    let requested = [(SettingKind::Model, model), (SettingKind::Effort, effort)];
    if let Some(session_id) = resume
        && response.agent_capabilities.load_session
    {
        let session_id = acp::SessionId::new(session_id);
        let _ = events.unbounded_send(AgentEvent::ReplayStarted);
        let loaded = connection
            .send_request(acp::LoadSessionRequest::new(session_id.clone(), cwd))
            .block_task()
            .await;
        let _ = events.unbounded_send(AgentEvent::ReplayFinished);
        match loaded {
            Ok(loaded) => {
                let options = loaded.config_options.unwrap_or_default();
                apply_settings(connection, &session_id, options, requested, events).await;
                return Ok(session_id);
            }
            Err(error) => {
                log::warn!("could not load session {session_id}, starting a new one: {error}")
            }
        }
    }
    let session = connection
        .send_request(acp::NewSessionRequest::new(cwd))
        .block_task()
        .await?;
    let options = session.config_options.unwrap_or_default();
    apply_settings(connection, &session.session_id, options, requested, events).await;
    Ok(session.session_id)
}

async fn apply_settings(
    connection: &v1::ConnectionTo<Agent>,
    session_id: &acp::SessionId,
    mut options: Vec<acp::SessionConfigOption>,
    requested: [(SettingKind, Option<&str>); 2],
    events: &mpsc::UnboundedSender<AgentEvent>,
) {
    for (kind, value) in requested {
        let Some(value) = value else {
            continue;
        };
        let Some((config_id, value)) = setting_choice(&options, kind, value) else {
            log::warn!("the agent offers no {kind:?} {value:?}, keeping its default");
            continue;
        };
        let request = acp::SetSessionConfigOptionRequest::new(
            session_id.clone(),
            config_id,
            acp::SessionConfigOptionValue::value_id(value),
        );
        if let Some(changed) = set_config_option(connection, request).await {
            options = changed;
        }
    }
    if options.is_empty() {
        return;
    }
    let update = acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(options));
    let _ = events.unbounded_send(AgentEvent::Update(update));
}

async fn set_config_option(
    connection: &v1::ConnectionTo<Agent>,
    request: acp::SetSessionConfigOptionRequest,
) -> Option<Vec<acp::SessionConfigOption>> {
    let config_id = request.config_id.clone();
    let value = request.value.clone();
    match connection.send_request(request).block_task().await {
        Ok(response) => Some(response.config_options),
        Err(error) => {
            log::warn!("could not set {config_id} to {value:?}: {error}");
            None
        }
    }
}

async fn change_setting(
    connection: &v1::ConnectionTo<Agent>,
    request: acp::SetSessionConfigOptionRequest,
) -> Option<BTreeMap<SettingKind, SessionSetting>> {
    let options = set_config_option(connection, request).await?;
    Some(session_settings(&options))
}

fn setting_choice(
    options: &[acp::SessionConfigOption],
    kind: SettingKind,
    requested: &str,
) -> Option<(String, String)> {
    let setting = session_settings(options).remove(&kind)?;
    let same = |text: &str| text.eq_ignore_ascii_case(requested);
    let has_word = |text: &str| text.split(|c: char| !c.is_ascii_alphanumeric()).any(same);
    let choice = setting
        .choices
        .iter()
        .find(|choice| same(&choice.value) || same(&choice.name))
        .or_else(|| {
            setting
                .choices
                .iter()
                .find(|choice| has_word(&choice.value) || has_word(&choice.name))
        })?;
    Some((setting.config_id, choice.value.clone()))
}

pub(crate) async fn prompt(
    connection: &v1::ConnectionTo<Agent>,
    session_id: acp::SessionId,
    text: String,
) -> agent_client_protocol::Result<acp::PromptResponse> {
    connection
        .send_request(acp::PromptRequest::new(session_id, vec![text.into()]))
        .block_task()
        .await
}

fn route_file_access(
    roots: &[PathBuf],
    access: FileAccess,
    events: &mpsc::UnboundedSender<AgentEvent>,
) {
    if is_inside(roots, access.path()) {
        access.allow();
        return;
    }
    if let Err(error) = events.unbounded_send(AgentEvent::FileAccess(access))
        && let AgentEvent::FileAccess(access) = error.into_inner()
    {
        access.deny();
    }
}

fn file_roots(worktree: PathBuf, allowed_paths: &[PathBuf]) -> Vec<PathBuf> {
    std::iter::once(worktree)
        .chain(allowed_paths.iter().filter_map(|path| resolve(path)))
        .collect()
}

fn is_inside(roots: &[PathBuf], path: &Path) -> bool {
    resolve(path).is_some_and(|resolved| roots.iter().any(|root| resolved.starts_with(root)))
}

fn resolve(path: &Path) -> Option<PathBuf> {
    if !path.is_absolute() {
        return None;
    }
    let mut missing = Vec::new();
    let mut current = path;
    loop {
        if let Ok(base) = current.canonicalize() {
            return Some(
                missing
                    .iter()
                    .rev()
                    .fold(base, |resolved, part| resolved.join(part)),
            );
        }
        if current.symlink_metadata().is_ok() {
            return None;
        }
        let Some(Component::Normal(name)) = current.components().next_back() else {
            return None;
        };
        missing.push(name);
        current = current.parent()?;
    }
}

fn read_text_file(request: &acp::ReadTextFileRequest) -> io::Result<String> {
    let text = std::fs::read_to_string(&request.path)?;
    if request.line.is_none() && request.limit.is_none() {
        return Ok(text);
    }
    let start = request
        .line
        .map_or(0, |line| line.saturating_sub(1) as usize);
    let limit = request.limit.map_or(usize::MAX, |limit| limit as usize);
    Ok(text.split_inclusive('\n').skip(start).take(limit).collect())
}

fn write_text_file(request: &acp::WriteTextFileRequest) -> io::Result<()> {
    if let Some(parent) = request.path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&request.path, &request.content)
}

#[cfg(test)]
pub(crate) mod tests {
    use std::time::Instant;

    use futures::FutureExt as _;
    use futures::future::{LocalBoxFuture, select};

    use super::*;
    use crate::agents::queue::SlotQueue;
    use crate::agents::store::load_threads;
    use crate::agents::thread::{Chunk, ThreadId, ToolStatus};
    use crate::model::TaskId;

    #[derive(Clone, Copy)]
    enum Load {
        Unsupported,
        Works,
        WorksWithoutSettings,
        Fails,
    }

    struct Reports {
        chosen: mpsc::UnboundedReceiver<acp::RequestPermissionOutcome>,
        reads: mpsc::UnboundedReceiver<Result<String, String>>,
        configs: mpsc::UnboundedReceiver<(String, String)>,
        prompts: mpsc::UnboundedReceiver<String>,
    }

    fn model_value(value: &str, name: &str) -> acp::SessionConfigSelectOption {
        acp::SessionConfigSelectOption::new(value.to_string(), name.to_string())
    }

    fn model_values() -> Vec<acp::SessionConfigSelectOption> {
        vec![
            model_value("default", "Default (recommended)"),
            model_value("opus", "Opus"),
            model_value("sonnet[1m]", "Sonnet (1M context)"),
            model_value("claude-fable-5", "Fable 5"),
        ]
    }

    fn model_option() -> acp::SessionConfigOption {
        acp::SessionConfigOption::select("model", "Model", "default", model_values())
            .category(acp::SessionConfigOptionCategory::Model)
    }

    fn effort_values(model: &str) -> Vec<acp::SessionConfigSelectOption> {
        let mut values = vec![model_value("low", "Low"), model_value("high", "High")];
        if model == "opus" {
            values.push(model_value("max", "Max"));
        }
        values
    }

    fn config_options(model: &str, effort: &str) -> Vec<acp::SessionConfigOption> {
        vec![
            acp::SessionConfigOption::select("model", "Model", model.to_string(), model_values())
                .category(acp::SessionConfigOptionCategory::Model),
            acp::SessionConfigOption::select(
                "effort",
                "Effort",
                effort.to_string(),
                effort_values(model),
            )
            .category(acp::SessionConfigOptionCategory::ThoughtLevel),
        ]
    }

    struct Chosen {
        model: String,
        effort: String,
    }

    impl Chosen {
        fn options(&self) -> Vec<acp::SessionConfigOption> {
            config_options(&self.model, &self.effort)
        }

        fn set(&mut self, config_id: &str, value: String) {
            match config_id {
                "model" => self.model = value,
                _ => self.effort = value,
            }
        }
    }

    fn prompt_text(request: &acp::PromptRequest) -> String {
        match request.prompt.first() {
            Some(acp::ContentBlock::Text(text)) => text.text.clone(),
            _ => String::new(),
        }
    }

    fn fake_agent(load: Load) -> (impl ConnectTo<Client> + 'static, Reports) {
        let (chosen, chosen_rx) = mpsc::unbounded();
        let (reads, reads_rx) = mpsc::unbounded();
        let (configs, configs_rx) = mpsc::unbounded();
        let (prompts, prompts_rx) = mpsc::unbounded();
        let chosen_settings = std::sync::Arc::new(std::sync::Mutex::new(Chosen {
            model: "default".to_string(),
            effort: "high".to_string(),
        }));
        let (new_settings, set_settings, load_settings) = (
            chosen_settings.clone(),
            chosen_settings.clone(),
            chosen_settings,
        );
        let agent = Agent
            .v1()
            .on_receive_request(
                async move |request: acp::InitializeRequest, responder, _connection| {
                    let load_session = !matches!(load, Load::Unsupported);
                    responder.respond(
                        acp::InitializeResponse::new(request.protocol_version).agent_capabilities(
                            acp::AgentCapabilities::new().load_session(load_session),
                        ),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |_request: acp::NewSessionRequest, responder, _connection| {
                    let options = new_settings.lock().unwrap().options();
                    responder.respond(
                        acp::NewSessionResponse::new("new-session").config_options(options),
                    )
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::SetSessionConfigOptionRequest, responder, _connection| {
                    let value = request
                        .value
                        .as_value_id()
                        .map(ToString::to_string)
                        .unwrap_or_default();
                    let options = {
                        let mut chosen = set_settings.lock().unwrap();
                        chosen.set(&request.config_id.0, value.clone());
                        chosen.options()
                    };
                    let _ = configs.unbounded_send((request.config_id.to_string(), value));
                    responder.respond(acp::SetSessionConfigOptionResponse::new(options))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::LoadSessionRequest, responder, connection| {
                    if matches!(load, Load::Fails) {
                        return responder.respond_with_error(agent_client_protocol::Error::new(
                            ErrorCode::RESOURCE_NOT_FOUND,
                            "no such session",
                        ));
                    }
                    connection.send_notification(acp::SessionNotification::new(
                        request.session_id,
                        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                            "old history".into(),
                        )),
                    ))?;
                    if matches!(load, Load::WorksWithoutSettings) {
                        return responder.respond(acp::LoadSessionResponse::new());
                    }
                    let options = load_settings.lock().unwrap().options();
                    responder.respond(acp::LoadSessionResponse::new().config_options(options))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |request: acp::PromptRequest, responder, connection| {
                    let chosen = chosen.clone();
                    let reads = reads.clone();
                    let prompts = prompts.clone();
                    connection.spawn({
                        let connection = connection.clone();
                        async move {
                            let text = prompt_text(&request);
                            let _ = prompts.unbounded_send(text.clone());
                            let session_id = request.session_id;
                            if text == "edit please" {
                                let tool_call = acp::ToolCallUpdate::new(
                                    "t1",
                                    acp::ToolCallUpdateFields::new().title("Edit".to_string()),
                                );
                                let options = vec![
                                    acp::PermissionOption::new(
                                        "allow",
                                        "Allow once",
                                        acp::PermissionOptionKind::AllowOnce,
                                    ),
                                    acp::PermissionOption::new(
                                        "reject",
                                        "Reject",
                                        acp::PermissionOptionKind::RejectOnce,
                                    ),
                                ];
                                let answer = connection
                                    .send_request(acp::RequestPermissionRequest::new(
                                        session_id.clone(),
                                        tool_call,
                                        options,
                                    ))
                                    .block_task()
                                    .await?;
                                let _ = chosen.unbounded_send(answer.outcome);
                            }
                            if let Some(path) = text.strip_prefix("read ") {
                                let read = connection
                                    .send_request(acp::ReadTextFileRequest::new(
                                        session_id.clone(),
                                        path,
                                    ))
                                    .block_task()
                                    .await
                                    .map(|response| response.content)
                                    .map_err(|error| error.message);
                                let _ = reads.unbounded_send(read);
                            }
                            connection.send_notification(acp::SessionNotification::new(
                                session_id,
                                acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(
                                    "Hello".into(),
                                )),
                            ))?;
                            responder.respond(acp::PromptResponse::new(acp::StopReason::EndTurn))
                        }
                    })
                },
                agent_client_protocol::on_receive_request!(),
            );
        let reports = Reports {
            chosen: chosen_rx,
            reads: reads_rx,
            configs: configs_rx,
            prompts: prompts_rx,
        };
        (agent, reports)
    }

    fn run_with_agent<T: 'static>(
        agent: impl ConnectTo<Client> + 'static,
        roots: &[PathBuf],
        driver: impl AsyncFnOnce(
            v1::ConnectionTo<Agent>,
            mpsc::UnboundedSender<AgentEvent>,
            mpsc::UnboundedReceiver<AgentEvent>,
        ) -> T
        + 'static,
    ) -> T {
        let (events, incoming) = mpsc::unbounded();
        let (connected_tx, connected_rx) = oneshot::channel();
        let client: LocalBoxFuture<'_, _> =
            run_client(agent, roots.to_vec(), events.clone(), connected_tx).boxed_local();
        let driver: LocalBoxFuture<'_, T> = async move {
            let connection = connected_rx.await.unwrap();
            driver(connection, events, incoming).await
        }
        .boxed_local();
        futures::executor::block_on(async move {
            match select(client, driver).await {
                Either::Left((result, _)) => panic!("client ended early: {result:?}"),
                Either::Right((value, _)) => value,
            }
        })
    }

    fn drain(incoming: &mut mpsc::UnboundedReceiver<AgentEvent>, record: &mut ThreadRecord) {
        while let Ok(event) = incoming.try_recv() {
            if let AgentEvent::Update(update) = event {
                apply_update(record, update);
            }
        }
    }

    fn new_record() -> ThreadRecord {
        ThreadRecord::new(TaskId::new(), "claude".to_string(), "Claude".to_string())
    }

    struct Worktree {
        _dir: tempfile::TempDir,
        root: PathBuf,
        outside: PathBuf,
        allowed: PathBuf,
    }

    fn worktree() -> Worktree {
        let dir = tempfile::tempdir().unwrap();
        let base = dir.path().canonicalize().unwrap();
        let root = base.join("wt");
        let outside = base.join("outside.txt");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::write(root.join("inside.txt"), "inside").unwrap();
        std::fs::write(&outside, "outside").unwrap();
        std::os::unix::fs::symlink(&outside, root.join("link.txt")).unwrap();
        std::os::unix::fs::symlink(base.join("gone.txt"), root.join("dangling.txt")).unwrap();
        let allowed = base.join("allowed");
        std::fs::create_dir_all(&allowed).unwrap();
        std::fs::write(allowed.join("notes.md"), "allowed").unwrap();
        std::os::unix::fs::symlink(&outside, allowed.join("link.txt")).unwrap();
        Worktree {
            _dir: dir,
            root,
            outside,
            allowed,
        }
    }

    async fn file_access_during(
        turn: impl Future<Output = agent_client_protocol::Result<acp::PromptResponse>>,
        incoming: &mut mpsc::UnboundedReceiver<AgentEvent>,
    ) -> FileAccess {
        futures::pin_mut!(turn);
        loop {
            match select(turn.as_mut(), incoming.next()).await {
                Either::Right((Some(AgentEvent::FileAccess(access)), _)) => return access,
                Either::Right((Some(_), _)) => {}
                _ => panic!("expected a file access request first"),
            }
        }
    }

    #[test]
    fn a_prompt_streams_a_message_and_ends_done() {
        let (agent, _reports) = fake_agent(Load::Unsupported);
        let record = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, mut incoming| {
                let mut record = new_record();
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                record.session_id = Some(session_id.to_string());
                record.status = ThreadStatus::Working;

                let response = prompt(&connection, session_id, "hi".to_string())
                    .await
                    .unwrap();
                drain(&mut incoming, &mut record);
                record.finish_turn(response.stop_reason);
                record
            },
        );

        assert_eq!(record.session_id.as_deref(), Some("new-session"));
        assert_eq!(
            record.entries,
            vec![Entry::Assistant {
                chunks: vec![Chunk::Message("Hello".to_string())]
            }]
        );
        assert_eq!(record.status, ThreadStatus::Done);
        assert!(!record.seen);
    }

    #[test]
    fn a_permission_answer_sends_the_chosen_option() {
        let (agent, mut reports) = fake_agent(Load::Unsupported);
        let record = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, mut incoming| {
                let mut record = new_record();
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                drain(&mut incoming, &mut record);
                let turn = prompt(&connection, session_id, "edit please".to_string());
                futures::pin_mut!(turn);
                let event = match select(turn.as_mut(), incoming.next()).await {
                    Either::Right((Some(event), _)) => event,
                    _ => panic!("expected a permission request first"),
                };
                let AgentEvent::Permission { request, responder } = event else {
                    panic!("expected a permission request");
                };
                record.request_permission(request.tool_call, request.options);
                assert_eq!(record.status, ThreadStatus::WaitingForInput);
                assert!(record.answer_permission("t1", "allow"));
                select_option(responder, "allow");
                turn.await.unwrap();
                record
            },
        );

        assert_eq!(record.tool_call("t1").unwrap().permission, None);
        assert_eq!(
            reports.chosen.try_recv().ok(),
            Some(acp::RequestPermissionOutcome::Selected(
                acp::SelectedPermissionOutcome::new("allow")
            ))
        );
    }

    #[test]
    fn a_saved_session_is_loaded_and_its_replay_is_marked() {
        let (agent, _reports) = fake_agent(Load::Works);
        let (session_id, events) = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, mut incoming| {
                let session_id = start_session(
                    &connection,
                    Path::new("/repo"),
                    Some("saved".to_string()),
                    None,
                    None,
                    &events,
                )
                .await
                .unwrap();
                let mut kinds = Vec::new();
                while let Ok(event) = incoming.try_recv() {
                    kinds.push(match event {
                        AgentEvent::ReplayStarted => "started",
                        AgentEvent::ReplayFinished => "finished",
                        AgentEvent::Update(_) => "update",
                        AgentEvent::Permission { .. } => "permission",
                        AgentEvent::FileAccess(_) => "file access",
                    });
                }
                (session_id.to_string(), kinds)
            },
        );

        assert_eq!(session_id, "saved");
        assert_eq!(events, ["started", "update", "finished", "update"]);
    }

    #[test]
    fn without_load_support_a_saved_session_starts_new() {
        let (agent, _reports) = fake_agent(Load::Unsupported);
        let session_id = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, _| {
                start_session(
                    &connection,
                    Path::new("/repo"),
                    Some("saved".to_string()),
                    None,
                    None,
                    &events,
                )
                .await
                .unwrap()
                .to_string()
            },
        );

        assert_eq!(session_id, "new-session");
    }

    #[test]
    fn an_unloadable_session_starts_new() {
        let (agent, _reports) = fake_agent(Load::Fails);
        let session_id = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, _| {
                start_session(
                    &connection,
                    Path::new("/repo"),
                    Some("saved".to_string()),
                    None,
                    None,
                    &events,
                )
                .await
                .unwrap()
                .to_string()
            },
        );

        assert_eq!(session_id, "new-session");
    }

    #[test]
    fn a_read_inside_the_worktree_needs_no_prompt() {
        let wt = worktree();
        let path = wt.root.join("inside.txt");
        let (agent, mut reports) = fake_agent(Load::Unsupported);
        let asked = run_with_agent(
            agent,
            std::slice::from_ref(&wt.root),
            async move |connection, events, mut incoming| {
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                let text = format!("read {}", path.display());
                prompt(&connection, session_id, text).await.unwrap();
                std::iter::from_fn(|| incoming.try_recv().ok())
                    .any(|event| matches!(event, AgentEvent::FileAccess(_)))
            },
        );

        assert!(!asked);
        assert_eq!(
            reports.reads.try_recv().ok(),
            Some(Ok("inside".to_string()))
        );
    }

    #[test]
    fn a_read_outside_the_worktree_waits_for_allow() {
        let wt = worktree();
        let outside = wt.outside.clone();
        let (agent, mut reports) = fake_agent(Load::Unsupported);
        let record = run_with_agent(
            agent,
            std::slice::from_ref(&wt.root),
            async move |connection, events, mut incoming| {
                let mut record = new_record();
                record.status = ThreadStatus::Working;
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                let text = format!("read {}", outside.display());
                let turn = prompt(&connection, session_id, text).shared();
                let access = file_access_during(turn.clone(), &mut incoming).await;
                record.request_permission(access.tool_call("rcs-fs-1"), file_access_options());

                assert_eq!(record.status, ThreadStatus::WaitingForInput);
                assert_eq!(
                    record.tool_call("rcs-fs-1").unwrap().title,
                    format!("Read {} (outside the worktree)", outside.display())
                );
                assert!(reports.reads.try_recv().is_err());

                assert!(record.answer_permission("rcs-fs-1", ALLOW_FILE_ACCESS));
                assert!(access.allow());
                turn.await.unwrap();
                assert_eq!(
                    reports.reads.try_recv().ok(),
                    Some(Ok("outside".to_string()))
                );
                record
            },
        );

        assert_eq!(record.status, ThreadStatus::Working);
        assert_eq!(
            record.tool_call("rcs-fs-1").unwrap().status,
            ToolStatus::InProgress
        );
    }

    #[test]
    fn a_rejected_read_through_a_symlink_returns_an_error() {
        let wt = worktree();
        let link = wt.root.join("link.txt");
        let (agent, mut reports) = fake_agent(Load::Unsupported);
        run_with_agent(
            agent,
            std::slice::from_ref(&wt.root),
            async move |connection, events, mut incoming| {
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                let text = format!("read {}", link.display());
                let turn = prompt(&connection, session_id, text).shared();
                let access = file_access_during(turn.clone(), &mut incoming).await;
                access.deny();
                turn.await.unwrap();
            },
        );

        let error = reports.reads.try_recv().unwrap().unwrap_err();
        assert!(error.contains("The user denied access to"), "{error}");
    }

    #[test]
    fn only_paths_that_resolve_into_the_worktree_are_inside() {
        let wt = worktree();
        let root = &wt.root;
        let roots = [root.clone()];

        assert!(is_inside(&roots, &root.join("inside.txt")));
        assert!(is_inside(&roots, &root.join("new/dir/file.txt")));
        assert!(!is_inside(&roots, &wt.outside));
        assert!(!is_inside(&roots, &root.join("link.txt")));
        assert!(!is_inside(&roots, &root.join("dangling.txt")));
        assert!(!is_inside(&roots, &root.join("new/../../outside.txt")));
        assert!(!is_inside(&roots, Path::new("inside.txt")));
    }

    #[test]
    fn dropping_an_agent_process_stops_its_children() {
        let config = AgentConfig {
            name: "sh".to_string(),
            title: "sh".to_string(),
            command: "sh".to_string(),
            args: vec!["-c".to_string(), "sleep 30 & echo $!; wait".to_string()],
            env: HashMap::new(),
            max_sessions: 0,
        };
        let mut process = spawn_agent(
            &config,
            &std::env::temp_dir(),
            &HashMap::new(),
            &HashMap::new(),
        )
        .unwrap();
        let stdout = process.child.stdout.take().unwrap();
        let line = futures::executor::block_on(BufReader::new(stdout).lines().next())
            .unwrap()
            .unwrap();
        let sleeper: libc::pid_t = line.trim().parse().unwrap();

        drop(process);

        let deadline = Instant::now() + Duration::from_secs(5);
        while unsafe { libc::kill(sleeper, 0) } == 0 {
            assert!(Instant::now() < deadline, "child {sleeper} is still alive");
            std::thread::sleep(Duration::from_millis(20));
        }
    }

    #[test]
    fn reading_a_file_honors_line_and_limit() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("file.txt");
        std::fs::write(&path, "one\ntwo\nthree\nfour\n").unwrap();

        let whole = read_text_file(&acp::ReadTextFileRequest::new("s", path.clone())).unwrap();
        let part = read_text_file(
            &acp::ReadTextFileRequest::new("s", path.clone())
                .line(2)
                .limit(2),
        )
        .unwrap();

        assert_eq!(whole, "one\ntwo\nthree\nfour\n");
        assert_eq!(part, "two\nthree\n");
    }

    #[test]
    fn writing_a_file_creates_missing_folders() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("new/dir/file.txt");

        write_text_file(&acp::WriteTextFileRequest::new("s", path.clone(), "hi")).unwrap();

        assert_eq!(std::fs::read_to_string(path).unwrap(), "hi");
    }

    fn thread_in(threads_dir: &Path) -> AgentThread {
        AgentThread::new(
            new_record(),
            None,
            threads_dir.to_path_buf(),
            HashMap::new(),
            threads_dir.to_path_buf(),
        )
    }

    #[test]
    fn a_thread_being_deleted_writes_no_file() {
        let dir = tempfile::tempdir().unwrap();
        let mut thread = thread_in(dir.path());
        thread.deleting = true;

        thread.save();

        assert!(load_threads(dir.path()).unwrap().is_empty());
    }

    #[test]
    fn the_thread_env_is_set_over_the_task_env() {
        let config = AgentConfig {
            name: "sh".to_string(),
            title: "sh".to_string(),
            command: "sh".to_string(),
            args: vec![
                "-c".to_string(),
                "printf '%s %s' \"$RCS_TASK\" \"$RCS_SHARED\"".to_string(),
            ],
            env: HashMap::new(),
            max_sessions: 0,
        };
        let task_env = HashMap::from([
            ("RCS_TASK".to_string(), "task".to_string()),
            ("RCS_SHARED".to_string(), "task".to_string()),
        ]);
        let extra_env = HashMap::from([("RCS_SHARED".to_string(), "thread".to_string())]);

        let mut process =
            spawn_agent(&config, &std::env::temp_dir(), &task_env, &extra_env).unwrap();
        let stdout = process.child.stdout.take().unwrap();
        let line = futures::executor::block_on(BufReader::new(stdout).lines().next())
            .unwrap()
            .unwrap();

        assert_eq!(line, "task thread");
    }

    fn configs_sent(reports: &mut Reports) -> Vec<(String, String)> {
        std::iter::from_fn(|| reports.configs.try_recv().ok()).collect()
    }

    fn shown(record: &ThreadRecord, kind: SettingKind) -> (String, Vec<String>) {
        let setting = &record.settings[&kind];
        let values = setting
            .choices
            .iter()
            .map(|choice| choice.value.clone())
            .collect();
        (setting.current.clone(), values)
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(ToString::to_string).collect()
    }

    fn started_thread(
        resume: Option<&'static str>,
        model: Option<&'static str>,
        effort: Option<&'static str>,
    ) -> (AgentThread, tempfile::TempDir, Reports) {
        let dir = tempfile::tempdir().unwrap();
        let mut thread = thread_in(dir.path());
        let (agent, reports) = fake_agent(Load::Works);
        let events = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async move |connection, events, mut incoming| {
                start_session(
                    &connection,
                    Path::new("/repo"),
                    resume.map(ToString::to_string),
                    model,
                    effort,
                    &events,
                )
                .await
                .unwrap();
                std::iter::from_fn(|| incoming.try_recv().ok()).collect::<Vec<_>>()
            },
        );
        for event in events {
            thread.receive(event);
        }
        (thread, dir, reports)
    }

    #[test]
    fn a_new_session_reports_its_model_and_effort_lists() {
        let (thread, _dir, _reports) = started_thread(None, None, None);

        assert_eq!(
            shown(&thread.record, SettingKind::Model),
            (
                "default".to_string(),
                strings(&["default", "opus", "sonnet[1m]", "claude-fable-5"])
            )
        );
        assert_eq!(
            shown(&thread.record, SettingKind::Effort),
            ("high".to_string(), strings(&["low", "high"]))
        );
    }

    #[test]
    fn a_probe_of_an_agent_that_never_answers_ends_at_the_deadline() {
        let silent = Agent.v1().on_receive_request(
            async move |request: acp::InitializeRequest, responder, _connection| {
                futures::future::pending::<()>().await;
                responder.respond(acp::InitializeResponse::new(request.protocol_version))
            },
            agent_client_protocol::on_receive_request!(),
        );

        let probed = futures::executor::block_on(probe_over(
            silent,
            Path::new("/repo"),
            futures::future::ready(()),
        ));

        assert!(probed.is_none());
    }

    #[test]
    fn a_probe_reports_the_lists_and_defaults_of_a_new_session() {
        let (agent, mut reports) = fake_agent(Load::Works);

        let settings = futures::executor::block_on(probe_over(
            agent,
            Path::new("/repo"),
            futures::future::pending(),
        ))
        .unwrap()
        .unwrap();

        let mut record = new_record();
        record.settings = settings;
        assert_eq!(
            shown(&record, SettingKind::Model),
            (
                "default".to_string(),
                strings(&["default", "opus", "sonnet[1m]", "claude-fable-5"])
            )
        );
        assert_eq!(
            shown(&record, SettingKind::Effort),
            ("high".to_string(), strings(&["low", "high"]))
        );
        assert!(configs_sent(&mut reports).is_empty());
    }

    #[test]
    fn a_loaded_session_reports_the_lists_after_the_requested_model() {
        let (thread, _dir, _reports) = started_thread(Some("saved"), Some("opus"), None);

        assert_eq!(shown(&thread.record, SettingKind::Model).0, "opus");
        assert_eq!(
            shown(&thread.record, SettingKind::Effort),
            ("high".to_string(), strings(&["low", "high", "max"]))
        );
    }

    #[test]
    fn a_new_session_gets_the_requested_model() {
        let (agent, mut reports) = fake_agent(Load::Unsupported);
        run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, _| {
                start_session(
                    &connection,
                    Path::new("/repo"),
                    None,
                    Some("Opus"),
                    None,
                    &events,
                )
                .await
                .unwrap();
            },
        );

        assert_eq!(
            configs_sent(&mut reports),
            [("model".to_string(), "opus".to_string())]
        );
    }

    #[test]
    fn a_loaded_session_gets_the_requested_model() {
        let (agent, mut reports) = fake_agent(Load::Works);
        let session_id = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, _| {
                start_session(
                    &connection,
                    Path::new("/repo"),
                    Some("saved".to_string()),
                    Some("fable"),
                    None,
                    &events,
                )
                .await
                .unwrap()
                .to_string()
            },
        );

        assert_eq!(session_id, "saved");
        assert_eq!(
            configs_sent(&mut reports),
            [("model".to_string(), "claude-fable-5".to_string())]
        );
    }

    #[test]
    fn an_unknown_model_keeps_the_agent_default_and_the_session_starts() {
        let (agent, mut reports) = fake_agent(Load::Unsupported);
        let session_id = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, _| {
                start_session(
                    &connection,
                    Path::new("/repo"),
                    None,
                    Some("gpt"),
                    None,
                    &events,
                )
                .await
                .unwrap()
                .to_string()
            },
        );

        assert_eq!(session_id, "new-session");
        assert!(configs_sent(&mut reports).is_empty());
    }

    #[test]
    fn an_effort_the_agent_does_not_offer_is_skipped_and_the_session_starts() {
        let (thread, _dir, mut reports) = started_thread(None, None, Some("max"));

        assert!(configs_sent(&mut reports).is_empty());
        assert_eq!(thread.record.settings[&SettingKind::Effort].current, "high");
    }

    #[test]
    fn the_effort_is_set_after_the_model_that_offers_it() {
        let (thread, _dir, mut reports) = started_thread(None, Some("opus"), Some("max"));

        assert_eq!(
            configs_sent(&mut reports),
            [
                ("model".to_string(), "opus".to_string()),
                ("effort".to_string(), "max".to_string())
            ]
        );
        assert_eq!(thread.record.settings[&SettingKind::Effort].current, "max");
    }

    pub(crate) fn go_live_with_fake_agent(
        thread: &gpui_kit::Entity<AgentThread>,
        cx: &mut gpui_kit::TestAppContext,
    ) {
        let (agent, _reports) = fake_agent(Load::Unsupported);
        let (events, mut incoming) = mpsc::unbounded();
        let (connected_tx, connected_rx) = oneshot::channel();
        cx.foreground_executor()
            .spawn(run_client(agent, Vec::new(), events.clone(), connected_tx))
            .detach();
        let thread = thread.downgrade();
        cx.spawn(async move |mut cx| {
            let connection = connected_rx.await.unwrap();
            let session_id =
                start_session(&connection, Path::new("/repo"), None, None, None, &events)
                    .await
                    .unwrap();
            thread
                .update(&mut cx, |thread, cx| {
                    while let Ok(event) = incoming.try_recv() {
                        thread.handle_event(event, cx);
                    }
                    thread.live = Some(Live {
                        connection,
                        session_id,
                        process: GroupProcess::spawn(std::process::Command::new("cat")).unwrap(),
                        _io: Task::ready(()),
                    });
                    thread.changed(cx);
                })
                .unwrap();
        })
        .detach();
    }

    fn with_live<T: 'static>(
        mut thread: AgentThread,
        act: impl AsyncFnOnce(&mut AgentThread) -> T + 'static,
    ) -> (AgentThread, T, Reports) {
        let (agent, reports) = fake_agent(Load::Unsupported);
        let (thread, value) = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async move |connection, events, _| {
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                let process = GroupProcess::spawn(std::process::Command::new("cat")).unwrap();
                thread.live = Some(Live {
                    connection,
                    session_id,
                    process,
                    _io: Task::ready(()),
                });
                let value = act(&mut thread).await;
                thread.live = None;
                (thread, value)
            },
        );
        (thread, value, reports)
    }

    async fn pick(thread: &mut AgentThread, kind: SettingKind, value: &str) -> bool {
        match thread.pick_setting(kind, value.to_string()) {
            Pick::Accepted => true,
            Pick::Held => false,
            Pick::Ask(connection, request) => {
                let answer = change_setting(&connection, *request).await;
                thread.settle_setting(kind, value.to_string(), answer)
            }
        }
    }

    #[test]
    fn picking_a_value_on_a_running_thread_sends_it_and_shows_it() {
        let (thread, _dir, _) = started_thread(None, None, None);

        let (thread, accepted, mut reports) =
            with_live(thread, async |thread: &mut AgentThread| {
                pick(thread, SettingKind::Effort, "low").await
            });

        assert!(accepted);
        assert_eq!(thread.record.requested_effort.as_deref(), Some("low"));
        assert_eq!(thread.record.settings[&SettingKind::Effort].current, "low");
        assert_eq!(
            configs_sent(&mut reports),
            [("effort".to_string(), "low".to_string())]
        );
    }

    #[test]
    fn a_pick_the_running_agent_refuses_is_not_requested_or_accepted() {
        let (thread, _dir, _) = started_thread(None, None, None);

        let (thread, (asked, accepted), _) = with_live(thread, async |thread: &mut AgentThread| {
            let asked = matches!(
                thread.pick_setting(SettingKind::Effort, "low".to_string()),
                Pick::Ask(..)
            ) && thread.record.requested_effort.is_none();
            let accepted = thread.settle_setting(SettingKind::Effort, "low".to_string(), None);
            (asked, accepted)
        });

        assert!(asked);
        assert!(!accepted);
        assert_eq!(thread.record.requested_effort, None);
        assert_eq!(thread.record.settings[&SettingKind::Effort].current, "high");
    }

    #[test]
    fn picking_another_model_on_a_running_thread_replaces_the_effort_list() {
        let (thread, _dir, _) = started_thread(None, Some("opus"), None);
        assert_eq!(
            shown(&thread.record, SettingKind::Effort).1,
            strings(&["low", "high", "max"])
        );

        let (thread, accepted, _) = with_live(thread, async |thread: &mut AgentThread| {
            pick(thread, SettingKind::Model, "sonnet[1m]").await
        });

        assert!(accepted);
        assert_eq!(shown(&thread.record, SettingKind::Model).0, "sonnet[1m]");
        assert_eq!(
            shown(&thread.record, SettingKind::Effort).1,
            strings(&["low", "high"])
        );
    }

    fn picked_while_starting(kind: SettingKind, value: &str) -> AgentThread {
        let (mut thread, _dir, _) = started_thread(None, None, None);
        thread.connecting = true;

        assert!(matches!(
            thread.pick_setting(kind, value.to_string()),
            Pick::Held
        ));
        thread
    }

    #[test]
    fn a_pick_while_the_agent_starts_is_held_and_not_yet_requested() {
        let thread = picked_while_starting(SettingKind::Effort, "low");

        assert_eq!(thread.record.requested_effort, None);
        assert_eq!(thread.record.settings[&SettingKind::Effort].current, "low");
        assert_eq!(
            thread.held_picks,
            BTreeMap::from([(SettingKind::Effort, "low".to_string())])
        );
    }

    #[test]
    fn a_pick_while_the_agent_starts_is_sent_once_the_session_is_up() {
        let thread = picked_while_starting(SettingKind::Effort, "low");

        let (thread, accepted, mut reports) =
            with_live(thread, async |thread: &mut AgentThread| {
                let mut accepted = Vec::new();
                for (kind, value) in thread.finish_connecting() {
                    accepted.push(pick(thread, kind, &value).await);
                }
                accepted
            });

        assert_eq!(accepted, [true]);
        assert_eq!(
            configs_sent(&mut reports),
            [("effort".to_string(), "low".to_string())]
        );
        assert_eq!(thread.record.requested_effort.as_deref(), Some("low"));
        assert_eq!(thread.record.settings[&SettingKind::Effort].current, "low");
    }

    #[test]
    fn a_pick_while_the_agent_starts_that_it_refuses_is_not_requested_or_accepted() {
        let thread = picked_while_starting(SettingKind::Effort, "low");

        let (thread, accepted, _) = with_live(thread, async |thread: &mut AgentThread| {
            let mut accepted = Vec::new();
            for (kind, value) in thread.finish_connecting() {
                let Pick::Ask(..) = thread.pick_setting(kind, value.clone()) else {
                    panic!("expected the pick to be sent to the agent");
                };
                accepted.push(thread.settle_setting(kind, value, None));
            }
            accepted
        });

        assert_eq!(accepted, [false]);
        assert_eq!(thread.record.requested_effort, None);
    }

    #[test]
    fn a_pick_while_a_start_fails_is_kept_for_the_next_start() {
        let mut thread = picked_while_starting(SettingKind::Effort, "low");

        let held = thread.finish_connecting();
        let accepted: Vec<bool> = held
            .into_iter()
            .map(|(kind, value)| matches!(thread.pick_setting(kind, value), Pick::Accepted))
            .collect();

        assert_eq!(accepted, [true]);
        assert_eq!(thread.record.requested_effort.as_deref(), Some("low"));
        assert!(thread.held_picks.is_empty());
    }

    fn picked_on_a_stopped_thread(
        kind: SettingKind,
        value: &str,
    ) -> (ThreadRecord, Vec<(String, String)>) {
        let (mut thread, _dir, _) = started_thread(None, None, None);

        assert!(matches!(
            thread.pick_setting(kind, value.to_string()),
            Pick::Accepted
        ));

        let (agent, mut reports) = fake_agent(Load::Unsupported);
        let record = thread.record.clone();
        run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async move |connection, events, _| {
                let (model, effort) = requested(&record);
                start_session(
                    &connection,
                    Path::new("/repo"),
                    None,
                    model,
                    effort,
                    &events,
                )
                .await
                .unwrap();
            },
        );
        (thread.record, configs_sent(&mut reports))
    }

    #[test]
    fn an_effort_picked_on_a_stopped_thread_is_kept_and_sent_at_the_next_start() {
        let (record, sent) = picked_on_a_stopped_thread(SettingKind::Effort, "low");

        assert_eq!(record.requested_effort.as_deref(), Some("low"));
        assert_eq!(record.settings[&SettingKind::Effort].current, "low");
        assert_eq!(sent, [("effort".to_string(), "low".to_string())]);
    }

    #[test]
    fn a_model_picked_on_a_stopped_thread_is_kept_and_sent_at_the_next_start() {
        let (record, sent) = picked_on_a_stopped_thread(SettingKind::Model, "opus");

        assert_eq!(record.requested_model.as_deref(), Some("opus"));
        assert_eq!(record.settings[&SettingKind::Model].current, "opus");
        assert_eq!(sent, [("model".to_string(), "opus".to_string())]);
    }

    #[test]
    fn a_pick_on_a_stopped_thread_without_that_setting_is_still_requested() {
        let dir = tempfile::tempdir().unwrap();
        let mut thread = thread_in(dir.path());

        assert!(matches!(
            thread.pick_setting(SettingKind::Model, "opus".to_string()),
            Pick::Accepted
        ));

        assert_eq!(thread.record.requested_model.as_deref(), Some("opus"));
        assert!(thread.record.settings.is_empty());
    }

    #[test]
    fn a_resume_without_settings_keeps_the_last_known_lists() {
        let (mut thread, _dir, _) = started_thread(None, None, None);
        let known = thread.record.settings.clone();
        let (agent, _reports) = fake_agent(Load::WorksWithoutSettings);

        let events = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async |connection, events, mut incoming| {
                start_session(
                    &connection,
                    Path::new("/repo"),
                    Some("saved".to_string()),
                    None,
                    None,
                    &events,
                )
                .await
                .unwrap();
                std::iter::from_fn(|| incoming.try_recv().ok()).collect::<Vec<_>>()
            },
        );
        for event in events {
            thread.receive(event);
        }

        assert!(!known.is_empty());
        assert_eq!(thread.record.settings, known);
    }

    #[test]
    fn a_model_matches_a_value_or_name_ignoring_case_then_a_word_of_it() {
        let options = [model_option()];
        let cases = [
            ("OPUS", Some("opus")),
            ("default", Some("default")),
            ("fable 5", Some("claude-fable-5")),
            ("fable", Some("claude-fable-5")),
            ("sonnet", Some("sonnet[1m]")),
            ("son", None),
            ("gpt", None),
        ];
        for (requested, expected) in cases {
            let chosen = setting_choice(&options, SettingKind::Model, requested);
            assert_eq!(
                chosen
                    .as_ref()
                    .map(|(_, value)| value.to_string())
                    .as_deref(),
                expected,
                "{requested}"
            );
        }
    }

    #[test]
    fn the_model_option_is_found_by_category_or_by_its_id() {
        let by_category = acp::SessionConfigOption::select("llm", "LLM", "opus", model_values())
            .category(acp::SessionConfigOptionCategory::Model);
        let by_id = acp::SessionConfigOption::select("model", "Model", "opus", model_values());
        let other = acp::SessionConfigOption::select("mode", "Mode", "opus", model_values())
            .category(acp::SessionConfigOptionCategory::Mode);

        let chosen_id = |options: &[acp::SessionConfigOption]| {
            setting_choice(options, SettingKind::Model, "opus").map(|(id, _)| id)
        };

        assert_eq!(
            chosen_id(&[other.clone(), by_category]).as_deref(),
            Some("llm")
        );
        assert_eq!(chosen_id(&[other.clone(), by_id]).as_deref(), Some("model"));
        assert_eq!(chosen_id(&[other]), None);
    }

    #[test]
    fn a_read_inside_an_allowed_path_needs_no_prompt() {
        let wt = worktree();
        let path = wt.allowed.join("notes.md");
        let (agent, mut reports) = fake_agent(Load::Unsupported);
        let roots = file_roots(wt.root.clone(), std::slice::from_ref(&wt.allowed));
        let asked = run_with_agent(
            agent,
            &roots,
            async move |connection, events, mut incoming| {
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                let text = format!("read {}", path.display());
                prompt(&connection, session_id, text).await.unwrap();
                std::iter::from_fn(|| incoming.try_recv().ok())
                    .any(|event| matches!(event, AgentEvent::FileAccess(_)))
            },
        );

        assert!(!asked);
        assert_eq!(
            reports.reads.try_recv().ok(),
            Some(Ok("allowed".to_string()))
        );
    }

    #[test]
    fn allowed_paths_resolve_like_the_worktree() {
        let wt = worktree();
        let dir = tempfile::tempdir().unwrap();
        let unresolved = dir.path().join("..").join(dir.path().file_name().unwrap());
        let resolved = dir.path().canonicalize().unwrap();

        let roots = file_roots(
            wt.root.clone(),
            &[wt.allowed.clone(), unresolved, PathBuf::from("relative")],
        );

        assert_eq!(
            roots,
            [wt.root.clone(), wt.allowed.clone(), resolved.clone()]
        );
        assert!(is_inside(&roots, &wt.allowed.join("notes.md")));
        assert!(is_inside(&roots, &resolved.join("new.txt")));
        assert!(!is_inside(&roots, &wt.allowed.join("link.txt")));
        assert!(!is_inside(&roots, &wt.outside));
    }

    #[test]
    fn a_file_root_allows_only_that_file_even_before_it_exists() {
        let wt = worktree();
        let dir = tempfile::tempdir().unwrap();
        let plan = dir.path().join("plan.md");
        let review = dir.path().join("review.json");
        std::fs::write(&plan, "").unwrap();

        let roots = file_roots(wt.root.clone(), &[plan.clone(), review.clone()]);

        assert!(is_inside(&roots, &plan));
        assert!(is_inside(&roots, &review));
        assert!(!is_inside(&roots, &dir.path().join("other.md")));
    }

    #[test]
    fn a_queued_first_prompt_is_sent_once_its_slot_frees() {
        let dir = tempfile::tempdir().unwrap();
        let mut queue = SlotQueue::default();
        let running = ThreadId::new();
        let mut thread = thread_in(dir.path());
        assert!(queue.try_start("claude", running, 1));

        assert!(thread.queue_prompt("first".to_string()));
        assert!(!queue.try_start("claude", thread.record.id, 1));
        assert_eq!(thread.record.status, ThreadStatus::Queued);
        assert!(!thread.queue_prompt("second".to_string()));

        assert_eq!(queue.finish("claude", running), Some(thread.record.id));
        let text = thread.take_prompt().unwrap();
        assert_eq!(thread.record.status, ThreadStatus::Working);
        assert_eq!(thread.take_prompt(), None);

        let (agent, mut reports) = fake_agent(Load::Unsupported);
        run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async move |connection, events, _| {
                let session_id =
                    start_session(&connection, Path::new("/repo"), None, None, None, &events)
                        .await
                        .unwrap();
                prompt(&connection, session_id, text).await.unwrap();
            },
        );

        let sent: Vec<String> = std::iter::from_fn(|| reports.prompts.try_recv().ok()).collect();
        assert_eq!(sent, ["first"]);
    }

    #[test]
    fn a_replay_ends_no_turn_and_the_prompt_response_ends_it() {
        let dir = tempfile::tempdir().unwrap();
        let mut thread = thread_in(dir.path());
        thread.record.session_id = Some("saved".to_string());
        thread.queue_prompt("hi".to_string());
        let text = thread.take_prompt().unwrap();
        let (agent, _reports) = fake_agent(Load::Works);

        let (replayed, response, streamed) = run_with_agent(
            agent,
            &[PathBuf::from("/repo")],
            async move |connection, events, mut incoming| {
                let session_id = start_session(
                    &connection,
                    Path::new("/repo"),
                    Some("saved".to_string()),
                    None,
                    None,
                    &events,
                )
                .await
                .unwrap();
                let mut replayed = Vec::new();
                while let Ok(event) = incoming.try_recv() {
                    let finished = matches!(event, AgentEvent::ReplayFinished);
                    replayed.push(event);
                    if finished {
                        break;
                    }
                }
                let response = prompt(&connection, session_id, text).await;
                let streamed: Vec<AgentEvent> =
                    std::iter::from_fn(|| incoming.try_recv().ok()).collect();
                (replayed, response, streamed)
            },
        );
        for event in replayed {
            assert!(matches!(thread.receive(event), Received::Nothing));
        }

        assert_eq!(thread.record.status, ThreadStatus::Working);
        assert_eq!(
            thread.record.entries,
            [Entry::User {
                text: "hi".to_string()
            }]
        );

        for event in streamed {
            thread.receive(event);
        }
        thread.settle_turn(response.map_err(|error| error.to_string()));

        assert_eq!(thread.record.status, ThreadStatus::Done);
        assert_eq!(thread.record.entries.len(), 2);
    }
}
