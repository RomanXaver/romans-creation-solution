use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;

use agent_client_protocol::v1::schema as acp;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::model::{TaskId, unix_now};

const MODEL_META_KEY: &str = "_claude/model";
const MODEL_CONFIG_ID: &str = "model";
const EFFORT_CONFIG_ID: &str = "effort";

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct ThreadId(pub Uuid);

impl ThreadId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }
}

impl Default for ThreadId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ThreadRecord {
    pub id: ThreadId,
    pub task_id: TaskId,
    pub agent: String,
    pub title: String,
    pub session_id: Option<String>,
    pub entries: Vec<Entry>,
    pub status: ThreadStatus,
    pub seen: bool,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub context: Option<ContextUsage>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub requested_model: Option<String>,
    #[serde(default)]
    pub extra_env: HashMap<String, String>,
    #[serde(default)]
    pub allowed_paths: Vec<PathBuf>,
    #[serde(default)]
    pub settings: BTreeMap<SettingKind, SessionSetting>,
    #[serde(default)]
    pub requested_effort: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ThreadOptions {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub env: HashMap<String, String>,
    pub first_prompt: Option<String>,
    pub title: Option<String>,
    pub allowed_paths: Vec<PathBuf>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[serde(rename_all = "snake_case")]
pub enum SettingKind {
    Model,
    Effort,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SettingChoice {
    pub value: String,
    pub name: String,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq, Eq)]
pub struct SessionSetting {
    pub config_id: String,
    pub current: String,
    pub choices: Vec<SettingChoice>,
}

impl SessionSetting {
    pub fn current_name(&self) -> &str {
        self.choices
            .iter()
            .find(|choice| choice.value == self.current)
            .map_or(&self.current, |choice| &choice.name)
    }
}

pub fn with_picks(
    settings: BTreeMap<SettingKind, SessionSetting>,
    model: Option<&str>,
    effort: Option<&str>,
) -> BTreeMap<SettingKind, SessionSetting> {
    settings
        .into_iter()
        .map(|(kind, setting)| {
            let pick = match kind {
                SettingKind::Model => model,
                SettingKind::Effort => effort,
            };
            let current = pick.map_or(setting.current, ToString::to_string);
            (kind, SessionSetting { current, ..setting })
        })
        .collect()
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub struct ContextUsage {
    pub used: u64,
    pub size: u64,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Entry {
    User { text: String },
    Assistant { chunks: Vec<Chunk> },
    ToolCall(ToolCallEntry),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum Chunk {
    Message(String),
    Thought(String),
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct ToolCallEntry {
    pub id: String,
    pub title: String,
    pub kind: ToolKind,
    pub status: ToolStatus,
    pub content: Vec<ToolContent>,
    pub permission: Option<PermissionPrompt>,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum ToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    #[serde(other)]
    Other,
}

impl ToolKind {
    pub fn label(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Edit => "edit",
            Self::Delete => "delete",
            Self::Move => "move",
            Self::Search => "search",
            Self::Execute => "execute",
            Self::Think => "think",
            Self::Fetch => "fetch",
            Self::Other => "other",
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolStatus {
    Pending,
    InProgress,
    Completed,
    Failed,
    Rejected,
    Canceled,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PermissionPrompt {
    pub options: Vec<PermissionChoice>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub struct PermissionChoice {
    pub id: String,
    pub label: String,
    pub kind: PermissionKind,
}

#[derive(Serialize, Deserialize, Clone, Copy, Debug, PartialEq, Eq)]
pub enum PermissionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ToolContent {
    Text(String),
    Diff {
        path: PathBuf,
        old_text: Option<String>,
        new_text: String,
    },
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
pub enum ThreadStatus {
    Idle,
    Queued,
    Working,
    WaitingForInput,
    Done,
    Failed(String),
}

impl ThreadRecord {
    pub fn new(task_id: TaskId, agent: String, title: String) -> Self {
        Self {
            id: ThreadId::new(),
            task_id,
            agent,
            title,
            session_id: None,
            entries: Vec::new(),
            status: ThreadStatus::Idle,
            seen: true,
            created_at: unix_now(),
            context: None,
            model: None,
            requested_model: None,
            extra_env: HashMap::new(),
            allowed_paths: Vec::new(),
            settings: BTreeMap::new(),
            requested_effort: None,
        }
    }

    pub fn is_busy(&self) -> bool {
        matches!(
            self.status,
            ThreadStatus::Queued | ThreadStatus::Working | ThreadStatus::WaitingForInput
        )
    }

    pub fn tool_call(&self, id: &str) -> Option<&ToolCallEntry> {
        self.entries.iter().find_map(|entry| match entry {
            Entry::ToolCall(call) if call.id == id => Some(call),
            _ => None,
        })
    }

    fn tool_call_mut(&mut self, id: &str) -> Option<&mut ToolCallEntry> {
        self.entries.iter_mut().find_map(|entry| match entry {
            Entry::ToolCall(call) if call.id == id => Some(call),
            _ => None,
        })
    }

    fn tool_calls_mut(&mut self) -> impl Iterator<Item = &mut ToolCallEntry> {
        self.entries.iter_mut().filter_map(|entry| match entry {
            Entry::ToolCall(call) => Some(call),
            _ => None,
        })
    }

    pub fn request_permission(
        &mut self,
        tool_call: acp::ToolCallUpdate,
        options: Vec<acp::PermissionOption>,
    ) {
        let id = tool_call.tool_call_id.to_string();
        upsert_tool_call(self, tool_call);
        let options = options.into_iter().filter_map(permission_choice).collect();
        if let Some(call) = self.tool_call_mut(&id) {
            call.permission = Some(PermissionPrompt { options });
        }
        self.status = ThreadStatus::WaitingForInput;
    }

    pub fn answer_permission(&mut self, tool_call_id: &str, option_id: &str) -> bool {
        let Some(call) = self.tool_call_mut(tool_call_id) else {
            return false;
        };
        let Some(kind) = call.permission.as_ref().and_then(|prompt| {
            prompt
                .options
                .iter()
                .find(|choice| choice.id == option_id)
                .map(|choice| choice.kind)
        }) else {
            return false;
        };
        call.permission = None;
        call.status = match kind {
            PermissionKind::AllowOnce | PermissionKind::AllowAlways => ToolStatus::InProgress,
            PermissionKind::RejectOnce | PermissionKind::RejectAlways => ToolStatus::Rejected,
        };
        if !self.tool_calls_mut().any(|call| call.permission.is_some()) {
            self.status = ThreadStatus::Working;
        }
        true
    }

    pub fn cancel_turn(&mut self) {
        self.close_open_tool_calls();
        self.status = ThreadStatus::Working;
    }

    pub fn interrupt(&mut self) {
        self.close_open_tool_calls();
        self.status = ThreadStatus::Idle;
    }

    fn close_open_tool_calls(&mut self) {
        for call in self.tool_calls_mut() {
            call.permission = None;
            if matches!(call.status, ToolStatus::Pending | ToolStatus::InProgress) {
                call.status = ToolStatus::Canceled;
            }
        }
    }

    pub fn finish_turn(&mut self, stop_reason: acp::StopReason) {
        if stop_reason == acp::StopReason::Cancelled {
            self.status = ThreadStatus::Idle;
            return;
        }
        self.status = ThreadStatus::Done;
        self.seen = false;
    }

    pub fn fail_turn(&mut self, message: String) {
        self.close_open_tool_calls();
        self.status = ThreadStatus::Failed(message);
    }
}

pub fn apply_update(record: &mut ThreadRecord, update: acp::SessionUpdate) {
    match update {
        acp::SessionUpdate::AgentMessageChunk(chunk) => {
            if let Some(text) = block_text(chunk.content) {
                append_chunk(record, Chunk::Message(text));
            }
        }
        acp::SessionUpdate::AgentThoughtChunk(chunk) => {
            if let Some(text) = block_text(chunk.content) {
                append_chunk(record, Chunk::Thought(text));
            }
        }
        acp::SessionUpdate::ToolCall(call) => upsert_tool_call(record, call.into()),
        acp::SessionUpdate::ToolCallUpdate(update) => upsert_tool_call(record, update),
        acp::SessionUpdate::UsageUpdate(usage) => {
            record.context = Some(ContextUsage {
                used: usage.used,
                size: usage.size,
            });
            if let Some(model) = usage
                .meta
                .as_ref()
                .and_then(|meta| meta.get(MODEL_META_KEY))
                .and_then(|model| model.as_str())
            {
                record.model = Some(model.to_string());
            }
        }
        acp::SessionUpdate::ConfigOptionUpdate(update) => {
            record.settings = session_settings(&update.config_options);
        }
        _ => {}
    }
}

pub fn session_settings(
    options: &[acp::SessionConfigOption],
) -> BTreeMap<SettingKind, SessionSetting> {
    options
        .iter()
        .filter_map(|option| {
            let kind = setting_kind(option)?;
            let acp::SessionConfigKind::Select(select) = &option.kind else {
                return None;
            };
            let choices = select_values(select)
                .into_iter()
                .map(|value| SettingChoice {
                    value: value.value.to_string(),
                    name: value.name.clone(),
                })
                .collect();
            let setting = SessionSetting {
                config_id: option.id.to_string(),
                current: select.current_value.to_string(),
                choices,
            };
            Some((kind, setting))
        })
        .collect()
}

fn setting_kind(option: &acp::SessionConfigOption) -> Option<SettingKind> {
    match (&option.category, &*option.id.0) {
        (Some(acp::SessionConfigOptionCategory::Model), _) | (_, MODEL_CONFIG_ID) => {
            Some(SettingKind::Model)
        }
        (Some(acp::SessionConfigOptionCategory::ThoughtLevel), _) | (_, EFFORT_CONFIG_ID) => {
            Some(SettingKind::Effort)
        }
        _ => None,
    }
}

fn select_values(select: &acp::SessionConfigSelect) -> Vec<&acp::SessionConfigSelectOption> {
    match &select.options {
        acp::SessionConfigSelectOptions::Ungrouped(values) => values.iter().collect(),
        acp::SessionConfigSelectOptions::Grouped(groups) => {
            groups.iter().flat_map(|group| &group.options).collect()
        }
        _ => Vec::new(),
    }
}

fn append_chunk(record: &mut ThreadRecord, chunk: Chunk) {
    let Some(Entry::Assistant { chunks }) = record.entries.last_mut() else {
        record.entries.push(Entry::Assistant {
            chunks: vec![chunk],
        });
        return;
    };
    match (chunks.last_mut(), chunk) {
        (Some(Chunk::Message(text)), Chunk::Message(more))
        | (Some(Chunk::Thought(text)), Chunk::Thought(more)) => text.push_str(&more),
        (_, chunk) => chunks.push(chunk),
    }
}

fn upsert_tool_call(record: &mut ThreadRecord, update: acp::ToolCallUpdate) {
    let id = update.tool_call_id.to_string();
    if let Some(call) = record.tool_call_mut(&id) {
        merge_fields(call, update.fields);
        return;
    }
    let mut call = ToolCallEntry {
        id,
        title: String::new(),
        kind: ToolKind::Other,
        status: ToolStatus::Pending,
        content: Vec::new(),
        permission: None,
    };
    merge_fields(&mut call, update.fields);
    record.entries.push(Entry::ToolCall(call));
}

fn merge_fields(call: &mut ToolCallEntry, fields: acp::ToolCallUpdateFields) {
    if let Some(title) = fields.title {
        call.title = title;
    }
    if let Some(kind) = fields.kind {
        call.kind = tool_kind(kind);
    }
    if let Some(status) = fields.status {
        call.status = tool_status(status);
    }
    if let Some(content) = fields.content {
        call.content = content.into_iter().filter_map(tool_content).collect();
    }
}

fn block_text(block: acp::ContentBlock) -> Option<String> {
    match block {
        acp::ContentBlock::Text(text) => Some(text.text),
        _ => None,
    }
}

fn tool_content(content: acp::ToolCallContent) -> Option<ToolContent> {
    match content {
        acp::ToolCallContent::Content(content) => {
            block_text(content.content).map(ToolContent::Text)
        }
        acp::ToolCallContent::Diff(diff) => Some(ToolContent::Diff {
            path: diff.path,
            old_text: diff.old_text,
            new_text: diff.new_text,
        }),
        _ => None,
    }
}

fn tool_kind(kind: acp::ToolKind) -> ToolKind {
    match kind {
        acp::ToolKind::Read => ToolKind::Read,
        acp::ToolKind::Edit => ToolKind::Edit,
        acp::ToolKind::Delete => ToolKind::Delete,
        acp::ToolKind::Move => ToolKind::Move,
        acp::ToolKind::Search => ToolKind::Search,
        acp::ToolKind::Execute => ToolKind::Execute,
        acp::ToolKind::Think => ToolKind::Think,
        acp::ToolKind::Fetch => ToolKind::Fetch,
        _ => ToolKind::Other,
    }
}

fn tool_status(status: acp::ToolCallStatus) -> ToolStatus {
    match status {
        acp::ToolCallStatus::InProgress => ToolStatus::InProgress,
        acp::ToolCallStatus::Completed => ToolStatus::Completed,
        acp::ToolCallStatus::Failed => ToolStatus::Failed,
        _ => ToolStatus::Pending,
    }
}

fn permission_choice(option: acp::PermissionOption) -> Option<PermissionChoice> {
    let kind = match option.kind {
        acp::PermissionOptionKind::AllowOnce => PermissionKind::AllowOnce,
        acp::PermissionOptionKind::AllowAlways => PermissionKind::AllowAlways,
        acp::PermissionOptionKind::RejectOnce => PermissionKind::RejectOnce,
        acp::PermissionOptionKind::RejectAlways => PermissionKind::RejectAlways,
        _ => return None,
    };
    Some(PermissionChoice {
        id: option.option_id.to_string(),
        label: option.name,
        kind,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record() -> ThreadRecord {
        ThreadRecord::new(
            TaskId::new(),
            "claude".to_string(),
            "Claude Code".to_string(),
        )
    }

    fn message(text: &str) -> acp::SessionUpdate {
        acp::SessionUpdate::AgentMessageChunk(acp::ContentChunk::new(text.into()))
    }

    fn thought(text: &str) -> acp::SessionUpdate {
        acp::SessionUpdate::AgentThoughtChunk(acp::ContentChunk::new(text.into()))
    }

    fn permission_options() -> Vec<acp::PermissionOption> {
        vec![
            acp::PermissionOption::new("allow", "Allow once", acp::PermissionOptionKind::AllowOnce),
            acp::PermissionOption::new("reject", "Reject", acp::PermissionOptionKind::RejectOnce),
        ]
    }

    fn choice(value: &'static str, name: &str) -> acp::SessionConfigSelectOption {
        acp::SessionConfigSelectOption::new(value, name)
    }

    fn setting(config_id: &str, current: &str, choices: &[(&str, &str)]) -> SessionSetting {
        SessionSetting {
            config_id: config_id.to_string(),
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

    fn model_option() -> acp::SessionConfigOption {
        acp::SessionConfigOption::select(
            "model",
            "Model",
            "opus",
            vec![choice("default", "Default"), choice("opus", "Opus")],
        )
        .category(acp::SessionConfigOptionCategory::Model)
    }

    fn effort_option() -> acp::SessionConfigOption {
        acp::SessionConfigOption::select(
            "effort",
            "Effort",
            "high",
            vec![choice("low", "Low"), choice("high", "High")],
        )
        .category(acp::SessionConfigOptionCategory::ThoughtLevel)
    }

    fn waiting_record() -> ThreadRecord {
        let mut record = record();
        record.status = ThreadStatus::Working;
        let tool_call = acp::ToolCallUpdate::new(
            "t1",
            acp::ToolCallUpdateFields::new().title("Edit main.rs".to_string()),
        );
        record.request_permission(tool_call, permission_options());
        record
    }

    #[test]
    fn consecutive_message_chunks_join_into_one_assistant_entry() {
        let mut record = record();

        apply_update(&mut record, message("Hel"));
        apply_update(&mut record, message("lo"));

        assert_eq!(
            record.entries,
            vec![Entry::Assistant {
                chunks: vec![Chunk::Message("Hello".to_string())]
            }]
        );
    }

    #[test]
    fn thoughts_become_thought_chunks_in_the_same_entry() {
        let mut record = record();

        apply_update(&mut record, thought("Let me "));
        apply_update(&mut record, thought("think"));
        apply_update(&mut record, message("Done"));

        assert_eq!(
            record.entries,
            vec![Entry::Assistant {
                chunks: vec![
                    Chunk::Thought("Let me think".to_string()),
                    Chunk::Message("Done".to_string()),
                ]
            }]
        );
    }

    #[test]
    fn a_user_entry_starts_a_new_assistant_entry() {
        let mut record = record();
        apply_update(&mut record, message("one"));
        record.entries.push(Entry::User {
            text: "next".to_string(),
        });

        apply_update(&mut record, message("two"));

        assert_eq!(record.entries.len(), 3);
        assert_eq!(
            record.entries[2],
            Entry::Assistant {
                chunks: vec![Chunk::Message("two".to_string())]
            }
        );
    }

    #[test]
    fn a_tool_call_is_inserted_and_later_updated() {
        let mut record = record();
        let call = acp::ToolCall::new("t1", "Read file")
            .kind(acp::ToolKind::Read)
            .status(acp::ToolCallStatus::Pending);

        apply_update(&mut record, acp::SessionUpdate::ToolCall(call));
        apply_update(
            &mut record,
            acp::SessionUpdate::ToolCallUpdate(acp::ToolCallUpdate::new(
                "t1",
                acp::ToolCallUpdateFields::new()
                    .status(acp::ToolCallStatus::Completed)
                    .title("Read main.rs".to_string())
                    .content(vec!["fn main() {}".into()]),
            )),
        );

        assert_eq!(
            record.entries,
            vec![Entry::ToolCall(ToolCallEntry {
                id: "t1".to_string(),
                title: "Read main.rs".to_string(),
                kind: ToolKind::Read,
                status: ToolStatus::Completed,
                content: vec![ToolContent::Text("fn main() {}".to_string())],
                permission: None,
            })]
        );
    }

    #[test]
    fn diff_content_is_kept() {
        let mut record = record();
        let diff = acp::Diff::new("/repo/main.rs", "new").old_text("old".to_string());
        let call = acp::ToolCall::new("t1", "Edit")
            .kind(acp::ToolKind::Edit)
            .content(vec![diff.into()]);

        apply_update(&mut record, acp::SessionUpdate::ToolCall(call));

        let entry = record.tool_call("t1").unwrap();
        assert_eq!(entry.kind, ToolKind::Edit);
        assert_eq!(
            entry.content,
            vec![ToolContent::Diff {
                path: PathBuf::from("/repo/main.rs"),
                old_text: Some("old".to_string()),
                new_text: "new".to_string(),
            }]
        );
    }

    #[test]
    fn tool_kinds_load_from_their_saved_names() {
        let kinds: Vec<ToolKind> =
            serde_json::from_str(r#"["read", "execute", "switch_mode", "other"]"#).unwrap();

        assert_eq!(
            kinds,
            [
                ToolKind::Read,
                ToolKind::Execute,
                ToolKind::Other,
                ToolKind::Other
            ]
        );
        assert_eq!(ToolKind::Fetch.label(), "fetch");
    }

    #[test]
    fn a_usage_update_sets_the_context_and_model() {
        let mut record = record();
        let update: acp::SessionUpdate = serde_json::from_value(serde_json::json!({
            "sessionUpdate": "usage_update",
            "used": 62000,
            "size": 200000,
            "_meta": { "_claude/model": "claude-opus-4-5-20251101" }
        }))
        .unwrap();

        apply_update(&mut record, update);

        assert_eq!(
            record.context,
            Some(ContextUsage {
                used: 62_000,
                size: 200_000
            })
        );
        assert_eq!(record.model.as_deref(), Some("claude-opus-4-5-20251101"));
    }

    #[test]
    fn a_usage_update_without_a_model_keeps_the_last_model() {
        let mut record = record();
        record.model = Some("claude-opus-4-5".to_string());

        apply_update(
            &mut record,
            acp::SessionUpdate::UsageUpdate(acp::UsageUpdate::new(1_000, 200_000)),
        );

        assert_eq!(record.model.as_deref(), Some("claude-opus-4-5"));
        assert_eq!(record.context.map(|context| context.used), Some(1_000));
    }

    #[test]
    fn a_thread_saved_before_usage_loads_without_it() {
        let mut saved = serde_json::to_value(record()).unwrap();
        let fields = saved.as_object_mut().unwrap();
        fields.remove("context");
        fields.remove("model");

        let loaded: ThreadRecord = serde_json::from_value(saved).unwrap();

        assert_eq!(loaded.context, None);
        assert_eq!(loaded.model, None);
    }

    #[test]
    fn a_thread_saved_before_thread_options_loads_without_them() {
        let mut saved = serde_json::to_value(record()).unwrap();
        let fields = saved.as_object_mut().unwrap();
        fields.remove("requested_model");
        fields.remove("extra_env");
        fields.remove("allowed_paths");

        let loaded: ThreadRecord = serde_json::from_value(saved).unwrap();

        assert_eq!(loaded.requested_model, None);
        assert!(loaded.extra_env.is_empty());
        assert!(loaded.allowed_paths.is_empty());
    }

    #[test]
    fn a_config_option_update_sets_the_model_and_effort_settings() {
        let mut record = record();

        apply_update(
            &mut record,
            acp::SessionUpdate::ConfigOptionUpdate(acp::ConfigOptionUpdate::new(vec![
                model_option(),
                effort_option(),
            ])),
        );

        assert_eq!(
            record.settings,
            BTreeMap::from([
                (
                    SettingKind::Model,
                    setting("model", "opus", &[("default", "Default"), ("opus", "Opus")])
                ),
                (
                    SettingKind::Effort,
                    setting("effort", "high", &[("low", "Low"), ("high", "High")])
                ),
            ])
        );
    }

    #[test]
    fn settings_are_found_by_category_or_by_id() {
        let by_category =
            acp::SessionConfigOption::select("llm", "LLM", "opus", vec![choice("opus", "Opus")])
                .category(acp::SessionConfigOptionCategory::Model);
        let by_id =
            acp::SessionConfigOption::select("effort", "Effort", "low", vec![choice("low", "Low")]);

        let settings = session_settings(&[by_category, by_id]);

        assert_eq!(
            settings,
            BTreeMap::from([
                (
                    SettingKind::Model,
                    setting("llm", "opus", &[("opus", "Opus")])
                ),
                (
                    SettingKind::Effort,
                    setting("effort", "low", &[("low", "Low")])
                ),
            ])
        );
    }

    #[test]
    fn settings_ignore_other_options_and_non_select_options() {
        let mode = acp::SessionConfigOption::select(
            "mode",
            "Mode",
            "default",
            vec![choice("default", "Default")],
        )
        .category(acp::SessionConfigOptionCategory::Mode);
        let ultracode = acp::SessionConfigOption::boolean("ultracode", "Ultracode", true);
        let boolean_model = acp::SessionConfigOption::boolean("model", "Model", true);

        assert!(session_settings(&[mode, ultracode, boolean_model]).is_empty());
    }

    #[test]
    fn grouped_setting_choices_are_flattened() {
        let grouped = acp::SessionConfigOption::select(
            "model",
            "Model",
            "sonnet",
            vec![
                acp::SessionConfigSelectGroup::new("big", "Big", vec![choice("opus", "Opus")]),
                acp::SessionConfigSelectGroup::new(
                    "small",
                    "Small",
                    vec![choice("sonnet", "Sonnet")],
                ),
            ],
        );

        let settings = session_settings(&[grouped]);

        assert_eq!(
            settings.get(&SettingKind::Model),
            Some(&setting(
                "model",
                "sonnet",
                &[("opus", "Opus"), ("sonnet", "Sonnet")]
            ))
        );
    }

    #[test]
    fn the_current_name_is_the_name_of_the_current_choice() {
        let known = setting("effort", "high", &[("low", "Low"), ("high", "High")]);
        let unknown = setting("effort", "max", &[("low", "Low")]);

        assert_eq!(known.current_name(), "High");
        assert_eq!(unknown.current_name(), "max");
    }

    #[test]
    fn a_thread_with_session_settings_loads_them_back() {
        let mut saved = record();
        saved.requested_effort = Some("low".to_string());
        saved.settings = BTreeMap::from([
            (
                SettingKind::Model,
                setting("model", "opus", &[("default", "Default"), ("opus", "Opus")]),
            ),
            (
                SettingKind::Effort,
                setting("effort", "low", &[("low", "Low"), ("high", "High")]),
            ),
        ]);

        let loaded: ThreadRecord =
            serde_json::from_str(&serde_json::to_string(&saved).unwrap()).unwrap();

        assert_eq!(loaded, saved);
    }

    #[test]
    fn a_thread_saved_before_session_settings_loads_without_them() {
        let mut saved = serde_json::to_value(record()).unwrap();
        let fields = saved.as_object_mut().unwrap();
        fields.remove("settings");
        fields.remove("requested_effort");

        let loaded: ThreadRecord = serde_json::from_value(saved).unwrap();

        assert!(loaded.settings.is_empty());
        assert_eq!(loaded.requested_effort, None);
    }

    #[test]
    fn other_updates_are_ignored() {
        let mut record = record();

        apply_update(
            &mut record,
            acp::SessionUpdate::UserMessageChunk(acp::ContentChunk::new("hi".into())),
        );

        assert!(record.entries.is_empty());
    }

    #[test]
    fn a_permission_request_waits_for_input_with_the_options() {
        let record = waiting_record();

        assert_eq!(record.status, ThreadStatus::WaitingForInput);
        let entry = record.tool_call("t1").unwrap();
        assert_eq!(entry.title, "Edit main.rs");
        assert_eq!(
            entry.permission,
            Some(PermissionPrompt {
                options: vec![
                    PermissionChoice {
                        id: "allow".to_string(),
                        label: "Allow once".to_string(),
                        kind: PermissionKind::AllowOnce,
                    },
                    PermissionChoice {
                        id: "reject".to_string(),
                        label: "Reject".to_string(),
                        kind: PermissionKind::RejectOnce,
                    },
                ]
            })
        );
    }

    #[test]
    fn allowing_clears_the_prompt_and_resumes_work() {
        let mut record = waiting_record();

        assert!(record.answer_permission("t1", "allow"));

        assert_eq!(record.status, ThreadStatus::Working);
        let entry = record.tool_call("t1").unwrap();
        assert_eq!(entry.permission, None);
        assert_eq!(entry.status, ToolStatus::InProgress);
    }

    #[test]
    fn rejecting_marks_the_tool_call_rejected() {
        let mut record = waiting_record();

        assert!(record.answer_permission("t1", "reject"));

        assert_eq!(record.tool_call("t1").unwrap().status, ToolStatus::Rejected);
    }

    #[test]
    fn an_unknown_option_is_not_an_answer() {
        let mut record = waiting_record();

        assert!(!record.answer_permission("t1", "maybe"));

        assert_eq!(record.status, ThreadStatus::WaitingForInput);
    }

    #[test]
    fn a_failed_turn_closes_open_prompts() {
        let mut record = waiting_record();

        record.fail_turn("gone".to_string());

        assert_eq!(record.status, ThreadStatus::Failed("gone".to_string()));
        assert_eq!(record.tool_call("t1").unwrap().permission, None);
    }

    #[test]
    fn a_finished_turn_is_done_and_unseen() {
        let mut record = record();
        record.status = ThreadStatus::Working;

        record.finish_turn(acp::StopReason::EndTurn);

        assert_eq!(record.status, ThreadStatus::Done);
        assert!(!record.seen);
    }

    #[test]
    fn a_cancelled_turn_goes_back_to_idle() {
        let mut record = waiting_record();

        record.cancel_turn();
        record.finish_turn(acp::StopReason::Cancelled);

        assert_eq!(record.status, ThreadStatus::Idle);
        let entry = record.tool_call("t1").unwrap();
        assert_eq!(entry.status, ToolStatus::Canceled);
        assert_eq!(entry.permission, None);
    }
}
