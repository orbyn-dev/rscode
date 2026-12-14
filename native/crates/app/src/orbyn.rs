//! Isolated Orbyn ADE <-> IDE host integration.
//!
//! Activated exclusively when `ORBYN_ADE_URL` is set to a valid loopback HTTP URL
//! (`http://127.0.0.1:<port>` or `http://localhost:<port>`). When unset, stock
//! RSCode behavior is 100% unchanged.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

use futures::StreamExt;
use futures::channel::mpsc::{UnboundedSender, unbounded};
use gpui::{Context, Div, ParentElement, Rgba, Styled, Window, canvas, div};
use serde_json::{Value, json};

use crate::commands::Outcome;
use crate::editor::{Position, Selection, VerticalReveal};
use crate::keybindings::{self, Item as KeybindingItem, Os};
use crate::theme::{ColorThemeEntry, ThemeKind};
use crate::webview::{self, Webview, WebviewEvent};
use crate::workbench::Workbench;

const BRIDGE_CHANNEL: &str = "orbyn-invoke";
const SUPPORTED_COMMANDS: [&str; 2] = ["person_key", "crew_presence"];

/// Display mode of the unified Orbyn window.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OrbynMode {
    /// Full-window Orbyn ADE React surface.
    Ade,
    /// RSCode IDE workspace, optionally with Orbyn ADE docked in `Part::AuxiliaryBar`.
    Ide,
}

/// Shell SSE events pushed from `orbynd` (`GET {ORBYN_API_URL}/api/shell/events`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ShellEvent {
    IdeModeChanged { mode: Option<OrbynMode>, dock: Option<bool> },
    IdeOpenFile { path: PathBuf, line: Option<usize>, column: Option<usize> },
}

/// Returns `true` when `ORBYN_ADE_URL` is configured to a valid loopback URL.
pub fn is_enabled() -> bool {
    std::env::var("ORBYN_ADE_URL").ok().and_then(|raw| webview::validate_orbyn_loopback_url(&raw)).is_some()
}

/// Default keybindings registered only when Orbyn mode is enabled.
pub fn default_keybindings() -> Vec<KeybindingItem> {
    let mod_key = if keybindings::OS == Os::Macintosh { "cmd" } else { "ctrl" };
    let mut items = Vec::new();
    for (combo, command) in [
        (format!("{mod_key}+alt+e"), "orbyn.toggleMode"),
        (format!("{mod_key}+l"), "orbyn.toggleDock"),
    ] {
        let chords = keybindings::parse_keybinding(&combo);
        items.push(KeybindingItem {
            keybinding: chords.clone(),
            chords,
            bubble: false,
            command: command.to_owned(),
            args: None,
            when: None,
            is_default: true,
            extension: None,
            system_wide: false,
            source_key: Some(combo),
            when_text: None,
        });
    }
    items
}

/// Loads `orbyn-light.json`, `orbyn-dark.json`, and `orbyn-dim.json` from `ORBYN_THEMES_DIR`
/// (or `Resources/orbyn-themes` beside the binary) into RSCode `ColorThemeEntry` records.
pub fn load_orbyn_themes() -> Vec<ColorThemeEntry> {
    let Some(dir) = resolve_themes_dir() else {
        return Vec::new();
    };
    load_orbyn_themes_from_dir(&dir)
}

fn resolve_themes_dir() -> Option<PathBuf> {
    if let Ok(dir) = std::env::var("ORBYN_THEMES_DIR") {
        let path = PathBuf::from(dir);
        if path.is_dir() {
            return Some(path);
        }
    }
    let exe = std::env::current_exe().ok()?;
    let exe_dir = exe.parent()?;
    let candidates = [
        exe_dir.parent().map(|contents| contents.join("Resources/orbyn-themes")),
        Some(exe_dir.join("Resources/orbyn-themes")),
        Some(exe_dir.join("resources/orbyn-themes")),
    ];
    candidates.into_iter().flatten().find(|path| path.is_dir())
}

pub fn load_orbyn_themes_from_dir(dir: &Path) -> Vec<ColorThemeEntry> {
    const SPECS: [(&str, &str, ThemeKind); 3] = [
        ("orbyn-light.json", "Orbyn Light", ThemeKind::Light),
        ("orbyn-dark.json", "Orbyn Dark", ThemeKind::Dark),
        ("orbyn-dim.json", "Orbyn Dim", ThemeKind::Dark),
    ];
    let mut entries = Vec::new();
    for (file_name, fallback_label, kind) in SPECS {
        let path = dir.join(file_name);
        if !path.is_file() {
            continue;
        }
        let label = std::fs::read_to_string(&path)
            .ok()
            .and_then(|text| serde_json::from_str::<Value>(&text).ok())
            .and_then(|value| value["name"].as_str().map(str::to_owned))
            .filter(|name| !name.trim().is_empty())
            .unwrap_or_else(|| fallback_label.to_owned());
        entries.push(ColorThemeEntry::from_file(label.clone(), label, kind, path));
    }
    entries
}

/// Document-start init script injecting `window.__TAURI_INTERNALS__ = { invoke(command, args) }`
/// so Orbyn's `web/` bridge talks to `OrbynHost` identically to Tauri.
pub fn init_script() -> String {
    format!(
        r#"(() => {{
  if (window.__TAURI_INTERNALS__) return;
  let nextId = 1;
  const pending = new Map();
  window.__orbynBridgeReply = (id, ok, value) => {{
    const entry = pending.get(id);
    if (!entry) return;
    pending.delete(id);
    if (ok) entry.resolve(value);
    else entry.reject(new Error(typeof value === 'string' ? value : JSON.stringify(value)));
  }};
  window.__TAURI_INTERNALS__ = {{
    invoke(command, args) {{
      const id = nextId++;
      return new Promise((resolve, reject) => {{
        pending.set(id, {{ resolve, reject }});
        try {{
          window.webkit.messageHandlers.vscodeWebviewHost.postMessage(
            JSON.stringify({{ channel: {channel}, data: {{ id, command, args: args ?? null }} }})
          );
        }} catch (err) {{
          pending.delete(id);
          reject(err);
        }}
      }});
    }},
  }};
}})();"#,
        channel = json!(BRIDGE_CHANNEL),
    )
}

/// Strictly enforces the 2-command JS->Rust bridge allowlist (`person_key`, `crew_presence`).
/// All other commands are rejected with `"unsupported_command"`.
pub fn handle_bridge_invoke(command: &str, _args: &Value, person_key: Option<&str>) -> Result<Value, String> {
    if !SUPPORTED_COMMANDS.contains(&command) {
        return Err("unsupported_command".to_owned());
    }
    match command {
        "person_key" => Ok(person_key.map_or(Value::Null, |key| Value::String(key.to_owned()))),
        "crew_presence" => {
            let nonce = generate_dialog_nonce();
            Ok(json!({
                "allowed": false,
                "reason": "embedded_host_refusal",
                "nonce": nonce,
            }))
        }
        _ => Err("unsupported_command".to_owned()),
    }
}

fn generate_dialog_nonce() -> String {
    let mut bytes = [0u8; 16];
    let _ = getrandom::fill(&mut bytes);
    let mut hex = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut hex, "{byte:02x}");
    }
    hex
}

/// Formats the `webview.evaluate(...)` script resolving or rejecting a pending JS `invoke()` promise.
pub fn format_bridge_reply(id: u64, result: Result<Value, String>) -> String {
    match result {
        Ok(value) => format!("window.__orbynBridgeReply?.({id}, true, {});", json!(value)),
        Err(error) => format!("window.__orbynBridgeReply?.({id}, false, {});", json!(error)),
    }
}

/// Parses an SSE event (`event:` line + `data:` payload) into a typed `ShellEvent`.
pub fn parse_sse_event(event_type: Option<&str>, data: &str) -> Option<ShellEvent> {
    let value: Value = serde_json::from_str(data.trim()).ok()?;
    let kind = event_type
        .map(str::trim)
        .filter(|name| !name.is_empty() && *name != "message")
        .or_else(|| value.get("type").and_then(Value::as_str))
        .or_else(|| value.get("event").and_then(Value::as_str))?;
    let payload = value.get("payload").filter(|payload| payload.is_object()).unwrap_or(&value);
    match kind {
        "ide_mode_changed" => {
            let mode = payload.get("mode").and_then(Value::as_str).and_then(|mode| match mode.to_ascii_lowercase().as_str() {
                "ade" => Some(OrbynMode::Ade),
                "ide" => Some(OrbynMode::Ide),
                _ => None,
            });
            let dock = payload.get("dock").and_then(Value::as_bool);
            if mode.is_none() && dock.is_none() {
                return None;
            }
            Some(ShellEvent::IdeModeChanged { mode, dock })
        }
        "ide_open_file" => {
            let raw_path = payload.get("path").and_then(Value::as_str).filter(|path| !path.trim().is_empty())?;
            let line = payload.get("line").and_then(Value::as_u64).map(|line| line as usize);
            let column = payload.get("column").and_then(Value::as_u64).map(|column| column as usize);
            Some(ShellEvent::IdeOpenFile { path: PathBuf::from(raw_path), line, column })
        }
        _ => None,
    }
}

/// Persistent single-window Orbyn ADE <-> IDE host state.
pub struct OrbynHost {
    pub api_url: Option<String>,
    pub api_token: Option<String>,
    pub person_key: Option<String>,
    pub mode: OrbynMode,
    pub dock: bool,
    pub webview: Option<Webview>,
}

impl OrbynHost {
    /// Initializes `OrbynHost` from `ORBYN_ADE_URL` (and optional `ORBYN_API_URL`, `ORBYN_API_TOKEN`,
    /// `ORBYN_PERSON_KEY`). Returns `None` when `ORBYN_ADE_URL` is unset or not a valid loopback URL.
    pub fn from_env(
        window: &mut Window,
        cx: &mut gpui::App,
        events: UnboundedSender<WebviewEvent>,
    ) -> Option<Self> {
        let raw_ade_url = std::env::var("ORBYN_ADE_URL").ok()?;
        let (ade_url, ade_origin) = webview::validate_orbyn_loopback_url(&raw_ade_url)?;
        let api_url = std::env::var("ORBYN_API_URL")
            .ok()
            .and_then(|raw| webview::validate_orbyn_loopback_url(&raw).map(|(_, origin)| origin))
            .or(Some(ade_origin));
        let api_token = std::env::var("ORBYN_API_TOKEN").ok().filter(|token| !token.is_empty());
        let person_key = std::env::var("ORBYN_PERSON_KEY").ok().filter(|key| !key.is_empty());
        let webview = webview::supported()
            .then(|| Webview::new_orbyn(ade_url, init_script(), window, cx, events))
            .flatten();
        Some(OrbynHost {
            api_url,
            api_token,
            person_key,
            mode: OrbynMode::Ade,
            dock: true,
            webview,
        })
    }

    pub fn is_ade_fullscreen(&self) -> bool {
        self.mode == OrbynMode::Ade
    }

    pub fn is_ide_docked(&self) -> bool {
        self.mode == OrbynMode::Ide && self.dock
    }

    pub fn toggle_mode(&mut self) -> OrbynMode {
        self.mode = match self.mode {
            OrbynMode::Ade => OrbynMode::Ide,
            OrbynMode::Ide => OrbynMode::Ade,
        };
        self.mode
    }

    pub fn toggle_dock(&mut self) -> bool {
        self.dock = !self.dock;
        self.dock
    }

    /// Renders the single persistent WebView handle into any GPUI container (fullscreen ADE or
    /// docked `Part::AuxiliaryBar`) without recreating or reloading the underlying view.
    pub fn webview_element(&self, background: Rgba) -> Option<Div> {
        let webview = self.webview.as_ref()?;
        let element = webview.element();
        let view = element.is_none().then(|| webview.view());
        let shown = element.clone();
        Some(
            div()
                .flex_1()
                .min_h_0()
                .size_full()
                .relative()
                .child(
                    canvas(
                        move |bounds, window, cx| {
                            if let Some(view) = &view {
                                webview::place(view, window, bounds, cx);
                            }
                            if let Some(shown) = &shown {
                                shown.set_background(background, cx);
                            }
                        },
                        |_, _, _, _| {},
                    )
                    .size_full(),
                )
                .children(element.map(|element| div().absolute().top_0().left_0().size_full().child(element))),
        )
    }

    /// Hides the native view on non-macOS platforms when neither fullscreen ADE nor docked IDE is active.
    pub fn sync_visibility(&self) {
        if !self.is_ade_fullscreen() && !self.is_ide_docked()
            && let Some(webview) = &self.webview
        {
            webview.hide();
        }
    }

    /// Handles a JS->Rust bridge event from the Orbyn WebView and replies via `webview.evaluate(...)`.
    pub fn handle_webview_event(&self, event: WebviewEvent) {
        if event.channel != BRIDGE_CHANNEL {
            return;
        }
        let Some(id) = event.data.get("id").and_then(Value::as_u64) else {
            return;
        };
        let command = event.data.get("command").and_then(Value::as_str).unwrap_or_default();
        let args = event.data.get("args").unwrap_or(&Value::Null);
        let result = handle_bridge_invoke(command, args, self.person_key.as_deref());
        if let Some(webview) = &self.webview {
            webview.evaluate(&format_bridge_reply(id, result));
        }
    }

    /// Posts the active RSCode editor selection to `POST {ORBYN_API_URL}/api/ide/handoff` so
    /// Orbyn inserts a live `FileChip` into the docked thread.
    pub fn handoff_selection(&self, path: &str, start_line: usize, end_line: usize, excerpt: &str) {
        let Some(api_url) = self.api_url.clone() else {
            return;
        };
        let token = self.api_token.clone();
        let body = json!({
            "path": path,
            "start_line": start_line,
            "end_line": end_line,
            "excerpt": excerpt,
        })
        .to_string();
        std::thread::Builder::new()
            .name("orbyn-handoff".into())
            .spawn(move || {
                if let Err(error) = post_loopback_json(&api_url, "/api/ide/handoff", token.as_deref(), &body) {
                    eprintln!("[orbyn] handoff failed: {error}");
                }
            })
            .ok();
    }
}

fn spawn_sse_listener(api_url: String, token: Option<String>, tx: UnboundedSender<ShellEvent>) {
    let _ = std::thread::Builder::new()
        .name("orbyn-sse".into())
        .spawn(move || {
            let mut backoff_secs = 1u64;
            loop {
                if tx.is_closed() {
                    break;
                }
                match stream_sse_once(&api_url, token.as_deref(), &tx) {
                    Ok(()) => backoff_secs = 1,
                    Err(_) => {
                        if tx.is_closed() {
                            break;
                        }
                        std::thread::sleep(Duration::from_secs(backoff_secs));
                        backoff_secs = (backoff_secs * 2).min(5);
                    }
                }
            }
        });
}

fn parse_loopback_host_port(api_url: &str) -> Option<(String, u16)> {
    let (normalized, _) = webview::validate_orbyn_loopback_url(api_url)?;
    let parsed = url::Url::parse(&normalized).ok()?;
    Some((parsed.host_str()?.to_owned(), parsed.port()?))
}

fn post_loopback_json(api_url: &str, path: &str, token: Option<&str>, body: &str) -> std::io::Result<()> {
    let Some((host, port)) = parse_loopback_host_port(api_url) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid loopback api_url"));
    };
    let mut stream = TcpStream::connect((host.as_str(), port))?;
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut request = format!(
        "POST {path} HTTP/1.1\r\nHost: {host}:{port}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    stream.write_all(body.as_bytes())?;
    stream.flush()?;
    let mut sink = [0u8; 512];
    let _ = stream.read(&mut sink);
    Ok(())
}

fn stream_sse_once(api_url: &str, token: Option<&str>, tx: &UnboundedSender<ShellEvent>) -> std::io::Result<()> {
    let Some((host, port)) = parse_loopback_host_port(api_url) else {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "invalid loopback api_url"));
    };
    let mut stream = TcpStream::connect((host.as_str(), port))?;
    stream.set_write_timeout(Some(Duration::from_secs(5)))?;
    let mut request = format!(
        "GET /api/shell/events HTTP/1.1\r\nHost: {host}:{port}\r\nAccept: text/event-stream\r\nCache-Control: no-cache\r\nConnection: keep-alive\r\n"
    );
    if let Some(token) = token {
        request.push_str(&format!("Authorization: Bearer {token}\r\n"));
    }
    request.push_str("\r\n");
    stream.write_all(request.as_bytes())?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    let mut status_line = String::new();
    if reader.read_line(&mut status_line)? == 0 {
        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "empty SSE response"));
    }
    if !status_line.contains(" 200 ") {
        return Err(std::io::Error::new(std::io::ErrorKind::Other, format!("SSE status: {}", status_line.trim())));
    }
    let mut chunked = false;
    loop {
        let mut header = String::new();
        if reader.read_line(&mut header)? == 0 {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "truncated SSE headers"));
        }
        let trimmed = header.trim();
        if trimmed.is_empty() {
            break;
        }
        if let Some((name, value)) = trimmed.split_once(':')
            && name.eq_ignore_ascii_case("transfer-encoding")
            && value.to_ascii_lowercase().contains("chunked")
        {
            chunked = true;
        }
    }

    let mut event_name: Option<String> = None;
    let mut data_lines: Vec<String> = Vec::new();
    let mut line_buf = String::new();

    let process_line = |line: &str, event_name: &mut Option<String>, data_lines: &mut Vec<String>| -> bool {
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            if !data_lines.is_empty() {
                let data = data_lines.join("\n");
                if let Some(event) = parse_sse_event(event_name.as_deref(), &data)
                    && tx.unbounded_send(event).is_err()
                {
                    return false;
                }
                data_lines.clear();
            }
            *event_name = None;
            return true;
        }
        if let Some(rest) = line.strip_prefix("event:") {
            *event_name = Some(rest.trim().to_owned());
        } else if let Some(rest) = line.strip_prefix("data:") {
            data_lines.push(rest.strip_prefix(' ').unwrap_or(rest).to_owned());
        }
        true
    };

    if chunked {
        let mut pending = String::new();
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line)? == 0 {
                break;
            }
            let hex = size_line.trim().split(';').next().unwrap_or_default();
            let Ok(chunk_len) = usize::from_str_radix(hex, 16) else {
                break;
            };
            if chunk_len == 0 {
                break;
            }
            let mut chunk = vec![0u8; chunk_len];
            reader.read_exact(&mut chunk)?;
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
            pending.push_str(&String::from_utf8_lossy(&chunk));
            while let Some(newline) = pending.find('\n') {
                let line = pending[..newline].to_owned();
                pending.drain(..=newline);
                if !process_line(&line, &mut event_name, &mut data_lines) {
                    return Ok(());
                }
            }
        }
    } else {
        loop {
            line_buf.clear();
            if reader.read_line(&mut line_buf)? == 0 {
                break;
            }
            if !process_line(&line_buf, &mut event_name, &mut data_lines) {
                return Ok(());
            }
        }
    }
    Ok(())
}

impl Workbench {
    /// Initializes the Orbyn host when `ORBYN_ADE_URL` is configured, wiring JS->Rust bridge events,
    /// SSE shell events, and the 3 Orbyn workbench commands.
    pub fn init_orbyn(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (webview_tx, mut webview_rx) = unbounded::<WebviewEvent>();
        let Some(host) = OrbynHost::from_env(window, cx, webview_tx) else {
            return;
        };
        let sse_api_url = host.api_url.clone();
        let sse_token = host.api_token.clone();
        self.orbyn = Some(host);
        self.register_orbyn_commands();

        cx.spawn_in(window, async move |workbench, cx| {
            while let Some(event) = webview_rx.next().await {
                if workbench
                    .update(cx, |workbench, _| {
                        if let Some(orbyn) = &workbench.orbyn {
                            orbyn.handle_webview_event(event);
                        }
                    })
                    .is_err()
                {
                    break;
                }
            }
        })
        .detach();

        if let Some(api_url) = sse_api_url {
            let (sse_tx, mut sse_rx) = unbounded::<ShellEvent>();
            spawn_sse_listener(api_url, sse_token, sse_tx);
            cx.spawn_in(window, async move |workbench, cx| {
                while let Some(event) = sse_rx.next().await {
                    if workbench
                        .update_in(cx, |workbench, window, cx| workbench.handle_orbyn_shell_event(event, window, cx))
                        .is_err()
                    {
                        break;
                    }
                }
            })
            .detach();
        }
    }

    fn register_orbyn_commands(&mut self) {
        self.commands.register("orbyn.toggleMode", |workbench, _, _, cx| {
            let Some(orbyn) = workbench.orbyn.as_mut() else {
                return Outcome::done();
            };
            let mode = orbyn.toggle_mode();
            let dock = orbyn.dock;
            orbyn.sync_visibility();
            if mode == OrbynMode::Ide {
                workbench.set_auxiliary_bar_visible(dock, cx);
            }
            cx.notify();
            Outcome::done()
        });
        self.commands.register("orbyn.toggleDock", |workbench, _, _, cx| {
            let Some(orbyn) = workbench.orbyn.as_mut() else {
                return Outcome::done();
            };
            let dock = orbyn.toggle_dock();
            let is_ide = orbyn.mode == OrbynMode::Ide;
            orbyn.sync_visibility();
            if is_ide {
                workbench.set_auxiliary_bar_visible(dock, cx);
            }
            cx.notify();
            Outcome::done()
        });
        self.commands.register("orbyn.sendSelectionToThread", |workbench, _, _, _| {
            workbench.orbyn_send_selection_to_thread();
            Outcome::done()
        });
    }

    fn handle_orbyn_shell_event(&mut self, event: ShellEvent, window: &mut Window, cx: &mut Context<Self>) {
        match event {
            ShellEvent::IdeModeChanged { mode, dock } => {
                let Some(orbyn) = self.orbyn.as_mut() else {
                    return;
                };
                if let Some(mode) = mode {
                    orbyn.mode = mode;
                }
                if let Some(dock) = dock {
                    orbyn.dock = dock;
                }
                let is_ide = orbyn.mode == OrbynMode::Ide;
                let show_dock = orbyn.dock;
                orbyn.sync_visibility();
                if is_ide {
                    self.set_auxiliary_bar_visible(show_dock, cx);
                }
                cx.notify();
            }
            ShellEvent::IdeOpenFile { path, line, column } => {
                if let Some(orbyn) = self.orbyn.as_mut() {
                    orbyn.mode = OrbynMode::Ide;
                    let show_dock = orbyn.dock;
                    orbyn.sync_visibility();
                    self.set_auxiliary_bar_visible(show_dock, cx);
                }
                self.open_file(path, true, window, cx);
                if let Some(line_1based) = line {
                    let viewport = self.editors.viewport;
                    if let Some(editor) = self.editors.active_mut() {
                        let max_line = editor.document().lines.len().saturating_sub(1);
                        let target_line = line_1based.saturating_sub(1).min(max_line);
                        let max_col = editor.document().lines.get(target_line).map_or(0, String::len);
                        let target_col = column.unwrap_or(1).saturating_sub(1).min(max_col);
                        let position = Position::new(target_line, target_col);
                        editor.set_selections(vec![Selection { anchor: position, head: position }]);
                        editor.reveal_range(position, position, VerticalReveal::Center, viewport);
                    }
                }
                cx.notify();
            }
        }
    }

    fn orbyn_send_selection_to_thread(&self) {
        let (Some(orbyn), Some(editor)) = (&self.orbyn, self.editors.active()) else {
            return;
        };
        let document = editor.document();
        let path = document.path.to_string_lossy().into_owned();
        let selection = editor.selection();
        let start = selection.start();
        let end = selection.end();
        let excerpt = crate::editor::text_between(&document.lines, start, end);
        let excerpt = if excerpt.is_empty() {
            document.lines.get(start.line).cloned().unwrap_or_default()
        } else {
            excerpt
        };
        orbyn.handoff_selection(&path, start.line + 1, end.line + 1, &excerpt);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn loopback_url_validation_accepts_only_loopback_http_with_port() {
        assert_eq!(
            webview::validate_orbyn_loopback_url("http://127.0.0.1:4173"),
            Some(("http://127.0.0.1:4173/".to_owned(), "http://127.0.0.1:4173".to_owned()))
        );
        assert_eq!(
            webview::validate_orbyn_loopback_url("http://localhost:8080/thread/123?tab=chat"),
            Some(("http://localhost:8080/thread/123?tab=chat".to_owned(), "http://localhost:8080".to_owned()))
        );

        // Rejects external hosts, https, missing port, userinfo tricks, and non-http schemes.
        assert_eq!(webview::validate_orbyn_loopback_url("https://127.0.0.1:4173"), None);
        assert_eq!(webview::validate_orbyn_loopback_url("http://127.0.0.1"), None);
        assert_eq!(webview::validate_orbyn_loopback_url("http://localhost"), None);
        assert_eq!(webview::validate_orbyn_loopback_url("http://example.com:8080"), None);
        assert_eq!(webview::validate_orbyn_loopback_url("http://localhost:8080@evil.com/"), None);
        assert_eq!(webview::validate_orbyn_loopback_url("http://127.0.0.1.evil.com:8080/"), None);
        assert_eq!(webview::validate_orbyn_loopback_url("file:///etc/passwd"), None);
        assert_eq!(webview::validate_orbyn_loopback_url("javascript:alert(1)"), None);
    }

    #[test]
    fn exact_origin_check_prevents_prefix_bypass() {
        assert!(webview::is_exact_origin("http://127.0.0.1:4173/app", "http://127.0.0.1:4173"));
        assert!(webview::is_exact_origin("http://localhost:3000/?foo=bar", "http://localhost:3000"));
        assert!(!webview::is_exact_origin("http://127.0.0.1:4174/app", "http://127.0.0.1:4173"));
        assert!(!webview::is_exact_origin("https://127.0.0.1:4173/app", "http://127.0.0.1:4173"));
        assert!(!webview::is_exact_origin("http://localhost:3000.evil.com/", "http://localhost:3000"));
    }

    #[test]
    fn bridge_allowlist_enforces_two_commands_only() {
        assert_eq!(SUPPORTED_COMMANDS, ["person_key", "crew_presence"]);

        // 1. person_key returns configured key or null.
        assert_eq!(
            handle_bridge_invoke("person_key", &Value::Null, Some("pk_test_123")),
            Ok(Value::String("pk_test_123".to_owned()))
        );
        assert_eq!(handle_bridge_invoke("person_key", &Value::Null, None), Ok(Value::Null));

        // 2. crew_presence returns structured refusal with non-empty hex nonce.
        let presence = handle_bridge_invoke("crew_presence", &json!({}), None).expect("crew_presence allowed");
        assert_eq!(presence["allowed"], Value::Bool(false));
        assert_eq!(presence["reason"], Value::String("embedded_host_refusal".to_owned()));
        let nonce = presence["nonce"].as_str().expect("nonce string");
        assert_eq!(nonce.len(), 32);
        assert!(nonce.bytes().all(|b| b.is_ascii_hexdigit()));

        // 3. All other commands are rejected with "unsupported_command".
        for forbidden in ["exec", "read_file", "write_file", "shell_open", "", "PERSON_KEY"] {
            assert_eq!(
                handle_bridge_invoke(forbidden, &Value::Null, Some("pk_test_123")),
                Err("unsupported_command".to_owned()),
                "command {forbidden:?} must be rejected"
            );
        }
    }

    #[test]
    fn sse_event_parsing_handles_mode_changed_and_open_file() {
        assert_eq!(
            parse_sse_event(Some("ide_mode_changed"), r#"{"mode":"ide","dock":true}"#),
            Some(ShellEvent::IdeModeChanged { mode: Some(OrbynMode::Ide), dock: Some(true) })
        );
        assert_eq!(
            parse_sse_event(None, r#"{"type":"ide_mode_changed","mode":"ade","dock":false}"#),
            Some(ShellEvent::IdeModeChanged { mode: Some(OrbynMode::Ade), dock: Some(false) })
        );
        assert_eq!(
            parse_sse_event(
                Some("ide_open_file"),
                r#"{"path":"/tmp/hello.rs","line":42,"column":7}"#
            ),
            Some(ShellEvent::IdeOpenFile {
                path: PathBuf::from("/tmp/hello.rs"),
                line: Some(42),
                column: Some(7),
            })
        );
        assert_eq!(
            parse_sse_event(
                Some("message"),
                r#"{"event":"ide_open_file","payload":{"path":"src/main.rs","line":10}}"#
            ),
            Some(ShellEvent::IdeOpenFile {
                path: PathBuf::from("src/main.rs"),
                line: Some(10),
                column: None,
            })
        );

        // Unknown or malformed events are ignored.
        assert_eq!(parse_sse_event(Some("heartbeat"), r#"{"ok":true}"#), None);
        assert_eq!(parse_sse_event(Some("ide_open_file"), r#"{"path":""}"#), None);
        assert_eq!(parse_sse_event(Some("ide_mode_changed"), r#"not-json"#), None);
    }
}
