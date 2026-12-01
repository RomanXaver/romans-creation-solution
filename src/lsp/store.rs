use std::collections::HashMap;
use std::ffi::OsString;
use std::future::Future;
use std::os::unix::fs::PermissionsExt as _;
use std::path::{Path, PathBuf};
use std::pin::pin;
use std::rc::Rc;
use std::time::Duration;

use anyhow::{Result, anyhow};
use futures::StreamExt as _;
use futures::future::Either;
use gpui_kit::component::Rope;
use gpui_kit::component::input::{
    CompletionProvider, DefinitionProvider, HoverProvider, RopeExt as _,
};
use gpui_kit::{App, AppContext as _, Context, Entity, EventEmitter, Task, WeakEntity, Window};
use lsp_types::notification::{DidOpenTextDocument, DidSaveTextDocument, Initialized};
use lsp_types::request::{Completion, GotoDefinition, HoverRequest, Initialize};
use lsp_types::{
    CompletionContext, CompletionItem, CompletionParams, CompletionResponse, CompletionTextEdit,
    CompletionTriggerKind, DidChangeTextDocumentParams, DidCloseTextDocumentParams,
    DidOpenTextDocumentParams, DidSaveTextDocumentParams, GotoDefinitionParams,
    GotoDefinitionResponse, Hover, HoverParams, InitializeParams, InitializeResult,
    InitializedParams, InsertReplaceEdit, LocationLink, TextDocumentContentChangeEvent,
    TextDocumentIdentifier, TextDocumentItem, TextDocumentPositionParams, TextEdit,
    VersionedTextDocumentIdentifier,
};
use serde_json::{Value, json};

use super::client::{LspClient, ServerMessage};
use super::position::{lsp_range_to_editor, offset_to_lsp};
use super::{LspLanguage, find_server, language_for_path, language_id, path_to_uri, uri_to_path};

const MAX_COMPLETIONS: usize = 100;
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(30);

pub struct LspStore {
    root: PathBuf,
    env: HashMap<String, String>,
    servers: HashMap<LspLanguage, Slot>,
    documents: HashMap<PathBuf, Document>,
}

enum Slot {
    Unavailable,
    Running(Server),
}

struct Server {
    name: String,
    client: LspClient,
    ready: bool,
    io: Task<()>,
    _messages: Task<()>,
}

struct Document {
    language: LspLanguage,
    version: i32,
    text: String,
}

#[derive(Debug, Clone, PartialEq)]
pub enum LspStoreEvent {
    Diagnostics {
        path: PathBuf,
        diagnostics: Vec<lsp_types::Diagnostic>,
    },
    Notice(String),
}

impl EventEmitter<LspStoreEvent> for LspStore {}

impl LspStore {
    pub fn new(root: PathBuf, env: HashMap<String, String>, cx: &mut Context<Self>) -> Self {
        let _ = cx;
        Self {
            root,
            env,
            servers: HashMap::new(),
            documents: HashMap::new(),
        }
    }

    pub fn open(&mut self, path: &Path, text: &str, cx: &mut Context<Self>) {
        let Some(language) = language_for_path(path) else {
            return;
        };
        if self.documents.contains_key(path) {
            return;
        }
        self.documents.insert(
            path.to_path_buf(),
            Document {
                language,
                version: 0,
                text: text.to_string(),
            },
        );
        match self.servers.get(&language) {
            None => self.start(language, cx),
            Some(Slot::Running(server)) if server.ready => {
                did_open(&server.client, path, &self.documents[path]);
            }
            Some(_) => {}
        }
    }

    pub fn changed(&mut self, path: &Path, text: &str, cx: &mut Context<Self>) {
        let _ = cx;
        let Some(document) = self.documents.get_mut(path) else {
            return;
        };
        if document.text == text {
            return;
        }
        document.version += 1;
        document.text = text.to_string();
        let Some(client) = ready_client(&self.servers, document.language) else {
            return;
        };
        let params = DidChangeTextDocumentParams {
            text_document: VersionedTextDocumentIdentifier::new(
                path_to_uri(path),
                document.version,
            ),
            content_changes: vec![TextDocumentContentChangeEvent {
                range: None,
                range_length: None,
                text: document.text.clone(),
            }],
        };
        log_error(client.change(params));
    }

    pub fn saved(&mut self, path: &Path, cx: &mut Context<Self>) {
        let _ = cx;
        let Some(client) = self.client_for(path) else {
            return;
        };
        log_error(
            client.notify::<DidSaveTextDocument>(DidSaveTextDocumentParams {
                text_document: TextDocumentIdentifier::new(path_to_uri(path)),
                text: None,
            }),
        );
    }

    pub fn closed(&mut self, path: &Path, cx: &mut Context<Self>) {
        let _ = cx;
        let client = self.client_for(path);
        if self.documents.remove(path).is_none() {
            return;
        }
        let Some(client) = client else {
            return;
        };
        log_error(client.close(DidCloseTextDocumentParams {
            text_document: TextDocumentIdentifier::new(path_to_uri(path)),
        }));
    }

    pub fn providers(store: &Entity<Self>, path: &Path) -> Option<Rc<DocumentLsp>> {
        language_for_path(path)?;
        Some(Rc::new(DocumentLsp {
            store: store.downgrade(),
            path: path.to_path_buf(),
        }))
    }

    pub fn shutdown(&mut self, cx: &mut Context<Self>) {
        let _ = cx;
        for (_, slot) in self.servers.drain() {
            if let Slot::Running(server) = slot {
                server.client.shutdown();
                server.io.detach();
            }
        }
        self.documents.clear();
    }

    fn client_for(&self, path: &Path) -> Option<LspClient> {
        let document = self.documents.get(path)?;
        ready_client(&self.servers, document.language)
    }

    fn sync(&mut self, path: &Path, text: &Rope, cx: &mut Context<Self>) -> Option<LspClient> {
        let stale = self
            .documents
            .get(path)
            .is_some_and(|document| *text != document.text);
        if stale {
            self.changed(path, &text.to_string(), cx);
        }
        self.client_for(path)
    }

    fn start(&mut self, language: LspLanguage, cx: &mut Context<Self>) {
        let path_var = self.env.get("PATH").map(OsString::from);
        let Some(command) = find_server(language, |name| find_on_path(name, path_var.clone()))
        else {
            self.servers.insert(language, Slot::Unavailable);
            cx.emit(LspStoreEvent::Notice(missing_note(language)));
            return;
        };
        let name = command.program.file_name().map_or_else(
            || command.program.display().to_string(),
            |name| name.to_string_lossy().into_owned(),
        );
        let (client, io, mut messages) =
            match LspClient::start(&command, &self.root, self.env.clone()) {
                Ok(started) => started,
                Err(error) => {
                    log::error!("could not start {name}: {error:#}");
                    self.servers.insert(language, Slot::Unavailable);
                    cx.emit(LspStoreEvent::Notice(format!(
                        "Could not start {name}: {error}"
                    )));
                    return;
                }
            };
        let io = cx.background_spawn(io);
        let messages = cx.spawn(async move |this, cx| {
            while let Some(message) = messages.next().await {
                if this
                    .update(cx, |store, cx| store.on_message(language, message, cx))
                    .is_err()
                {
                    return;
                }
            }
        });
        let initialize = client.request::<Initialize>(initialize_params(&self.root, language));
        let deadline = cx.background_executor().timer(INITIALIZE_TIMEOUT);
        cx.spawn(async move |this, cx| {
            let result = within_deadline(initialize, deadline).await;
            let _ = this.update(cx, |store, cx| store.on_initialized(language, result, cx));
        })
        .detach();
        self.servers.insert(
            language,
            Slot::Running(Server {
                name,
                client,
                ready: false,
                io,
                _messages: messages,
            }),
        );
    }

    fn on_initialized(
        &mut self,
        language: LspLanguage,
        result: Result<InitializeResult>,
        cx: &mut Context<Self>,
    ) {
        let Some(Slot::Running(server)) = self.servers.get_mut(&language) else {
            return;
        };
        if let Err(error) = result {
            log::error!("{} failed to start: {error:#}", server.name);
            let notice = format!("{} failed to start: {error}", server.name);
            server.client.shutdown();
            self.servers.insert(language, Slot::Unavailable);
            cx.emit(LspStoreEvent::Notice(notice));
            return;
        }
        log_error(server.client.notify::<Initialized>(InitializedParams {}));
        server.ready = true;
        for (path, document) in &self.documents {
            if document.language == language {
                did_open(&server.client, path, document);
            }
        }
    }

    fn on_message(
        &mut self,
        language: LspLanguage,
        message: ServerMessage,
        cx: &mut Context<Self>,
    ) {
        match message {
            ServerMessage::Diagnostics(params) => {
                let Some(path) = uri_to_path(&params.uri) else {
                    return;
                };
                cx.emit(LspStoreEvent::Diagnostics {
                    path,
                    diagnostics: params.diagnostics,
                });
            }
            ServerMessage::ShowMessage(text) => log::info!("language server: {text}"),
            ServerMessage::Exited => {
                let Some(Slot::Running(server)) = self.servers.remove(&language) else {
                    return;
                };
                log::warn!("{} stopped", server.name);
                self.servers.insert(language, Slot::Unavailable);
                cx.emit(LspStoreEvent::Notice(format!("{} stopped.", server.name)));
            }
        }
    }
}

fn ready_client(servers: &HashMap<LspLanguage, Slot>, language: LspLanguage) -> Option<LspClient> {
    match servers.get(&language)? {
        Slot::Running(server) if server.ready => Some(server.client.clone()),
        _ => None,
    }
}

fn did_open(client: &LspClient, path: &Path, document: &Document) {
    log_error(
        client.notify::<DidOpenTextDocument>(DidOpenTextDocumentParams {
            text_document: TextDocumentItem::new(
                path_to_uri(path),
                language_id(path).to_string(),
                document.version,
                document.text.clone(),
            ),
        }),
    );
}

fn log_error(result: Result<()>) {
    if let Err(error) = result {
        log::warn!("could not reach the language server: {error:#}");
    }
}

fn find_on_path(name: &str, path_var: Option<OsString>) -> Option<PathBuf> {
    let paths = path_var.or_else(|| std::env::var_os("PATH"))?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|candidate| {
            candidate
                .metadata()
                .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
        })
}

fn missing_note(language: LspLanguage) -> String {
    let (language, servers) = match language {
        LspLanguage::Rust => ("Rust", "rust-analyzer"),
        LspLanguage::Python => ("Python", "basedpyright, pyright or pylsp"),
        LspLanguage::TypeScript => ("TypeScript and JavaScript", "typescript-language-server"),
    };
    format!("No language server for {language}: install {servers} for diagnostics and completion.")
}

async fn within_deadline<T>(
    work: impl Future<Output = Result<T>>,
    deadline: impl Future<Output = ()>,
) -> Result<T> {
    match futures::future::select(pin!(work), pin!(deadline)).await {
        Either::Left((result, _)) => result,
        Either::Right(_) => Err(anyhow!(
            "it did not answer within {} seconds",
            INITIALIZE_TIMEOUT.as_secs()
        )),
    }
}

fn initialize_params(root: &Path, language: LspLanguage) -> InitializeParams {
    let uri = path_to_uri(root);
    let name = root
        .file_name()
        .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
    let options = match language {
        LspLanguage::Rust => json!({
            "cargo": {"targetDir": true},
            "completion": {"autoimport": {"enable": false}}
        }),
        LspLanguage::Python | LspLanguage::TypeScript => Value::Null,
    };
    serde_json::from_value(json!({
        "processId": std::process::id(),
        "rootUri": uri,
        "workspaceFolders": [{"uri": uri, "name": name}],
        "initializationOptions": options,
        "clientInfo": {"name": "rcs"},
        "capabilities": {
            "general": {"positionEncodings": ["utf-16"]},
            "workspace": {"configuration": true, "workspaceFolders": true},
            "textDocument": {
                "synchronization": {"didSave": true},
                "completion": {"completionItem": {"snippetSupport": false}},
                "hover": {"contentFormat": ["markdown", "plaintext"]},
                "definition": {"linkSupport": true},
                "publishDiagnostics": {}
            }
        }
    }))
    .expect("the initialize params are valid")
}

pub struct DocumentLsp {
    store: WeakEntity<LspStore>,
    path: PathBuf,
}

impl DocumentLsp {
    fn client(&self, text: &Rope, cx: &mut App) -> Option<LspClient> {
        self.store
            .upgrade()?
            .update(cx, |store, cx| store.sync(&self.path, text, cx))
    }

    fn position(&self, text: &Rope, offset: usize) -> TextDocumentPositionParams {
        TextDocumentPositionParams {
            text_document: TextDocumentIdentifier::new(path_to_uri(&self.path)),
            position: offset_to_lsp(text, offset),
        }
    }
}

impl CompletionProvider for DocumentLsp {
    fn completions(
        &self,
        text: &Rope,
        offset: usize,
        _trigger: CompletionContext,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<CompletionResponse>> {
        let Some(client) = self.client(text, cx) else {
            return Task::ready(Ok(CompletionResponse::Array(Vec::new())));
        };
        let request = client.request::<Completion>(CompletionParams {
            text_document_position: self.position(text, offset),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
            context: Some(CompletionContext {
                trigger_kind: CompletionTriggerKind::INVOKED,
                trigger_character: None,
            }),
        });
        let text = text.clone();
        cx.background_spawn(async move {
            let items = match request.await? {
                None => Vec::new(),
                Some(CompletionResponse::Array(items)) => items,
                Some(CompletionResponse::List(list)) => list.items,
            };
            Ok(CompletionResponse::Array(prepare_completions(
                items, &text, offset,
            )))
        })
    }

    fn is_completion_trigger(&self, _offset: usize, new_text: &str, _cx: &mut App) -> bool {
        new_text
            .chars()
            .last()
            .is_some_and(|c| c.is_alphanumeric() || matches!(c, '_' | '.' | ':'))
    }
}

impl HoverProvider for DocumentLsp {
    fn hover(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Option<Hover>>> {
        let Some(client) = self.client(text, cx) else {
            return Task::ready(Ok(None));
        };
        let request = client.request::<HoverRequest>(HoverParams {
            text_document_position_params: self.position(text, offset),
            work_done_progress_params: Default::default(),
        });
        let text = text.clone();
        cx.background_spawn(async move {
            Ok(request.await?.map(|hover| Hover {
                range: hover.range.map(|range| lsp_range_to_editor(&text, range)),
                ..hover
            }))
        })
    }
}

impl DefinitionProvider for DocumentLsp {
    fn definitions(
        &self,
        text: &Rope,
        offset: usize,
        _window: &mut Window,
        cx: &mut App,
    ) -> Task<Result<Vec<LocationLink>>> {
        let Some(client) = self.client(text, cx) else {
            return Task::ready(Ok(Vec::new()));
        };
        let request = client.request::<GotoDefinition>(GotoDefinitionParams {
            text_document_position_params: self.position(text, offset),
            work_done_progress_params: Default::default(),
            partial_result_params: Default::default(),
        });
        let text = text.clone();
        cx.background_spawn(async move {
            let links = match request.await? {
                None => Vec::new(),
                Some(GotoDefinitionResponse::Scalar(location)) => vec![location_link(location)],
                Some(GotoDefinitionResponse::Array(locations)) => {
                    locations.into_iter().map(location_link).collect()
                }
                Some(GotoDefinitionResponse::Link(links)) => links,
            };
            Ok(links
                .into_iter()
                .map(|link| LocationLink {
                    origin_selection_range: link
                        .origin_selection_range
                        .map(|range| lsp_range_to_editor(&text, range)),
                    ..link
                })
                .collect())
        })
    }
}

fn location_link(location: lsp_types::Location) -> LocationLink {
    LocationLink {
        origin_selection_range: None,
        target_uri: location.uri,
        target_range: location.range,
        target_selection_range: location.range,
    }
}

fn prepare_completions(
    items: Vec<CompletionItem>,
    text: &Rope,
    offset: usize,
) -> Vec<CompletionItem> {
    let word_len: usize = text
        .chars_at(offset)
        .reversed()
        .take_while(|c| c.is_alphanumeric() || *c == '_')
        .map(char::len_utf8)
        .sum();
    let word = offset - word_len..offset;
    let query = text.slice(word.clone()).to_string().to_lowercase();
    let word_range = lsp_types::Range::new(
        text.offset_to_position(word.start),
        text.offset_to_position(word.end),
    );
    let mut items: Vec<CompletionItem> = items
        .into_iter()
        .filter(|item| fuzzy_match(&query, item.filter_text.as_deref().unwrap_or(&item.label)))
        .collect();
    items.sort_by(|a, b| sort_key(a).cmp(sort_key(b)));
    items.truncate(MAX_COMPLETIONS);
    for item in &mut items {
        item.text_edit = Some(match item.text_edit.take() {
            Some(CompletionTextEdit::Edit(edit)) => CompletionTextEdit::Edit(TextEdit {
                range: lsp_range_to_editor(text, edit.range),
                new_text: edit.new_text,
            }),
            Some(CompletionTextEdit::InsertAndReplace(edit)) => {
                CompletionTextEdit::InsertAndReplace(InsertReplaceEdit {
                    new_text: edit.new_text,
                    insert: lsp_range_to_editor(text, edit.insert),
                    replace: lsp_range_to_editor(text, edit.replace),
                })
            }
            None => CompletionTextEdit::Edit(TextEdit {
                range: word_range,
                new_text: item
                    .insert_text
                    .clone()
                    .unwrap_or_else(|| item.label.clone()),
            }),
        });
    }
    items
}

fn sort_key(item: &CompletionItem) -> &str {
    item.sort_text.as_deref().unwrap_or(&item.label)
}

fn fuzzy_match(query: &str, candidate: &str) -> bool {
    let mut candidate = candidate.chars().flat_map(char::to_lowercase);
    query.chars().all(|wanted| candidate.any(|c| c == wanted))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rust_analyzer_builds_into_its_own_target_folder() {
        let params = initialize_params(Path::new("/tmp/my repo"), LspLanguage::Rust);

        assert_eq!(
            params.initialization_options.unwrap()["cargo"],
            json!({"targetDir": true})
        );
        assert_eq!(
            params.workspace_folders.unwrap()[0].uri.as_str(),
            "file:///tmp/my%20repo"
        );
        assert_eq!(
            params
                .capabilities
                .text_document
                .unwrap()
                .definition
                .unwrap()
                .link_support,
            Some(true)
        );
    }

    #[test]
    fn other_servers_get_no_initialization_options() {
        let params = initialize_params(Path::new("/tmp/repo"), LspLanguage::Python);

        assert_eq!(params.initialization_options, None);
    }

    #[test]
    fn rust_analyzer_offers_no_auto_import_completions() {
        let params = initialize_params(Path::new("/tmp/repo"), LspLanguage::Rust);

        assert_eq!(
            params.initialization_options.unwrap()["completion"],
            json!({"autoimport": {"enable": false}})
        );
    }

    #[test]
    fn a_server_that_answers_in_time_gives_its_result() {
        let result = futures::executor::block_on(within_deadline(
            async { Ok(7) },
            futures::future::pending(),
        ));

        assert_eq!(result.unwrap(), 7);
    }

    #[test]
    fn a_server_that_does_not_answer_in_time_fails() {
        let result = futures::executor::block_on(within_deadline(
            futures::future::pending::<Result<i32>>(),
            async {},
        ));

        assert_eq!(
            result.unwrap_err().to_string(),
            "it did not answer within 30 seconds"
        );
    }

    fn item(label: &str, sort_text: Option<&str>) -> CompletionItem {
        CompletionItem {
            label: label.to_string(),
            sort_text: sort_text.map(str::to_string),
            ..Default::default()
        }
    }

    fn labels(items: &[CompletionItem]) -> Vec<&str> {
        items.iter().map(|item| item.label.as_str()).collect()
    }

    #[test]
    fn completions_keep_only_items_that_fuzzy_match_the_word_before_the_cursor() {
        let text = Rope::from("let x = vn");
        let items = vec![
            item("Vec::new", None),
            item("len", None),
            item("value", None),
        ];

        let prepared = prepare_completions(items, &text, text.len());

        assert_eq!(labels(&prepared), vec!["Vec::new"]);
    }

    #[test]
    fn completions_are_sorted_by_sort_text_then_label() {
        let text = Rope::from("x");
        let items = vec![
            item("beta", None),
            item("zeta", Some("0")),
            item("alpha", None),
        ];

        let prepared = prepare_completions(items, &text, 0);

        assert_eq!(labels(&prepared), vec!["zeta", "alpha", "beta"]);
    }

    #[test]
    fn completions_are_capped() {
        let text = Rope::from("");
        let items = (0..MAX_COMPLETIONS + 5)
            .map(|index| item(&format!("item{index:03}"), None))
            .collect();

        let prepared = prepare_completions(items, &text, 0);

        assert_eq!(prepared.len(), MAX_COMPLETIONS);
        assert_eq!(prepared[0].label, "item000");
    }

    #[test]
    fn a_completion_without_an_edit_replaces_the_word_counted_in_characters() {
        let text = Rope::from("x = naïv");
        let items = vec![CompletionItem {
            insert_text: Some("naïve".to_string()),
            ..item("naïve", None)
        }];

        let prepared = prepare_completions(items, &text, text.len());

        assert_eq!(
            prepared[0].text_edit,
            Some(CompletionTextEdit::Edit(TextEdit {
                range: lsp_types::Range::new(
                    lsp_types::Position::new(0, 4),
                    lsp_types::Position::new(0, 8)
                ),
                new_text: "naïve".to_string(),
            }))
        );
    }

    fn executable(dir: &Path, name: &str, mode: u32) {
        let path = dir.join(name);
        std::fs::write(&path, "").unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    }

    #[test]
    fn find_on_path_finds_an_executable_file() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        executable(second.path(), "rust-analyzer", 0o755);
        let path_var = std::env::join_paths([first.path(), second.path()]).unwrap();

        let found = find_on_path("rust-analyzer", Some(path_var));

        assert_eq!(found, Some(second.path().join("rust-analyzer")));
    }

    #[test]
    fn find_on_path_skips_a_file_that_is_not_executable() {
        let first = tempfile::tempdir().unwrap();
        let second = tempfile::tempdir().unwrap();
        executable(first.path(), "pylsp", 0o644);
        executable(second.path(), "pylsp", 0o755);
        let path_var = std::env::join_paths([first.path(), second.path()]).unwrap();

        let found = find_on_path("pylsp", Some(path_var));

        assert_eq!(found, Some(second.path().join("pylsp")));
    }

    #[test]
    fn find_on_path_gives_none_when_the_program_is_absent() {
        let dir = tempfile::tempdir().unwrap();

        let found = find_on_path("pylsp", Some(dir.path().as_os_str().to_owned()));

        assert_eq!(found, None);
    }

    #[test]
    fn the_missing_server_note_names_the_servers_to_install() {
        let cases = [
            (
                LspLanguage::Rust,
                "No language server for Rust: install rust-analyzer for diagnostics and completion.",
            ),
            (
                LspLanguage::Python,
                "No language server for Python: install basedpyright, pyright or pylsp for diagnostics and completion.",
            ),
            (
                LspLanguage::TypeScript,
                "No language server for TypeScript and JavaScript: install typescript-language-server for diagnostics and completion.",
            ),
        ];

        for (language, note) in cases {
            assert_eq!(missing_note(language), note, "{language:?}");
        }
    }
}
