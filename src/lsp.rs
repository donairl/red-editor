//! Minimal Language Server Protocol (LSP) client over Content-Length framed
//! JSON-RPC 2.0 stdio: diagnostics, Go to Definition, and hover.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::highlighter::Language;

/// Called from the reader thread when a message arrives so the UI wakes up.
pub type Waker = Arc<dyn Fn() + Send + Sync>;

/// Diagnostic severity from LSP (`1` = Error .. `4` = Hint).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Severity {
    Error = 1,
    Warning = 2,
    Information = 3,
    Hint = 4,
}

impl Severity {
    fn from_lsp(value: Option<u64>) -> Self {
        match value {
            Some(1) | None => Self::Error,
            Some(2) => Self::Warning,
            Some(3) => Self::Information,
            Some(_) => Self::Hint,
        }
    }
}

/// One diagnostic reported by a language server (0-based lines and UTF-16 cols).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Diagnostic {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub severity: Severity,
    pub message: String,
}

/// A target location returned by `textDocument/definition`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Location {
    pub path: PathBuf,
    /// 0-based line.
    pub line: u32,
    /// 0-based UTF-16 column.
    pub col: u32,
}

/// A text edit returned by `textDocument/rename` or `textDocument/codeAction`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TextEdit {
    pub start_line: u32,
    pub start_col: u32,
    pub end_line: u32,
    pub end_col: u32,
    pub new_text: String,
}

/// Edits grouped by file path.
pub type WorkspaceEdit = Vec<(PathBuf, Vec<TextEdit>)>;

/// A code action / quick fix with an applicable workspace edit.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CodeAction {
    pub title: String,
    pub edit: WorkspaceEdit,
}

/// Events produced by [`LspManager::poll`] for the UI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum LspEvent {
    DiagnosticsUpdated,
    Definition { id: u64, locations: Vec<Location> },
    Hover { id: u64, text: Option<String> },
    Rename { id: u64, edit: WorkspaceEdit },
    CodeActions { id: u64, actions: Vec<CodeAction> },
}

/// Server launch specification for a language.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ServerSpec {
    pub program: &'static str,
    pub args: &'static [&'static str],
    pub language_id: &'static str,
}

/// Whether an LSP server configuration exists for `language`.
pub fn supports(language: Language) -> bool {
    server_for_language(language).is_some()
}

/// Maps an editor language to its default language server, if any.
pub fn server_for_language(language: Language) -> Option<ServerSpec> {
    match language {
        Language::Rust => Some(ServerSpec { program: "rust-analyzer", args: &[], language_id: "rust" }),
        Language::Go => Some(ServerSpec { program: "gopls", args: &[], language_id: "go" }),
        Language::TypeScript => Some(ServerSpec {
            program: "typescript-language-server",
            args: &["--stdio"],
            language_id: "typescript",
        }),
        Language::JavaScript => Some(ServerSpec {
            program: "typescript-language-server",
            args: &["--stdio"],
            language_id: "javascript",
        }),
        Language::Python => Some(ServerSpec {
            program: "pyright-langserver",
            args: &["--stdio"],
            language_id: "python",
        }),
        Language::C => Some(ServerSpec { program: "clangd", args: &[], language_id: "c" }),
        Language::Cpp => Some(ServerSpec { program: "clangd", args: &[], language_id: "cpp" }),
        _ => None,
    }
}

/// Maximum JSON-RPC message payload accepted from an LSP server (64 MiB).
const MAX_LSP_MESSAGE_BYTES: usize = 64 * 1024 * 1024;
/// Maximum consecutive crashes before stopping automatic server restarts.
const MAX_SERVER_CRASHES: u32 = 3;
/// Debounce window for `textDocument/didChange` notifications while typing.
const DID_CHANGE_DEBOUNCE: Duration = Duration::from_millis(200);

/// Converts a filesystem path to an RFC 3986 percent-encoded `file://` URI.
pub fn path_to_uri(path: &Path) -> String {
    let raw = path.to_string_lossy();
    let normalized = if let Some(unc) = raw.strip_prefix(r"\\?\UNC\") {
        format!("//{}", unc.replace('\\', "/"))
    } else if let Some(verbatim) = raw.strip_prefix(r"\\?\") {
        verbatim.replace('\\', "/")
    } else {
        raw.replace('\\', "/")
    };
    let mut encoded = String::with_capacity(normalized.len() + 8);
    if let Some(unc) = normalized.strip_prefix("//") {
        encoded.push_str("file://");
        percent_encode_uri_path(unc, &mut encoded);
    } else {
        encoded.push_str("file://");
        if !normalized.starts_with('/') {
            encoded.push('/');
        }
        percent_encode_uri_path(&normalized, &mut encoded);
    }
    encoded
}

fn percent_encode_uri_path(path: &str, out: &mut String) {
    use std::fmt::Write as _;
    for byte in path.bytes() {
        if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~' | b'/' | b':') {
            out.push(byte as char);
        } else {
            let _ = write!(out, "%{byte:02X}");
        }
    }
}

/// Converts a `file://` URI back to a filesystem path.
pub fn uri_to_path(uri: &str) -> Option<PathBuf> {
    let rest = uri.strip_prefix("file://")?;
    let rest = rest.split(['?', '#']).next().unwrap_or(rest);
    let rest = if let Some(after) = rest.strip_prefix("localhost/") {
        format!("/{after}")
    } else if !rest.starts_with('/') {
        // UNC authority: `file://server/share/...` -> `//server/share/...`
        format!("//{rest}")
    } else {
        rest.to_owned()
    };
    let decoded = percent_decode(&rest);
    // Windows drive URIs start with `/C:/...` -> strip leading `/` before drive letter.
    let bytes = decoded.as_bytes();
    let trimmed = if bytes.len() >= 3 && bytes[0] == b'/' && bytes[1].is_ascii_alphabetic() && bytes[2] == b':' {
        &decoded[1..]
    } else {
        &decoded
    };
    Some(PathBuf::from(trimmed))
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let Ok(hex) = std::str::from_utf8(&bytes[i + 1..i + 3])
            && let Ok(val) = u8::from_str_radix(hex, 16)
        {
            out.push(val);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Converts a 0-based `(line, utf16_col)` LSP position into a `char` index in `text`.
pub fn pos_to_char(text: &str, line: u32, utf16_col: u32) -> usize {
    let mut cur_line = 0u32;
    let mut chars = 0usize;
    let mut it = text.chars().peekable();
    while cur_line < line {
        match it.next() {
            Some('\n') => {
                cur_line += 1;
                chars += 1;
            }
            Some(_) => chars += 1,
            None => return chars,
        }
    }
    let mut utf16 = 0u32;
    while let Some(&ch) = it.peek() {
        if ch == '\n' || ch == '\r' || utf16 >= utf16_col {
            break;
        }
        utf16 += ch.len_utf16() as u32;
        chars += 1;
        it.next();
    }
    chars
}

/// Converts a `char` index in `text` into a 0-based `(line, utf16_col)` LSP position.
pub fn char_to_pos(text: &str, char_idx: usize) -> (u32, u32) {
    let mut line = 0u32;
    let mut utf16_col = 0u32;
    for ch in text.chars().take(char_idx) {
        if ch == '\n' {
            line += 1;
            utf16_col = 0;
        } else {
            utf16_col += ch.len_utf16() as u32;
        }
    }
    (line, utf16_col)
}

/// Reads one `Content-Length` framed JSON-RPC message; `Ok(None)` on EOF.
pub fn read_message(reader: &mut BufReader<impl Read>) -> io::Result<Option<Value>> {
    let mut content_length: Option<usize> = None;
    let mut header = String::new();
    loop {
        header.clear();
        let n = reader.read_line(&mut header)?;
        if n == 0 {
            return Ok(None);
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, val)) = trimmed.split_once(':')
            && name.trim().eq_ignore_ascii_case("Content-Length")
            && let Ok(len) = val.trim().parse::<usize>()
        {
            content_length = Some(len);
        }
    }
    let Some(len) = content_length else {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "missing Content-Length"));
    };
    if len > MAX_LSP_MESSAGE_BYTES {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "LSP message exceeds size limit"));
    }
    let mut buf = vec![0u8; len];
    reader.read_exact(&mut buf)?;
    let value: Value = serde_json::from_slice(&buf)
        .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
    Ok(Some(value))
}

/// Writes one `Content-Length` framed JSON-RPC message.
pub fn write_message(writer: &mut impl Write, message: &Value) -> io::Result<()> {
    let body = message.to_string();
    write!(writer, "Content-Length: {}\r\n\r\n{}", body.len(), body)?;
    writer.flush()
}

enum Incoming {
    Message(Value),
    Closed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PendingKind {
    Initialize,
    Definition,
    Hover,
    Rename,
    CodeAction,
}

struct ServerEntry {
    child: Child,
    outgoing: Sender<Value>,
    incoming: Receiver<Incoming>,
    ready: bool,
    pending: HashMap<u64, PendingKind>,
    queued_notifications: Vec<(&'static str, Value)>,
}

impl Drop for ServerEntry {
    fn drop(&mut self) {
        let _ = self.outgoing.send(json!({ "jsonrpc": "2.0", "method": "exit" }));
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl ServerEntry {
    fn spawn(spec: ServerSpec, root: &Path, init_id: u64, waker: Waker) -> io::Result<Self> {
        let mut cmd = Command::new(spec.program);
        cmd.args(spec.args)
            .current_dir(root)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null());
        crate::process::hide_console(&mut cmd);
        let mut child = cmd.spawn()?;
        let (stdin, stdout) = match (child.stdin.take(), child.stdout.take()) {
            (Some(stdin), Some(stdout)) => (stdin, stdout),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(io::Error::other("missing stdio pipes"));
            }
        };

        let (out_tx, out_rx) = mpsc::channel::<Value>();
        let (in_tx, in_rx) = mpsc::channel::<Incoming>();

        if let Err(err) = thread::Builder::new()
            .name(format!("lsp-writer-{}", spec.program))
            .spawn(move || {
                let mut writer = io::BufWriter::new(stdin);
                for msg in out_rx {
                    if write_message(&mut writer, &msg).is_err() {
                        break;
                    }
                }
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        if let Err(err) = thread::Builder::new()
            .name(format!("lsp-reader-{}", spec.program))
            .spawn(move || {
                let mut reader = BufReader::new(stdout);
                while let Ok(Some(msg)) = read_message(&mut reader) {
                    if in_tx.send(Incoming::Message(msg)).is_err() {
                        return;
                    }
                    waker();
                }
                let _ = in_tx.send(Incoming::Closed);
                waker();
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }

        let mut entry = Self {
            child,
            outgoing: out_tx,
            incoming: in_rx,
            ready: false,
            pending: HashMap::new(),
            queued_notifications: Vec::new(),
        };
        let root_uri = path_to_uri(root);
        let init_params = json!({
            "processId": std::process::id(),
            "rootUri": root_uri,
            "capabilities": {
                "textDocument": {
                    "publishDiagnostics": {},
                    "definition": { "linkSupport": true },
                    "hover": { "contentFormat": ["markdown", "plaintext"] },
                    "synchronization": { "didSave": true }
                }
            }
        });
        entry.send_request(init_id, PendingKind::Initialize, "initialize", init_params);
        Ok(entry)
    }

    fn send_request(&mut self, id: u64, kind: PendingKind, method: &'static str, params: Value) -> u64 {
        self.pending.insert(id, kind);
        let _ = self.outgoing.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        }));
        id
    }

    fn send_notification(&mut self, method: &'static str, params: Value) {
        if !self.ready && method != "initialized" {
            self.queued_notifications.push((method, params));
            return;
        }
        let _ = self.outgoing.send(json!({
            "jsonrpc": "2.0",
            "method": method,
            "params": params,
        }));
    }
}

type ServerKey = (&'static str, PathBuf);

/// Manages language server processes, open document sync, diagnostics, and
/// definition/hover queries.
#[derive(Default)]
pub struct LspManager {
    servers: HashMap<ServerKey, ServerEntry>,
    unavailable: HashSet<&'static str>,
    failures: HashMap<ServerKey, (u32, Instant)>,
    next_id: u64,
    open_docs: HashMap<PathBuf, (ServerKey, i32, u64)>,
    pending_changes: HashMap<PathBuf, (ServerKey, String, u64, Instant)>,
    diagnostics: HashMap<PathBuf, Arc<[Diagnostic]>>,
}

fn hash_text(text: &str) -> u64 {
    let mut hasher = DefaultHasher::new();
    text.hash(&mut hasher);
    hasher.finish()
}

fn server_request_reply(method: &str, params: &Value) -> Value {
    if method == "workspace/configuration" {
        let count = params
            .get("items")
            .and_then(Value::as_array)
            .map_or(0, Vec::len);
        return Value::Array(vec![Value::Null; count]);
    }
    Value::Null
}

impl LspManager {
    fn alloc_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    fn ensure_server(
        &mut self,
        language: Language,
        root: &Path,
        waker: &Waker,
    ) -> Option<ServerKey> {
        let spec = server_for_language(language)?;
        if self.unavailable.contains(spec.program) {
            return None;
        }
        let key = (spec.program, root.to_path_buf());
        if let Some(&(count, retry_after)) = self.failures.get(&key)
            && (count >= MAX_SERVER_CRASHES || Instant::now() < retry_after)
        {
            return None;
        }
        if !self.servers.contains_key(&key) {
            let init_id = self.alloc_id();
            match ServerEntry::spawn(spec, root, init_id, Arc::clone(waker)) {
                Ok(entry) => {
                    self.servers.insert(key.clone(), entry);
                }
                Err(err) => {
                    if err.kind() == io::ErrorKind::NotFound {
                        self.unavailable.insert(spec.program);
                    } else {
                        self.record_failure(key);
                    }
                    return None;
                }
            }
        }
        Some(key)
    }

    fn record_failure(&mut self, key: ServerKey) {
        let count = self.failures.get(&key).map_or(0, |&(c, _)| c) + 1;
        let backoff = Duration::from_secs(5 * (1u64 << (count - 1).min(4)));
        self.failures.insert(key, (count, Instant::now() + backoff));
    }

    /// Stops all running language servers and clears workspace state.
    pub fn shutdown_all(&mut self) {
        self.servers.clear();
        self.open_docs.clear();
        self.pending_changes.clear();
        self.diagnostics.clear();
        self.failures.clear();
    }

    /// Flushes a debounced `didChange` for `path`, if one is queued.
    pub fn flush_pending_change(&mut self, path: &Path) {
        let Some((key, text, text_hash, _)) = self.pending_changes.remove(path) else {
            return;
        };
        let Some((doc_key, version, last_hash)) = self.open_docs.get_mut(path) else {
            return;
        };
        if *doc_key != key {
            return;
        }
        *last_hash = text_hash;
        *version += 1;
        let version = *version;
        if let Some(server) = self.servers.get_mut(&key) {
            server.send_notification(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": path_to_uri(path), "version": version },
                    "contentChanges": [{ "text": text }],
                }),
            );
        }
    }

    /// Whether a debounced `didChange` is waiting to flush.
    pub fn has_pending_changes(&self) -> bool {
        !self.pending_changes.is_empty()
    }

    /// Synchronizes an open document's full text with its language server.
    /// Initial `didOpen` sends immediately; subsequent edits debounce by 200ms.
    pub fn sync_document(
        &mut self,
        path: &Path,
        language: Language,
        root: &Path,
        text: &str,
        waker: &Waker,
    ) {
        let Some(spec) = server_for_language(language) else {
            // Switching a tab to PlainText or another unsupported language closes it.
            self.close_document(path);
            return;
        };
        let target_key = (spec.program, root.to_path_buf());
        if let Some((existing_key, _, _)) = self.open_docs.get(path)
            && *existing_key != target_key
        {
            self.close_document(path);
        }
        let Some(key) = self.ensure_server(language, root, waker) else { return };
        let text_hash = hash_text(text);
        if let Some((_, _, pending_hash, _)) = self.pending_changes.get(path)
            && *pending_hash == text_hash
        {
            return;
        }
        if let Some((_, _, last_hash)) = self.open_docs.get(path) {
            if *last_hash == text_hash {
                self.pending_changes.remove(path);
                return;
            }
            self.pending_changes.insert(
                path.to_path_buf(),
                (key, text.to_owned(), text_hash, Instant::now() + DID_CHANGE_DEBOUNCE),
            );
            return;
        }
        let uri = path_to_uri(path);
        let Some(server) = self.servers.get_mut(&key) else { return };
        self.open_docs.insert(path.to_path_buf(), (key, 1, text_hash));
        server.send_notification(
            "textDocument/didOpen",
            json!({
                "textDocument": {
                    "uri": uri,
                    "languageId": spec.language_id,
                    "version": 1,
                    "text": text,
                }
            }),
        );
    }

    /// Notifies the language server that a document was saved.
    pub fn save_document(&mut self, path: &Path, text: &str) {
        self.flush_pending_change(path);
        let Some((key, _, _)) = self.open_docs.get(path) else { return };
        if let Some(server) = self.servers.get_mut(key) {
            server.send_notification(
                "textDocument/didSave",
                json!({
                    "textDocument": { "uri": path_to_uri(path) },
                    "text": text,
                }),
            );
        }
    }

    /// Notifies the language server that a document was closed.
    pub fn close_document(&mut self, path: &Path) {
        self.pending_changes.remove(path);
        let Some((key, _, _)) = self.open_docs.remove(path) else { return };
        self.diagnostics.remove(path);
        if let Some(server) = self.servers.get_mut(&key) {
            server.send_notification(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": path_to_uri(path) } }),
            );
        }
    }

    /// Sends a `textDocument/definition` request if a ready server exists.
    pub fn request_definition(
        &mut self,
        path: &Path,
        language: Language,
        root: &Path,
        line: u32,
        utf16_col: u32,
        waker: &Waker,
    ) -> Option<u64> {
        self.flush_pending_change(path);
        let key = self.ensure_server(language, root, waker)?;
        if !self.servers.get(&key)?.ready {
            return None;
        }
        let id = self.alloc_id();
        let server = self.servers.get_mut(&key)?;
        Some(server.send_request(
            id,
            PendingKind::Definition,
            "textDocument/definition",
            json!({
                "textDocument": { "uri": path_to_uri(path) },
                "position": { "line": line, "character": utf16_col },
            }),
        ))
    }

    /// Sends a `textDocument/hover` request if a ready server exists.
    pub fn request_hover(
        &mut self,
        path: &Path,
        language: Language,
        root: &Path,
        line: u32,
        utf16_col: u32,
        waker: &Waker,
    ) -> Option<u64> {
        self.flush_pending_change(path);
        let key = self.ensure_server(language, root, waker)?;
        if !self.servers.get(&key)?.ready {
            return None;
        }
        let id = self.alloc_id();
        let server = self.servers.get_mut(&key)?;
        Some(server.send_request(
            id,
            PendingKind::Hover,
            "textDocument/hover",
            json!({
                "textDocument": { "uri": path_to_uri(path) },
                "position": { "line": line, "character": utf16_col },
            }),
        ))
    }

    /// Sends a `textDocument/rename` request if a ready server exists.
    #[allow(clippy::too_many_arguments)]
    pub fn request_rename(
        &mut self,
        path: &Path,
        language: Language,
        root: &Path,
        line: u32,
        utf16_col: u32,
        new_name: &str,
        waker: &Waker,
    ) -> Option<u64> {
        self.flush_pending_change(path);
        let key = self.ensure_server(language, root, waker)?;
        if !self.servers.get(&key)?.ready {
            return None;
        }
        let id = self.alloc_id();
        let server = self.servers.get_mut(&key)?;
        Some(server.send_request(
            id,
            PendingKind::Rename,
            "textDocument/rename",
            json!({
                "textDocument": { "uri": path_to_uri(path) },
                "position": { "line": line, "character": utf16_col },
                "newName": new_name,
            }),
        ))
    }

    /// Sends a `textDocument/codeAction` request if a ready server exists.
    pub fn request_code_actions(
        &mut self,
        path: &Path,
        language: Language,
        root: &Path,
        line: u32,
        utf16_col: u32,
        waker: &Waker,
    ) -> Option<u64> {
        self.flush_pending_change(path);
        let key = self.ensure_server(language, root, waker)?;
        if !self.servers.get(&key)?.ready {
            return None;
        }
        let diags: Vec<Value> = self
            .diagnostics_for(path)
            .iter()
            .filter(|d| d.start_line <= line && line <= d.end_line)
            .map(|d| {
                json!({
                    "range": {
                        "start": { "line": d.start_line, "character": d.start_col },
                        "end": { "line": d.end_line, "character": d.end_col },
                    },
                    "severity": d.severity as u64,
                    "message": d.message,
                })
            })
            .collect();
        let id = self.alloc_id();
        let server = self.servers.get_mut(&key)?;
        Some(server.send_request(
            id,
            PendingKind::CodeAction,
            "textDocument/codeAction",
            json!({
                "textDocument": { "uri": path_to_uri(path) },
                "range": {
                    "start": { "line": line, "character": utf16_col },
                    "end": { "line": line, "character": utf16_col },
                },
                "context": { "diagnostics": diags },
            }),
        ))
    }

    /// Drains all incoming LSP messages from all running servers and flushes
    /// any debounced `didChange` notifications that are due.
    pub fn poll(&mut self) -> Vec<LspEvent> {
        let now = Instant::now();
        let due: Vec<PathBuf> = self
            .pending_changes
            .iter()
            .filter(|(_, (_, _, _, at))| *at <= now)
            .map(|(p, _)| p.clone())
            .collect();
        for path in due {
            self.flush_pending_change(&path);
        }
        let mut events = Vec::new();
        let mut dead_keys = Vec::new();
        for (key, server) in &mut self.servers {
            while let Ok(msg) = server.incoming.try_recv() {
                match msg {
                    Incoming::Closed => {
                        dead_keys.push(key.clone());
                        break;
                    }
                    Incoming::Message(val) => {
                        let method = val.get("method").and_then(Value::as_str);
                        let raw_id = val.get("id").filter(|v| !v.is_null());
                        if let (Some(method), Some(id)) = (method, raw_id) {
                            // Server-to-client request (numeric or string id).
                            let params = val.get("params").unwrap_or(&Value::Null);
                            let _ = server.outgoing.send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": server_request_reply(method, params),
                            }));
                        } else if let Some(id) = raw_id.and_then(Value::as_u64) {
                            if let Some(kind) = server.pending.remove(&id) {
                                let has_error = val.get("error").is_some_and(|e| !e.is_null());
                                let result = val.get("result").cloned().unwrap_or(Value::Null);
                                match kind {
                                    PendingKind::Initialize => {
                                        if has_error {
                                            dead_keys.push(key.clone());
                                            break;
                                        }
                                        server.ready = true;
                                        server.send_notification("initialized", json!({}));
                                        let queued = std::mem::take(&mut server.queued_notifications);
                                        for (m, p) in queued {
                                            server.send_notification(m, p);
                                        }
                                    }
                                    PendingKind::Definition => {
                                        events.push(LspEvent::Definition {
                                            id,
                                            locations: if has_error { Vec::new() } else { parse_locations(&result) },
                                        });
                                    }
                                    PendingKind::Hover => {
                                        events.push(LspEvent::Hover {
                                            id,
                                            text: if has_error { None } else { parse_hover(&result) },
                                        });
                                    }
                                    PendingKind::Rename => {
                                        events.push(LspEvent::Rename {
                                            id,
                                            edit: if has_error { Vec::new() } else { parse_workspace_edit(&result) },
                                        });
                                    }
                                    PendingKind::CodeAction => {
                                        events.push(LspEvent::CodeActions {
                                            id,
                                            actions: if has_error { Vec::new() } else { parse_code_actions(&result) },
                                        });
                                    }
                                }
                            }
                        } else if method == Some("textDocument/publishDiagnostics")
                            && let Some(params) = val.get("params")
                            && let Some((path, diags)) = parse_publish_diagnostics(params)
                        {
                            if diags.is_empty() {
                                self.diagnostics.remove(&path);
                            } else {
                                self.diagnostics.insert(path, Arc::from(diags));
                            }
                            events.push(LspEvent::DiagnosticsUpdated);
                        }
                    }
                }
            }
        }
        for key in dead_keys {
            self.servers.remove(&key);
            self.record_failure(key.clone());
            let mut cleared = false;
            let stale_paths: Vec<PathBuf> = self
                .open_docs
                .iter()
                .filter(|(_, (k, _, _))| *k == key)
                .map(|(p, _)| p.clone())
                .collect();
            for path in stale_paths {
                self.open_docs.remove(&path);
                self.pending_changes.remove(&path);
                if self.diagnostics.remove(&path).is_some() {
                    cleared = true;
                }
            }
            if cleared {
                events.push(LspEvent::DiagnosticsUpdated);
            }
        }
        events
    }

    pub fn diagnostics_for(&self, path: &Path) -> Arc<[Diagnostic]> {
        self.diagnostics
            .get(path)
            .cloned()
            .unwrap_or_else(|| Arc::from([]))
    }

    pub fn all_diagnostics(&self) -> Vec<(&PathBuf, &[Diagnostic])> {
        let mut out: Vec<_> = self
            .diagnostics
            .iter()
            .filter(|(_, d)| !d.is_empty())
            .map(|(p, d)| (p, d.as_ref()))
            .collect();
        out.sort_by(|a, b| a.0.cmp(b.0));
        out
    }

    pub fn has_any_diagnostics(&self) -> bool {
        self.diagnostics.values().any(|d| !d.is_empty())
    }

    pub fn counts(&self) -> (usize, usize) {
        let (mut errors, mut warnings) = (0, 0);
        for diags in self.diagnostics.values() {
            for d in diags.iter() {
                match d.severity {
                    Severity::Error => errors += 1,
                    Severity::Warning => warnings += 1,
                    Severity::Information | Severity::Hint => {}
                }
            }
        }
        (errors, warnings)
    }
}

pub fn parse_publish_diagnostics(params: &Value) -> Option<(PathBuf, Vec<Diagnostic>)> {
    let uri = params.get("uri")?.as_str()?;
    let path = uri_to_path(uri)?;
    let list = params.get("diagnostics")?.as_array()?;
    let mut diags = Vec::with_capacity(list.len());
    for item in list {
        let Some(range) = item.get("range") else { continue };
        let start = range.get("start");
        let end = range.get("end");
        let start_line = start.and_then(|s| s.get("line")).and_then(Value::as_u64).unwrap_or(0) as u32;
        let start_col = start.and_then(|s| s.get("character")).and_then(Value::as_u64).unwrap_or(0) as u32;
        let end_line = end.and_then(|s| s.get("line")).and_then(Value::as_u64).unwrap_or(start_line as u64) as u32;
        let end_col = end.and_then(|s| s.get("character")).and_then(Value::as_u64).unwrap_or(start_col as u64) as u32;
        let severity = Severity::from_lsp(item.get("severity").and_then(Value::as_u64));
        let message = item
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        diags.push(Diagnostic {
            start_line,
            start_col,
            end_line,
            end_col,
            severity,
            message,
        });
    }
    Some((path, diags))
}

pub fn parse_locations(result: &Value) -> Vec<Location> {
    let items = match result {
        Value::Array(arr) => arr.as_slice(),
        Value::Object(_) => std::slice::from_ref(result),
        _ => return Vec::new(),
    };
    let mut out = Vec::new();
    for item in items {
        let (uri, range) = if let Some(uri) = item.get("targetUri").and_then(Value::as_str) {
            (uri, item.get("targetSelectionRange").or_else(|| item.get("targetRange")))
        } else if let Some(uri) = item.get("uri").and_then(Value::as_str) {
            (uri, item.get("range"))
        } else {
            continue;
        };
        let Some(path) = uri_to_path(uri) else { continue };
        let start = range.and_then(|r| r.get("start"));
        let line = start.and_then(|s| s.get("line")).and_then(Value::as_u64).unwrap_or(0) as u32;
        let col = start.and_then(|s| s.get("character")).and_then(Value::as_u64).unwrap_or(0) as u32;
        out.push(Location { path, line, col });
    }
    out
}

pub fn parse_hover(result: &Value) -> Option<String> {
    let contents = result.get("contents")?;
    let text = match contents {
        Value::String(s) => s.clone(),
        Value::Object(obj) => obj.get("value").and_then(Value::as_str)?.to_owned(),
        Value::Array(arr) => arr
            .iter()
            .filter_map(|v| match v {
                Value::String(s) => Some(s.as_str()),
                Value::Object(o) => o.get("value").and_then(Value::as_str),
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("\n\n"),
        _ => return None,
    };
    let trimmed = text.trim();
    if trimmed.is_empty() { None } else { Some(trimmed.to_owned()) }
}

fn parse_text_edits(list: &[Value]) -> Vec<TextEdit> {
    let mut edits = Vec::with_capacity(list.len());
    for item in list {
        let Some(range) = item.get("range") else { continue };
        let start = range.get("start");
        let end = range.get("end");
        let start_line = start.and_then(|s| s.get("line")).and_then(Value::as_u64).unwrap_or(0) as u32;
        let start_col = start.and_then(|s| s.get("character")).and_then(Value::as_u64).unwrap_or(0) as u32;
        let end_line = end.and_then(|s| s.get("line")).and_then(Value::as_u64).unwrap_or(start_line as u64) as u32;
        let end_col = end.and_then(|s| s.get("character")).and_then(Value::as_u64).unwrap_or(start_col as u64) as u32;
        let Some(new_text) = item.get("newText").and_then(Value::as_str) else { continue };
        edits.push(TextEdit {
            start_line,
            start_col,
            end_line,
            end_col,
            new_text: new_text.to_owned(),
        });
    }
    edits
}

/// Parses an LSP `WorkspaceEdit` (`changes` and/or `documentChanges`).
pub fn parse_workspace_edit(value: &Value) -> WorkspaceEdit {
    let mut by_path: HashMap<PathBuf, Vec<TextEdit>> = HashMap::new();
    if let Some(changes) = value.get("changes").and_then(Value::as_object) {
        for (uri, edits_val) in changes {
            if let (Some(path), Some(arr)) = (uri_to_path(uri), edits_val.as_array()) {
                by_path.entry(path).or_default().extend(parse_text_edits(arr));
            }
        }
    }
    if let Some(doc_changes) = value.get("documentChanges").and_then(Value::as_array) {
        for entry in doc_changes {
            let uri = entry
                .get("textDocument")
                .and_then(|d| d.get("uri"))
                .and_then(Value::as_str);
            let edits_arr = entry.get("edits").and_then(Value::as_array);
            if let (Some(uri), Some(arr)) = (uri, edits_arr)
                && let Some(path) = uri_to_path(uri)
            {
                by_path.entry(path).or_default().extend(parse_text_edits(arr));
            }
        }
    }
    let mut out: WorkspaceEdit = by_path.into_iter().filter(|(_, e)| !e.is_empty()).collect();
    out.sort_by(|a, b| a.0.cmp(&b.0));
    out
}

/// Parses an LSP `textDocument/codeAction` response, keeping actions with edits.
pub fn parse_code_actions(result: &Value) -> Vec<CodeAction> {
    let Some(arr) = result.as_array() else {
        return Vec::new();
    };
    let mut actions = Vec::new();
    for item in arr {
        let Some(title) = item.get("title").and_then(Value::as_str) else { continue };
        let Some(edit_val) = item.get("edit") else { continue };
        let edit = parse_workspace_edit(edit_val);
        if !edit.is_empty() {
            actions.push(CodeAction { title: title.to_owned(), edit });
        }
    }
    actions
}

/// Applies a set of non-overlapping LSP `TextEdit`s to `text` in reverse order.
pub fn apply_text_edits(text: &str, edits: &[TextEdit]) -> String {
    let mut resolved: Vec<(usize, usize, &str)> = edits
        .iter()
        .map(|e| {
            let start = pos_to_char(text, e.start_line, e.start_col);
            let end = pos_to_char(text, e.end_line, e.end_col).max(start);
            (start, end, e.new_text.as_str())
        })
        .collect();
    resolved.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| b.1.cmp(&a.1)));
    let mut out = text.to_owned();
    for (start_ch, end_ch, replacement) in resolved {
        let start_b = out.char_indices().nth(start_ch).map_or(out.len(), |(b, _)| b);
        let end_b = out.char_indices().nth(end_ch).map_or(out.len(), |(b, _)| b);
        if start_b <= end_b {
            out.replace_range(start_b..end_b, replacement);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_content_length_round_trip() {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": "initialize"});
        let mut buf = Vec::new();
        write_message(&mut buf, &msg).unwrap();
        let mut reader = BufReader::new(buf.as_slice());
        let parsed = read_message(&mut reader).unwrap().unwrap();
        assert_eq!(parsed, msg);
        assert_eq!(read_message(&mut reader).unwrap(), None);
    }

    #[test]
    fn test_uri_and_path_round_trip() {
        let p = Path::new("/tmp/my project/café/main.rs");
        let uri = path_to_uri(p);
        assert_eq!(uri, "file:///tmp/my%20project/caf%C3%A9/main.rs");
        assert_eq!(uri_to_path(&uri), Some(p.to_path_buf()));
        assert_eq!(
            uri_to_path("file://localhost/tmp/main.rs"),
            Some(PathBuf::from("/tmp/main.rs"))
        );
    }

    #[test]
    fn test_utf16_position_conversions() {
        let text = "a🦀b\r\ncd";
        // '🦀' takes 2 UTF-16 code units, so 'b' is at col 3 (char index 2).
        assert_eq!(pos_to_char(text, 0, 3), 2);
        // End-of-line column stops before `\r` in CRLF.
        assert_eq!(pos_to_char(text, 0, 99), 3);
        assert_eq!(char_to_pos(text, 2), (0, 3));
        assert_eq!(pos_to_char(text, 1, 1), 6);
        assert_eq!(char_to_pos(text, 6), (1, 1));
    }

    #[test]
    fn test_workspace_configuration_reply_matches_item_count() {
        let reply = server_request_reply(
            "workspace/configuration",
            &json!({"items": [{"section": "rust"}, {"section": "cargo"}]}),
        );
        assert_eq!(reply, json!([null, null]));
        assert_eq!(server_request_reply("client/registerCapability", &json!({})), Value::Null);
    }

    #[test]
    fn test_parse_publish_diagnostics_and_locations_and_hover() {
        let diag_params = json!({
            "uri": "file:///tmp/main.rs",
            "diagnostics": [
                {
                    "range": { "start": { "line": 2, "character": 4 }, "end": { "line": 2, "character": 9 } },
                    "severity": 1,
                    "message": "cannot find value"
                }
            ]
        });
        let (path, diags) = parse_publish_diagnostics(&diag_params).unwrap();
        assert_eq!(path, PathBuf::from("/tmp/main.rs"));
        assert_eq!(diags.len(), 1);
        assert_eq!(diags[0].severity, Severity::Error);
        assert_eq!(diags[0].message, "cannot find value");

        let loc_res = json!([
            {
                "targetUri": "file:///tmp/lib.rs",
                "targetSelectionRange": { "start": { "line": 10, "character": 3 }, "end": { "line": 10, "character": 7 } }
            }
        ]);
        let locs = parse_locations(&loc_res);
        assert_eq!(locs, vec![Location { path: PathBuf::from("/tmp/lib.rs"), line: 10, col: 3 }]);

        let hover_res = json!({ "contents": { "kind": "markdown", "value": "fn main()" } });
        assert_eq!(parse_hover(&hover_res).as_deref(), Some("fn main()"));
    }

    #[test]
    fn test_parse_workspace_edit_changes_and_document_changes() {
        let edit = parse_workspace_edit(&json!({
            "changes": {
                "file:///tmp/a.rs": [
                    {
                        "range": { "start": { "line": 0, "character": 4 }, "end": { "line": 0, "character": 7 } },
                        "newText": "bar"
                    }
                ]
            },
            "documentChanges": [
                {
                    "textDocument": { "uri": "file:///tmp/b.rs", "version": 1 },
                    "edits": [
                        {
                            "range": { "start": { "line": 1, "character": 0 }, "end": { "line": 1, "character": 3 } },
                            "newText": "baz"
                        }
                    ]
                }
            ]
        }));
        assert_eq!(edit.len(), 2);
        assert_eq!(edit[0].0, PathBuf::from("/tmp/a.rs"));
        assert_eq!(edit[0].1[0].new_text, "bar");
        assert_eq!(edit[1].0, PathBuf::from("/tmp/b.rs"));
        assert_eq!(edit[1].1[0].new_text, "baz");
    }

    #[test]
    fn test_parse_code_actions_filters_editless_entries() {
        let actions = parse_code_actions(&json!([
            { "title": "Command only", "command": { "title": "Run", "command": "x" } },
            {
                "title": "Import std::fmt",
                "edit": {
                    "changes": {
                        "file:///tmp/main.rs": [
                            {
                                "range": { "start": { "line": 0, "character": 0 }, "end": { "line": 0, "character": 0 } },
                                "newText": "use std::fmt;\n"
                            }
                        ]
                    }
                }
            }
        ]));
        assert_eq!(actions.len(), 1);
        assert_eq!(actions[0].title, "Import std::fmt");
        assert_eq!(actions[0].edit.len(), 1);
    }

    #[test]
    fn test_apply_text_edits_reverse_order_and_utf16() {
        let src = "let 🦀 = foo;\nlet y = foo;\n";
        let edits = vec![
            TextEdit {
                start_line: 0,
                start_col: 9,
                end_line: 0,
                end_col: 12,
                new_text: "renamed".to_owned(),
            },
            TextEdit {
                start_line: 1,
                start_col: 8,
                end_line: 1,
                end_col: 11,
                new_text: "renamed".to_owned(),
            },
        ];
        assert_eq!(
            apply_text_edits(src, &edits),
            "let 🦀 = renamed;\nlet y = renamed;\n"
        );
    }
}
