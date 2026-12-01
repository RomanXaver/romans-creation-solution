use std::collections::HashMap;
use std::future::Future;
use std::path::Path;
use std::pin::pin;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, Result, anyhow};
use async_process::{ChildStderr, ChildStdin, ChildStdout};
use futures::channel::mpsc::{self, UnboundedReceiver, UnboundedSender};
use futures::channel::oneshot;
use futures::io::BufReader;
use futures::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, StreamExt as _};
use lsp_types::notification::{DidChangeTextDocument, DidCloseTextDocument, Notification as _};
use lsp_types::{DidChangeTextDocumentParams, DidCloseTextDocumentParams};
use serde::Serialize;
use serde_json::{Value, json};

use super::ServerCommand;
use super::framing::{Decoder, encode};
use crate::process::{GroupProcess, terminate_group_later};

const READ_BUFFER: usize = 64 * 1024;
const METHOD_NOT_FOUND: i64 = -32601;

type Pending = Arc<Mutex<HashMap<i64, oneshot::Sender<Result<Value>>>>>;
type Changes = Arc<Mutex<PendingChanges>>;

#[derive(Debug, Clone)]
pub struct LspClient {
    inner: Arc<Inner>,
}

#[derive(Debug)]
struct Inner {
    outgoing: UnboundedSender<Outgoing>,
    pending: Pending,
    changes: Changes,
    next_id: AtomicI64,
    process_group: libc::pid_t,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ServerMessage {
    Diagnostics(lsp_types::PublishDiagnosticsParams),
    ShowMessage(String),
    Exited,
}

#[derive(Debug)]
enum Outgoing {
    Message(Value),
    Change { uri: String, id: u64 },
}

#[derive(Debug, Default)]
struct PendingChanges {
    next_id: u64,
    latest: HashMap<String, (u64, Value)>,
}

impl PendingChanges {
    fn put(&mut self, uri: &str, message: Value) -> Option<u64> {
        if let Some((_, latest)) = self.latest.get_mut(uri) {
            *latest = message;
            return None;
        }
        self.next_id += 1;
        self.latest.insert(uri.to_string(), (self.next_id, message));
        Some(self.next_id)
    }

    fn take(&mut self, uri: &str, id: u64) -> Option<Value> {
        if self.latest.get(uri)?.0 != id {
            return None;
        }
        self.latest.remove(uri).map(|(_, message)| message)
    }

    fn forget(&mut self, uri: &str) {
        self.latest.remove(uri);
    }
}

impl LspClient {
    pub fn start(
        command: &ServerCommand,
        root: &Path,
        env: HashMap<String, String>,
    ) -> Result<(
        Self,
        impl Future<Output = ()> + Send + 'static,
        UnboundedReceiver<ServerMessage>,
    )> {
        let mut process = spawn_server(command, root, env)
            .with_context(|| format!("start {}", command.program.display()))?;
        let stdin = process.child.stdin.take().expect("stdin is piped");
        let stdout = process.child.stdout.take().expect("stdout is piped");
        let stderr = process.child.stderr.take().expect("stderr is piped");
        let (outgoing, outgoing_rx) = mpsc::unbounded();
        let (messages, messages_rx) = mpsc::unbounded();
        let pending = Pending::default();
        let changes = Changes::default();
        let client = Self {
            inner: Arc::new(Inner {
                outgoing: outgoing.clone(),
                pending: pending.clone(),
                changes: changes.clone(),
                next_id: AtomicI64::new(1),
                process_group: process.group(),
            }),
        };
        let io = async move {
            let reading = pin!(read_messages(stdout, pending, outgoing, messages));
            let side = pin!(async {
                futures::future::join(
                    write_messages(stdin, outgoing_rx, changes),
                    log_stderr(stderr),
                )
                .await;
                futures::future::pending::<()>().await
            });
            futures::future::select(reading, side).await;
            drop(process);
        };
        Ok((client, io, messages_rx))
    }

    pub fn request<R: lsp_types::request::Request>(
        &self,
        params: R::Params,
    ) -> impl Future<Output = Result<R::Result>> + 'static {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let (responder, response) = oneshot::channel();
        self.inner.pending.lock().unwrap().insert(id, responder);
        let sent = message(Some(id), R::METHOD, params).and_then(|message| self.send(message));
        if sent.is_err() {
            self.inner.pending.lock().unwrap().remove(&id);
        }
        async move {
            sent?;
            let value = response.await.map_err(|_| stopped())??;
            serde_json::from_value(value)
                .with_context(|| format!("parse the {} response", R::METHOD))
        }
    }

    pub fn notify<N: lsp_types::notification::Notification>(
        &self,
        params: N::Params,
    ) -> Result<()> {
        self.send(message(None, N::METHOD, params)?)
    }

    pub fn change(&self, params: DidChangeTextDocumentParams) -> Result<()> {
        let uri = params.text_document.uri.as_str().to_string();
        let message = message(None, DidChangeTextDocument::METHOD, params)?;
        let queued = self.inner.changes.lock().unwrap().put(&uri, message);
        match queued {
            Some(id) => self.queue(Outgoing::Change { uri, id }),
            None => Ok(()),
        }
    }

    pub fn close(&self, params: DidCloseTextDocumentParams) -> Result<()> {
        self.inner
            .changes
            .lock()
            .unwrap()
            .forget(params.text_document.uri.as_str());
        self.notify::<DidCloseTextDocument>(params)
    }

    pub fn shutdown(&self) {
        let id = self.inner.next_id.fetch_add(1, Ordering::Relaxed);
        let _ = self.send(json!({"jsonrpc": "2.0", "id": id, "method": "shutdown"}));
        let _ = self.send(json!({"jsonrpc": "2.0", "method": "exit"}));
        terminate_group_later(self.inner.process_group);
    }

    fn send(&self, message: Value) -> Result<()> {
        self.queue(Outgoing::Message(message))
    }

    fn queue(&self, outgoing: Outgoing) -> Result<()> {
        self.inner
            .outgoing
            .unbounded_send(outgoing)
            .map_err(|_| stopped())
    }
}

fn spawn_server(
    command: &ServerCommand,
    root: &Path,
    env: HashMap<String, String>,
) -> std::io::Result<GroupProcess> {
    let mut std_command = std::process::Command::new(&command.program);
    std_command.args(&command.args).current_dir(root).envs(env);
    GroupProcess::spawn(std_command)
}

fn message(id: Option<i64>, method: &str, params: impl Serialize) -> Result<Value> {
    let mut message = json!({"jsonrpc": "2.0", "method": method});
    let params = serde_json::to_value(params)?;
    if !params.is_null() {
        message["params"] = params;
    }
    if let Some(id) = id {
        message["id"] = id.into();
    }
    Ok(message)
}

fn stopped() -> anyhow::Error {
    anyhow!("the language server stopped")
}

async fn write_messages(
    mut stdin: ChildStdin,
    mut outgoing: UnboundedReceiver<Outgoing>,
    changes: Changes,
) {
    while let Some(outgoing) = outgoing.next().await {
        let message = match outgoing {
            Outgoing::Message(message) => message,
            Outgoing::Change { uri, id } => {
                let Some(message) = changes.lock().unwrap().take(&uri, id) else {
                    continue;
                };
                message
            }
        };
        let written = stdin.write_all(&encode(&message)).await;
        if let Err(error) = written.and(stdin.flush().await) {
            log::warn!("could not write to the language server: {error}");
            return;
        }
    }
}

async fn read_messages(
    mut stdout: ChildStdout,
    pending: Pending,
    outgoing: UnboundedSender<Outgoing>,
    messages: UnboundedSender<ServerMessage>,
) {
    let mut decoder = Decoder::new();
    let mut buffer = vec![0; READ_BUFFER];
    loop {
        let read = match stdout.read(&mut buffer).await {
            Ok(0) => break,
            Ok(read) => read,
            Err(error) => {
                log::warn!("could not read from the language server: {error}");
                break;
            }
        };
        let decoded = match decoder.push(&buffer[..read]) {
            Ok(decoded) => decoded,
            Err(error) => {
                log::warn!("the language server sent a bad message: {error:#}");
                break;
            }
        };
        for message in decoded {
            dispatch(message, &pending, &outgoing, &messages);
        }
    }
    pending.lock().unwrap().clear();
    let _ = messages.unbounded_send(ServerMessage::Exited);
}

fn dispatch(
    message: Value,
    pending: &Pending,
    outgoing: &UnboundedSender<Outgoing>,
    messages: &UnboundedSender<ServerMessage>,
) {
    let method = message.get("method").and_then(Value::as_str);
    match (method, message.get("id")) {
        (Some(method), Some(id)) => {
            let answer = answer(method, &message["params"], id.clone());
            let _ = outgoing.unbounded_send(Outgoing::Message(answer));
        }
        (Some(method), None) => {
            if let Some(server_message) = notification(method, message["params"].clone()) {
                let _ = messages.unbounded_send(server_message);
            }
        }
        (None, Some(id)) => {
            let Some(responder) = id
                .as_i64()
                .and_then(|id| pending.lock().unwrap().remove(&id))
            else {
                log::debug!("response to an unknown request: {message}");
                return;
            };
            let _ = responder.send(response(&message));
        }
        (None, None) => log::debug!("unknown message from the language server: {message}"),
    }
}

fn response(message: &Value) -> Result<Value> {
    if let Some(error) = message.get("error") {
        let text = error["message"].as_str().unwrap_or("unknown error");
        return Err(anyhow!("the language server failed: {text}"));
    }
    Ok(message.get("result").cloned().unwrap_or(Value::Null))
}

fn answer(method: &str, params: &Value, id: Value) -> Value {
    match method {
        "workspace/configuration" => {
            let items = params["items"].as_array().map_or(0, Vec::len);
            json!({"jsonrpc": "2.0", "id": id, "result": vec![Value::Null; items]})
        }
        "window/workDoneProgress/create"
        | "client/registerCapability"
        | "client/unregisterCapability" => json!({"jsonrpc": "2.0", "id": id, "result": null}),
        _ => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": {"code": METHOD_NOT_FOUND, "message": format!("{method} is not supported")}
        }),
    }
}

fn notification(method: &str, params: Value) -> Option<ServerMessage> {
    match method {
        "textDocument/publishDiagnostics" => serde_json::from_value(params)
            .inspect_err(|error| log::warn!("bad diagnostics from the language server: {error}"))
            .ok()
            .map(ServerMessage::Diagnostics),
        "window/showMessage" => {
            let params: lsp_types::ShowMessageParams = serde_json::from_value(params).ok()?;
            Some(ServerMessage::ShowMessage(params.message))
        }
        _ => None,
    }
}

async fn log_stderr(stderr: ChildStderr) {
    let mut lines = BufReader::new(stderr).lines();
    while let Some(Ok(line)) = lines.next().await {
        log::debug!("language server stderr: {line}");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::lsp::framing::encode;
    use lsp_types::request::HoverRequest;
    use lsp_types::{
        Hover, HoverContents, HoverParams, MarkedString, Position, TextDocumentIdentifier,
        TextDocumentPositionParams, Uri,
    };
    use serde_json::json;
    use std::path::PathBuf;
    use std::str::FromStr as _;

    fn fake_server(replies: &[serde_json::Value]) -> ServerCommand {
        let payload: Vec<u8> = replies.iter().flat_map(encode).collect();
        ServerCommand {
            program: PathBuf::from("sh"),
            args: vec![
                "-c".to_string(),
                "read -r header; printf '%s' \"$1\"; cat > /dev/null".to_string(),
                "fake-server".to_string(),
                String::from_utf8(payload).unwrap(),
            ],
        }
    }

    fn hover_params() -> HoverParams {
        HoverParams {
            text_document_position_params: TextDocumentPositionParams {
                text_document: TextDocumentIdentifier {
                    uri: Uri::from_str("file:///tmp/main.rs").unwrap(),
                },
                position: Position::new(0, 0),
            },
            work_done_progress_params: Default::default(),
        }
    }

    fn start(replies: &[serde_json::Value]) -> (LspClient, UnboundedReceiver<ServerMessage>) {
        let (client, io, messages) =
            LspClient::start(&fake_server(replies), &std::env::temp_dir(), HashMap::new()).unwrap();
        std::thread::spawn(move || futures::executor::block_on(io));
        (client, messages)
    }

    #[test]
    fn a_request_gets_the_response_with_its_id() {
        let (client, _messages) = start(&[
            json!({"jsonrpc": "2.0", "id": 99, "result": {"contents": "other"}}),
            json!({"jsonrpc": "2.0", "id": 1, "result": {"contents": "hello"}}),
        ]);

        let hover = futures::executor::block_on(client.request::<HoverRequest>(hover_params()));
        client.shutdown();

        assert_eq!(
            hover.unwrap(),
            Some(Hover {
                contents: HoverContents::Scalar(MarkedString::String("hello".to_string())),
                range: None,
            })
        );
    }

    #[test]
    fn published_diagnostics_become_a_server_message() {
        let (client, mut messages) = start(&[json!({
            "jsonrpc": "2.0",
            "method": "textDocument/publishDiagnostics",
            "params": {
                "uri": "file:///tmp/main.rs",
                "diagnostics": [{
                    "range": {"start": {"line": 1, "character": 2}, "end": {"line": 1, "character": 4}},
                    "severity": 1,
                    "message": "mismatched types"
                }]
            }
        })]);

        client
            .notify::<lsp_types::notification::Initialized>(lsp_types::InitializedParams {})
            .unwrap();
        let message = futures::executor::block_on(messages.next());
        client.shutdown();

        let Some(ServerMessage::Diagnostics(params)) = message else {
            panic!("expected diagnostics, got {message:?}");
        };
        assert_eq!(params.uri.as_str(), "file:///tmp/main.rs");
        assert_eq!(params.diagnostics.len(), 1);
        assert_eq!(params.diagnostics[0].message, "mismatched types");
    }

    #[test]
    fn only_the_latest_pending_change_of_a_document_is_written() {
        let mut changes = PendingChanges::default();

        let first = changes.put("file:///a.rs", json!(1));
        let second = changes.put("file:///a.rs", json!(2));

        assert_eq!(second, None);
        assert_eq!(changes.take("file:///a.rs", first.unwrap()), Some(json!(2)));
        assert_eq!(changes.take("file:///a.rs", first.unwrap()), None);
    }

    #[test]
    fn a_change_forgotten_on_close_is_not_written_for_the_reopened_document() {
        let mut changes = PendingChanges::default();
        let before_close = changes.put("file:///a.rs", json!("old")).unwrap();
        changes.forget("file:///a.rs");

        let after_reopen = changes.put("file:///a.rs", json!("new")).unwrap();

        assert_eq!(changes.take("file:///a.rs", before_close), None);
        assert_eq!(
            changes.take("file:///a.rs", after_reopen),
            Some(json!("new"))
        );
    }
}
