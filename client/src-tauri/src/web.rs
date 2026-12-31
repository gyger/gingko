// Embedded local HTTP + WebSocket server for remote browser access (e.g. via Tailscale).
// Bound strictly to 127.0.0.1 and scoped exclusively to currently open + recent documents.

use std::net::TcpListener as StdTcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};

use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::{header, HeaderValue, StatusCode, Uri};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use futures_util::{SinkExt, StreamExt};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use tokio::sync::{broadcast, oneshot};

pub const DEFAULT_PORT: u16 = 4193;

/* ==== Public wire types ==== */

#[derive(Clone, Debug, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum WebEvent {
    FileChanged {
        #[serde(rename = "docId")]
        doc_id: String,
        content: String,
        hash: String,
        #[serde(rename = "originClientId", skip_serializing_if = "Option::is_none")]
        origin_client_id: Option<String>,
    },
    DesktopEditMode {
        #[serde(rename = "docId")]
        doc_id: String,
        editing: bool,
    },
    DocsListChanged,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDocSummary {
    pub id: String,
    pub name: String,
    pub is_open: bool,
    pub is_untitled: bool,
    pub is_desktop_editing: bool,
    pub mtime_ms: f64,
    pub atime_ms: f64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDocInit {
    pub id: String,
    pub name: String,
    pub file_path: String,
    pub file_data: Option<String>,
    pub file_settings: Value,
    pub undo_data: Vec<Value>,
    pub is_untitled: bool,
    pub hash: String,
    pub is_desktop_editing: bool,
    pub is_open: bool,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebDocHead {
    pub hash: String,
    pub is_desktop_editing: bool,
    pub is_open: bool,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSaveRequest {
    pub data: String,
    pub base_hash: Option<String>,
    #[serde(default)]
    pub force: bool,
    #[serde(default)]
    pub client_id: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSaveResponse {
    pub file_path: String,
    pub timestamp: f64,
    pub is_untitled: bool,
    pub hash: String,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebCommitRequest {
    pub objects: Vec<Value>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebSettingRequest {
    pub key: String,
    pub value: Value,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WebExportDocxRequest {
    pub content: String,
}

#[derive(Debug)]
pub enum WebError {
    NotFound,
    Conflict {
        current_hash: String,
        content: String,
    },
    BadRequest(String),
    Internal(String),
}

impl IntoResponse for WebError {
    fn into_response(self) -> Response {
        match self {
            WebError::NotFound => (
                StatusCode::NOT_FOUND,
                Json(json!({ "error": "Document not found" })),
            )
                .into_response(),
            WebError::Conflict {
                current_hash,
                content,
            } => (
                StatusCode::CONFLICT,
                Json(json!({
                    "error": "conflict",
                    "currentHash": current_hash,
                    "content": content,
                })),
            )
                .into_response(),
            WebError::BadRequest(msg) => (
                StatusCode::BAD_REQUEST,
                Json(json!({ "error": msg })),
            )
                .into_response(),
            WebError::Internal(msg) => (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({ "error": msg })),
            )
                .into_response(),
        }
    }
}

/* ==== Backend trait ==== */

pub trait WebBackend: Send + Sync + 'static {
    fn list_docs(&self) -> Vec<WebDocSummary>;
    fn get_doc(&self, id: &str) -> Result<WebDocInit, WebError>;
    fn get_doc_head(&self, id: &str) -> Result<WebDocHead, WebError>;
    fn save_doc(&self, id: &str, req: WebSaveRequest) -> Result<WebSaveResponse, WebError>;
    fn commit_doc(&self, id: &str, objects: Vec<Value>) -> Result<(), WebError>;
    fn set_doc_setting(&self, id: &str, key: String, value: Value) -> Result<(), WebError>;
    fn export_docx(&self, id: &str, content: String) -> Result<Vec<u8>, WebError>;
    fn get_asset(&self, path: &str) -> Option<(Vec<u8>, String)>;
    fn subscribe_events(&self) -> broadcast::Receiver<WebEvent>;
    /// Optional RAII guard keeping a file watcher alive for the lifetime of a WS connection.
    fn watch_doc(&self, id: &str) -> Option<Box<dyn Send + Sync>>;
}

/* ==== Helpers ==== */

/// Stable, opaque document ID derived from the canonical file path.
pub fn doc_id_for_path(path: &Path) -> String {
    let canonical = std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf());
    let mut hasher = Sha1::new();
    hasher.update(canonical.to_string_lossy().as_bytes());
    let full = hex::encode(hasher.finalize());
    full[..16].to_string()
}

pub fn guess_mime(path: &str) -> &'static str {
    let ext = Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase());
    match ext.as_deref() {
        Some("html") | Some("htm") => "text/html; charset=utf-8",
        Some("js") | Some("mjs") => "application/javascript; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("json") => "application/json; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("ico") => "image/x-icon",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        _ => "application/octet-stream",
    }
}

/* ==== Server lifecycle manager ==== */

pub struct WebServerManager {
    inner: Mutex<Option<RunningServer>>,
}

struct RunningServer {
    port: u16,
    shutdown_tx: oneshot::Sender<()>,
}

impl Default for WebServerManager {
    fn default() -> Self {
        Self {
            inner: Mutex::new(None),
        }
    }
}

impl WebServerManager {
    pub fn running_port(&self) -> Option<u16> {
        self.inner.lock().unwrap().as_ref().map(|r| r.port)
    }

    pub fn is_running(&self) -> bool {
        self.inner.lock().unwrap().is_some()
    }

    /// Binds synchronously on `127.0.0.1:<port>` so port conflicts surface immediately,
    /// then spawns `axum::serve` onto the provided Tokio runtime handle.
    pub fn start(
        &self,
        rt: &tokio::runtime::Handle,
        backend: Arc<dyn WebBackend>,
        port: u16,
    ) -> Result<u16, String> {
        let mut guard = self.inner.lock().unwrap();
        if let Some(ref existing) = *guard {
            return Ok(existing.port);
        }

        let std_listener = StdTcpListener::bind(("127.0.0.1", port))
            .map_err(|e| format!("Could not bind 127.0.0.1:{}: {}", port, e))?;
        let actual_port = std_listener
            .local_addr()
            .map_err(|e| e.to_string())?
            .port();
        std_listener
            .set_nonblocking(true)
            .map_err(|e| e.to_string())?;

        let (shutdown_tx, shutdown_rx) = oneshot::channel::<()>();
        let router = build_router(backend);

        rt.spawn(async move {
            let Ok(listener) = tokio::net::TcpListener::from_std(std_listener) else {
                return;
            };
            let _ = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    let _ = shutdown_rx.await;
                })
                .await;
        });

        *guard = Some(RunningServer {
            port: actual_port,
            shutdown_tx,
        });
        Ok(actual_port)
    }

    pub fn stop(&self) {
        let running = self.inner.lock().unwrap().take();
        if let Some(r) = running {
            let _ = r.shutdown_tx.send(());
        }
    }
}

/* ==== Router & handlers ==== */

#[derive(Clone)]
struct RouterState {
    backend: Arc<dyn WebBackend>,
}

pub fn build_router(backend: Arc<dyn WebBackend>) -> Router {
    let state = RouterState { backend };
    Router::new()
        .route("/", get(serve_home))
        .route("/doc", get(serve_doc_page))
        .route("/doc/{id}", get(redirect_doc_page))
        .route("/api/docs", get(api_list_docs))
        .route("/api/docs/{id}", get(api_get_doc))
        .route("/api/docs/{id}/head", get(api_get_doc_head))
        .route("/api/docs/{id}/save", post(api_save_doc))
        .route("/api/docs/{id}/commit", post(api_commit_doc))
        .route("/api/docs/{id}/settings", post(api_set_doc_setting))
        .route("/api/docs/{id}/export/docx", post(api_export_docx))
        .route("/api/docs/{id}/ws", get(api_doc_ws))
        .route("/api/events/ws", get(api_events_ws))
        .fallback(get(serve_asset))
        .with_state(state)
}

fn asset_response(bytes: Vec<u8>, mime: String, cache: &'static str) -> Response {
    let mut res = Response::new(axum::body::Body::from(bytes));
    if let Ok(val) = HeaderValue::from_str(&mime) {
        res.headers_mut().insert(header::CONTENT_TYPE, val);
    }
    res.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static(cache));
    res
}

async fn serve_home(State(state): State<RouterState>) -> Response {
    match state.backend.get_asset("web-home.html") {
        Some((bytes, mime)) => asset_response(bytes, mime, "no-cache"),
        None => (StatusCode::NOT_FOUND, "web-home.html not found").into_response(),
    }
}

#[derive(Deserialize)]
struct DocPageQuery {
    id: Option<String>,
}

async fn serve_doc_page(
    State(state): State<RouterState>,
    Query(query): Query<DocPageQuery>,
) -> Response {
    let Some(id) = query.id.filter(|s| !s.is_empty()) else {
        return Redirect::temporary("/").into_response();
    };
    if state.backend.get_doc_head(&id).is_err() {
        return (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/html; charset=utf-8")],
            "<!doctype html><html><body style=\"font-family:system-ui;padding:2rem\">\
             <h2>Document not found</h2>\
             <p>This document is no longer open or in your recent documents list.</p>\
             <p><a href=\"/\">Back to documents</a></p></body></html>",
        )
            .into_response();
    }
    match state.backend.get_asset("renderer.html") {
        Some((bytes, mime)) => asset_response(bytes, mime, "no-cache"),
        None => (StatusCode::NOT_FOUND, "renderer.html not found").into_response(),
    }
}

async fn redirect_doc_page(AxumPath(id): AxumPath<String>) -> Redirect {
    Redirect::temporary(&format!("/doc?id={}", id))
}

async fn serve_asset(State(state): State<RouterState>, uri: Uri) -> Response {
    let raw = uri.path().trim_start_matches('/');
    if raw.is_empty() || raw.contains("..") || raw.contains('\\') {
        return StatusCode::NOT_FOUND.into_response();
    }
    match state.backend.get_asset(raw) {
        Some((bytes, mime)) => {
            let cache = if raw.ends_with(".woff2")
                || raw.ends_with(".woff")
                || raw.ends_with(".ttf")
                || raw.ends_with(".png")
                || raw.ends_with(".ico")
            {
                "public, max-age=86400"
            } else {
                "no-cache"
            };
            asset_response(bytes, mime, cache)
        }
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

async fn api_list_docs(State(state): State<RouterState>) -> Json<Vec<WebDocSummary>> {
    Json(state.backend.list_docs())
}

async fn api_get_doc(
    State(state): State<RouterState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<WebDocInit>, WebError> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.get_doc(&id))
        .await
        .map_err(|e| WebError::Internal(e.to_string()))?
        .map(Json)
}

async fn api_get_doc_head(
    State(state): State<RouterState>,
    AxumPath(id): AxumPath<String>,
) -> Result<Json<WebDocHead>, WebError> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.get_doc_head(&id))
        .await
        .map_err(|e| WebError::Internal(e.to_string()))?
        .map(Json)
}

async fn api_save_doc(
    State(state): State<RouterState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<WebSaveRequest>,
) -> Result<Json<WebSaveResponse>, WebError> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.save_doc(&id, req))
        .await
        .map_err(|e| WebError::Internal(e.to_string()))?
        .map(Json)
}

async fn api_commit_doc(
    State(state): State<RouterState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<WebCommitRequest>,
) -> Result<StatusCode, WebError> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.commit_doc(&id, req.objects))
        .await
        .map_err(|e| WebError::Internal(e.to_string()))??;
    Ok(StatusCode::NO_CONTENT)
}

async fn api_set_doc_setting(
    State(state): State<RouterState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<WebSettingRequest>,
) -> Result<StatusCode, WebError> {
    let backend = state.backend.clone();
    tokio::task::spawn_blocking(move || backend.set_doc_setting(&id, req.key, req.value))
        .await
        .map_err(|e| WebError::Internal(e.to_string()))??;
    Ok(StatusCode::NO_CONTENT)
}

async fn api_export_docx(
    State(state): State<RouterState>,
    AxumPath(id): AxumPath<String>,
    Json(req): Json<WebExportDocxRequest>,
) -> Result<Response, WebError> {
    let backend = state.backend.clone();
    let bytes = tokio::task::spawn_blocking(move || backend.export_docx(&id, req.content))
        .await
        .map_err(|e| WebError::Internal(e.to_string()))??;
    Ok(asset_response(
        bytes,
        "application/vnd.openxmlformats-officedocument.wordprocessingml.document".into(),
        "no-store",
    ))
}

async fn api_doc_ws(
    State(state): State<RouterState>,
    AxumPath(id): AxumPath<String>,
    ws: WebSocketUpgrade,
) -> Result<Response, WebError> {
    // Reject unknown document IDs before upgrading.
    let head = state.backend.get_doc_head(&id)?;
    let backend = state.backend.clone();
    Ok(ws.on_upgrade(move |socket| handle_doc_ws(socket, backend, id, head)))
}

async fn handle_doc_ws(
    socket: WebSocket,
    backend: Arc<dyn WebBackend>,
    doc_id: String,
    initial_head: WebDocHead,
) {
    let mut rx = backend.subscribe_events();
    let _watch_guard = backend.watch_doc(&doc_id);
    let (mut ws_tx, mut ws_rx) = socket.split();

    // Send initial head immediately so reconnecting clients can detect missed changes.
    let init_msg = json!({
        "type": "head",
        "hash": initial_head.hash,
        "isDesktopEditing": initial_head.is_desktop_editing,
        "isOpen": initial_head.is_open,
    });
    if ws_tx
        .send(Message::Text(init_msg.to_string().into()))
        .await
        .is_err()
    {
        return;
    }

    loop {
        tokio::select! {
            evt = rx.recv() => {
                match evt {
                    Ok(ev) => {
                        let matches = match &ev {
                            WebEvent::FileChanged { doc_id: d, .. } => d == &doc_id,
                            WebEvent::DesktopEditMode { doc_id: d, .. } => d == &doc_id,
                            WebEvent::DocsListChanged => false,
                        };
                        if matches {
                            if let Ok(txt) = serde_json::to_string(&ev) {
                                if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        // Missed events: send current head so client can resync.
                        if let Ok(head) = backend.get_doc_head(&doc_id) {
                            let msg = json!({
                                "type": "head",
                                "hash": head.hash,
                                "isDesktopEditing": head.is_desktop_editing,
                                "isOpen": head.is_open,
                            });
                            if ws_tx.send(Message::Text(msg.to_string().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Text(text))) => {
                        if text.contains("sync") {
                            if let Ok(head) = backend.get_doc_head(&doc_id) {
                                let msg = json!({
                                    "type": "head",
                                    "hash": head.hash,
                                    "isDesktopEditing": head.is_desktop_editing,
                                    "isOpen": head.is_open,
                                });
                                if ws_tx.send(Message::Text(msg.to_string().into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Some(Ok(Message::Ping(payload))) => {
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

async fn api_events_ws(State(state): State<RouterState>, ws: WebSocketUpgrade) -> Response {
    let backend = state.backend.clone();
    ws.on_upgrade(move |socket| handle_events_ws(socket, backend))
}

async fn handle_events_ws(socket: WebSocket, backend: Arc<dyn WebBackend>) {
    let mut rx = backend.subscribe_events();
    let (mut ws_tx, mut ws_rx) = socket.split();

    loop {
        tokio::select! {
            evt = rx.recv() => {
                match evt {
                    Ok(ev) => {
                        let send_it = matches!(
                            ev,
                            WebEvent::DocsListChanged | WebEvent::DesktopEditMode { .. }
                        );
                        if send_it {
                            if let Ok(txt) = serde_json::to_string(&ev) {
                                if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                                    break;
                                }
                            }
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let msg = json!({ "type": "docsListChanged" });
                        if ws_tx.send(Message::Text(msg.to_string().into())).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
            incoming = ws_rx.next() => {
                match incoming {
                    Some(Ok(Message::Ping(payload))) => {
                        if ws_tx.send(Message::Pong(payload)).await.is_err() {
                            break;
                        }
                    }
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
        }
    }
}

/* ==== Tests ==== */

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    struct FakeDoc {
        name: String,
        content: String,
        is_open: bool,
        is_desktop_editing: bool,
        settings: Value,
        undo: HashMap<String, Value>,
    }

    struct FakeBackend {
        docs: Mutex<HashMap<String, FakeDoc>>,
        assets: HashMap<String, (Vec<u8>, String)>,
        events: broadcast::Sender<WebEvent>,
    }

    impl FakeBackend {
        fn new() -> Arc<Self> {
            let (events, _) = broadcast::channel(32);
            let mut docs = HashMap::new();
            docs.insert(
                "doc1".into(),
                FakeDoc {
                    name: "Notes".into(),
                    content: "<gingko-card id=\"1\">Hello</gingko-card>".into(),
                    is_open: true,
                    is_desktop_editing: false,
                    settings: json!({ "theme": "dark" }),
                    undo: HashMap::new(),
                },
            );
            let mut assets = HashMap::new();
            assets.insert(
                "web-home.html".into(),
                (b"<h1>Home</h1>".to_vec(), "text/html; charset=utf-8".into()),
            );
            assets.insert(
                "renderer.html".into(),
                (b"<h1>Doc</h1>".to_vec(), "text/html; charset=utf-8".into()),
            );
            assets.insert(
                "style.css".into(),
                (b"body{}".to_vec(), "text/css; charset=utf-8".into()),
            );
            Arc::new(Self {
                docs: Mutex::new(docs),
                assets,
                events,
            })
        }

        fn hash_str(s: &str) -> String {
            let mut h = Sha1::new();
            h.update(s.as_bytes());
            hex::encode(h.finalize())
        }
    }

    impl WebBackend for FakeBackend {
        fn list_docs(&self) -> Vec<WebDocSummary> {
            self.docs
                .lock()
                .unwrap()
                .iter()
                .map(|(id, d)| WebDocSummary {
                    id: id.clone(),
                    name: d.name.clone(),
                    is_open: d.is_open,
                    is_untitled: false,
                    is_desktop_editing: d.is_desktop_editing,
                    mtime_ms: 1000.0,
                    atime_ms: 1000.0,
                })
                .collect()
        }

        fn get_doc(&self, id: &str) -> Result<WebDocInit, WebError> {
            let docs = self.docs.lock().unwrap();
            let d = docs.get(id).ok_or(WebError::NotFound)?;
            Ok(WebDocInit {
                id: id.into(),
                name: d.name.clone(),
                file_path: format!("{}.gkw", d.name),
                file_data: Some(d.content.clone()),
                file_settings: d.settings.clone(),
                undo_data: d.undo.values().cloned().collect(),
                is_untitled: false,
                hash: Self::hash_str(&d.content),
                is_desktop_editing: d.is_desktop_editing,
                is_open: d.is_open,
            })
        }

        fn get_doc_head(&self, id: &str) -> Result<WebDocHead, WebError> {
            let docs = self.docs.lock().unwrap();
            let d = docs.get(id).ok_or(WebError::NotFound)?;
            Ok(WebDocHead {
                hash: Self::hash_str(&d.content),
                is_desktop_editing: d.is_desktop_editing,
                is_open: d.is_open,
            })
        }

        fn save_doc(&self, id: &str, req: WebSaveRequest) -> Result<WebSaveResponse, WebError> {
            let mut docs = self.docs.lock().unwrap();
            let d = docs.get_mut(id).ok_or(WebError::NotFound)?;
            let current = Self::hash_str(&d.content);
            if !req.force {
                if let Some(ref base) = req.base_hash {
                    if base != &current {
                        return Err(WebError::Conflict {
                            current_hash: current,
                            content: d.content.clone(),
                        });
                    }
                }
            }
            d.content = req.data.clone();
            let new_hash = Self::hash_str(&d.content);
            let _ = self.events.send(WebEvent::FileChanged {
                doc_id: id.into(),
                content: req.data,
                hash: new_hash.clone(),
                origin_client_id: req.client_id,
            });
            Ok(WebSaveResponse {
                file_path: format!("{}.gkw", d.name),
                timestamp: 2000.0,
                is_untitled: false,
                hash: new_hash,
            })
        }

        fn commit_doc(&self, id: &str, objects: Vec<Value>) -> Result<(), WebError> {
            let mut docs = self.docs.lock().unwrap();
            let d = docs.get_mut(id).ok_or(WebError::NotFound)?;
            for obj in objects {
                if let Some(oid) = obj.get("_id").and_then(|v| v.as_str()) {
                    d.undo.insert(oid.into(), obj);
                }
            }
            Ok(())
        }

        fn set_doc_setting(&self, id: &str, key: String, value: Value) -> Result<(), WebError> {
            let mut docs = self.docs.lock().unwrap();
            let d = docs.get_mut(id).ok_or(WebError::NotFound)?;
            d.settings[key] = value;
            Ok(())
        }

        fn export_docx(&self, _id: &str, _content: String) -> Result<Vec<u8>, WebError> {
            Ok(b"PK\x03\x04fake-docx".to_vec())
        }

        fn get_asset(&self, path: &str) -> Option<(Vec<u8>, String)> {
            self.assets.get(path).cloned()
        }

        fn subscribe_events(&self) -> broadcast::Receiver<WebEvent> {
            self.events.subscribe()
        }

        fn watch_doc(&self, _id: &str) -> Option<Box<dyn Send + Sync>> {
            None
        }
    }

    async fn http_req(
        port: u16,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> (u16, String) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let body_bytes = body.unwrap_or("").as_bytes();
        let req = if body.is_some() {
            format!(
                "{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
                method,
                path,
                body_bytes.len(),
                body.unwrap()
            )
        } else {
            format!(
                "{} {} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n\r\n",
                method, path
            )
        };
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        stream.read_to_string(&mut resp).await.unwrap();
        let (head, resp_body) = resp.split_once("\r\n\r\n").unwrap_or((&resp, ""));
        let status: u16 = head
            .lines()
            .next()
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, resp_body.to_string())
    }

    #[test]
    fn doc_id_is_stable_16_hex() {
        let p = PathBuf::from("/tmp/some-test-gingko-file.gkw");
        let id1 = doc_id_for_path(&p);
        let id2 = doc_id_for_path(&p);
        assert_eq!(id1, id2);
        assert_eq!(id1.len(), 16);
        assert!(id1.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[tokio::test]
    async fn server_crud_and_conflict_detection() {
        let backend = FakeBackend::new();
        let mgr = WebServerManager::default();
        let rt = tokio::runtime::Handle::current();
        let port = mgr.start(&rt, backend.clone(), 0).expect("start server");
        assert!(mgr.is_running());

        // 1. Home page and static assets
        let (status, body) = http_req(port, "GET", "/", None).await;
        assert_eq!(status, 200);
        assert!(body.contains("Home"));

        let (status, _) = http_req(port, "GET", "/../etc/passwd", None).await;
        assert_eq!(status, 404);

        // 2. List docs
        let (status, body) = http_req(port, "GET", "/api/docs", None).await;
        assert_eq!(status, 200);
        let docs: Vec<WebDocSummary> = serde_json::from_str(&body).unwrap();
        assert_eq!(docs.len(), 1);
        assert_eq!(docs[0].id, "doc1");

        // 3. Unknown doc rejected
        let (status, _) = http_req(port, "GET", "/api/docs/unknown", None).await;
        assert_eq!(status, 404);

        // 4. Fetch doc
        let (status, body) = http_req(port, "GET", "/api/docs/doc1", None).await;
        assert_eq!(status, 200);
        let init: WebDocInit = serde_json::from_str(&body).unwrap();
        assert_eq!(init.name, "Notes");

        // 5. Save with matching baseHash succeeds
        let payload = json!({
            "data": "<gingko-card id=\"1\">Updated</gingko-card>",
            "baseHash": init.hash
        })
        .to_string();
        let (status, body) = http_req(port, "POST", "/api/docs/doc1/save", Some(&payload)).await;
        assert_eq!(status, 200);
        let saved: WebSaveResponse = serde_json::from_str(&body).unwrap();
        assert_ne!(saved.hash, init.hash);

        // 6. Save with stale baseHash returns 409 Conflict
        let stale = json!({
            "data": "<gingko-card id=\"1\">Stale</gingko-card>",
            "baseHash": init.hash
        })
        .to_string();
        let (status, body) = http_req(port, "POST", "/api/docs/doc1/save", Some(&stale)).await;
        assert_eq!(status, 409);
        let conflict: Value = serde_json::from_str(&body).unwrap();
        assert_eq!(conflict["error"], "conflict");
        assert_eq!(conflict["currentHash"], saved.hash);
        assert!(conflict["content"].as_str().unwrap().contains("Updated"));

        // 7. Save with force: true overrides
        let forced = json!({
            "data": "<gingko-card id=\"1\">Forced</gingko-card>",
            "baseHash": init.hash,
            "force": true
        })
        .to_string();
        let (status, _) = http_req(port, "POST", "/api/docs/doc1/save", Some(&forced)).await;
        assert_eq!(status, 200);

        // 8. Commit and settings
        let commit = json!({ "objects": [{ "_id": "abc", "type": "commit" }] }).to_string();
        let (status, _) = http_req(port, "POST", "/api/docs/doc1/commit", Some(&commit)).await;
        assert_eq!(status, 204);

        let setting = json!({ "key": "theme", "value": "green" }).to_string();
        let (status, _) = http_req(port, "POST", "/api/docs/doc1/settings", Some(&setting)).await;
        assert_eq!(status, 204);

        let (_, body) = http_req(port, "GET", "/api/docs/doc1", None).await;
        let reloaded: WebDocInit = serde_json::from_str(&body).unwrap();
        assert_eq!(reloaded.file_settings["theme"], "green");
        assert_eq!(reloaded.undo_data.len(), 1);

        // 9. Stop server cleanly
        mgr.stop();
        assert!(!mgr.is_running());
    }
}
