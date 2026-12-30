mod bridge;
mod config;
mod speakers;

use axum::{
    extract::{
        ws::{Message, WebSocket},
        Path, State, WebSocketUpgrade,
    },
    response::{IntoResponse, Json},
    routing::{get, post},
    Router,
};
use include_dir::{include_dir, Dir};
use std::sync::Arc;
use tauri::Manager;
use tokio::sync::RwLock;
use tower_http::services::ServeDir;

// The whole frontend (and the seed config.json) is embedded in the binary so
// the app is self-contained on platforms without a resource directory
// (Android). On desktop the on-disk static/ dir still wins when present.
static EMBEDDED_STATIC: Dir<'_> = include_dir!("$CARGO_MANIFEST_DIR/static");

struct AppState {
    config: RwLock<config::ResolvedConfig>,
    raw_config: RwLock<serde_json::Value>,
    config_path: std::path::PathBuf,
    wing_host: Option<String>,
    speakers: Arc<speakers::Hub>,
}

const PORT: u16 = 3161;

fn get_local_url() -> String {
    let ip = local_ip_address::local_ip()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| "127.0.0.1".to_string());
    format!("http://{}:{}", ip, PORT)
}

/// The on-disk static dir (desktop): bundle Resources or ./static in dev.
fn get_static_dir() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().unwrap_or_default();
    let bundle_resource = exe
        .parent() // MacOS/
        .and_then(|p| p.parent()) // Contents/
        .map(|p| p.join("Resources").join("static"));
    if let Some(p) = bundle_resource {
        if p.exists() {
            return Some(p);
        }
    }
    let dev = std::path::PathBuf::from("static");
    if dev.join("config.json").exists() {
        return Some(dev);
    }
    None
}

fn load_state(config_path: std::path::PathBuf, wing_host: Option<String>) -> Arc<AppState> {
    // First run without an on-disk config: seed from the embedded copy.
    if !config_path.exists() {
        if let Some(parent) = config_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let seed = EMBEDDED_STATIC
            .get_file("config.json")
            .expect("embedded config.json missing")
            .contents();
        std::fs::write(&config_path, seed).expect("cannot seed config.json");
        println!("Seeded config at {}", config_path.display());
    }

    let raw_config: serde_json::Value = serde_json::from_str(
        &std::fs::read_to_string(&config_path)
            .unwrap_or_else(|_| panic!("Cannot read {}", config_path.display())),
    )
    .expect("Invalid config.json");

    let resolved = config::resolve_config(&raw_config);
    println!(
        "Config resolved: {} outputs, {} inputs, {} fx, {} sources",
        resolved.outputs.len(),
        resolved.inputs.len(),
        resolved.fx.len(),
        resolved.sources.len() + resolved.fx_sources.len() + resolved.output_fx_sources.len(),
    );

    Arc::new(AppState {
        config: RwLock::new(resolved),
        raw_config: RwLock::new(raw_config),
        config_path,
        wing_host,
        speakers: speakers::Hub::start(),
    })
}

fn mime_for(path: &str) -> &'static str {
    match path.rsplit('.').next().unwrap_or("") {
        "html" => "text/html; charset=utf-8",
        "js" => "text/javascript",
        "css" => "text/css",
        "svg" => "image/svg+xml",
        "png" => "image/png",
        "ico" => "image/x-icon",
        "json" | "webmanifest" => "application/json",
        _ => "application/octet-stream",
    }
}

async fn embedded_file(uri: axum::http::Uri) -> axum::response::Response {
    let path = uri.path().trim_start_matches('/');
    let path = if path.is_empty() { "index.html" } else { path };
    match EMBEDDED_STATIC.get_file(path) {
        Some(f) => (
            [(axum::http::header::CONTENT_TYPE, mime_for(path))],
            f.contents(),
        )
            .into_response(),
        None => (axum::http::StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// Bind the port synchronously (so the webview can't race the server), then
/// serve on the Tauri-managed tokio runtime.
fn start_server(state: Arc<AppState>, static_dir: Option<std::path::PathBuf>) {
    let std_listener =
        std::net::TcpListener::bind(("0.0.0.0", PORT)).expect("cannot bind port 3161");
    std_listener
        .set_nonblocking(true)
        .expect("cannot set nonblocking");

    tauri::async_runtime::spawn(async move {
        let router = Router::new()
            .route("/api/config", get(get_config))
            .route("/api/config/raw", get(get_raw_config))
            .route("/api/config/raw", post(save_raw_config))
            .route("/api/speakers", get(get_speakers))
            .route("/api/speakers/{id}/power", post(set_speaker_power))
            .route("/ws", get(ws_upgrade));
        let router = match static_dir {
            Some(dir) => router.fallback_service(ServeDir::new(dir)),
            None => router.fallback(embedded_file),
        };
        // Assets have fixed names (app.js/app.css), so force revalidation —
        // otherwise webviews cache stale UI across app updates.
        let app = router.with_state(state).layer(
            tower_http::set_header::SetResponseHeaderLayer::overriding(
                axum::http::header::CACHE_CONTROL,
                axum::http::HeaderValue::from_static("no-cache"),
            ),
        );

        println!("HTTP server listening on 0.0.0.0:{}", PORT);
        println!("Access from other devices: {}", get_local_url());
        let listener = tokio::net::TcpListener::from_std(std_listener).unwrap();
        axum::serve(listener, app).await.unwrap();
    });
}

/// Show, un-minimize and focus the main window, and bring the app to the front.
#[cfg(desktop)]
fn show_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
    }
}

/// Tray left-click: hide the window when it is already in front of you,
/// otherwise bring it there. "In front" means visible, on the current
/// desktop, and not covered by another app's window; focus is ignored since
/// a menu-bar-only app loses it the moment another app is clicked.
#[cfg(desktop)]
fn toggle_main_window(app: &tauri::AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let visible = win.is_visible().unwrap_or(false);
        #[cfg(target_os = "macos")]
        let in_front = visible
            && win
                .ns_window()
                .map(|w| unsafe { macos_window::is_frontmost_on_active_space(w) })
                .unwrap_or(false);
        #[cfg(not(target_os = "macos"))]
        let in_front = visible;
        if in_front {
            let _ = win.hide();
        } else {
            show_main_window(app);
        }
    }
}

#[cfg(desktop)]
fn setup_tray(app: &mut tauri::App, url: String) -> tauri::Result<()> {
    use tauri::{
        menu::{MenuBuilder, MenuItemBuilder},
        tray::TrayIconBuilder,
    };

    #[cfg(target_os = "macos")]
    // Menu bar only: no Dock icon and no Cmd-Tab entry. Info.plist's
    // LSUIElement does the same from launch, so the Dock never flashes.
    app.set_activation_policy(tauri::ActivationPolicy::Accessory);

    let url_item = MenuItemBuilder::with_id("url", &url).build(app)?;
    let quit = MenuItemBuilder::with_id("quit", "Quit").build(app)?;

    let menu = MenuBuilder::new(app)
        .item(&url_item)
        .separator()
        .item(&quit)
        .build()?;

    // The colorful app icon has an opaque rounded-square background. Using it
    // as a macOS template icon turns that whole background into a solid block,
    // so the menu bar gets its own transparent monochrome asset.
    #[cfg(target_os = "macos")]
    let tray_icon = tauri::image::Image::new(include_bytes!("../icons/tray-icon.rgba"), 36, 36);
    #[cfg(not(target_os = "macos"))]
    let tray_icon = app.default_window_icon().cloned().unwrap();

    // On macOS an NSStatusItem with a menu attached opens it on every click
    // and never reports the click, so the tray is built without one and the
    // menu is attached only for the duration of a right-click (see below).
    #[cfg(target_os = "macos")]
    let tray_builder = TrayIconBuilder::new();
    #[cfg(not(target_os = "macos"))]
    let tray_builder = TrayIconBuilder::new().menu(&menu).show_menu_on_left_click(false);

    let tray = tray_builder
        .icon(tray_icon)
        .icon_as_template(true)
        .tooltip(&format!("Studio161 — {}", url))
        .on_tray_icon_event(|tray, event| {
            use tauri::tray::{MouseButton, MouseButtonState, TrayIconEvent};
            if let TrayIconEvent::Click { button, button_state: MouseButtonState::Down, .. } = event {
                match button {
                    MouseButton::Left => toggle_main_window(tray.app_handle()),
                    #[cfg(target_os = "macos")]
                    MouseButton::Right => {
                        let _ = tray.with_inner_tray_icon(|inner| {
                            if let Some(item) = inner.ns_status_item() {
                                macos_tray::popup_menu(&item);
                            }
                        });
                    }
                    _ => {}
                }
            }
        })
        .on_menu_event({
            let url_copy = url.clone();
            move |_app, event| match event.id().as_ref() {
                "url" => {
                    use std::process::Command;
                    let child = Command::new("pbcopy")
                        .stdin(std::process::Stdio::piped())
                        .spawn();
                    if let Ok(mut child) = child {
                        if let Some(stdin) = child.stdin.as_mut() {
                            use std::io::Write;
                            let _ = write!(stdin, "{}", url_copy);
                        }
                        if child.wait().is_ok_and(|status| status.success()) {
                            let _ = Command::new("osascript")
                                .args([
                                    "-e",
                                    r#"display notification "URL copied to clipboard" with title "Studio161""#,
                                ])
                                .spawn();
                        }
                    }
                }
                "quit" => {
                    std::process::exit(0);
                }
                _ => {}
            }
        })
        .build(app)?;

    // Tauri has no accessor for the native NSMenu, so attach it once to read
    // it back off the status item, keep it, and detach it again.
    #[cfg(target_os = "macos")]
    {
        tray.set_menu(Some(menu))?;
        tray.with_inner_tray_icon(|inner| {
            if let Some(item) = inner.ns_status_item() {
                macos_tray::capture_menu(&item);
            }
        })?;
        tray.set_menu(None::<tauri::menu::Menu<tauri::Wry>>)?;
    }
    #[cfg(not(target_os = "macos"))]
    let _ = tray;

    Ok(())
}

#[cfg(target_os = "macos")]
mod macos_window {
    use objc2::rc::Retained;
    use objc2::runtime::AnyObject;
    use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};
    use objc2_foundation::{ns_string, NSArray, NSDictionary, NSNumber, NSString};
    use std::ffi::c_void;

    #[link(name = "CoreGraphics", kind = "framework")]
    extern "C" {
        fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> *mut c_void;
    }
    const ON_SCREEN_ONLY: u32 = 1 << 0;
    const EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;

    /// Showing the window brings it to the desktop you are on, instead of
    /// macOS switching you to whichever desktop it was last left on.
    ///
    /// # Safety
    /// `ns_window` must be a live NSWindow pointer, used on the main thread.
    pub unsafe fn move_to_active_space(ns_window: *mut c_void) {
        let w = &*(ns_window as *const NSWindow);
        w.setCollectionBehavior(w.collectionBehavior() | NSWindowCollectionBehavior::MoveToActiveSpace);
    }

    /// True when the window is on the current desktop and is the frontmost
    /// ordinary (layer 0) window there, i.e. nothing from any app covers it.
    ///
    /// # Safety
    /// `ns_window` must be a live NSWindow pointer, used on the main thread.
    pub unsafe fn is_frontmost_on_active_space(ns_window: *mut c_void) -> bool {
        let w = &*(ns_window as *const NSWindow);
        if !w.isOnActiveSpace() {
            return false;
        }
        let ours = w.windowNumber() as i64;
        // On-screen windows of the current desktop, front to back. Window
        // numbers and layers need no Screen Recording permission.
        let raw = CGWindowListCopyWindowInfo(ON_SCREEN_ONLY | EXCLUDE_DESKTOP_ELEMENTS, 0);
        let Some(list) = Retained::<NSArray<NSDictionary<NSString, AnyObject>>>::from_raw(raw.cast())
        else {
            return false;
        };
        let number = |d: &NSDictionary<NSString, AnyObject>, key: &NSString| {
            d.objectForKey(key)
                .and_then(|v| v.downcast::<NSNumber>().ok())
        };
        for d in list.iter() {
            let layer = number(&d, ns_string!("kCGWindowLayer")).map(|n| n.integerValue());
            let alpha = number(&d, ns_string!("kCGWindowAlpha")).map(|n| n.doubleValue());
            // Skip menu bar, Dock, overlays and invisible helper windows.
            if layer != Some(0) || alpha.is_some_and(|a| a <= 0.0) {
                continue;
            }
            let id = number(&d, ns_string!("kCGWindowNumber")).map(|n| n.integerValue() as i64);
            return id == Some(ours);
        }
        false
    }
}

#[cfg(target_os = "macos")]
mod macos_tray {
    use objc2::rc::Retained;
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSMenu, NSStatusItem};
    use std::cell::RefCell;

    thread_local! {
        static MENU: RefCell<Option<Retained<NSMenu>>> = const { RefCell::new(None) };
    }

    pub fn capture_menu(item: &NSStatusItem) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        let menu = item.menu(mtm);
        MENU.with(|m| *m.borrow_mut() = menu);
    }

    /// Attach the menu, open it (performClick runs its tracking loop until it
    /// closes), then detach it so left clicks reach the app again.
    pub fn popup_menu(item: &NSStatusItem) {
        let Some(mtm) = MainThreadMarker::new() else { return };
        MENU.with(|m| {
            let Some(menu) = &*m.borrow() else { return };
            unsafe {
                item.setMenu(Some(menu));
                if let Some(button) = item.button(mtm) {
                    button.performClick(None);
                }
                item.setMenu(None);
            }
        });
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let wing_host = std::env::args().nth(1).filter(|a| !a.starts_with('-'));
    if let Some(ref h) = wing_host {
        println!("Wing host: {}", h);
    } else {
        println!("No host specified, will auto-discover Wing on network");
    }

    let builder = tauri::Builder::default().setup(move |app| {
        let static_dir = get_static_dir();
        let config_path = match &static_dir {
            Some(dir) => dir.join("config.json"),
            None => app.path().app_data_dir()?.join("config.json"),
        };
        let state = load_state(config_path, wing_host.clone());
        start_server(state, static_dir);

        // The window is created here, after the server socket is bound, so
        // the webview's first load can never hit a connection-refused race.
        let url: tauri::Url = format!("http://localhost:{}", PORT).parse().unwrap();
        let win_builder =
            tauri::WebviewWindowBuilder::new(app, "main", tauri::WebviewUrl::External(url));
        #[cfg(desktop)]
        let win_builder = win_builder
            .title("Studio161")
            .inner_size(1200.0, 900.0)
            .min_inner_size(600.0, 500.0)
            .minimizable(false);
        // Wayland compositors advertise no server-side decorations, so GTK
        // draws its own titlebar: a strip of min/max/close buttons that just
        // duplicates what the window manager already does. Drop it. Not done
        // on macOS, where the titlebar is the only drag handle and carries
        // the traffic lights.
        #[cfg(target_os = "linux")]
        let win_builder = win_builder.decorations(false);
        let _window = win_builder.build()?;

        // minimizable(false) only greys out the yellow traffic light on
        // macOS. Hiding it alone leaves a gap that pushes the green button
        // into the title, so hide green too and keep just the close button.
        #[cfg(target_os = "macos")]
        if let Ok(ns_window) = _window.ns_window() {
            unsafe { macos_window::move_to_active_space(ns_window) };
            use objc2_app_kit::{NSWindow, NSWindowButton};
            let ns_window = unsafe { &*(ns_window as *const NSWindow) };
            for kind in [NSWindowButton::MiniaturizeButton, NSWindowButton::ZoomButton] {
                if let Some(button) = ns_window.standardWindowButton(kind) {
                    button.setHidden(true);
                }
            }
        }

        // WebKitGTK shows its own native context menu (Reload / Go Back /
        // Inspect) on right-click, and preventDefault() on the DOM event does
        // not stop it. Returning true from the signal suppresses the menu.
        #[cfg(target_os = "linux")]
        {
            use webkit2gtk::WebViewExt;
            _window.with_webview(|webview| {
                webview.inner().connect_context_menu(|_, _, _, _| true);
            })?;
        }

        #[cfg(desktop)]
        setup_tray(app, get_local_url())?;

        Ok(())
    });

    #[cfg(desktop)]
    let builder = builder.on_window_event(|window, event| {
        if let tauri::WindowEvent::CloseRequested { api, .. } = event {
            api.prevent_close();
            let _ = window.hide();
        }
    });

    builder
        .build(tauri::generate_context!())
        .expect("error while building tauri application")
        .run(|_app, _event| {
            #[cfg(target_os = "macos")]
            // Opening the app again (Finder, Spotlight) while it is running.
            if let tauri::RunEvent::Reopen { .. } = _event {
                show_main_window(_app);
            }
        });
}

async fn get_config(State(state): State<Arc<AppState>>) -> Json<config::ResolvedConfig> {
    Json(state.config.read().await.clone())
}

async fn get_raw_config(State(state): State<Arc<AppState>>) -> Json<serde_json::Value> {
    Json(state.raw_config.read().await.clone())
}

async fn save_raw_config(
    State(state): State<Arc<AppState>>,
    Json(new_config): Json<serde_json::Value>,
) -> axum::response::Result<Json<serde_json::Value>> {
    let json = serde_json::to_string_pretty(&new_config)
        .map_err(|e| format!("Invalid JSON: {}", e))?;
    std::fs::write(&state.config_path, &json)
        .map_err(|e| format!("Failed to write config: {}", e))?;
    let resolved = config::resolve_config(&new_config);
    *state.config.write().await = resolved;
    *state.raw_config.write().await = new_config;
    Ok(Json(serde_json::json!({"ok": true})))
}

async fn get_speakers(State(state): State<Arc<AppState>>) -> Json<Vec<speakers::RoomView>> {
    Json(state.speakers.rooms())
}

#[derive(serde::Deserialize)]
struct PowerReq {
    on: bool,
}

async fn set_speaker_power(
    State(state): State<Arc<AppState>>,
    Path(id): Path<String>,
    Json(req): Json<PowerReq>,
) -> axum::http::StatusCode {
    if state.speakers.set_power(&id, req.on) {
        axum::http::StatusCode::NO_CONTENT
    } else {
        axum::http::StatusCode::SERVICE_UNAVAILABLE
    }
}

fn speakers_msg(state: &AppState) -> Message {
    let json = serde_json::json!({ "type": "speakers", "rooms": state.speakers.rooms() });
    Message::Text(json.to_string().into())
}

async fn ws_upgrade(
    ws: WebSocketUpgrade,
    State(state): State<Arc<AppState>>,
) -> axum::response::Response {
    ws.on_upgrade(move |socket| handle_ws(socket, state))
}

async fn handle_ws(mut socket: WebSocket, state: Arc<AppState>) {
    println!("WebSocket client connected");

    let (cmd_tx, mut evt_rx) = bridge::spawn_bridge(state.wing_host.clone());

    // Speaker power state rides the same socket: a snapshot now, then one
    // on every change.
    let mut speakers_rx = state.speakers.subscribe();
    if socket.send(speakers_msg(&state)).await.is_err() {
        return;
    }

    loop {
        tokio::select! {
            changed = speakers_rx.recv() => {
                match changed {
                    Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {
                        if socket.send(speakers_msg(&state)).await.is_err() {
                            break;
                        }
                    }
                    Err(_) => {}
                }
            }
            evt = evt_rx.recv() => {
                match evt {
                    Some(msg) => {
                        let json = serde_json::to_string(&msg).unwrap();
                        if socket.send(Message::Text(json.into())).await.is_err() {
                            break;
                        }
                    }
                    None => {
                        let disc = serde_json::to_string(&bridge::ServerMsg::Disconnected).unwrap();
                        let _ = socket.send(Message::Text(disc.into())).await;
                        break;
                    }
                }
            }
            msg = socket.recv() => {
                match msg {
                    Some(Ok(Message::Text(text))) => {
                        match serde_json::from_str::<bridge::ClientMsg>(&text) {
                            Ok(cmd) => {
                                if cmd_tx.send(cmd).is_err() {
                                    break;
                                }
                            }
                            Err(e) => {
                                eprintln!("Bad client message: {}", e);
                            }
                        }
                    }
                    Some(Ok(Message::Close(_))) | None => break,
                    _ => {}
                }
            }
        }
    }

    println!("WebSocket client disconnected");
}
