// Gingko Writer Desktop — Tauri 2 backend.
// Port of the Electron main process (src/electron/main.js).

mod legacy;
mod web;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sha1::{Digest, Sha1};
use tauri::menu::{
    CheckMenuItem, CheckMenuItemBuilder, IsMenuItem, Menu, MenuItem, MenuItemBuilder,
    PredefinedMenuItem, Submenu, SubmenuBuilder,
};
use tauri::{
    AppHandle, Emitter, Manager, State, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry,
};
use tauri_plugin_dialog::{
    DialogExt, MessageDialogButtons, MessageDialogKind, MessageDialogResult,
};
use tokio::sync::broadcast;

/* ==== State ==== */

struct DocState {
    file_path: PathBuf,
    is_untitled: bool,
    is_edit_mode: bool,
    // Initial file contents, consumed by get_doc_state on renderer boot.
    file_data: Option<String>,
    undo_data: HashMap<String, Value>,
    // sha1 of the last content this app wrote (or loaded); used to tell
    // external file modifications apart from our own saves.
    last_saved_hash: Option<[u8; 20]>,
    // Keeps the file watcher alive for the lifetime of the window.
    watcher: Option<notify::RecommendedWatcher>,
}

// Every window has its own menu, updated in place. A menu shared by all
// windows dies with the first one that closes (Windows destroys a window's
// menu along with it), and replacing a window's menu bar makes it re-layout.
struct MenuHandles {
    menu: Menu<Wry>,
    recent: Submenu<Wry>,
    web_server: CheckMenuItem<Wry>,
    // Document windows only.
    save: Option<MenuItem<Wry>>,
    // Text commands while a card is edited, card commands otherwise; one of
    // the two is in the menu bar at a time.
    edit_text: Submenu<Wry>,
    edit_card: Submenu<Wry>,
    edit_is_text: bool,
}

#[derive(Clone, Copy)]
struct DocMenuState {
    is_untitled: bool,
    is_edit_mode: bool,
}

struct WebWatchEntry {
    ref_count: usize,
    last_hash: Option<[u8; 20]>,
    watcher: Option<notify::RecommendedWatcher>,
}

struct AppState {
    docs: Mutex<HashMap<String, DocState>>,
    doc_counter: Mutex<u32>,
    // Menu handles per window label (home and document windows).
    menus: Mutex<HashMap<String, MenuHandles>>,
    // Held while a document window is being opened, so that two concurrent
    // requests (e.g. a double-click in the home window) can't open the same
    // file twice.
    opening: Mutex<()>,
    // Serialises read-modify-write updates to settings.json across desktop & web.
    settings_lock: Mutex<()>,
    web_server: web::WebServerManager,
    web_events: broadcast::Sender<web::WebEvent>,
    web_watchers: Mutex<HashMap<PathBuf, WebWatchEntry>>,
}

impl Default for AppState {
    fn default() -> Self {
        let (web_events, _) = broadcast::channel(64);
        Self {
            docs: Mutex::new(HashMap::new()),
            doc_counter: Mutex::new(0),
            menus: Mutex::new(HashMap::new()),
            opening: Mutex::new(()),
            settings_lock: Mutex::new(()),
            web_server: web::WebServerManager::default(),
            web_events,
            web_watchers: Mutex::new(HashMap::new()),
        }
    }
}

#[derive(Serialize, Deserialize, Clone)]
#[serde(rename_all = "camelCase")]
struct RecentDoc {
    name: String,
    path: String,
    birthtime_ms: f64,
    atime_ms: f64,
    mtime_ms: f64,
}

/* ==== Helpers ==== */

fn to_ms(time: SystemTime) -> Option<f64> {
    time.duration_since(UNIX_EPOCH)
        .ok()
        .map(|d| d.as_millis() as f64)
}

fn now_ms() -> f64 {
    to_ms(SystemTime::now()).unwrap_or(0.0)
}

fn settings_path(app: &AppHandle) -> PathBuf {
    let dir = app.path().app_config_dir().expect("no app config dir");
    let _ = fs::create_dir_all(&dir);
    dir.join("settings.json")
}

fn load_settings(app: &AppHandle) -> Value {
    fs::read_to_string(settings_path(app))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({}))
}

fn save_settings(app: &AppHandle, settings: &Value) {
    if let Ok(s) = serde_json::to_string_pretty(settings) {
        let _ = fs::write(settings_path(app), s);
    }
}

fn get_recent_documents(app: &AppHandle) -> Vec<RecentDoc> {
    load_settings(app)
        .get("recentDocuments")
        .cloned()
        .and_then(|v| serde_json::from_value(v).ok())
        .unwrap_or_default()
}

fn set_recent_documents(app: &AppHandle, docs: &[RecentDoc]) {
    {
        let state = app.state::<AppState>();
        let _lock = state.settings_lock.lock().unwrap();
        let mut settings = load_settings(app);
        settings["recentDocuments"] = serde_json::to_value(docs).unwrap_or(json!([]));
        save_settings(app, &settings);
    }
    refresh_recent_menus(app);
    let _ = app
        .state::<AppState>()
        .web_events
        .send(web::WebEvent::DocsListChanged);
}

fn add_to_recent_documents(app: &AppHandle, file_path: &Path) {
    let meta = fs::metadata(file_path).ok();
    let meta_ms = |time: Option<SystemTime>| time.and_then(to_ms).unwrap_or_else(now_ms);
    let path = file_path.to_string_lossy().to_string();
    let entry = RecentDoc {
        name: file_path
            .file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default(),
        path: path.clone(),
        birthtime_ms: meta_ms(meta.as_ref().and_then(|m| m.created().ok())),
        atime_ms: now_ms(),
        mtime_ms: meta_ms(meta.as_ref().and_then(|m| m.modified().ok())),
    };
    let mut docs = get_recent_documents(app);
    docs.retain(|rd| rd.path != path);
    docs.push(entry);
    set_recent_documents(app, &docs);
}

fn date_hash_strings() -> (String, String) {
    let ms = now_ms() as u64;
    let mut hasher = Sha1::new();
    hasher.update(ms.to_string().as_bytes());
    let hash = hex::encode(hasher.finalize());
    // ISO date (yyyy-mm-dd) from days since epoch, no chrono dependency.
    let days = ms / 86_400_000;
    let (y, m, d) = civil_from_days(days as i64);
    (
        format!("{:04}-{:02}-{:02}", y, m, d),
        hash[0..6].to_string(),
    )
}

// Howard Hinnant's algorithm: days since 1970-01-01 -> (y, m, d)
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn swp_path(file_path: &Path) -> PathBuf {
    let mut p = file_path.as_os_str().to_owned();
    p.push(".swp");
    PathBuf::from(p)
}

// Paths reaching us from the recent-documents list, the command line and file
// dialogs can differ in case or prefix on Windows while naming the same file.
fn same_file(a: &Path, b: &Path) -> bool {
    if a == b {
        return true;
    }
    match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => false,
    }
}

// Equivalent of filenamifyPath(filePath, { replacement: '%' })
fn namify_path(file_path: &Path) -> String {
    file_path
        .to_string_lossy()
        .chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '%',
            c => c,
        })
        .collect()
}

fn undo_store_path(app: &AppHandle, file_path: &Path) -> PathBuf {
    let dir = app
        .path()
        .app_data_dir()
        .expect("no app data dir")
        .join("versionhistory");
    let _ = fs::create_dir_all(&dir);
    dir.join(format!("{}.json", namify_path(file_path)))
}

fn load_undo_data(app: &AppHandle, file_path: &Path) -> HashMap<String, Value> {
    fs::read_to_string(undo_store_path(app, file_path))
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn persist_undo_data(
    app: &AppHandle,
    file_path: &Path,
    data: &HashMap<String, Value>,
) -> Result<(), String> {
    let s = serde_json::to_string(data).map_err(|e| e.to_string())?;
    fs::write(undo_store_path(app, file_path), s).map_err(|e| e.to_string())
}

fn sha1_of(data: &[u8]) -> [u8; 20] {
    let mut hasher = Sha1::new();
    hasher.update(data);
    hasher.finalize().into()
}

// Watches the document's file for changes made outside the app (another
// editor, an agent) and sends the new content to the window as
// 'file-changed'. The app's own saves are recognised by their content hash.
fn start_watching(app: &AppHandle, label: &str) {
    use notify::{EventKind, RecursiveMode, Watcher};

    let state: State<AppState> = app.state();
    let path = match state.docs.lock().unwrap().get(label) {
        Some(doc) => doc.file_path.clone(),
        None => return,
    };
    let Some(dir) = path.parent().map(PathBuf::from) else {
        return;
    };

    let app2 = app.clone();
    let label2 = label.to_string();
    let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
        let Ok(event) = res else { return };
        if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
            || !event.paths.contains(&path)
        {
            return;
        }
        // Let in-progress writes settle before reading.
        std::thread::sleep(std::time::Duration::from_millis(100));
        let changed = {
            let state: State<AppState> = app2.state();
            let mut docs = state.docs.lock().unwrap();
            let Some(doc) = docs.get_mut(&label2).filter(|d| d.file_path == path) else {
                return;
            };
            // Read under the lock: save_file holds it while writing, so our own
            // saves are never seen half-written or with a stale hash.
            let Ok(bytes) = fs::read(&path) else { return };
            let hash = sha1_of(&bytes);
            if doc.last_saved_hash == Some(hash) {
                return;
            }
            doc.last_saved_hash = Some(hash);
            String::from_utf8(bytes).ok().map(|c| (c, hex::encode(hash)))
        };
        if let Some((content, hash_hex)) = changed {
            if let Some(win) = app2.get_webview_window(&label2) {
                let _ = win.emit_to(win.label(), "file-changed", &content);
            }
            let _ = app2
                .state::<AppState>()
                .web_events
                .send(web::WebEvent::FileChanged {
                    doc_id: web::doc_id_for_path(&path),
                    content,
                    hash: hash_hex,
                    origin_client_id: None,
                });
        }
    });
    let Ok(mut watcher) = watcher else { return };
    if watcher.watch(&dir, RecursiveMode::NonRecursive).is_err() {
        return;
    }
    let old = state
        .docs
        .lock()
        .unwrap()
        .get_mut(label)
        .and_then(|doc| doc.watcher.replace(watcher));
    // Dropping a watcher waits for its callback on macOS, and the callback may
    // be waiting for the docs lock: drop it only after the lock is released.
    drop(old);
}

fn title_text(file_path: &Path) -> String {
    format!(
        "{} - Gingko Writer",
        file_path
            .file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_default()
    )
}

/* ==== Menu ==== */

fn web_server_menu_label(port: u16, running: bool) -> String {
    if running {
        format!("&Web Server (127.0.0.1:{})", port)
    } else {
        "&Web Server (Off)".to_string()
    }
}

fn build_menu(app: &AppHandle, doc: Option<DocMenuState>) -> tauri::Result<MenuHandles> {
    let recent = SubmenuBuilder::new(app, "Open &Recent").build()?;
    fill_recent_menu(app, &recent)?;

    let mut file_menu = SubmenuBuilder::new(app, "&File")
        .item(
            &MenuItemBuilder::with_id("menu:new", "&New File")
                .accelerator("CmdOrCtrl+N")
                .build(app)?,
        )
        .item(
            &MenuItemBuilder::with_id("menu:open", "&Open...")
                .accelerator("CmdOrCtrl+O")
                .build(app)?,
        )
        .item(&recent);

    let mut save = None;
    if let Some(doc) = doc {
        let item = MenuItemBuilder::with_id("menu:save", "Save")
            .accelerator("CmdOrCtrl+S")
            .build(app)?;
        set_save_state(&item, doc.is_untitled);
        file_menu = file_menu
            .item(&MenuItemBuilder::with_id("menu:close", "&Close").build(app)?)
            .separator()
            .item(&item)
            .item(
                &MenuItemBuilder::with_id("menu:saveas", "Save As...")
                    .accelerator("CmdOrCtrl+Shift+S")
                    .build(app)?,
            )
            .separator()
            .item(&MenuItemBuilder::with_id("menu:export", "Export...").build(app)?);
        save = Some(item);
    }

    let running_port = app.state::<AppState>().web_server.running_port();
    let web_port = running_port.unwrap_or_else(|| web_server_port(app));
    let web_server = CheckMenuItemBuilder::with_id(
        "menu:webserver",
        web_server_menu_label(web_port, running_port.is_some()),
    )
    .checked(running_port.is_some())
    .build(app)?;
    file_menu = file_menu.separator().item(&web_server);

    #[cfg(not(target_os = "macos"))]
    {
        file_menu = file_menu
            .separator()
            .item(&MenuItemBuilder::with_id("menu:exit", "E&xit Gingko Writer").build(app)?);
    }

    let file_menu = file_menu.build()?;

    let edit_text = SubmenuBuilder::new(app, "&Edit")
        .item(&PredefinedMenuItem::undo(app, Some("&Undo"))?)
        .item(&PredefinedMenuItem::redo(app, Some("&Redo"))?)
        .separator()
        .item(&PredefinedMenuItem::cut(app, Some("Cu&t"))?)
        .item(&PredefinedMenuItem::copy(app, Some("&Copy"))?)
        .item(&PredefinedMenuItem::paste(app, Some("&Paste"))?)
        .build()?;

    // No accelerators: the renderer's Mousetrap bindings handle these keys,
    // menu accelerators would fire twice (and swallow keys in textareas).
    let edit_card = SubmenuBuilder::new(app, "&Edit")
        .item(&MenuItemBuilder::with_id("menu:undo", "&Undo/Redo (Version History)").build(app)?)
        .separator()
        .item(&MenuItemBuilder::with_id("menu:cut", "Cu&t current subtree").build(app)?)
        .item(&MenuItemBuilder::with_id("menu:copy", "&Copy current subtree").build(app)?)
        .item(
            &MenuItemBuilder::with_id("menu:paste", "&Paste subtree below current card")
                .build(app)?,
        )
        .item(
            &MenuItemBuilder::with_id("menu:pasteinto", "&Paste subtree as child of current card")
                .build(app)?,
        )
        .build()?;

    let mut theme_menu = SubmenuBuilder::new(app, "&Theme");
    for (id, label) in [
        ("theme:default", "Default"),
        ("theme:classic", "Classic"),
        ("theme:gray", "Gray"),
        ("theme:green", "Green"),
        ("theme:turquoise", "Turquoise"),
        ("theme:dark", "Dark"),
    ] {
        theme_menu = theme_menu.item(&MenuItemBuilder::with_id(id, label).build(app)?);
    }
    let view_menu = SubmenuBuilder::new(app, "&View")
        .item(&theme_menu.build()?)
        .build()?;

    let help_menu = SubmenuBuilder::new(app, "&Help")
        .item(&MenuItemBuilder::with_id("menu:shortcuts", "&Keyboard Shortcuts").build(app)?)
        .item(&MenuItemBuilder::with_id("menu:videos", "Help &Videos").build(app)?)
        .item(&MenuItemBuilder::with_id("menu:faq", "&FAQ && Documentation").build(app)?)
        .item(&MenuItemBuilder::with_id("menu:support", "Contact &Support").build(app)?)
        .separator()
        .item(&MenuItemBuilder::with_id("menu:devtools", "Toggle Developer Tools").build(app)?)
        .build()?;

    let edit_is_text = doc.is_some_and(|d| d.is_edit_mode);
    let edit_menu = if edit_is_text { &edit_text } else { &edit_card };
    let mut menus: Vec<&dyn IsMenuItem<Wry>> = vec![&file_menu, edit_menu];
    if doc.is_some() {
        menus.push(&view_menu);
    }
    menus.push(&help_menu);
    let menu = Menu::with_items(app, &menus)?;
    Ok(MenuHandles {
        menu,
        recent,
        web_server,
        save,
        edit_text,
        edit_card,
        edit_is_text,
    })
}

fn set_save_state(save: &MenuItem<Wry>, is_untitled: bool) {
    let _ = save.set_text(if is_untitled { "Save" } else { "Saved" });
    let _ = save.set_enabled(is_untitled);
}

fn fill_recent_menu(app: &AppHandle, recent: &Submenu<Wry>) -> tauri::Result<()> {
    while recent.remove_at(0)?.is_some() {}
    for (idx, rd) in get_recent_documents(app).iter().enumerate() {
        recent.append(
            &MenuItemBuilder::with_id(
                format!("recent:{}", rd.path),
                format!("&{}.  {}", idx + 1, rd.name),
            )
            .build(app)?,
        )?;
    }
    Ok(())
}

// Builds the menu for a new window and keeps its handles for later updates.
// On macOS the menu bar is app-wide, so the new window's menu replaces it.
fn window_with_menu<'a>(
    app: &'a AppHandle,
    builder: WebviewWindowBuilder<'a, Wry, AppHandle>,
    label: &str,
    doc: Option<DocMenuState>,
) -> tauri::Result<WebviewWindowBuilder<'a, Wry, AppHandle>> {
    let handles = build_menu(app, doc)?;
    let menu = handles.menu.clone();
    app.state::<AppState>()
        .menus
        .lock()
        .unwrap()
        .insert(label.to_string(), handles);
    #[cfg(target_os = "macos")]
    {
        app.set_menu(menu)?;
        Ok(builder)
    }
    #[cfg(not(target_os = "macos"))]
    Ok(builder.menu(menu))
}

// Menu updates run on the main thread, like window events, so the two never
// wait on each other.
fn refresh_recent_menus(app: &AppHandle) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        for m in app2.state::<AppState>().menus.lock().unwrap().values() {
            let _ = fill_recent_menu(&app2, &m.recent);
        }
    });
}

fn refresh_web_server_menus(app: &AppHandle) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let state: State<AppState> = app2.state();
        let running_port = state.web_server.running_port();
        let port = running_port.unwrap_or_else(|| web_server_port(&app2));
        let label = web_server_menu_label(port, running_port.is_some());
        let checked = running_port.is_some();
        for m in state.menus.lock().unwrap().values() {
            let _ = m.web_server.set_text(&label);
            let _ = m.web_server.set_checked(checked);
        }
    });
}

// Bring a document window's menu in line with its state.
fn update_doc_menu(app: &AppHandle, label: &str) {
    let app2 = app.clone();
    let label = label.to_string();
    let _ = app.run_on_main_thread(move || {
        let state: State<AppState> = app2.state();
        let Some((is_untitled, is_edit_mode)) = state
            .docs
            .lock()
            .unwrap()
            .get(&label)
            .map(|d| (d.is_untitled, d.is_edit_mode))
        else {
            return;
        };
        let mut menus = state.menus.lock().unwrap();
        let Some(m) = menus.get_mut(&label) else {
            return;
        };
        if let Some(save) = &m.save {
            set_save_state(save, is_untitled);
        }
        if m.edit_is_text != is_edit_mode {
            let (old, new) = if is_edit_mode {
                (&m.edit_card, &m.edit_text)
            } else {
                (&m.edit_text, &m.edit_card)
            };
            if m.menu.remove(old).is_ok() && m.menu.insert(new, 1).is_ok() {
                m.edit_is_text = is_edit_mode;
            }
        }
    });
}

fn focused_doc_window(app: &AppHandle) -> Option<WebviewWindow> {
    let windows = app.webview_windows();
    windows
        .values()
        .find(|w| w.label().starts_with("doc-") && w.is_focused().unwrap_or(false))
        .cloned()
        .or_else(|| {
            windows
                .values()
                .find(|w| w.label().starts_with("doc-"))
                .cloned()
        })
}

// Window creation must not happen on the main thread (menu events run there):
// WebviewWindowBuilder::build() deadlocks on Windows if the event loop is
// blocked by the caller (wry#583). Spawn a worker thread instead.
fn open_doc_off_main(app: &AppHandle, file_path: Option<PathBuf>, close_home: bool) {
    let app = app.clone();
    std::thread::spawn(move || {
        let _ = if close_home {
            open_doc(&app, file_path, None)
        } else {
            create_doc_window(&app, file_path, None)
        };
    });
}

fn handle_menu_event(app: &AppHandle, id: &str) {
    match id {
        "menu:new" => open_doc_off_main(app, None, true),
        "menu:open" => open_file_dialog(app),
        "menu:webserver" => toggle_web_server(app),
        // Close each window instead of exiting, so documents run their close
        // handling (save prompt for untitled docs, pending saves). The app
        // exits once the last window is gone.
        "menu:exit" => {
            for win in app.webview_windows().values() {
                let _ = win.close();
            }
        }
        "menu:shortcuts" => open_modal(app, "shortcuts"),
        "menu:videos" => open_modal(app, "videos"),
        "menu:faq" => open_modal(app, "faq"),
        "menu:support" => open_modal(app, "support"),
        "menu:devtools" => {
            if let Some(win) = focused_doc_window(app) {
                win.open_devtools();
            }
        }
        "menu:close" => {
            if let Some(win) = focused_doc_window(app) {
                let _ = win.close();
            }
        }
        "menu:save" | "menu:saveas" | "menu:export" | "menu:undo" | "menu:cut" | "menu:copy"
        | "menu:paste" | "menu:pasteinto" => emit_to_focused_doc(app, id),
        id if id.starts_with("theme:") => emit_to_focused_doc(app, id),
        _ => {
            if let Some(path) = id.strip_prefix("recent:") {
                open_doc_off_main(app, Some(PathBuf::from(path)), true);
            }
        }
    }
}

// For menu actions handled by the document's renderer. A plain emit() would
// reach every window.
fn emit_to_focused_doc(app: &AppHandle, id: &str) {
    if let Some(win) = focused_doc_window(app) {
        let _ = win.emit_to(win.label(), "menu-clicked", id);
    }
}

fn open_file_dialog(app: &AppHandle) {
    let app = app.clone();
    // Off the main thread for the same reason as open_doc_off_main; the
    // blocking dialog would deadlock there, too.
    std::thread::spawn(move || {
        let picked = app
            .dialog()
            .file()
            .add_filter("Gingko Writer Document", &["gkw"])
            .add_filter("Gingko Desktop Legacy", &["gko"])
            .add_filter("Markdown Document", &["md"])
            .add_filter("All Files", &["*"])
            .blocking_pick_file();
        if let Some(fp) = picked.and_then(|f| f.into_path().ok()) {
            let _ = open_doc(&app, Some(fp), None);
        }
    });
}

fn open_modal(app: &AppHandle, kind: &'static str) {
    let (url, title, w, h) = match kind {
        "shortcuts" => ("shortcuts.html", "Keyboard Shortcuts", 1000.0, 800.0),
        "videos" => ("videos.html", "Help Videos", 800.0, 400.0),
        "faq" => ("faq.html", "FAQ & Documentation", 445.0, 600.0),
        "support" => ("support.html", "Contact Support", 800.0, 445.0),
        _ => return,
    };
    // Off the main thread, see open_doc_off_main.
    let app = app.clone();
    std::thread::spawn(move || {
        let label = format!("modal-{}", kind);
        if let Some(existing) = app.get_webview_window(&label) {
            let _ = existing.set_focus();
            return;
        }
        let _ = WebviewWindowBuilder::new(&app, &label, WebviewUrl::App(url.into()))
            .title(title)
            .inner_size(w, h)
            .build();
    });
}

/* ==== Doc window lifecycle ==== */

// Opens a document window in place of the home window.
fn open_doc(
    app: &AppHandle,
    file_path: Option<PathBuf>,
    init_file_data: Option<String>,
) -> Result<(), String> {
    create_doc_window(app, file_path, init_file_data)?;
    if let Some(home) = app.get_webview_window("home") {
        let _ = home.destroy();
    }
    Ok(())
}

fn create_doc_window(
    app: &AppHandle,
    file_path: Option<PathBuf>,
    init_file_data: Option<String>,
) -> Result<(), String> {
    let state: State<AppState> = app.state();
    let _opening = state.opening.lock().unwrap();

    // Gingko Desktop 2.x .gko files (7z archives of a database) are converted
    // into a new Untitled document; the original file is left untouched.
    let (file_path, init_file_data) = match file_path {
        Some(fp) if legacy::is_legacy_gko(&fp) => {
            let convert = app
                .dialog()
                .message(
                    "This file is from Gingko Desktop 2.x, and must be converted to the new format.\n\n\
                     Convert and open a copy? (The original file is not modified.)",
                )
                .title("Legacy Gingko Desktop file")
                .buttons(tauri_plugin_dialog::MessageDialogButtons::OkCancelCustom(
                    "Convert".into(),
                    "Cancel".into(),
                ))
                .blocking_show();
            if !convert {
                return Err("Conversion declined".into());
            }
            match legacy::convert_gko_to_markdown(&fp) {
                Ok(markdown) => (None, Some(markdown)),
                Err(e) => {
                    app.dialog()
                        .message(format!("Could not convert this file:\n{}", e))
                        .title("Conversion failed")
                        .blocking_show();
                    return Err(e);
                }
            }
        }
        other => (other, init_file_data),
    };

    // A file can only be open once: surface the window that already has it.
    if let Some(ref fp) = file_path {
        let existing = {
            let docs = state.docs.lock().unwrap();
            docs.iter()
                .find(|(_, d)| same_file(&d.file_path, fp))
                .map(|(label, _)| label.clone())
        };
        if let Some(label) = existing {
            if let Some(win) = app.get_webview_window(&label) {
                if win.is_minimized().unwrap_or(false) {
                    let _ = win.unminimize();
                }
                let _ = win.show();
                let _ = win.set_focus();
            }
            return Ok(());
        }
    }

    let is_untitled = file_path.is_none();
    let (date_string, file_hash) = date_hash_strings();

    let (file_path, file_data) = match file_path {
        None => {
            let fp =
                std::env::temp_dir().join(format!("Untitled-{}-{}.gkw", date_string, file_hash));
            // Create the file itself, not just the swap copy: save_as copies
            // from it, and save_file only runs once the content changes.
            let _ = fs::write(&fp, "");
            let _ = fs::write(swp_path(&fp), "");
            (fp, init_file_data)
        }
        Some(fp) => {
            // Legacy archives were converted above; anything else must be text.
            let Ok(data) = String::from_utf8(fs::read(&fp).map_err(|e| e.to_string())?) else {
                app.dialog()
                    .message("This file is not a text document, and cannot be opened.")
                    .title("Cannot open file")
                    .blocking_show();
                return Err("Not a UTF-8 text file".into());
            };

            // Backup copy in temp, swap copy next to the file.
            let base = fp
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_default();
            let backup = std::env::temp_dir()
                .join(format!("{}-{}-{}.gkw.bak", base, date_string, file_hash));
            fs::copy(&fp, backup).map_err(|e| e.to_string())?;
            fs::copy(&fp, swp_path(&fp)).map_err(|e| e.to_string())?;

            add_to_recent_documents(app, &fp);
            (fp, Some(data))
        }
    };

    let undo_data = load_undo_data(app, &file_path);

    let label = {
        let mut counter = state.doc_counter.lock().unwrap();
        *counter += 1;
        format!("doc-{}", *counter)
    };

    let last_saved_hash = file_data.as_ref().map(|d| sha1_of(d.as_bytes()));
    state.docs.lock().unwrap().insert(
        label.clone(),
        DocState {
            file_path: file_path.clone(),
            is_untitled,
            is_edit_mode: is_untitled,
            file_data,
            undo_data,
            last_saved_hash,
            watcher: None,
        },
    );

    let builder = WebviewWindowBuilder::new(app, &label, WebviewUrl::App("renderer.html".into()))
        .title(title_text(&file_path))
        .inner_size(800.0, 600.0)
        .disable_drag_drop_handler();
    let doc_menu = DocMenuState {
        is_untitled,
        is_edit_mode: is_untitled,
    };
    window_with_menu(app, builder, &label, Some(doc_menu))
        .and_then(|builder| builder.build())
        .map_err(|e| e.to_string())?;

    start_watching(app, &label);
    let _ = state.web_events.send(web::WebEvent::DocsListChanged);

    Ok(())
}

fn cleanup_doc_window(app: &AppHandle, label: &str) {
    let state: State<AppState> = app.state();
    // Taken out of the map first, so its watcher is dropped outside the lock
    // (see start_watching).
    let doc = state.docs.lock().unwrap().remove(label);
    if let Some(doc) = doc {
        let _ = fs::remove_file(swp_path(&doc.file_path));
        let _ = state.web_events.send(web::WebEvent::DocsListChanged);
    }
}

/* ==== Commands ==== */

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct HomeState {
    recent_documents: Vec<RecentDoc>,
    language: String,
}

#[tauri::command(async)]
fn get_home_state(app: AppHandle) -> HomeState {
    let settings = load_settings(&app);
    HomeState {
        recent_documents: get_recent_documents(&app),
        language: settings
            .get("language")
            .and_then(|v| v.as_str())
            .unwrap_or("en")
            .to_string(),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DocInit {
    file_path: String,
    file_data: Option<String>,
    file_settings: Value,
    undo_data: Vec<Value>,
    is_untitled: bool,
}

#[tauri::command(async)]
fn get_doc_state(
    app: AppHandle,
    window: WebviewWindow,
    state: State<AppState>,
) -> Result<DocInit, String> {
    let mut docs = state.docs.lock().unwrap();
    let doc = docs
        .get_mut(window.label())
        .ok_or_else(|| format!("No doc state for window {}", window.label()))?;

    let file_settings = load_settings(&app)
        .get("fileSettings")
        .and_then(|s| s.get(doc.file_path.to_string_lossy().as_ref()))
        .cloned()
        .unwrap_or(Value::Null);

    let undo_data = doc
        .undo_data
        .iter()
        .map(|(k, v)| {
            let mut obj = v.clone();
            if let Some(map) = obj.as_object_mut() {
                map.insert("_id".to_string(), json!(k));
            }
            obj
        })
        .collect();

    Ok(DocInit {
        file_path: doc.file_path.to_string_lossy().to_string(),
        file_data: doc.file_data.take(),
        file_settings,
        undo_data,
        is_untitled: doc.is_untitled,
    })
}

#[tauri::command(async)]
fn new_document(app: AppHandle) -> Result<(), String> {
    open_doc(&app, None, None)
}

#[tauri::command(async)]
fn open_document(app: AppHandle, path: String) -> Result<(), String> {
    open_doc(&app, Some(PathBuf::from(path)), None)
}

#[tauri::command(async)]
fn open_document_dialog(app: AppHandle) {
    open_file_dialog(&app);
}

#[tauri::command(async)]
fn import_document(app: AppHandle, file_data: String) -> Result<(), String> {
    open_doc(&app, None, Some(file_data))
}

#[tauri::command(async)]
fn remove_recent_document(app: AppHandle, path: String) {
    let mut docs = get_recent_documents(&app);
    docs.retain(|rd| rd.path != path);
    set_recent_documents(&app, &docs);
}

// Returns (filePath, timestampMs, isUntitled), mirroring the Electron 'file-saved' payload.
#[tauri::command(async)]
fn save_file(
    window: WebviewWindow,
    state: State<AppState>,
    data: String,
) -> Result<(String, f64, bool), String> {
    let (file_path, is_untitled, hash_hex) = {
        let mut docs = state.docs.lock().unwrap();
        let doc = docs
            .get_mut(window.label())
            .ok_or_else(|| format!("No doc state for window {}", window.label()))?;

        // Record the hash before writing, so the file watcher ignores this save.
        let hash = sha1_of(data.as_bytes());
        doc.last_saved_hash = Some(hash);

        let swp = swp_path(&doc.file_path);
        fs::write(&swp, &data).map_err(|e| e.to_string())?;
        fs::copy(&swp, &doc.file_path).map_err(|e| e.to_string())?;

        (doc.file_path.clone(), doc.is_untitled, hex::encode(hash))
    };

    let _ = state.web_events.send(web::WebEvent::FileChanged {
        doc_id: web::doc_id_for_path(&file_path),
        content: data,
        hash: hash_hex,
        origin_client_id: None,
    });

    Ok((file_path.to_string_lossy().to_string(), now_ms(), is_untitled))
}

#[tauri::command(async)]
fn save_as(
    app: AppHandle,
    window: WebviewWindow,
    state: State<AppState>,
    new_path: String,
) -> Result<(String, f64, bool), String> {
    let new_path = PathBuf::from(new_path);

    {
        let mut docs = state.docs.lock().unwrap();
        let doc = docs
            .get_mut(window.label())
            .ok_or_else(|| format!("No doc state for window {}", window.label()))?;
        let orig_path = &doc.file_path;

        // Saving onto the current file: nothing to move. Copying a file onto
        // itself can truncate it, and the cleanup below would delete the
        // history and swap file of the file we keep.
        if same_file(orig_path, &new_path) {
            return Ok((
                orig_path.to_string_lossy().to_string(),
                now_ms(),
                doc.is_untitled,
            ));
        }

        fs::copy(orig_path, &new_path).map_err(|e| e.to_string())?;
        fs::copy(orig_path, swp_path(&new_path)).map_err(|e| e.to_string())?;
        let _ = fs::rename(
            undo_store_path(&app, orig_path),
            undo_store_path(&app, &new_path),
        );
        let _ = fs::remove_file(swp_path(orig_path));
        // An untitled document now lives at new_path; drop its temp file.
        if doc.is_untitled {
            let _ = fs::remove_file(orig_path);
        }

        doc.file_path = new_path.clone();
        doc.is_untitled = false;
    }

    start_watching(&app, window.label());

    add_to_recent_documents(&app, &new_path);
    update_doc_menu(&app, window.label());

    let _ = window.set_title(&title_text(&new_path));
    Ok((new_path.to_string_lossy().to_string(), now_ms(), false))
}

// Persist pre-filtered commit objects. The renderer computes the commit
// (port of src/electron/commit.js) and filters already-saved immutables.
#[tauri::command(async)]
fn commit_data(
    app: AppHandle,
    window: WebviewWindow,
    state: State<AppState>,
    objects: Vec<Value>,
) -> Result<(), String> {
    let mut docs = state.docs.lock().unwrap();
    let doc = docs
        .get_mut(window.label())
        .ok_or_else(|| format!("No doc state for window {}", window.label()))?;

    for mut obj in objects {
        if let Some(Value::String(id)) = obj.as_object_mut().and_then(|m| m.remove("_id")) {
            doc.undo_data.insert(id, obj);
        }
    }
    persist_undo_data(&app, &doc.file_path, &doc.undo_data)
}

fn update_file_setting(app: &AppHandle, file_path: &Path, key: &str, value: Value) {
    let path_str = file_path.to_string_lossy().to_string();
    let state = app.state::<AppState>();
    let _lock = state.settings_lock.lock().unwrap();
    let mut settings = load_settings(app);
    if !settings["fileSettings"].is_object() {
        settings["fileSettings"] = json!({});
    }
    if !settings["fileSettings"][&path_str].is_object() {
        settings["fileSettings"][&path_str] = json!({});
    }
    settings["fileSettings"][&path_str][key] = value;
    save_settings(app, &settings);
}

#[tauri::command(async)]
fn local_store_set(
    app: AppHandle,
    window: WebviewWindow,
    state: State<AppState>,
    key: String,
    value: Value,
) {
    let path = {
        let docs = state.docs.lock().unwrap();
        match docs.get(window.label()) {
            Some(doc) => doc.file_path.clone(),
            None => return,
        }
    };
    update_file_setting(&app, &path, &key, value);
}

#[tauri::command(async)]
fn set_edit_mode(
    app: AppHandle,
    window: WebviewWindow,
    state: State<AppState>,
    is_edit_mode: bool,
) {
    let doc_id = {
        let mut docs = state.docs.lock().unwrap();
        match docs.get_mut(window.label()) {
            Some(doc) if doc.is_edit_mode != is_edit_mode => {
                doc.is_edit_mode = is_edit_mode;
                web::doc_id_for_path(&doc.file_path)
            }
            _ => return,
        }
    };
    update_doc_menu(&app, window.label());
    let _ = state.web_events.send(web::WebEvent::DesktopEditMode {
        doc_id,
        editing: is_edit_mode,
    });
}

#[tauri::command(async)]
fn export_file(path: String, content: String) -> Result<(), String> {
    fs::write(path, content).map_err(|e| e.to_string())
}

#[tauri::command(async)]
fn export_docx(app: AppHandle, path: String, content: String) -> Result<(), String> {
    let file_name = Path::new(&path)
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "export".into());
    let tmp_md = std::env::temp_dir().join(format!("{}.md", file_name));
    fs::write(&tmp_md, &content).map_err(|e| e.to_string())?;

    // Prefer a bundled pandoc, then the dev-tree copy, then pandoc on PATH.
    let exe_dir = app.path().resource_dir().ok().or_else(|| {
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(PathBuf::from))
    });
    let (bundled, dev_bin) = if cfg!(target_os = "windows") {
        ("pandoc.exe", "src/bin/win/pandoc.exe")
    } else if cfg!(target_os = "macos") {
        ("pandoc", "src/bin/mac/pandoc")
    } else {
        ("pandoc", "src/bin/linux/pandoc")
    };
    let candidates = exe_dir
        .map(|dir| dir.join(bundled))
        .into_iter()
        .chain([Path::new("..").join(dev_bin), PathBuf::from("pandoc")]);

    let mut result = Err("pandoc not found".to_string());
    for pandoc in candidates {
        result = match std::process::Command::new(&pandoc)
            .arg(&tmp_md)
            .arg("--from=gfm+hard_line_breaks")
            .arg("--to=docx")
            .arg(format!("--output={}", path))
            .output()
        {
            Ok(out) if out.status.success() => Ok(()),
            Ok(out) => Err(String::from_utf8_lossy(&out.stderr).to_string()),
            Err(e) => Err(e.to_string()),
        };
        if result.is_ok() {
            break;
        }
    }
    let _ = fs::remove_file(&tmp_md);
    result
}

// Three-button "Save changes?" dialog. Returns "save" | "discard" | "cancel".
#[tauri::command(async)]
fn ask_save_changes(window: WebviewWindow) -> String {
    let answer = window
        .dialog()
        .message("Do you want to save your changes?")
        .title("Save changes?")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::YesNoCancel)
        .parent(&window)
        .blocking_show_with_result();
    match answer {
        MessageDialogResult::Yes => "save".into(),
        MessageDialogResult::No => "discard".into(),
        _ => "cancel".into(),
    }
}

#[tauri::command(async)]
fn import_json_dialog(window: WebviewWindow) -> Option<String> {
    window
        .dialog()
        .file()
        .add_filter("JSON", &["json"])
        .blocking_pick_file()
        .and_then(|f| f.into_path().ok())
        .and_then(|p| fs::read_to_string(p).ok())
}

#[tauri::command(async)]
fn save_file_dialog(window: WebviewWindow, state: State<AppState>) -> Option<String> {
    let current_path = {
        let docs = state.docs.lock().unwrap();
        docs.get(window.label()).map(|d| d.file_path.clone())
    };
    let mut builder = window
        .dialog()
        .file()
        .add_filter("Gingko Writer Document", &["gkw"])
        .add_filter("Markdown Document", &["md"])
        .add_filter("All Files", &["*"]);
    // Untitled documents live in the temp dir; don't suggest saving there.
    if let Some(path) = current_path.filter(|p| !p.starts_with(std::env::temp_dir())) {
        if let Some(name) = path.file_name() {
            builder = builder.set_file_name(name.to_string_lossy());
        }
        if let Some(dir) = path.parent() {
            builder = builder.set_directory(dir);
        }
    }
    builder
        .blocking_save_file()
        .and_then(|f| f.into_path().ok())
        .map(|p| p.to_string_lossy().to_string())
}

#[tauri::command(async)]
fn export_file_dialog(
    window: WebviewWindow,
    state: State<AppState>,
    format: String,
) -> Option<String> {
    let default_name = {
        let docs = state.docs.lock().unwrap();
        docs.get(window.label()).map(|d| {
            let stem = d
                .file_path
                .file_stem()
                .map(|s| s.to_string_lossy().to_string())
                .unwrap_or_else(|| "export".into());
            format!("{}.{}", stem, format)
        })
    };
    let mut builder = window
        .dialog()
        .file()
        .add_filter(format.clone(), &[format.as_str()]);
    if let Some(name) = default_name {
        builder = builder.set_file_name(name);
    }
    builder
        .blocking_save_file()
        .and_then(|f| f.into_path().ok())
        .map(|p| p.to_string_lossy().to_string())
}

// The Destroyed window event cleans up the document state.
#[tauri::command(async)]
fn close_document(window: WebviewWindow) {
    let _ = window.destroy();
}

/* ==== Embedded Web Server ==== */

fn web_server_enabled(app: &AppHandle) -> bool {
    if let Ok(val) = std::env::var("GINGKO_WEB_SERVER") {
        return val == "1" || val.eq_ignore_ascii_case("true");
    }
    load_settings(app)
        .get("webServerEnabled")
        .and_then(|v| v.as_bool())
        .unwrap_or(false)
}

fn web_server_port(app: &AppHandle) -> u16 {
    if let Some(p) = std::env::var("GINGKO_WEB_PORT")
        .ok()
        .and_then(|s| s.parse::<u16>().ok())
    {
        return p;
    }
    load_settings(app)
        .get("webServerPort")
        .and_then(|v| v.as_u64())
        .and_then(|p| u16::try_from(p).ok())
        .unwrap_or(web::DEFAULT_PORT)
}

fn set_web_server_enabled(app: &AppHandle, enabled: bool) {
    let state = app.state::<AppState>();
    let _lock = state.settings_lock.lock().unwrap();
    let mut settings = load_settings(app);
    settings["webServerEnabled"] = json!(enabled);
    save_settings(app, &settings);
}

fn start_web_server(app: &AppHandle) -> Result<u16, String> {
    let port = web_server_port(app);
    let backend = Arc::new(TauriWebBackend { app: app.clone() });
    let tauri::async_runtime::RuntimeHandle::Tokio(rt) = tauri::async_runtime::handle();
    let actual_port = app
        .state::<AppState>()
        .web_server
        .start(&rt, backend, port)?;
    refresh_web_server_menus(app);
    Ok(actual_port)
}

fn stop_web_server(app: &AppHandle) {
    app.state::<AppState>().web_server.stop();
    refresh_web_server_menus(app);
}

fn toggle_web_server(app: &AppHandle) {
    let app = app.clone();
    // Off the main thread so any error dialog cannot deadlock on Windows.
    std::thread::spawn(move || {
        let is_running = app.state::<AppState>().web_server.is_running();
        if is_running {
            stop_web_server(&app);
            set_web_server_enabled(&app, false);
        } else {
            match start_web_server(&app) {
                Ok(_) => set_web_server_enabled(&app, true),
                Err(e) => {
                    refresh_web_server_menus(&app);
                    app.dialog()
                        .message(format!("Failed to start web server:\n{}", e))
                        .title("Web Server Error")
                        .kind(MessageDialogKind::Error)
                        .blocking_show();
                }
            }
        }
    });
}

struct WebWatchGuard {
    app: AppHandle,
    path: PathBuf,
}

impl Drop for WebWatchGuard {
    fn drop(&mut self) {
        let dropped_watcher = {
            let state: State<AppState> = self.app.state();
            let mut watchers = state.web_watchers.lock().unwrap();
            if let Some(entry) = watchers.get_mut(&self.path) {
                entry.ref_count = entry.ref_count.saturating_sub(1);
                if entry.ref_count == 0 {
                    watchers.remove(&self.path).and_then(|e| e.watcher)
                } else {
                    None
                }
            } else {
                None
            }
        };
        // Drop outside the lock (on macOS dropping a watcher waits for its callback).
        drop(dropped_watcher);
    }
}

struct TauriWebBackend {
    app: AppHandle,
}

impl TauriWebBackend {
    /// Resolves an opaque document ID exclusively against open desktop windows
    /// and the recent-documents list, preventing arbitrary filesystem access.
    fn resolve_doc(&self, id: &str) -> Option<(PathBuf, Option<String>, bool, bool)> {
        let state: State<AppState> = self.app.state();
        {
            let docs = state.docs.lock().unwrap();
            for (label, doc) in docs.iter() {
                if web::doc_id_for_path(&doc.file_path) == id {
                    return Some((
                        doc.file_path.clone(),
                        Some(label.clone()),
                        doc.is_untitled,
                        doc.is_edit_mode,
                    ));
                }
            }
        }
        for rd in get_recent_documents(&self.app) {
            let path = PathBuf::from(&rd.path);
            if path.is_file() && web::doc_id_for_path(&path) == id {
                return Some((path, None, false, false));
            }
        }
        None
    }

    fn display_name(path: &Path) -> String {
        path.file_stem()
            .map(|s| s.to_string_lossy().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                path.file_name()
                    .map(|s| s.to_string_lossy().to_string())
                    .unwrap_or_else(|| "Document".into())
            })
    }

    fn file_name_str(path: &Path) -> String {
        path.file_name()
            .map(|s| s.to_string_lossy().to_string())
            .unwrap_or_else(|| "document.gkw".into())
    }
}

impl web::WebBackend for TauriWebBackend {
    fn list_docs(&self) -> Vec<web::WebDocSummary> {
        let recent = get_recent_documents(&self.app);
        let recent_atime: HashMap<String, f64> = recent
            .iter()
            .map(|rd| (web::doc_id_for_path(Path::new(&rd.path)), rd.atime_ms))
            .collect();

        let mut seen = HashSet::new();
        let mut open_list = Vec::new();
        {
            let state: State<AppState> = self.app.state();
            let docs = state.docs.lock().unwrap();
            for doc in docs.values() {
                let id = web::doc_id_for_path(&doc.file_path);
                seen.insert(id.clone());
                let mtime_ms = fs::metadata(&doc.file_path)
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(to_ms)
                    .unwrap_or_else(now_ms);
                let atime_ms = recent_atime.get(&id).copied().unwrap_or(mtime_ms);
                open_list.push(web::WebDocSummary {
                    id,
                    name: Self::display_name(&doc.file_path),
                    is_open: true,
                    is_untitled: doc.is_untitled,
                    is_desktop_editing: doc.is_edit_mode,
                    mtime_ms,
                    atime_ms,
                });
            }
        }
        open_list.sort_by(|a, b| b.mtime_ms.total_cmp(&a.mtime_ms));

        let mut recent_list = Vec::new();
        for rd in recent {
            let path = PathBuf::from(&rd.path);
            if !path.is_file() {
                continue;
            }
            let id = web::doc_id_for_path(&path);
            if !seen.insert(id.clone()) {
                continue;
            }
            let mtime_ms = fs::metadata(&path)
                .ok()
                .and_then(|m| m.modified().ok())
                .and_then(to_ms)
                .unwrap_or(rd.mtime_ms);
            recent_list.push(web::WebDocSummary {
                id,
                name: if rd.name.is_empty() {
                    Self::display_name(&path)
                } else {
                    rd.name
                },
                is_open: false,
                is_untitled: false,
                is_desktop_editing: false,
                mtime_ms,
                atime_ms: rd.atime_ms,
            });
        }
        recent_list.sort_by(|a, b| b.atime_ms.total_cmp(&a.atime_ms));

        open_list.extend(recent_list);
        open_list
    }

    fn get_doc(&self, id: &str) -> Result<web::WebDocInit, web::WebError> {
        let state: State<AppState> = self.app.state();
        let (path, is_untitled, is_desktop_editing, is_open, bytes, undo_map) = {
            let docs = state.docs.lock().unwrap();
            if let Some((_, doc)) = docs
                .iter()
                .find(|(_, d)| web::doc_id_for_path(&d.file_path) == id)
            {
                let bytes = fs::read(&doc.file_path)
                    .map_err(|e| web::WebError::Internal(e.to_string()))?;
                (
                    doc.file_path.clone(),
                    doc.is_untitled,
                    doc.is_edit_mode,
                    true,
                    bytes,
                    doc.undo_data.clone(),
                )
            } else {
                drop(docs);
                let (path, _, is_untitled, is_desktop_editing) =
                    self.resolve_doc(id).ok_or(web::WebError::NotFound)?;
                let bytes =
                    fs::read(&path).map_err(|e| web::WebError::Internal(e.to_string()))?;
                let undo_map = load_undo_data(&self.app, &path);
                (path, is_untitled, is_desktop_editing, false, bytes, undo_map)
            }
        };

        let hash = hex::encode(sha1_of(&bytes));
        let content =
            String::from_utf8(bytes).map_err(|_| web::WebError::BadRequest("Not UTF-8".into()))?;
        let file_settings = load_settings(&self.app)
            .get("fileSettings")
            .and_then(|s| s.get(path.to_string_lossy().as_ref()))
            .cloned()
            .unwrap_or(Value::Null);

        let undo_data = undo_map
            .into_iter()
            .map(|(k, mut obj)| {
                if let Some(map) = obj.as_object_mut() {
                    map.insert("_id".to_string(), json!(k));
                }
                obj
            })
            .collect();

        Ok(web::WebDocInit {
            id: id.to_string(),
            name: Self::display_name(&path),
            file_path: Self::file_name_str(&path),
            file_data: Some(content),
            file_settings,
            undo_data,
            is_untitled,
            hash,
            is_desktop_editing,
            is_open,
        })
    }

    fn get_doc_head(&self, id: &str) -> Result<web::WebDocHead, web::WebError> {
        let state: State<AppState> = self.app.state();
        let (bytes, is_desktop_editing, is_open) = {
            let docs = state.docs.lock().unwrap();
            if let Some((_, doc)) = docs
                .iter()
                .find(|(_, d)| web::doc_id_for_path(&d.file_path) == id)
            {
                let bytes = fs::read(&doc.file_path)
                    .map_err(|e| web::WebError::Internal(e.to_string()))?;
                (bytes, doc.is_edit_mode, true)
            } else {
                drop(docs);
                let (path, _, _, _) = self.resolve_doc(id).ok_or(web::WebError::NotFound)?;
                let bytes =
                    fs::read(&path).map_err(|e| web::WebError::Internal(e.to_string()))?;
                (bytes, false, false)
            }
        };
        Ok(web::WebDocHead {
            hash: hex::encode(sha1_of(&bytes)),
            is_desktop_editing,
            is_open,
        })
    }

    fn save_doc(
        &self,
        id: &str,
        req: web::WebSaveRequest,
    ) -> Result<web::WebSaveResponse, web::WebError> {
        let state: State<AppState> = self.app.state();
        let (path, open_label, is_untitled, new_hash_hex) = {
            let mut docs = state.docs.lock().unwrap();
            let open_label = docs
                .iter()
                .find(|(_, d)| web::doc_id_for_path(&d.file_path) == id)
                .map(|(l, _)| l.clone());

            let (path, is_untitled) = if let Some(ref label) = open_label {
                let d = docs.get(label).unwrap();
                (d.file_path.clone(), d.is_untitled)
            } else {
                let mut found = None;
                for rd in get_recent_documents(&self.app) {
                    let p = PathBuf::from(&rd.path);
                    if p.is_file() && web::doc_id_for_path(&p) == id {
                        found = Some(p);
                        break;
                    }
                }
                let p = found.ok_or(web::WebError::NotFound)?;
                (p, false)
            };

            let current_bytes =
                fs::read(&path).map_err(|e| web::WebError::Internal(e.to_string()))?;
            let current_hash = hex::encode(sha1_of(&current_bytes));
            if !req.force {
                if let Some(ref base) = req.base_hash {
                    if base != &current_hash {
                        let current_content = String::from_utf8(current_bytes).unwrap_or_default();
                        return Err(web::WebError::Conflict {
                            current_hash,
                            content: current_content,
                        });
                    }
                }
            }

            let new_hash = sha1_of(req.data.as_bytes());
            let new_hash_hex = hex::encode(new_hash);

            if let Some(ref label) = open_label {
                if let Some(doc) = docs.get_mut(label) {
                    doc.last_saved_hash = Some(new_hash);
                }
            }
            if let Some(entry) = state.web_watchers.lock().unwrap().get_mut(&path) {
                entry.last_hash = Some(new_hash);
            }

            let swp = swp_path(&path);
            fs::write(&swp, &req.data).map_err(|e| web::WebError::Internal(e.to_string()))?;
            fs::copy(&swp, &path).map_err(|e| web::WebError::Internal(e.to_string()))?;
            if open_label.is_none() {
                let _ = fs::remove_file(&swp);
            }

            (path, open_label, is_untitled, new_hash_hex)
        };

        if let Some(label) = open_label {
            if let Some(win) = self.app.get_webview_window(&label) {
                let _ = win.emit_to(win.label(), "file-changed", &req.data);
            }
        }
        let _ = state.web_events.send(web::WebEvent::FileChanged {
            doc_id: id.to_string(),
            content: req.data,
            hash: new_hash_hex.clone(),
            origin_client_id: req.client_id,
        });

        Ok(web::WebSaveResponse {
            file_path: Self::file_name_str(&path),
            timestamp: now_ms(),
            is_untitled,
            hash: new_hash_hex,
        })
    }

    fn commit_doc(&self, id: &str, objects: Vec<Value>) -> Result<(), web::WebError> {
        let state: State<AppState> = self.app.state();
        let mut docs = state.docs.lock().unwrap();
        if let Some((_, doc)) = docs
            .iter_mut()
            .find(|(_, d)| web::doc_id_for_path(&d.file_path) == id)
        {
            for mut obj in objects {
                if let Some(Value::String(oid)) =
                    obj.as_object_mut().and_then(|m| m.remove("_id"))
                {
                    doc.undo_data.insert(oid, obj);
                }
            }
            return persist_undo_data(&self.app, &doc.file_path, &doc.undo_data)
                .map_err(web::WebError::Internal);
        }
        drop(docs);

        let (path, _, _, _) = self.resolve_doc(id).ok_or(web::WebError::NotFound)?;
        let mut undo_data = load_undo_data(&self.app, &path);
        for mut obj in objects {
            if let Some(Value::String(oid)) = obj.as_object_mut().and_then(|m| m.remove("_id")) {
                undo_data.insert(oid, obj);
            }
        }
        persist_undo_data(&self.app, &path, &undo_data).map_err(web::WebError::Internal)
    }

    fn set_doc_setting(
        &self,
        id: &str,
        key: String,
        value: Value,
    ) -> Result<(), web::WebError> {
        let (path, _, _, _) = self.resolve_doc(id).ok_or(web::WebError::NotFound)?;
        update_file_setting(&self.app, &path, &key, value);
        Ok(())
    }

    fn export_docx(&self, id: &str, content: String) -> Result<Vec<u8>, web::WebError> {
        let (path, _, _, _) = self.resolve_doc(id).ok_or(web::WebError::NotFound)?;
        let (_, hash) = date_hash_strings();
        let stem = Self::display_name(&path);
        let tmp_docx = std::env::temp_dir().join(format!("{}-{}.docx", stem, hash));
        let tmp_str = tmp_docx.to_string_lossy().to_string();
        let res = export_docx(self.app.clone(), tmp_str, content);
        let out = match res {
            Ok(()) => fs::read(&tmp_docx).map_err(|e| web::WebError::Internal(e.to_string())),
            Err(e) => Err(web::WebError::Internal(e)),
        };
        let _ = fs::remove_file(&tmp_docx);
        out
    }

    fn get_asset(&self, path: &str) -> Option<(Vec<u8>, String)> {
        if let Some(asset) = self.app.asset_resolver().get(path.to_string()) {
            let mime = if asset.mime_type.is_empty() {
                web::guess_mime(path).to_string()
            } else {
                asset.mime_type
            };
            return Some((asset.bytes.to_vec(), mime));
        }
        None
    }

    fn subscribe_events(&self) -> broadcast::Receiver<web::WebEvent> {
        self.app.state::<AppState>().web_events.subscribe()
    }

    fn watch_doc(&self, id: &str) -> Option<Box<dyn Send + Sync>> {
        use notify::{EventKind, RecursiveMode, Watcher};

        let (path, _, _, _) = self.resolve_doc(id)?;
        let dir = path.parent().map(PathBuf::from)?;
        let state: State<AppState> = self.app.state();

        let mut watchers = state.web_watchers.lock().unwrap();
        if let Some(entry) = watchers.get_mut(&path) {
            entry.ref_count += 1;
            return Some(Box::new(WebWatchGuard {
                app: self.app.clone(),
                path,
            }));
        }

        let initial_hash = fs::read(&path).ok().map(|b| sha1_of(&b));
        let app2 = self.app.clone();
        let path2 = path.clone();
        let doc_id = id.to_string();
        let watcher = notify::recommended_watcher(move |res: notify::Result<notify::Event>| {
            let Ok(event) = res else { return };
            if !matches!(event.kind, EventKind::Create(_) | EventKind::Modify(_))
                || !event.paths.contains(&path2)
            {
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            let changed = {
                let state: State<AppState> = app2.state();
                let mut watchers = state.web_watchers.lock().unwrap();
                let Some(entry) = watchers.get_mut(&path2) else {
                    return;
                };
                let Ok(bytes) = fs::read(&path2) else { return };
                let hash = sha1_of(&bytes);
                if entry.last_hash == Some(hash) {
                    return;
                }
                entry.last_hash = Some(hash);
                String::from_utf8(bytes).ok().map(|c| (c, hex::encode(hash)))
            };
            if let Some((content, hash_hex)) = changed {
                let _ = app2
                    .state::<AppState>()
                    .web_events
                    .send(web::WebEvent::FileChanged {
                        doc_id: doc_id.clone(),
                        content,
                        hash: hash_hex,
                        origin_client_id: None,
                    });
            }
        });
        let mut watcher = watcher.ok()?;
        if watcher.watch(&dir, RecursiveMode::NonRecursive).is_err() {
            return None;
        }
        watchers.insert(
            path.clone(),
            WebWatchEntry {
                ref_count: 1,
                last_hash: initial_hash,
                watcher: Some(watcher),
            },
        );
        Some(Box::new(WebWatchGuard {
            app: self.app.clone(),
            path,
        }))
    }
}

/* ==== App setup ==== */

fn create_home_window(app: &AppHandle) {
    let builder = WebviewWindowBuilder::new(app, "home", WebviewUrl::App("home.html".into()))
        .title("Gingko Writer - Home")
        .inner_size(800.0, 600.0);
    let _ = window_with_menu(app, builder, "home", None).and_then(|builder| builder.build());
}

fn path_argument(args: &[String]) -> Option<PathBuf> {
    args.iter().skip(1).map(PathBuf::from).find(|p| p.is_file())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let mut builder = tauri::Builder::default();

    #[cfg(desktop)]
    {
        builder = builder.plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            // Second instance: open the file it was launched with, or focus.
            if let Some(path) = path_argument(&args) {
                open_doc_off_main(app, Some(path), false);
            } else if let Some(win) = app.webview_windows().values().next() {
                let _ = win.set_focus();
            }
        }));
    }

    builder
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            get_home_state,
            get_doc_state,
            new_document,
            open_document,
            open_document_dialog,
            import_document,
            remove_recent_document,
            save_file,
            save_as,
            commit_data,
            local_store_set,
            set_edit_mode,
            export_file,
            export_docx,
            ask_save_changes,
            import_json_dialog,
            save_file_dialog,
            export_file_dialog,
            close_document,
        ])
        .on_menu_event(|app, event| handle_menu_event(app, event.id().as_ref()))
        .on_window_event(|window, event| match event {
            #[cfg(target_os = "macos")]
            tauri::WindowEvent::Focused(true) => {
                let state: State<AppState> = window.state();
                if let Some(m) = state.menus.lock().unwrap().get(window.label()) {
                    let _ = window.app_handle().set_menu(m.menu.clone());
                }
            }
            tauri::WindowEvent::Destroyed => {
                let state: State<AppState> = window.state();
                state.menus.lock().unwrap().remove(window.label());
                if window.label().starts_with("doc-") {
                    cleanup_doc_window(window.app_handle(), window.label());
                }
            }
            _ => {}
        })
        .setup(|app| {
            let handle = app.handle();
            if web_server_enabled(handle) {
                if let Err(e) = start_web_server(handle) {
                    eprintln!("Web server failed to start: {}", e);
                }
            }
            let args: Vec<String> = std::env::args().collect();
            if let Some(path) = path_argument(&args) {
                let _ = create_doc_window(handle, Some(path), None);
            } else {
                create_home_window(handle);
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|app, event| {
            #[cfg(target_os = "macos")]
            match event {
                tauri::RunEvent::Reopen { .. } if app.webview_windows().is_empty() => {
                    let app = app.clone();
                    std::thread::spawn(move || create_home_window(&app));
                }
                tauri::RunEvent::Opened { urls } => {
                    for path in urls.iter().filter_map(|url| url.to_file_path().ok()) {
                        open_doc_off_main(app, Some(path), false);
                    }
                }
                _ => {}
            }
            #[cfg(not(target_os = "macos"))]
            let _ = (app, event);
        });
}
