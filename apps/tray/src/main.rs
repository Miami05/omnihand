//! omnihand tray / menu-bar app: keeps the clipboard in sync with no Terminal.
//!
//! The engine (`core_app::engine`) does the work; this app shows its status
//! in the tray (green = syncing, grey = nobody), offers the menu (devices,
//! Pause, Also sync passwords, Start at login, Pair a new device..., Quit) and
//! a small window for pairing and forgetting devices.
//!
//! Quit, logout/shutdown (`RunEvent::Exit`) and sleep stop the engine with
//! `EngineHandle::shutdown`, which clears a received password first. Waking
//! starts it again. A second copy of the app only brings up the window of the
//! first (`--quit` asks the first to quit); the engine's device lock still
//! refuses `clipd sync` while the app runs.
//!
//! A copy that looks like a password is held back; the menu and the window
//! offer to send it as normal text. The menu also has "Pause 60 s" (and the
//! shortcut Ctrl+Shift+Alt+P / Cmd+Shift+Option+P) and "Exclude <app>", and the window
//! lists the excluded apps. None of this ever shows the copied text.
//!
//! "Also sync passwords" asks for one confirmation before it turns on, shows
//! whether the connected device has it on too, and a password held back
//! because the other device does not accept passwords gives a short
//! notification (at most one a minute).

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod lifecycle;
mod power;
mod status;

use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use core_app::config::{self, Owner};
use core_app::engine::{self, DeviceState, EngineHandle, Options, SHORT_PAUSE, Status};
use core_app::pair::JoinTarget;
use lifecycle::{Lifecycle, Started};
use serde::Serialize;
use status::{
    CONFIRM_TEXT, CONFIRM_TITLE, HELD_PAUSED_TEXT, NOTICE_GAP, RateLimit, SEND_HELD_LABEL,
    SKIPPED_TEXT, SUSPECT_NOTICE_GAP, StatusDto, exclude_label, exclude_offer, held_back_holds,
    held_back_text, held_text, is_not_sent, menu_text, not_saved, not_sent, notices,
    passwords_line, pause_label, shortcut_taken_text, state_label, tooltip,
};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem, Submenu};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, RunEvent, WindowEvent};
use tauri_plugin_autostart::{MacosLauncher, ManagerExt};
use tauri_plugin_dialog::{DialogExt, MessageDialogButtons, MessageDialogKind};
use tauri_plugin_global_shortcut::{Code, GlobalShortcutExt, Modifiers, Shortcut, ShortcutState};
use tauri_plugin_notification::NotificationExt;
use tokio::sync::watch;

const TRAY: &str = "main";
const GREEN: &[u8] = include_bytes!("../icons/tray-green.png");
const GREY: &[u8] = include_bytes!("../icons/tray-grey.png");
/// How long Quit/logout waits for the engine (clipboard wipe + clean close).
const STOP_LIMIT: Duration = Duration::from_secs(5);
/// Sleep gives an app only a moment.
const SLEEP_LIMIT: Duration = Duration::from_secs(2);
/// Pause between start attempts while another omnihand holds the device.
const RETRY: Duration = Duration::from_secs(15);

/// The app's state: the running engine, if any.
struct AppState {
    dir: PathBuf,
    /// The running engine; halted while asleep or quitting. Starts and stops
    /// are serialized (sleep vs. wake/retry).
    life: Lifecycle<EngineHandle>,
    /// Why the engine is not running (e.g. "already running").
    start_error: Mutex<Option<String>>,
    /// The last thing the user asked for that did not work, worded for the
    /// notices ("Not saved: ..." for a setting, see [`status::not_saved`]).
    error_notice: Mutex<Option<String>>,
    /// The last "Password not sent" text, shown in the menu and window too
    /// (the OS notification can be missed, or not shown at all).
    held_back: Mutex<Option<String>>,
    /// Pause, kept across a restart of the engine (sleep and wake).
    paused: Mutex<bool>,
    /// A timed "Pause 60 s" that was running when the engine stopped: it ends
    /// at its own deadline, also across sleep and wake.
    pause_until: Mutex<Option<Instant>>,
    /// "Also sync passwords" as the engine had it after the user's last
    /// change, kept across a restart: an "off" that could not be saved must
    /// not turn back on when the engine re-reads the settings file.
    passwords: Mutex<Option<bool>>,
    /// Numbers the views (see [`StatusDto::seq`]).
    seq: AtomicU64,
    /// "Password not sent" notifications, at most one per [`NOTICE_GAP`]
    /// (kept across engine restarts).
    notices: Mutex<RateLimit>,
    /// "Held back: looks like a password" notifications, their own limit
    /// ([`SUSPECT_NOTICE_GAP`]), so a "Password not sent" does not hide one.
    suspect_notices: Mutex<RateLimit>,
    /// The "Pause 60 s" menu item, so its countdown can be redrawn each
    /// second without rebuilding the open menu.
    pause_item: Mutex<Option<MenuItem<tauri::Wry>>>,
    /// The "turn passwords on?" question is on screen (never two at once).
    asking: Mutex<bool>,
    /// Devices with a "will receive your passwords. Continue?" question open.
    trust_asking: Mutex<Vec<iroh::EndpointId>>,
    /// Why the shortcut for "Pause 60 s" is not working (shown in the window).
    shortcut_note: Mutex<Option<String>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

impl AppState {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            life: Lifecycle::new(),
            start_error: Mutex::new(None),
            error_notice: Mutex::new(None),
            held_back: Mutex::new(None),
            paused: Mutex::new(false),
            pause_until: Mutex::new(None),
            passwords: Mutex::new(None),
            seq: AtomicU64::new(0),
            notices: Mutex::new(RateLimit::new(NOTICE_GAP)),
            suspect_notices: Mutex::new(RateLimit::new(SUSPECT_NOTICE_GAP)),
            pause_item: Mutex::new(None),
            asking: Mutex::new(false),
            trust_asking: Mutex::new(Vec::new()),
            shortcut_note: Mutex::new(None),
        }
    }

    /// Options for the next start of the engine: Pause and the user's live
    /// passwords choice hold from its first moment (sleep/wake, the retry).
    /// Read inside the start's transition, so no setting change can fall
    /// between this snapshot and the new engine (see [`Self::toggle_pause`]).
    fn start_options(&self, base: Options) -> Options {
        Options {
            paused: *lock(&self.paused),
            pause_until: *lock(&self.pause_until),
            passwords_off: *lock(&self.passwords) == Some(false),
            ..base
        }
    }

    /// Starts the engine (unless halted or running), with [`Self::start_options`].
    fn start(&self, base: Options) -> (Started<anyhow::Error>, Option<watch::Receiver<Status>>) {
        let mut status_rx = None;
        let started = self.life.start(|| {
            let opts = self.start_options(base);
            let (handle, rx) = engine::start(self.dir.clone(), opts)?;
            status_rx = Some(rx);
            anyhow::Ok(handle)
        });
        (started, status_rx)
    }

    /// Stops the engine (`halt`: stay stopped), first noting a timed pause
    /// that is still running, so the next engine ends it at the same moment.
    fn stop(&self, halt: bool, limit: Duration) {
        self.life.stop(halt, |h| {
            *lock(&self.pause_until) = h.status().pause_ends;
            if let Err(e) = h.shutdown(limit) {
                eprintln!("{e:#}");
            }
        });
    }

    /// Switches Pause. Applied to the running engine and remembered for the
    /// next start as one step, with no engine start or stop in between
    /// (Astra, review of 1b1eaf8: sleep/wake could otherwise replace the
    /// engine between the two, and the new engine would run unpaused). With
    /// no engine (asleep), only remembered: waking starts with it.
    fn toggle_pause(&self) {
        self.life.with_engine(|h| {
            let mut paused = lock(&self.paused);
            // The engine's pause is the truth: it may be a timed "Pause 60 s"
            // the user now ends by hand (the remembered flag is only for a
            // start with no engine).
            let on = h.map_or(!*paused, |h| !h.status().paused);
            if let Some(h) = h {
                h.pause(on);
            }
            *paused = on;
        });
    }

    /// Changes "Also sync passwords" now (no question asked), remembers the
    /// outcome for restarts and for the notices. Like [`Self::toggle_pause`],
    /// one step with no engine start or stop in between. With no engine, an
    /// "off" is remembered (the next start begins with it off); an "on"
    /// needs the engine to save it and does nothing.
    fn set_passwords_now(&self, on: bool) {
        self.life.with_engine(|h| match h {
            Some(h) => {
                let r = h.set_passwords(on);
                *lock(&self.passwords) = Some(h.status().passwords);
                self.saved(r);
            }
            None if !on => {
                // Remembered for the next start, and saved so an app restart
                // keeps it off too.
                *lock(&self.passwords) = Some(false);
                let r = config::Settings::update(&self.dir, |s| s.passwords = false)
                    .map_err(|e| {
                        e.context(
                            "passwords are off now, but the setting could not be saved                              (the next start may turn them on again)",
                        )
                    });
                self.saved(r);
            }
            None => {}
        });
    }

    /// What the tray and the window show, built from the latest state of
    /// everything (engine status, start error, notices) at this moment.
    fn view(&self) -> (Status, StatusDto) {
        // Numbered before reading: a view that read later never gets the
        // lower number.
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let s = self.status();
        let mut dto = StatusDto::new(
            &s,
            self.start_error().as_deref(),
            self.notices(&s),
            lock(&self.shortcut_note).clone(),
        );
        dto.seq = seq;
        (s, dto)
    }

    fn handle(&self) -> Result<EngineHandle, String> {
        self.life
            .get()
            .ok_or_else(|| "omnihand is not running".to_owned())
    }

    fn status(&self) -> Status {
        self.life.get().map(|h| h.status()).unwrap_or_default()
    }

    fn start_error(&self) -> Option<String> {
        lock(&self.start_error).clone()
    }

    fn notices(&self, s: &Status) -> Vec<String> {
        notices(
            s,
            lock(&self.error_notice).as_deref(),
            lock(&self.held_back).as_deref(),
        )
    }

    /// Remembers how the last passwords change went (shown until the next).
    fn saved(&self, r: anyhow::Result<()>) {
        let e = r.err().map(|e| format!("{e:#}"));
        if let Some(e) = &e {
            eprintln!("{e}");
        }
        *lock(&self.error_notice) = e.as_deref().map(not_saved);
    }
}

/// Starts the engine (unless halted or running); on failure tries again later.
fn start_engine(app: &AppHandle) {
    let state = app.state::<AppState>();
    let (started, status_rx) = state.start(Options::app());
    // Outside the transition: redrawing may wait for the main thread.
    match started {
        Started::Skipped => {}
        Started::Yes => {
            *lock(&state.start_error) = None;
            if let Some(rx) = status_rx {
                tauri::async_runtime::spawn(forward_status(app.clone(), rx));
            }
        }
        Started::Failed(e) => {
            *lock(&state.start_error) = Some(format!("{e:#}"));
            refresh(app);
            let app = app.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(RETRY).await;
                start_engine(&app);
            });
        }
    }
}

/// Stops the engine (wiping a received password first). `halt`: stay stopped.
fn stop_engine(app: &AppHandle, limit: Duration, halt: bool) {
    app.state::<AppState>().stop(halt, limit);
}

/// Keeps the tray and the window up to date with the engine's status, and
/// tells the user when a copied password was held back.
async fn forward_status(app: AppHandle, mut rx: tokio::sync::watch::Receiver<Status>) {
    // Counted per engine run (a restarted engine counts from 0 again).
    let mut held_back = rx.borrow().passwords_held_back;
    let mut suspects = rx.borrow().suspects_held;
    let mut last_notice = rx.borrow().notice.clone();
    loop {
        let s = rx.borrow_and_update().clone();
        let new_held_back = s.passwords_held_back != held_back;
        {
            let state = app.state::<AppState>();
            let mut text = lock(&state.held_back);
            if new_held_back {
                held_back = s.passwords_held_back;
                *text = Some(held_back_text(&s));
            } else if text.is_some() && !held_back_holds(&s) {
                *text = None;
            }
        }
        let new_suspect = s.suspects_held != suspects;
        suspects = s.suspects_held;
        refresh(&app);
        // A mesh notice ("Tablet added (introduced by Laptop)") also as a
        // notification, once per new text; the window keeps showing it.
        if s.notice != last_notice {
            last_notice = s.notice.clone();
            if let Some(text) = &s.notice {
                show_notification(&app, text);
            }
        }
        if new_held_back {
            notify_held_back(&app, &s);
        }
        // Only when a copy is held now: a count that moved down (a restarted
        // engine) or a copy already sent is no news.
        if new_suspect && s.held_suspect.is_some() {
            notify(&app, |st| &st.suspect_notices, held_text());
        }
        // While a timed pause runs, its countdown is redrawn every second.
        let mut ticking = s.pause_ends.is_some();
        loop {
            tokio::select! {
                r = rx.changed() => {
                    if r.is_err() {
                        return;
                    }
                    break;
                }
                _ = tokio::time::sleep(Duration::from_secs(1)), if ticking => {
                    ticking = rx.borrow().pause_ends.is_some();
                    tick_pause(&app);
                }
            }
        }
    }
}

/// Redraws only the pause countdown: the menu item's text and the window's
/// countdown line. Its own event, so the window does not rebuild its lists
/// (and lose keyboard focus on a button) every second.
fn tick_pause(app: &AppHandle) {
    let a = app.clone();
    let r = app.run_on_main_thread(move || {
        let state = a.state::<AppState>();
        let (s, dto) = state.view();
        if let Some(item) = lock(&state.pause_item).as_ref() {
            let _ = item.set_text(pause_label(&s, Instant::now()));
        }
        let _ = a.emit("pause_left", dto.pause_left);
    });
    if let Err(e) = r {
        eprintln!("cannot redraw: {e}");
    }
}

/// "Password not sent: <device> ...", rate-limited.
fn notify_held_back(app: &AppHandle, s: &Status) {
    notify(app, |st| &st.notices, held_back_text(s));
}

/// A notification, rate-limited per kind (`limit` picks the kind's limit):
/// the tray menu and the window keep the news for a notice that was held back.
fn notify(app: &AppHandle, limit: fn(&AppState) -> &Mutex<RateLimit>, body: impl Into<String>) {
    let allowed = lock(limit(&app.state::<AppState>())).allow(Instant::now());
    if !allowed {
        return;
    }
    show_notification(app, body);
}

/// A notification, not rate-limited (for news that is rare by itself).
fn show_notification(app: &AppHandle, body: impl Into<String>) {
    let r = app
        .notification()
        .builder()
        .title("omnihand")
        .body(body.into())
        .show();
    if let Err(e) = r {
        eprintln!("cannot show a notification: {e}");
    }
}

/// Turns "Also sync passwords" on (after one confirmation) or off (at once).
/// Used by the menu and the window. Redraws either way, so a tick the menu
/// set by itself goes back when the answer is no.
fn request_passwords(app: &AppHandle, on: bool) {
    let state = app.state::<AppState>();
    if !on {
        // Off applies at once even if it cannot be saved; then the menu and
        // the window say so. With no engine (stopping for sleep) it is
        // remembered and applied at the next start: off fails closed.
        state.set_passwords_now(false);
        refresh(app);
        return;
    }
    if state.handle().is_err() {
        refresh(app); // not running (e.g. "already running"): nothing to change
        return;
    }
    // Until confirmed, the menu and the window keep showing "off".
    refresh(app);
    {
        let mut asking = lock(&state.asking);
        if *asking {
            return;
        }
        *asking = true;
    }
    let app = app.clone();
    app.dialog()
        .message(CONFIRM_TEXT)
        .title(CONFIRM_TITLE)
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Turn on".to_owned(),
            "Cancel".to_owned(),
        ))
        .show({
            let app = app.clone();
            move |yes| {
                let state = app.state::<AppState>();
                *lock(&state.asking) = false;
                // Fetched again: the engine may have restarted meanwhile
                // (sleep and wake).
                if yes {
                    state.set_passwords_now(true);
                }
                refresh(&app);
            }
        });
}

/// Redraws the tray and the window. Every change (engine status, a save
/// error, a notice, a start error) asks for this; the drawing itself runs on
/// the main thread, one at a time, and reads the state as it is then. So the
/// last drawing always shows the latest state: a status redraw that was under
/// way cannot paint over a newer "Not saved" notice (Fable, 2d.3 review).
fn refresh(app: &AppHandle) {
    let a = app.clone();
    if let Err(e) = app.run_on_main_thread(move || draw(&a)) {
        eprintln!("cannot redraw: {e}");
    }
}

/// Draws the latest state (main thread only, see [`refresh`]).
fn draw(app: &AppHandle) {
    let state = app.state::<AppState>();
    let (s, dto) = state.view();
    let s = &s;
    if let Some(tray) = app.tray_by_id(TRAY) {
        let icon = if s.connected_count > 0 { GREEN } else { GREY };
        if let Ok(img) = Image::from_bytes(icon) {
            let _ = tray.set_icon(Some(img));
        }
        let _ = tray.set_tooltip(Some(tooltip(s, state.start_error().as_deref())));
        match build_menu(app, s, &dto.headline, &dto.notices) {
            Ok(menu) => {
                let _ = tray.set_menu(Some(menu));
            }
            Err(e) => eprintln!("cannot build the menu: {e}"),
        }
    }
    let _ = app.emit("status", dto);
}

fn build_menu(
    app: &AppHandle,
    s: &Status,
    headline: &str,
    notices: &[String],
) -> tauri::Result<Menu<tauri::Wry>> {
    let menu = Menu::new(app)?;
    menu.append(&MenuItem::with_id(
        app,
        "headline",
        menu_text(headline),
        false,
        None::<&str>,
    )?)?;
    for (i, n) in notices.iter().enumerate() {
        menu.append(&MenuItem::with_id(
            app,
            format!("notice:{i}"),
            menu_text(&format!("\u{26a0} {n}")),
            false,
            None::<&str>,
        )?)?;
    }
    if s.last_copy_ignored {
        menu.append(&MenuItem::with_id(
            app,
            "skipped",
            SKIPPED_TEXT,
            false,
            None::<&str>,
        )?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    if s.devices.is_empty() {
        menu.append(&MenuItem::with_id(
            app,
            "nodevices",
            "No devices yet",
            false,
            None::<&str>,
        )?)?;
    }
    for d in &s.devices {
        let line = format!("{}  -  {}", d.name, state_label(d.state));
        menu.append(&MenuItem::with_id(
            app,
            format!("device:{}", d.id),
            menu_text(&line),
            false,
            None::<&str>,
        )?)?;
    }
    let connected: Vec<_> = s.devices.iter().filter(|d| d.connected).collect();
    if !connected.is_empty() {
        let sub = Submenu::with_id(app, "send-to", "Send clipboard to", true)?;
        for d in connected {
            sub.append(&MenuItem::with_id(
                app,
                format!("sendto:{}", d.id),
                menu_text(&d.name),
                true,
                None::<&str>,
            )?)?;
        }
        menu.append(&sub)?;
    }
    // Questions wait in the window; the menu says so and opens it.
    for d in s
        .devices
        .iter()
        .filter(|d| d.state != DeviceState::NearbyUnpaired && d.owner == Owner::Unasked)
    {
        menu.append(&MenuItem::with_id(
            app,
            format!("ask:{}", d.id),
            menu_text(&format!("Is {} your device or someone else's?", d.name)),
            true,
            None::<&str>,
        )?)?;
    }
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    let running = app.state::<AppState>().handle().is_ok();
    menu.append(&CheckMenuItem::with_id(
        app,
        "pause",
        "Pause",
        running,
        s.paused,
        None::<&str>,
    )?)?;
    // "Pause 60 s" does nothing while a pause set by hand is on.
    let pause_item = MenuItem::with_id(
        app,
        "pause60",
        pause_label(s, Instant::now()),
        running && (!s.paused || s.pause_ends.is_some()),
        None::<&str>,
    )?;
    menu.append(&pause_item)?;
    *lock(&app.state::<AppState>().pause_item) = Some(pause_item);
    if s.held_suspect.is_some() {
        // Nothing is sent while paused: the item waits for the pause to end.
        menu.append(&MenuItem::with_id(
            app,
            "send-held",
            SEND_HELD_LABEL,
            running && !s.paused,
            None::<&str>,
        )?)?;
        if s.paused {
            menu.append(&MenuItem::with_id(
                app,
                "send-held-paused",
                HELD_PAUSED_TEXT,
                false,
                None::<&str>,
            )?)?;
        }
    }
    // The id carries the app, so a click excludes the app the label names even
    // if a newer copy arrived while the menu was open.
    if let Some(a) = exclude_offer(s) {
        menu.append(&MenuItem::with_id(
            app,
            format!("exclude:{a}"),
            menu_text(&exclude_label(a)),
            running,
            None::<&str>,
        )?)?;
    }
    menu.append(&CheckMenuItem::with_id(
        app,
        "passwords",
        "Also sync passwords",
        running,
        s.passwords,
        None::<&str>,
    )?)?;
    if let Some((line, warn)) = passwords_line(s) {
        let line = if warn {
            format!("\u{26a0} {line}")
        } else {
            line
        };
        menu.append(&MenuItem::with_id(
            app,
            "passwords-state",
            menu_text(&line),
            false,
            None::<&str>,
        )?)?;
    }
    let autostart = app.autolaunch().is_enabled().unwrap_or(false);
    menu.append(&CheckMenuItem::with_id(
        app,
        "autostart",
        "Start at login",
        true,
        autostart,
        None::<&str>,
    )?)?;
    menu.append(&MenuItem::with_id(
        app,
        "pair",
        "Pair a new device…",
        true,
        None::<&str>,
    )?)?;
    menu.append(&PredefinedMenuItem::separator(app)?)?;
    menu.append(&MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?)?;
    Ok(menu)
}

fn on_menu(app: &AppHandle, id: &str) {
    let state = app.state::<AppState>();
    match id {
        "pause" => state.toggle_pause(),
        "pause60" => pause_60(app),
        "send-held" => {
            if let Ok(h) = state.handle() {
                h.send_held();
            }
        }
        id if id.starts_with("exclude:") => {
            if let Ok(h) = state.handle()
                && let Err(e) = h.exclude_app(&id["exclude:".len()..])
            {
                eprintln!("{e:#}");
                *lock(&state.error_notice) = Some(not_saved(&format!("{e:#}")));
            }
            refresh(app);
        }
        "passwords" => {
            // No engine (stopping for sleep): the item was enabled, so it was
            // a click on a ticked or unticked item; only "off" can apply then.
            let on = state
                .handle()
                .map(|h| !h.status().passwords)
                .unwrap_or(false);
            request_passwords(app, on);
        }
        "autostart" => {
            let auto = app.autolaunch();
            let r = if auto.is_enabled().unwrap_or(false) {
                auto.disable()
            } else {
                auto.enable()
            };
            if let Err(e) = r {
                eprintln!("cannot change Start at login: {e}");
            }
            refresh(app);
        }
        id if id.starts_with("sendto:") => {
            // The menu is closed by now, so a failure is also a notification.
            // Not awaited here: this is the UI thread.
            let (app, id) = (app.clone(), id["sendto:".len()..].to_owned());
            tauri::async_runtime::spawn(async move {
                if let Err(e) = send_to_device(&app, &id).await {
                    eprintln!("{e}");
                    let text = not_sent(&e);
                    *lock(&app.state::<AppState>().error_notice) = Some(text.clone());
                    refresh(&app);
                    show_notification(&app, text);
                }
            });
        }
        id if id.starts_with("ask:") => show_window(app),
        "pair" => show_window(app),
        "quit" => quit(app),
        _ => {}
    }
}

/// "Pause 60 s": the menu item and the shortcut.
fn pause_60(app: &AppHandle) {
    if let Ok(h) = app.state::<AppState>().handle() {
        h.pause_for(SHORT_PAUSE);
    }
    refresh(app);
}

/// The shortcut for [`pause_60`]: Ctrl+Shift+Alt+P, Cmd+Shift+Option+P on
/// macOS. Not Ctrl+Alt+P: on German and other layouts AltGr is Ctrl+Alt, so
/// AltGr+P would pause; and Cmd+Option+P is Finder's "Show Path Bar".
fn pause_shortcut() -> Shortcut {
    let keys = if cfg!(target_os = "macos") {
        Modifiers::SUPER | Modifiers::SHIFT | Modifiers::ALT
    } else {
        Modifiers::CONTROL | Modifiers::SHIFT | Modifiers::ALT
    };
    Shortcut::new(Some(keys), Code::KeyP)
}

/// Registers the shortcut. If another app has it, the menu item still works
/// and the window says so.
fn register_shortcut(app: &AppHandle) {
    let r = app
        .global_shortcut()
        .on_shortcut(pause_shortcut(), |app, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                pause_60(app);
            }
        });
    if let Err(e) = r {
        eprintln!("cannot register the shortcut: {e}");
        *lock(&app.state::<AppState>().shortcut_note) = Some(shortcut_taken_text());
    }
}

fn show_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window("main") {
        let _ = w.show();
        let _ = w.unminimize();
        let _ = w.set_focus();
    }
}

fn quit(app: &AppHandle) {
    stop_engine(app, STOP_LIMIT, true);
    app.exit(0);
}

// ---- commands for the window (ui/app.js) ----

#[tauri::command]
fn status(state: tauri::State<'_, AppState>) -> StatusDto {
    state.view().1
}

#[derive(Serialize)]
struct CodeDto {
    pin: String,
    code: String,
}

/// Shows a new code. The outcome arrives with the `status` event.
#[tauri::command]
async fn show_code(state: tauri::State<'_, AppState>) -> Result<CodeDto, String> {
    let h = state.handle()?;
    let pairing = h.pair_host().await.map_err(|e| format!("{e:#}"))?;
    Ok(CodeDto {
        pin: pairing.pin,
        code: pairing.code.to_string(),
    })
}

/// Types a code shown on another device. `code`: its connection code, only
/// needed when it is not on the same network.
#[tauri::command]
async fn enter_code(
    state: tauri::State<'_, AppState>,
    pin: String,
    code: Option<String>,
) -> Result<String, String> {
    let h = state.handle()?;
    let target = match code.as_deref().map(str::trim).filter(|c| !c.is_empty()) {
        Some(c) => JoinTarget::Device(
            c.parse()
                .map_err(|_| "that connection code is not valid".to_owned())?,
        ),
        None => JoinTarget::Search,
    };
    let peer = h
        .pair_join(target, &pin)
        .await
        .map_err(|e| format!("{e:#}"))?;
    Ok(peer.name)
}

/// The window's "Also sync passwords" switch (on asks first, see
/// [`request_passwords`]).
#[tauri::command]
fn set_passwords(app: AppHandle, on: bool) {
    request_passwords(&app, on);
}

/// The window's "Send held copy as normal text".
#[tauri::command]
fn send_held(state: tauri::State<'_, AppState>) -> Result<(), String> {
    state.handle()?.send_held();
    Ok(())
}

/// The apps whose copies are never sent (app ids).
#[tauri::command]
fn ignore_list(state: tauri::State<'_, AppState>) -> Vec<String> {
    state.status().ignore_apps
}

/// The window's Remove button in "Never sync copies from...".
#[tauri::command]
fn remove_ignored(app: AppHandle, id: String) -> Result<(), String> {
    let state = app.state::<AppState>();
    let h = state.handle()?;
    let rest = h
        .status()
        .ignore_apps
        .into_iter()
        .filter(|a| !a.eq_ignore_ascii_case(&id))
        .collect();
    let r = h.set_ignore_apps(rest).map_err(|e| format!("{e:#}"));
    refresh(&app);
    r
}

#[tauri::command]
fn cancel_pairing(state: tauri::State<'_, AppState>) {
    if let Ok(h) = state.handle() {
        h.cancel_pairing();
    }
}

fn parse_id(id: &str) -> Result<iroh::EndpointId, String> {
    id.parse().map_err(|_| "unknown device".to_owned())
}

/// "Send clipboard to <device>" (menu and window): one copy, on purpose.
async fn send_to_device(app: &AppHandle, id: &str) -> Result<(), String> {
    let id = parse_id(id)?;
    let h = app.state::<AppState>().handle()?;
    h.send_to(id).await.map_err(|e| format!("{e:#}"))?;
    // An earlier failed send is over now; any other notice stays.
    let over = lock(&app.state::<AppState>().error_notice)
        .take_if(|n| is_not_sent(n))
        .is_some();
    if over {
        refresh(app);
    }
    Ok(())
}

#[tauri::command]
async fn send_to(app: AppHandle, id: String) -> Result<(), String> {
    send_to_device(&app, &id).await.map_err(|e| not_sent(&e))
}

/// Saves the switch the user toggled (`auto` and/or `passwords`: `Some`). The
/// engine merges it into the device's SAVED switches (the owner or the other
/// switch may have changed since the window was drawn) and says when turning
/// passwords on needs the user's confirmation first: then the question is
/// asked, and only "Continue" saves (`confirmed`). Blocking: run it on a
/// blocking thread.
fn apply_trust(
    app: &AppHandle,
    key: iroh::EndpointId,
    auto: Option<bool>,
    passwords: Option<bool>,
    confirmed: bool,
) {
    let state = app.state::<AppState>();
    if let Ok(h) = state.handle() {
        match h.update_trust(key, auto, passwords, confirmed) {
            Ok(engine::TrustUpdate::Saved(_)) => {}
            Ok(engine::TrustUpdate::NeedsConfirm) => ask_trust(app, &h, key, auto, passwords),
            Err(e) => {
                eprintln!("{e:#}");
                *lock(&state.error_notice) = Some(not_saved(&format!("{e:#}")));
            }
        }
    }
    refresh(app);
}

/// "<name> will receive your passwords. Continue?" (one question per device at
/// a time). "Continue" saves the change with the confirmation; until then the
/// window keeps showing the switch off.
fn ask_trust(
    app: &AppHandle,
    h: &EngineHandle,
    key: iroh::EndpointId,
    auto: Option<bool>,
    passwords: Option<bool>,
) {
    {
        let state = app.state::<AppState>();
        let mut asking = lock(&state.trust_asking);
        if asking.contains(&key) {
            return; // the question is open already
        }
        asking.push(key);
    }
    let name = h
        .status()
        .devices
        .into_iter()
        .find(|d| d.id == key)
        .map_or_else(|| "This device".to_owned(), |d| d.name);
    app.dialog()
        .message(format!("{name} will receive your passwords. Continue?"))
        .title("Also receive passwords?")
        .kind(MessageDialogKind::Warning)
        .buttons(MessageDialogButtons::OkCancelCustom(
            "Continue".to_owned(),
            "Cancel".to_owned(),
        ))
        .show({
            let app = app.clone();
            move |yes| {
                lock(&app.state::<AppState>().trust_asking).retain(|k| *k != key);
                if yes {
                    tauri::async_runtime::spawn_blocking(move || {
                        apply_trust(&app, key, auto, passwords, true);
                    });
                } else {
                    refresh(&app);
                }
            }
        });
}

/// The window's two switches for a device: `Some` for the one the user
/// toggled. Turning passwords on for a device that is not "my device" asks
/// first (decided by the engine on the saved switches, see [`apply_trust`]);
/// off never asks. The file work runs on a blocking thread.
#[tauri::command]
async fn set_trust(
    app: AppHandle,
    id: String,
    auto: Option<bool>,
    passwords: Option<bool>,
) -> Result<(), String> {
    let key = parse_id(&id)?;
    app.state::<AppState>().handle()?;
    if auto.is_none() && passwords.is_none() {
        return Ok(());
    }
    let a = app.clone();
    tauri::async_runtime::spawn_blocking(move || apply_trust(&a, key, auto, passwords, false))
        .await
        .map_err(|e| format!("{e}"))
}

/// The answer to "Is <name> your device or someone else's?" (file work on a
/// blocking thread).
#[tauri::command]
async fn answer_owner(app: AppHandle, id: String, mine: bool) -> Result<(), String> {
    let key = parse_id(&id)?;
    let h = app.state::<AppState>().handle()?;
    let r = tauri::async_runtime::spawn_blocking(move || h.answer_owner(key, mine))
        .await
        .map_err(|e| format!("{e}"))?
        .map_err(|e| format!("{e:#}"));
    refresh(&app);
    r
}

/// "Also connect <name> with your other devices": may talk to other devices,
/// so never on the UI thread.
#[tauri::command]
async fn introduce(app: AppHandle, id: String) -> Result<usize, String> {
    let key = parse_id(&id)?;
    let h = app.state::<AppState>().handle()?;
    let r = tauri::async_runtime::spawn_blocking(move || h.introduce(key))
        .await
        .map_err(|e| format!("{e}"))?
        .map_err(|e| format!("{e:#}"));
    refresh(&app);
    r
}

/// Forget a device; `everywhere` also tells the other "my device"s (waits for
/// deliveries in flight, up to ~35 s: on a blocking thread, never the UI).
#[tauri::command]
async fn forget(app: AppHandle, id: String, everywhere: bool) -> Result<(), String> {
    let key = parse_id(&id)?;
    let h = app.state::<AppState>().handle()?;
    let r = tauri::async_runtime::spawn_blocking(move || {
        if everywhere {
            h.forget_everywhere(key).map(|_| ())
        } else {
            h.forget(key).map(|_| ())
        }
    })
    .await
    .map_err(|e| format!("{e}"))?
    .map_err(|e| format!("{e:#}"));
    refresh(&app);
    r
}

fn main() {
    let dir = match config::dir() {
        Ok(d) => d,
        Err(e) => {
            eprintln!("error: {e:#}");
            std::process::exit(1);
        }
    };
    let app = tauri::Builder::default()
        // First: a second copy hands over to this one and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if args.iter().any(|a| a == "--quit") {
                quit(app);
            } else {
                show_window(app);
            }
        }))
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            Some(vec!["--autostart"]),
        ))
        .plugin(tauri_plugin_notification::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_global_shortcut::Builder::new().build())
        .manage(AppState::new(dir))
        .invoke_handler(tauri::generate_handler![
            status,
            show_code,
            enter_code,
            cancel_pairing,
            forget,
            send_to,
            set_trust,
            answer_owner,
            introduce,
            set_passwords,
            send_held,
            ignore_list,
            remove_ignored
        ])
        .setup(|app| {
            // Getting here means no other copy is running (the single-instance
            // plugin hands `--quit` to a running one and exits first). Then
            // there is nothing to quit: end before starting the engine, so no
            // device lock is taken.
            if std::env::args().skip(1).any(|a| a == "--quit") {
                eprintln!("omnihand is not running");
                std::process::exit(0);
            }
            // Menu bar only: no Dock icon, no app menu.
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
            let handle = app.handle().clone();
            let menu = build_menu(&handle, &Status::default(), "Starting...", &[])?;
            TrayIconBuilder::with_id(TRAY)
                .icon(Image::from_bytes(GREY)?)
                .tooltip("omnihand")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| on_menu(app, event.id().as_ref()))
                .build(app)?;
            register_shortcut(&handle);
            start_engine(&handle);
            let power_app = handle.clone();
            power::watch(move |sleeping| {
                if sleeping {
                    stop_engine(&power_app, SLEEP_LIMIT, true);
                } else {
                    power_app.state::<AppState>().life.resume();
                    start_engine(&power_app);
                }
            });
            Ok(())
        })
        .on_window_event(|window, event| {
            // Closing the window only hides it; the app lives in the tray.
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                let _ = window.hide();
            }
        })
        .build(tauri::generate_context!());
    let app = match app {
        Ok(a) => a,
        Err(e) => {
            eprintln!("error: cannot start the app: {e}");
            std::process::exit(1);
        }
    };
    app.run(|app, event| match event {
        // The hidden window does not keep the app alive; only Quit ends it.
        RunEvent::ExitRequested {
            code: None, api, ..
        } => api.prevent_exit(),
        // Quit, logout or shutdown: clear a received password, close cleanly.
        RunEvent::Exit => stop_engine(app, STOP_LIMIT, true),
        _ => {}
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    /// No clipboard, no network lookups: only the engine's settings matter.
    fn test_options() -> Options {
        Options {
            sync: false,
            relay: false,
            discovery: false,
            beacon: None,
            ..Options::app()
        }
    }

    /// Fable, 2d.3 review (seen natively 2/2): when turning passwords off
    /// cannot be saved, the "Not saved" notice must be in the view at once
    /// (every view reads the latest state; the window drops older views by
    /// `seq`), and a restart (sleep/wake, the retry) must not turn passwords
    /// back on from the stale file nor run unpaused for a moment.
    #[test]
    fn a_failed_passwords_off_shows_at_once_and_holds_across_a_restart() {
        let dir = std::env::temp_dir().join(format!("omnihand-tray-pw-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let settings = dir.join("settings.txt");
        config::Settings {
            passwords: true,
            ..Default::default()
        }
        .save(&dir)
        .unwrap();
        let state = AppState::new(dir.clone());
        let (started, _rx) = state.start(test_options());
        assert!(matches!(started, Started::Yes));
        assert!(state.view().0.passwords, "on from the file");
        // settings.txt cannot be written any more.
        std::fs::remove_file(&settings).unwrap();
        std::fs::create_dir_all(settings.join("blocked")).unwrap();
        state.set_passwords_now(false);
        let (s, dto) = state.view();
        assert!(!s.passwords, "off applies anyway");
        assert!(
            dto.notices.iter().any(|n| n.starts_with("Not saved")),
            "the notice is in the very next view: {:?}",
            dto.notices
        );
        assert!(state.view().1.seq > dto.seq, "views are numbered");
        // Restart while the file (readable again) still says on, paused.
        state
            .life
            .stop(false, |h| h.shutdown(Duration::from_secs(10)).unwrap());
        std::fs::remove_dir_all(&settings).unwrap();
        config::Settings {
            passwords: true,
            ..Default::default()
        }
        .save(&dir)
        .unwrap();
        *lock(&state.paused) = true;
        let (started, _rx) = state.start(test_options());
        assert!(matches!(started, Started::Yes));
        let s = state.status();
        assert!(!s.passwords, "the user's off holds across the restart");
        assert!(s.paused, "paused from the first moment");
        state
            .life
            .stop(true, |h| h.shutdown(Duration::from_secs(10)).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Astra and Sol, review of 1349a38: a timed "Pause 60 s" must survive
    /// sleep and wake: the new engine starts paused and ends it at the old
    /// deadline, not early and not a full time later. One that ran out while
    /// asleep is over.
    #[test]
    fn a_timed_pause_holds_across_a_restart_until_its_deadline() {
        let dir = std::env::temp_dir().join(format!("omnihand-tray-tp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let state = AppState::new(dir.clone());
        assert!(matches!(state.start(test_options()).0, Started::Yes));
        state.handle().unwrap().pause_for(Duration::from_secs(3));
        let ends = state.status().pause_ends.expect("timed pause is running");
        // Sleep: the engine stops with the pause still running.
        state.stop(false, Duration::from_secs(10));
        assert_eq!(*lock(&state.pause_until), Some(ends));
        // Wake before the deadline: paused from the first moment, same end.
        assert!(matches!(state.start(test_options()).0, Started::Yes));
        let s = state.status();
        assert!(s.paused, "still paused after the wake");
        assert_eq!(s.pause_ends, Some(ends), "the old deadline, not a new one");
        // Sleep again, past the deadline: no pause any more.
        state.stop(false, Duration::from_secs(10));
        std::thread::sleep(
            ends.saturating_duration_since(Instant::now()) + Duration::from_millis(50),
        );
        assert!(matches!(state.start(test_options()).0, Started::Yes));
        let s = state.status();
        assert!(
            !s.paused && s.pause_ends.is_none(),
            "it ran out while asleep"
        );
        state.stop(true, Duration::from_secs(10));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Astra, review of 1b1eaf8: Pause and "passwords off" are applied and
    /// remembered as one step, also while the engine is stopped (asleep) or
    /// being stopped, so the next engine always starts with the user's last
    /// choice.
    #[test]
    fn settings_changed_around_a_restart_hold_in_the_new_engine() {
        let dir = std::env::temp_dir().join(format!("omnihand-tray-life-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        config::Settings {
            passwords: true,
            ..Default::default()
        }
        .save(&dir)
        .unwrap();
        let state = std::sync::Arc::new(AppState::new(dir.clone()));
        assert!(matches!(state.start(test_options()).0, Started::Yes));
        state.toggle_pause();
        assert!(state.status().paused, "applied to the running engine");
        // Sleep is stopping the engine (slowly) when the user unpauses and
        // turns passwords off: both wait for the stop, then are remembered.
        let (begun_tx, begun_rx) = std::sync::mpsc::channel();
        let sleeper = {
            let state = state.clone();
            std::thread::spawn(move || {
                state.life.stop(true, |h| {
                    begun_tx.send(()).unwrap();
                    std::thread::sleep(Duration::from_millis(300));
                    h.shutdown(Duration::from_secs(10)).unwrap();
                })
            })
        };
        begun_rx.recv().unwrap();
        state.toggle_pause();
        state.set_passwords_now(false);
        sleeper.join().unwrap();
        assert!(!*lock(&state.paused));
        assert_eq!(*lock(&state.passwords), Some(false));
        // Asleep: pause again; wake starts with both choices.
        state.toggle_pause();
        state.life.resume();
        assert!(matches!(state.start(test_options()).0, Started::Yes));
        let s = state.status();
        assert!(s.paused, "the pause made while asleep holds");
        assert!(!s.passwords, "the off made during the stop holds");
        state
            .life
            .stop(true, |h| h.shutdown(Duration::from_secs(10)).unwrap());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
