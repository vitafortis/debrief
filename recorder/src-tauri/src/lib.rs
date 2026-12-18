//! Debrief Recorder: a tray app that notices when a meeting app takes the
//! microphone, records the call (asking first, or not, per app), and
//! streams it to Debrief.

pub mod audio;
pub mod detect;
pub mod mute;
pub mod reminders;
pub mod setup;
mod icons;
pub mod screens;
pub mod settings;
pub mod store;
pub mod update;
pub mod upload;

use settings::{Action, Settings};
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime};
use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, WebviewUrl, WebviewWindowBuilder};
use tauri_plugin_updater::UpdaterExt;
use uuid::Uuid;

struct Active {
    rec: audio::Recording,
    /// Watching the meeting app's window for shared screens.
    screens: Option<screens::Watcher>,
    /// Following Zoom's mute, for a Zoom call.
    _mute: Option<mute::Watch>,
    local: store::Local,
    started: Instant,
    /// The app whose microphone use started it; it stops when that app lets go.
    trigger: Option<String>,
    last_seen: Instant,
}

/// A question the popup is showing.
#[derive(Clone, Default, serde::Serialize)]
struct Prompt {
    kind: &'static str, // "start" | "stopped" | "error" | "notice"
    app: String,
    message: String,
    /// The app's bundle id or exe, to record just its sound.
    #[serde(skip)]
    app_id: String,
    /// A notice's heading ("Ready to review").
    #[serde(skip_serializing_if = "String::is_empty")]
    heading: String,
    /// Where a notice's Open goes.
    #[serde(skip)]
    url: String,
}

impl Prompt {
    fn error(message: impl Into<String>) -> Self {
        Self { kind: "error", message: message.into(), ..Default::default() }
    }
}

struct State {
    settings: Arc<RwLock<Settings>>,
    settings_path: PathBuf,
    recordings: Arc<RwLock<PathBuf>>,
    default_recordings: PathBuf,
    active: Mutex<Option<Active>>,
    current_id: Arc<Mutex<Option<Uuid>>>,
    uploader: upload::Uploader,
    prompt: Mutex<Option<Prompt>>,
    /// Apps answered "Not now" for, until they let go of the microphone.
    snoozed: Mutex<HashSet<String>>,
    tray: Mutex<Option<TrayMenu>>,
    updates: Mutex<update::Updates>,
}

struct TrayMenu {
    icon: TrayIcon,
    status: MenuItem<tauri::Wry>,
    toggle: MenuItem<tauri::Wry>,
    uploads: MenuItem<tauri::Wry>,
    update: MenuItem<tauri::Wry>,
    settings: MenuItem<tauri::Wry>,
}

type S<'a> = tauri::State<'a, State>;

fn fmt_elapsed(d: Duration) -> String {
    let s = d.as_secs();
    if s >= 3600 {
        format!("{}:{:02}:{:02}", s / 3600, (s / 60) % 60, s % 60)
    } else {
        format!("{}:{:02}", s / 60, s % 60)
    }
}

// --- Recording ---------------------------------------------------------------

/// Starts recording; `trigger` is the meeting app (name and id) when one started it.
fn start_recording(app: &AppHandle, trigger: Option<detect::MicUser>, title: Option<String>) -> anyhow::Result<()> {
    let st = app.state::<State>();
    let mut active = st.active.lock().unwrap();
    if active.is_some() {
        return Ok(());
    }
    let s = st.settings.read().unwrap().clone();
    let root = st.recordings.read().unwrap().clone();
    let call = match &trigger {
        _ if !s.capture_system_audio => audio::CallAudio::Off,
        Some(u) if s.only_meeting_app && !u.id.is_empty() => audio::CallAudio::App { name: u.name.clone(), id: u.id.clone() },
        _ => audio::CallAudio::Everything,
    };
    let app_user = trigger.clone().filter(|u| !u.id.is_empty());
    // A Zoom call: started for Zoom, or by hand while Zoom has the microphone.
    let zoom = match &trigger {
        Some(u) => mute::is_zoom(&u.name, &u.id),
        None => detect::mic_users().iter().any(|u| mute::is_zoom(&u.name, &u.id)),
    };
    let trigger = trigger.map(|u| u.name);
    let local = store::Local::new(trigger.clone(), title.filter(|t| !t.trim().is_empty()));
    std::fs::create_dir_all(local.dir(&root))?;
    local.save(&root)?;
    let rec = match audio::Recording::start(&local.audio(&root), &s.microphone, call) {
        Ok(r) => r,
        Err(e) => {
            let _ = std::fs::remove_dir_all(local.dir(&root));
            return Err(e);
        }
    };
    for w in &rec.warnings {
        log::warn!("{w}");
    }
    log::info!("Recording {} ({})", local.id, trigger.as_deref().unwrap_or("by hand"));
    let started = Instant::now();
    let screens = app_user.filter(|_| s.capture_screens).map(|u| screens::Watcher::start(local.dir(&root), u.name, u.id, started, s.record_video));
    let mute = (zoom && s.follow_zoom_mute).then(|| mute::Watch::start(rec.levels.clone()));
    *st.current_id.lock().unwrap() = Some(local.id);
    *active = Some(Active { rec, screens, _mute: mute, local, started, trigger, last_seen: Instant::now() });
    drop(active);
    refresh_tray(app);
    Ok(())
}

/// Stopped by you, from the menu or Settings. The apps on the microphone are
/// left alone until they let go of it, as with "Not now"; otherwise an
/// "Always record" app still in the call would start a new recording within
/// seconds. Snoozed first, since stopping takes a few seconds and the watch
/// loop sees nothing recording as soon as it begins.
fn stop_by_hand(app: &AppHandle, why: &str) {
    let st = app.state::<State>();
    let trigger = st.active.lock().unwrap().as_ref().and_then(|a| a.trigger.clone());
    {
        let mut snoozed = st.snoozed.lock().unwrap();
        snoozed.extend(trigger);
        snoozed.extend(detect::mic_users().into_iter().map(|u| u.name));
    }
    stop_recording(app, why);
}

fn stop_recording(app: &AppHandle, why: &str) {
    let st = app.state::<State>();
    let Some(mut a) = st.active.lock().unwrap().take() else { return };
    drop(a.screens.take());
    drop(a._mute.take());
    let root = st.recordings.read().unwrap().clone();
    let mut local = a.local;
    let s = st.settings.read().unwrap().clone();
    match a.rec.stop() {
        Ok(f) => {
            local.duration_secs = Some(f.duration_secs);
            if !f.mic_heard && f.duration_secs > 60.0 {
                show_prompt(app, Prompt::error("Your microphone recorded only silence. Check the microphone in Settings, and that Debrief Recorder may use it (macOS: System Settings → Privacy & Security → Microphone)."));
            } else if s.capture_system_audio && !f.system_heard && f.duration_secs > 60.0 {
                let only_app = s.only_meeting_app && a.trigger.is_some();
                show_prompt(
                    app,
                    Prompt::error(if only_app {
                        "Only your microphone had sound. If the call was on speakers or headphones, allow Debrief Recorder to record system audio (macOS: System Settings → Privacy & Security → Screen & System Audio Recording), or turn off \"Just the meeting app\" in Settings."
                    } else {
                        "Only your microphone had sound. If the call was on speakers or headphones, allow Debrief Recorder to record system audio (macOS: System Settings → Privacy & Security → Screen & System Audio Recording)."
                    }),
                );
            }
        }
        Err(e) => {
            log::error!("Stopping: {e:#}");
            local.duration_secs = store::ogg_duration(&local.audio(&root));
        }
    }
    local.ended_at = Some(chrono::Utc::now());
    let _ = local.save(&root);
    if !st.uploader.status.lock().unwrap().configured {
        show_prompt(app, Prompt::error("Recorded, but this computer isn't connected to Debrief yet, so it can't upload. Open Settings and add your server and an API key (Debrief → Settings → Devices & keys). It uploads as soon as you save."));
    }
    *st.current_id.lock().unwrap() = None;
    log::info!("Stopped {} after {} ({why})", local.id, fmt_elapsed(a.started.elapsed()));
    st.uploader.nudge();
    refresh_tray(app);
}

// --- Watching for meetings ---------------------------------------------------

fn watch(app: AppHandle) {
    std::thread::Builder::new()
        .name("watch".into())
        .spawn(move || loop {
            std::thread::sleep(Duration::from_secs(2));
            let st = app.state::<State>();
            let s = st.settings.read().unwrap().clone();
            let users = detect::mic_users();
            let names: HashSet<String> = users.iter().map(|u| u.name.clone()).collect();
            st.snoozed.lock().unwrap().retain(|n| names.contains(n));

            // Recording for an app: stop once it has let go of the microphone for a while.
            let mut stop = None;
            if let Some(a) = st.active.lock().unwrap().as_mut() {
                if let Some(t) = &a.trigger {
                    if names.contains(t) {
                        a.last_seen = Instant::now();
                    } else if a.last_seen.elapsed() >= Duration::from_secs(s.stop_after_secs.max(5)) {
                        stop = Some(t.clone());
                    }
                }
            }
            if let Some(t) = stop {
                stop_recording(&app, &format!("{t} let go of the microphone"));
                show_prompt(&app, Prompt { kind: "stopped", app: t.clone(), message: format!("{t} has finished with the microphone. The recording is going to Debrief."), app_id: String::new(), ..Default::default() });
                continue;
            }
            if st.active.lock().unwrap().is_some() {
                refresh_tray(&app);
                continue;
            }
            if !s.detect_meetings {
                continue;
            }
            for u in &users {
                if st.snoozed.lock().unwrap().contains(&u.name) {
                    continue;
                }
                match s.action_for(&u.name, &u.id) {
                    Action::Ignore => {}
                    Action::Record => {
                        if let Err(e) = start_recording(&app, Some(u.clone()), None) {
                            log::error!("Couldn't start recording: {e:#}");
                            st.snoozed.lock().unwrap().insert(u.name.clone());
                            show_prompt(&app, Prompt { kind: "error", app: u.name.clone(), message: format!("Couldn't start recording: {e}"), app_id: String::new(), ..Default::default() });
                        }
                        break;
                    }
                    Action::Ask => {
                        let showing = st.prompt.lock().unwrap().as_ref().map(|p| p.kind == "start" && p.app == u.name).unwrap_or(false);
                        if !showing {
                            show_prompt(&app, Prompt { kind: "start", app: u.name.clone(), message: format!("{} is using your microphone.", u.name), app_id: u.id.clone(), ..Default::default() });
                        }
                        break;
                    }
                }
            }
        })
        .expect("watch thread");
}

fn show_prompt(app: &AppHandle, p: Prompt) {
    let st = app.state::<State>();
    *st.prompt.lock().unwrap() = Some(p.clone());
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        // Asking needs room for the name and Record; a notice, for a few lines of text.
        let (w, h) = (360.0, if p.kind == "start" || p.kind == "notice" { 150.0 } else { 190.0 });
        // Shown without taking focus: keys typed into the call (or a screen
        // recorder) stay there instead of landing on Record.
        if let Some(win) = app2.get_webview_window("prompt") {
            let _ = win.set_size(tauri::LogicalSize::new(w, h));
            let _ = win.emit("prompt", &p);
            let _ = win.show();
            return;
        }
        let mut b = WebviewWindowBuilder::new(&app2, "prompt", WebviewUrl::App("prompt.html".into()))
            .title("Debrief Recorder")
            .inner_size(w, h)
            .resizable(false)
            .decorations(false)
            .always_on_top(true)
            .skip_taskbar(true)
            .focused(false)
            .visible(false);
        #[cfg(target_os = "macos")]
        {
            b = b.transparent(true);
        }
        // Top right, out of the way of the call window's controls.
        if let Ok(Some(m)) = app2.primary_monitor() {
            let scale = m.scale_factor();
            let size = m.size().to_logical::<f64>(scale);
            let pos = m.position().to_logical::<f64>(scale);
            b = b.position(pos.x + size.width - w - 16.0, pos.y + 40.0);
        }
        match b.build() {
            Ok(w) => {
                let _ = w.show();
            }
            Err(e) => log::error!("Popup: {e}"),
        }
    });
}

// --- Tray --------------------------------------------------------------------

fn refresh_tray(app: &AppHandle) {
    let st = app.state::<State>();
    let (recording, label) = match st.active.lock().unwrap().as_ref() {
        Some(a) => (true, format!("● Recording{} · {}", a.trigger.as_ref().map(|t| format!(" {t}")).unwrap_or_default(), fmt_elapsed(a.started.elapsed()))),
        None => (false, "Not recording".to_string()),
    };
    let u = st.uploader.status.lock().unwrap().clone();
    let waiting = |n: usize| if n > 0 { format!(" · {n} waiting") } else { String::new() };
    let uploads = match (u.configured, u.online, u.waiting) {
        (false, _, n) => format!("Not connected: add an API key in Settings{}", waiting(n)),
        (_, Some(false), n) => format!("Can't reach Debrief{}", waiting(n)),
        (_, _, 0) => "Everything is in Debrief".into(),
        (_, _, 1) => "Uploading 1 recording…".into(),
        (_, _, n) => format!("Uploading {n} recordings…"),
    };
    // Something still to set up (a permission, the server) shows like uploads that can't go through.
    let unfinished = setup::incomplete(app);
    let warn = !u.configured || u.online == Some(false) || unfinished;
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        let st = app2.state::<State>();
        let tray = st.tray.lock().unwrap();
        if let Some(t) = tray.as_ref() {
            let _ = t.status.set_text(&label);
            let _ = t.toggle.set_text(if recording { "Stop recording" } else { "Start recording" });
            let _ = t.uploads.set_text(&uploads);
            let _ = t.settings.set_text(if unfinished { "Finish setting up…" } else { "Settings…" });
            let (icon, template) = icons::tray(recording, warn);
            let _ = t.icon.set_icon_with_as_template(Some(icon), template);
            let _ = t.icon.set_tooltip(Some(&label));
        }
        drop(tray);
    });
}

fn open_settings(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("settings") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
        return;
    }
    match WebviewWindowBuilder::new(app, "settings", WebviewUrl::App("index.html".into()))
        .title("Debrief Recorder")
        .inner_size(560.0, 720.0)
        .min_inner_size(440.0, 480.0)
        .skip_taskbar(true)
        .build()
    {
        Ok(w) => {
            let _ = w.set_focus();
        }
        Err(e) => log::error!("Settings window: {e}"),
    }
}

fn build_tray(app: &AppHandle) -> tauri::Result<()> {
    let status = MenuItem::with_id(app, "status", "Not recording", false, None::<&str>)?;
    let toggle = MenuItem::with_id(app, "toggle", "Start recording", true, None::<&str>)?;
    let uploads = MenuItem::with_id(app, "uploads", "Everything is in Debrief", false, None::<&str>)?;
    let open = MenuItem::with_id(app, "open", "Open Debrief", true, None::<&str>)?;
    let folder = MenuItem::with_id(app, "folder", "Show recordings folder", true, None::<&str>)?;
    let update = MenuItem::with_id(app, "update", update_label(&app.state::<State>().updates.lock().unwrap()), true, None::<&str>)?;
    let settings = MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit Debrief Recorder", true, None::<&str>)?;
    let sep = || PredefinedMenuItem::separator(app);
    let menu = Menu::with_items(app, &[&status, &toggle, &sep()?, &uploads, &open, &folder, &sep()?, &update, &settings, &quit])?;
    let (image, template) = icons::tray(false, false);
    let icon = TrayIconBuilder::with_id("main")
        .icon(image)
        .icon_as_template(template)
        .tooltip("Debrief Recorder")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, e| match e.id().as_ref() {
            "toggle" => {
                if app.state::<State>().active.lock().unwrap().is_some() {
                    // Finishing the window video can take seconds: not on the main thread, which would freeze the menu bar.
                    let app = app.clone();
                    std::thread::spawn(move || stop_by_hand(&app, "stopped from the menu"));
                } else if let Err(err) = start_recording(app, None, None) {
                    show_prompt(app, Prompt::error(format!("Couldn't start recording: {err}")));
                }
            }
            "open" => {
                let url = app.state::<State>().settings.read().unwrap().server_url.clone();
                if !url.is_empty() {
                    let _ = tauri_plugin_opener::open_url(url, None::<&str>);
                }
            }
            "folder" => {
                let dir = app.state::<State>().recordings.read().unwrap().clone();
                let _ = std::fs::create_dir_all(&dir);
                let _ = tauri_plugin_opener::open_path(dir, None::<&str>);
            }
            "update" => {
                let available = app.state::<State>().updates.lock().unwrap().available.is_some();
                let app = app.clone();
                std::thread::spawn(move || {
                    if !available {
                        check_updates(&app, true);
                    } else if let Err(e) = install_update(&app) {
                        flash_update_item(&app, e);
                    }
                });
            }
            "settings" => open_settings(app),
            "quit" => {
                stop_recording(app, "quitting");
                app.exit(0);
            }
            _ => {}
        })
        .build(app)?;
    *app.state::<State>().tray.lock().unwrap() = Some(TrayMenu { icon, status, toggle, uploads, update, settings });
    Ok(())
}

// --- Updates -------------------------------------------------------------------

/// The update item's usual text, from the latest check.
fn update_label(u: &update::Updates) -> String {
    match (&u.available, u.state) {
        (_, "checking") => "Checking for updates…".into(),
        (Some(r), "installing") => format!("Installing {}…", r.version),
        (Some(r), _) => format!("Update to {}…", r.version),
        _ => "Check for updates…".into(),
    }
}

fn set_update_item(app: &AppHandle, text: String) {
    let app2 = app.clone();
    let _ = app.run_on_main_thread(move || {
        if let Some(t) = app2.state::<State>().tray.lock().unwrap().as_ref() {
            let _ = t.update.set_text(&text);
        }
    });
}

/// Shows `text` on the update item for a few seconds, then its usual text.
fn flash_update_item(app: &AppHandle, text: String) {
    set_update_item(app, text);
    let app = app.clone();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(4));
        let label = update_label(&app.state::<State>().updates.lock().unwrap());
        set_update_item(&app, label);
    });
}

/// Asks GitHub for a newer version and keeps the answer for the menu and
/// Settings. It blocks, so call it off the main thread. From the menu
/// (`by_hand`) the item briefly says how it went; otherwise it only changes
/// when there's an update.
fn check_updates(app: &AppHandle, by_hand: bool) -> update::Updates {
    let st = app.state::<State>();
    let mut u = st.updates.lock().unwrap();
    if u.state == "dev" || u.state == "checking" || u.state == "installing" {
        let out = u.clone();
        drop(u);
        if by_hand && out.state == "dev" {
            flash_update_item(app, "No update checks in dev builds".into());
        }
        return out;
    }
    u.state = "checking";
    let current = u.current.clone();
    let label = update_label(&u);
    drop(u);
    set_update_item(app, label);

    let result = update::check(&current);
    let mut u = st.updates.lock().unwrap();
    let flash = match result {
        Ok(Some(r)) => {
            if u.available.as_ref() != Some(&r) {
                log::info!("Debrief Recorder {} is available", r.version);
            }
            u.available = Some(r);
            u.state = "done";
            u.error = None;
            None
        }
        Ok(None) => {
            u.available = None;
            u.state = "done";
            u.error = None;
            Some(format!("Up to date ({current})"))
        }
        Err(e) => {
            log::error!("Checking for updates: {e:#}");
            u.state = "failed";
            u.error = Some(e.to_string());
            Some("Couldn't check for updates".to_string())
        }
    };
    let out = u.clone();
    let label = update_label(&u);
    drop(u);
    match flash {
        Some(text) if by_hand => flash_update_item(app, text),
        _ => set_update_item(app, label),
    }
    out
}

/// Whether this build has the updater's public key, so it can check and install
/// updates itself. Builds without one (dev, or a release made without the
/// updater secrets) open the download instead.
fn can_self_update(app: &AppHandle) -> bool {
    let key = app.config().plugins.0.get("updater").and_then(|u| u.get("pubkey")).and_then(|k| k.as_str());
    key.is_some_and(|k| !k.trim().is_empty())
}

/// Installs the update the last check found and restarts into it. Files the app
/// downloads itself aren't quarantined, so macOS doesn't stop it the way it stops
/// a .dmg from the browser. Not while recording, since restarting would end it.
/// Where this build or that release can't update in place, it opens the download.
/// It blocks, so call it off the main thread; on success it doesn't return.
fn install_update(app: &AppHandle) -> Result<(), String> {
    let st = app.state::<State>();
    if st.active.lock().unwrap().is_some() {
        return Err("Stop recording first: updating restarts the recorder".into());
    }
    let mut u = st.updates.lock().unwrap();
    let Some(r) = u.available.clone() else { return Ok(()) };
    if u.state == "installing" {
        return Ok(());
    }
    if !u.self_update {
        drop(u);
        let _ = tauri_plugin_opener::open_url(r.download_url, None::<&str>);
        return Ok(());
    }
    u.state = "installing";
    u.error = None;
    let label = update_label(&u);
    drop(u);
    set_update_item(app, label);
    log::info!("Installing Debrief Recorder {}", r.version);

    let result = tauri::async_runtime::block_on(fetch_and_install(app, &r));
    let mut u = st.updates.lock().unwrap();
    u.state = "done";
    let out = match result {
        Ok(true) => {
            drop(u);
            log::info!("Installed {}; restarting", r.version);
            app.restart();
        }
        Ok(false) => Err("A recording started, so it'll update another time".to_string()),
        Err(e) => {
            log::error!("Updating to {}: {e:#}", r.version);
            u.state = "failed";
            u.error = Some(format!("Couldn't update in place ({e}), so the download opened instead."));
            let _ = tauri_plugin_opener::open_url(r.download_url, None::<&str>);
            Ok(())
        }
    };
    let label = update_label(&u);
    drop(u);
    set_update_item(app, label);
    out
}

/// Fetches that release's update, checks its signature against our key, and
/// puts it in place of this app. Ok(false) if a recording started while it
/// downloaded: then nothing is replaced. On Windows the installer takes over
/// and this process exits inside `install`.
async fn fetch_and_install(app: &AppHandle, r: &update::Release) -> anyhow::Result<bool> {
    let updater = app
        .updater_builder()
        .endpoints(vec![tauri::Url::parse(&r.manifest_url)?])?
        .timeout(Duration::from_secs(30))
        .build()?;
    let Some(update) = updater.check().await? else {
        anyhow::bail!("{} isn't newer than this version", r.version);
    };
    let bytes = update.download(|_, _| {}, || {}).await?;
    if app.state::<State>().active.lock().unwrap().is_some() {
        return Ok(false);
    }
    update.install(bytes)?;
    Ok(true)
}

// --- Reminders -------------------------------------------------------------------

/// Every two minutes, asks Debrief what's waiting and shows it in the popup:
/// a recording from here that's ready, or the morning reminder. Not while
/// recording or over another question; it's shown on a later pass instead.
fn remind(app: AppHandle, seen_path: PathBuf) {
    std::thread::Builder::new()
        .name("reminders".into())
        .spawn(move || {
            let mut seen = reminders::Seen::load(&seen_path);
            std::thread::sleep(Duration::from_secs(90));
            loop {
                let st = app.state::<State>();
                let s = st.settings.read().unwrap().clone();
                let busy = st.active.lock().unwrap().is_some() || st.prompt.lock().unwrap().is_some();
                if s.reminders && !s.api_key.trim().is_empty() && !busy {
                    let now = chrono::Utc::now();
                    let since = seen.since.unwrap_or(now - chrono::Duration::hours(1));
                    let mut last_err = None;
                    for server in s.servers() {
                        match reminders::fetch(&server, &s.api_key, &s.device_name, since) {
                            Ok(reply) => {
                                if let Some(n) = reminders::next(&reply, &mut seen, &server, now) {
                                    log::info!("Reminder: {}: {}", n.heading, n.message);
                                    show_prompt(&app, Prompt { kind: "notice", heading: n.heading, message: n.message, url: n.url, ..Default::default() });
                                }
                                seen.save(&seen_path);
                                last_err = None;
                                break;
                            }
                            Err(e) => last_err = Some(e),
                        }
                    }
                    if let Some(e) = last_err {
                        log::debug!("Reminders: {e:#}");
                    }
                }
                std::thread::sleep(Duration::from_secs(120));
            }
        })
        .expect("reminders thread");
}

// --- Commands for the windows --------------------------------------------------

#[tauri::command]
fn get_settings(st: S) -> Settings {
    st.settings.read().unwrap().clone()
}

#[tauri::command]
fn save_settings(app: AppHandle, st: S, settings: Settings) -> Result<(), String> {
    let mut s = settings;
    s.server_url = s.server_url.trim().trim_end_matches('/').to_string();
    s.fallback_url = s.fallback_url.trim().trim_end_matches('/').to_string();
    s.api_key = s.api_key.trim().to_string();
    if s.device_name.trim().is_empty() {
        s.device_name = settings::default_device_name();
    }
    s.rules.retain(|r| !r.app.trim().is_empty());
    s.save(&st.settings_path).map_err(|e| e.to_string())?;
    *st.recordings.write().unwrap() = s.recordings_path(&st.default_recordings);
    {
        use tauri_plugin_autostart::ManagerExt;
        let al = app.autolaunch();
        let _ = if s.launch_at_login { al.enable() } else { al.disable() };
    }
    *st.settings.write().unwrap() = s;
    st.uploader.nudge();
    Ok(())
}

#[tauri::command]
async fn test_connection(server_url: String, api_key: String, device_name: String) -> Result<String, String> {
    tauri::async_runtime::spawn_blocking(move || upload::ping(&server_url, &api_key, &device_name).map_err(|e| e.to_string()))
        .await
        .map_err(|e| e.to_string())?
}

#[tauri::command]
fn microphones() -> Vec<String> {
    audio::input_devices()
}

#[derive(serde::Serialize)]
struct StatusView {
    recording: bool,
    app: Option<String>,
    elapsed: Option<String>,
    mic_level: u32,
    system_level: u32,
    upload: upload::Status,
    recordings_dir: String,
    recent: Vec<RecentView>,
    mic_users: Vec<String>,
    updates: update::Updates,
    setup: Vec<setup::Step>,
}

#[derive(serde::Serialize)]
struct RecentView {
    started_at: String,
    app: Option<String>,
    minutes: Option<f64>,
    state: String,
}

#[tauri::command]
fn status(app: AppHandle, st: S) -> StatusView {
    let setup = setup::steps(&app);
    let root = st.recordings.read().unwrap().clone();
    let active = st.active.lock().unwrap();
    let (mic, sys) = active
        .as_ref()
        .map(|a| {
            (
                a.rec.levels.mic.swap(0, std::sync::atomic::Ordering::Relaxed),
                a.rec.levels.system.swap(0, std::sync::atomic::Ordering::Relaxed),
            )
        })
        .unwrap_or((0, 0));
    let live = active.as_ref().map(|a| a.local.id);
    let mut recent: Vec<RecentView> = store::list(&root)
        .into_iter()
        .rev()
        .take(8)
        .map(|l| RecentView {
            started_at: l.started_at.to_rfc3339(),
            app: l.app.clone(),
            minutes: l.duration_secs.map(|d| (d / 60.0 * 10.0).round() / 10.0),
            state: if Some(l.id) == live {
                "recording".into()
            } else if l.done_at.is_some() {
                "uploaded".into()
            } else if let Some(e) = &l.last_error {
                format!("waiting: {e}")
            } else {
                "waiting".into()
            },
        })
        .collect();
    recent.truncate(8);
    StatusView {
        recording: active.is_some(),
        app: active.as_ref().and_then(|a| a.trigger.clone()),
        elapsed: active.as_ref().map(|a| fmt_elapsed(a.started.elapsed())),
        mic_level: mic,
        system_level: sys,
        upload: st.uploader.status.lock().unwrap().clone(),
        recordings_dir: root.to_string_lossy().into_owned(),
        recent,
        mic_users: detect::mic_users().into_iter().map(|u| u.name).collect(),
        updates: st.updates.lock().unwrap().clone(),
        setup,
    }
}

/// Settings → Quit and reopen: macOS applies Screen Recording only to a fresh start.
#[tauri::command]
async fn restart_app(app: AppHandle) {
    stop_by_hand(&app, "restarting");
    app.restart();
}

/// Settings → Set up: a step's button.
#[tauri::command]
fn setup_fix(app: AppHandle, key: String) -> Result<(), String> {
    setup::fix(&app, &key)
}

// Async, so it runs off the main thread: stopping can take seconds.
#[tauri::command]
async fn toggle_recording(app: AppHandle) -> Result<(), String> {
    if app.state::<State>().active.lock().unwrap().is_some() {
        stop_by_hand(&app, "stopped from Settings");
        Ok(())
    } else {
        start_recording(&app, None, None).map_err(|e| e.to_string())
    }
}

#[tauri::command]
fn current_prompt(st: S) -> Option<Prompt> {
    st.prompt.lock().unwrap().clone()
}

/// The popup's answer: "record", "always", "not_now", "never", or "close".
#[tauri::command]
fn answer_prompt(app: AppHandle, answer: String, title: Option<String>) -> Result<(), String> {
    let st = app.state::<State>();
    let p = st.prompt.lock().unwrap().take();
    if let Some(w) = app.get_webview_window("prompt") {
        let _ = w.hide();
    }
    let Some(p) = p else { return Ok(()) };
    if answer == "open" && !p.url.is_empty() {
        let _ = tauri_plugin_opener::open_url(&p.url, None::<&str>);
    }
    if p.kind != "start" {
        return Ok(());
    }
    let remember = |action: Action| {
        let mut s = st.settings.write().unwrap();
        s.set_rule(&p.app, action);
        let _ = s.save(&st.settings_path);
    };
    match answer.as_str() {
        "record" | "always" => {
            if answer == "always" {
                remember(Action::Record);
            }
            start_recording(&app, Some(detect::MicUser { name: p.app.clone(), id: p.app_id.clone() }), title).map_err(|e| e.to_string())?;
        }
        "never" => {
            remember(Action::Ignore);
            st.snoozed.lock().unwrap().insert(p.app);
        }
        _ => {
            st.snoozed.lock().unwrap().insert(p.app);
        }
    }
    Ok(())
}

#[tauri::command]
fn open_folder(st: S) {
    let dir = st.recordings.read().unwrap().clone();
    let _ = std::fs::create_dir_all(&dir);
    let _ = tauri_plugin_opener::open_path(dir, None::<&str>);
}

/// Settings → Check for updates: the same check as the menu's.
#[tauri::command]
async fn check_for_updates(app: AppHandle) -> Result<update::Updates, String> {
    tauri::async_runtime::spawn_blocking(move || check_updates(&app, false)).await.map_err(|e| e.to_string())
}

/// Settings → Install: installs the newer version the last check found and restarts.
#[tauri::command]
async fn install_update_now(app: AppHandle) -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(move || install_update(&app)).await.map_err(|e| e.to_string())?
}

// --- Start-up ------------------------------------------------------------------

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| open_settings(app)))
        .plugin(tauri_plugin_log::Builder::new().level(log::LevelFilter::Info).build())
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_updater::Builder::new().build())
        .plugin(tauri_plugin_autostart::init(tauri_plugin_autostart::MacosLauncher::LaunchAgent, None))
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let _ = upload::VERSION.set(app.package_info().version.to_string());

            let config_dir = app.path().app_config_dir()?;
            let settings_path = config_dir.join("settings.json");
            let first_run = !settings_path.exists();
            let s = Settings::load(&settings_path);
            let default_recordings = app.path().app_data_dir()?.join("recordings");
            let recordings = s.recordings_path(&default_recordings);
            std::fs::create_dir_all(&recordings)?;
            store::recover(&recordings, None);

            let settings = Arc::new(RwLock::new(s.clone()));
            let recordings = Arc::new(RwLock::new(recordings));
            let current_id = Arc::new(Mutex::new(None));
            let uploader = upload::Uploader::start(settings.clone(), recordings.clone(), current_id.clone());
            app.manage(State {
                settings,
                settings_path: settings_path.clone(),
                recordings,
                default_recordings,
                active: Mutex::new(None),
                current_id,
                uploader,
                prompt: Mutex::new(None),
                snoozed: Mutex::new(HashSet::new()),
                tray: Mutex::new(None),
                updates: Mutex::new(update::Updates {
                    self_update: can_self_update(app.handle()),
                    ..update::Updates::new(app.package_info().version.to_string())
                }),
            });
            if first_run {
                let _ = s.save(&settings_path);
                use tauri_plugin_autostart::ManagerExt;
                let _ = app.autolaunch().enable();
            }
            build_tray(app.handle())?;
            watch(app.handle().clone());
            // Until it's set up (the server, the permissions), Settings opens with the checklist.
            if s.server_url.is_empty() || s.api_key.is_empty() || setup::incomplete(app.handle()) {
                open_settings(app.handle());
            }
            // Keep the menu's upload line current.
            let h = app.handle().clone();
            std::thread::spawn(move || loop {
                std::thread::sleep(Duration::from_secs(5));
                refresh_tray(&h);
            });
            remind(app.handle().clone(), config_dir.join("reminders.json"));
            // Look for a newer version a minute after starting, then once a day.
            let h = app.handle().clone();
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(60));
                let mut last: Option<SystemTime> = None;
                loop {
                    if last.and_then(|t| t.elapsed().ok()).is_none_or(|d| d >= Duration::from_secs(24 * 3600)) {
                        check_updates(&h, false);
                        last = Some(SystemTime::now());
                    }
                    std::thread::sleep(Duration::from_secs(30 * 60));
                }
            });
            Ok(())
        })
        .on_window_event(|w, e| match e {
            // Closing a window hides it; the app lives in the tray.
            tauri::WindowEvent::CloseRequested { api, .. } => {
                api.prevent_close();
                let _ = w.hide();
                if w.label() == "prompt" {
                    let _ = answer_prompt(w.app_handle().clone(), "close".into(), None);
                }
            }
            // Settings tucks back into the tray when you click elsewhere, like a menu bar app.
            // While setting up it stays, since granting a permission means going to System Settings and back.
            tauri::WindowEvent::Focused(false) if w.label() == "settings" && !setup::incomplete(w.app_handle()) => {
                let _ = w.hide();
            }
            _ => {}
        })
        .invoke_handler(tauri::generate_handler![
            get_settings,
            save_settings,
            test_connection,
            microphones,
            status,
            toggle_recording,
            current_prompt,
            answer_prompt,
            open_folder,
            check_for_updates,
            setup_fix,
            restart_app,
            install_update_now
        ])
        .build(tauri::generate_context!())
        .expect("error while building the app")
        .run(|_app, e| match e {
            tauri::RunEvent::ExitRequested { api, code: None, .. } => api.prevent_exit(),
            // Opening the app from Finder or Launchpad while it runs: macOS tells this one
            // instead of starting another, so the single-instance hook never hears of it.
            #[cfg(target_os = "macos")]
            tauri::RunEvent::Reopen { .. } => open_settings(_app),
            _ => {}
        });
}
