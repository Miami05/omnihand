//! What the window and the tray menu show, made from the engine's status.

use std::time::{Duration, Instant};

use core_app::config::Owner;
use core_app::engine::{DeviceState, DeviceStatus, PairingState, Phase, Status};
use serde::Serialize;

/// Asked once before "Also sync passwords" is switched on.
pub const CONFIRM_TITLE: &str = "Also sync passwords?";
pub const CONFIRM_TEXT: &str = "Passwords you copy from a password manager will be sent to \
your paired devices that also have \"Also sync passwords\" turned on. There they are \
kept out of clipboard history and cleared from the clipboard after 30 seconds.";

/// The shortest gap between two "password not sent" notifications.
pub const NOTICE_GAP: Duration = Duration::from_secs(60);

/// The shortest gap between two "Held back: looks like a password"
/// notifications. Short, because each one is a new copy the user just made;
/// it only stops a burst of copies from stacking up notifications.
pub const SUSPECT_NOTICE_GAP: Duration = Duration::from_secs(5);

/// Under "Send held copy as normal text" while paused: nothing is sent then.
pub const HELD_PAUSED_TEXT: &str = "Paused - resume to send the held copy before it expires";

/// One device line for the window.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct DeviceDto {
    pub id: String,
    pub name: String,
    pub state: &'static str,
    /// Paired (can be forgotten), as opposed to merely seen nearby.
    pub paired: bool,
    /// Syncing with us right now.
    pub connected: bool,
    /// "mine", "others" or "unasked".
    pub owner: &'static str,
    /// "Receives my copies automatically".
    pub auto: bool,
    /// "Also receives my passwords".
    pub passwords_allowed: bool,
}

/// The words for an owner, as the window gets them.
pub fn owner_label(o: Owner) -> &'static str {
    match o {
        Owner::Mine => "mine",
        Owner::Others => "others",
        Owner::Unasked => "unasked",
    }
}

/// The status as the window gets it (event `status`, command `status`).
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct StatusDto {
    pub connected: Option<String>,
    pub devices: Vec<DeviceDto>,
    /// How many devices sync with us right now.
    pub connected_count: usize,
    /// Paired devices still asked "my device or someone else's?" (ids).
    /// Derived from the status, so the question returns after a restart.
    pub ask_owner: Vec<String>,
    pub paused: bool,
    pub passwords: bool,
    /// Whether the connected device accepts passwords; `None`: nobody
    /// connected.
    pub peer_passwords: Option<bool>,
    /// The password state in words (`None` while the setting is off here).
    pub passwords_line: Option<String>,
    /// The line is a warning: on here, off on the other device.
    pub passwords_warn: bool,
    /// One line for the top of the window and the menu.
    pub headline: String,
    /// "idle", "waiting", "joining", "paired" or "failed".
    pub pairing: &'static str,
    /// Name of the paired device, or why pairing failed.
    pub pairing_detail: Option<String>,
    /// Things the user should see until they are over (see [`notices`]).
    pub notices: Vec<String>,
    /// A copy that looks like a password is held back; the window offers
    /// "Send held copy as normal text". Never carries the text.
    pub held_suspect: bool,
    /// The app of the last copy (exe name or bundle id), never text.
    pub last_copy_app: Option<String>,
    /// "Exclude <app>", offered for the last copy's app unless it is ignored.
    pub exclude_label: Option<String>,
    /// "Never sync copies from..." (app ids).
    pub ignore_apps: Vec<String>,
    /// "Pause 60 s" or "Paused - N s left".
    pub pause_label: String,
    /// "Paused - N s left" while a timed pause runs (the window shows it).
    pub pause_left: Option<String>,
    /// Why the global shortcut does not work, if it does not.
    pub shortcut_note: Option<String>,
    /// The last copy was not synced because its app is excluded.
    pub skipped_note: Option<&'static str>,
    /// Grows with every view built: the window drops a view older than the
    /// one it shows (an event and a command reply can arrive out of order).
    pub seq: u64,
}

/// The words for a device state, as the menu and window show them.
pub fn state_label(state: DeviceState) -> &'static str {
    match state {
        DeviceState::Connected => "connected",
        DeviceState::Nearby => "nearby",
        DeviceState::NotNearby => "not nearby",
        DeviceState::NearbyUnpaired => "nearby, not paired",
    }
}

/// The headline: what the user most needs to know right now.
pub fn headline(s: &Status, start_error: Option<&str>) -> String {
    if let Some(e) = start_error {
        return format!("Not running: {e}");
    }
    match &s.phase {
        Phase::Failed(e) => return format!("Stopped: {e}"),
        Phase::Stopped => return "Stopped".to_owned(),
        Phase::Starting => return "Starting...".to_owned(),
        _ => {}
    }
    if s.paused {
        return "Paused".to_owned();
    }
    if s.connected_count > 1 {
        return format!("Syncing with {} devices", s.connected_count);
    }
    match &s.connected {
        Some(name) => format!("Syncing with {name}"),
        None if s
            .devices
            .iter()
            .any(|d| d.state != DeviceState::NearbyUnpaired) =>
        {
            "Waiting for your devices".to_owned()
        }
        None => "No devices paired yet".to_owned(),
    }
}

/// The tray icon's tooltip.
pub fn tooltip(s: &Status, start_error: Option<&str>) -> String {
    format!("omnihand - {}", headline(s, start_error))
}

/// The password state in words, and whether it is a warning. `None` while
/// "Also sync passwords" is off here (the unticked checkbox says it all).
/// Built from the device list, so it is right with any number of devices
/// connected: which connected devices get passwords, and which of those
/// allowed here have them off on their side (a warning).
pub fn passwords_line(s: &Status) -> Option<(String, bool)> {
    if !s.passwords {
        return None;
    }
    let connected: Vec<&DeviceStatus> = s.devices.iter().filter(|d| d.connected).collect();
    if connected.is_empty() {
        return Some(("Passwords: on here, no device connected".to_owned(), false));
    }
    let names = |want: &dyn Fn(&DeviceStatus) -> bool| {
        connected
            .iter()
            .filter(|d| want(d))
            .map(|d| core_app::printable(&d.name))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let syncing = names(&|d| d.passwords_allowed && d.peer_passwords == Some(true));
    let off_there = names(&|d| d.passwords_allowed && d.peer_passwords == Some(false));
    let not_here = names(&|d| !d.passwords_allowed);
    Some(match (syncing.is_empty(), off_there.is_empty()) {
        (_, false) => {
            let head = if syncing.is_empty() {
                "Passwords: on here, ".to_owned()
            } else {
                format!("Passwords: syncing with {syncing}; ")
            };
            (
                format!("{head}off on {off_there} - turn it on there too"),
                true,
            )
        }
        (false, true) => (format!("Passwords: syncing with {syncing}"), false),
        // Nobody takes them: the ones not allowed here, or still unknown.
        (true, true) if connected.iter().all(|d| !d.passwords_allowed) => (
            format!(
                "Passwords: on here, {not_here} {} not receive them",
                if connected.len() == 1 { "does" } else { "do" }
            ),
            false,
        ),
        (true, true) => ("Passwords: on here".to_owned(), false),
    })
}

/// The notification for a password that was held back, naming why: passwords
/// are off on this device ("Send clipboard to"), the device's "Also receives
/// my passwords" switch is off here, or the device itself does not accept
/// passwords.
pub fn held_back_text(s: &Status) -> String {
    let device = s.held_back_by.as_deref().unwrap_or("the other device");
    let switch_off_here = s
        .held_back_id
        .and_then(|id| s.devices.iter().find(|d| d.id == id))
        .is_some_and(|d| !d.passwords_allowed);
    if !s.passwords {
        // "Send clipboard to" with a password while they are off here.
        format!("Password not sent to {device}: \"Also sync passwords\" is off on this device")
    } else if switch_off_here {
        format!("Password not sent: {device} may not receive passwords (its switch here is off)")
    } else {
        format!("Password not sent: {device} does not accept passwords")
    }
}

/// The notification for a copy held back as a suspected password. Never
/// carries the text, nor a preview.
pub fn held_text() -> &'static str {
    "Held back: looks like a password - open omnihand to send it"
}

/// Shown while the last copy was skipped because of its app (never names text).
pub const SKIPPED_TEXT: &str = "Skipped (ignored app)";

/// The menu item (and window button) that sends the held copy as normal text.
pub const SEND_HELD_LABEL: &str = "Send held copy as normal text";

/// The app's name as people know it: no `.exe`, the last part of a bundle id.
fn friendly_app(app: &str) -> &str {
    let app = app.trim();
    let cut = app.len().saturating_sub(4);
    if app.is_char_boundary(cut) && app[cut..].eq_ignore_ascii_case(".exe") && cut > 0 {
        return &app[..cut];
    }
    match app.rsplit('.').next() {
        Some(last) if !last.is_empty() => last,
        _ => app,
    }
}

/// "Exclude Notepad++": the menu item for the app of the last copy.
pub fn exclude_label(app: &str) -> String {
    format!("Exclude {}", friendly_app(app))
}

/// The app "Exclude this app" is offered for: the app of the last copy, unless
/// it is on the ignore list already (compared without regard to case).
pub fn exclude_offer(s: &Status) -> Option<&str> {
    let app = s.last_copy_app.as_deref()?;
    let listed = s.ignore_apps.iter().any(|a| a.eq_ignore_ascii_case(app));
    (!listed).then_some(app)
}

/// "Pause 60 s", or while a timed pause runs "Paused - 42 s left".
pub fn pause_label(s: &Status, now: Instant) -> String {
    match s.pause_ends {
        Some(end) => {
            let left = end.saturating_duration_since(now);
            let secs = left.as_secs() + u64::from(left.subsec_nanos() > 0);
            format!("Paused - {secs} s left")
        }
        None => "Pause 60 s".to_owned(),
    }
}

/// The shortcut for "Pause 60 s", as the keys are named on this system.
pub const fn shortcut_name() -> &'static str {
    if cfg!(target_os = "macos") {
        "\u{2318}\u{21e7}\u{2325}P"
    } else {
        "Ctrl+Shift+Alt+P"
    }
}

/// Shown in the window when the shortcut could not be registered.
pub fn shortcut_taken_text() -> String {
    format!("Shortcut {} is used by another app", shortcut_name())
}

/// The notice for a setting that could not be saved.
pub fn not_saved(e: &str) -> String {
    format!("Not saved: {e}")
}

/// The notice for a "Send clipboard to" that sent nothing.
pub fn not_sent(e: &str) -> String {
    format!("{NOT_SENT}{e}")
}

/// Whether `notice` came from [`not_sent`] (over once a later send works).
pub fn is_not_sent(notice: &str) -> bool {
    notice.starts_with(NOT_SENT)
}

const NOT_SENT: &str = "Not sent: ";

/// "<device> does not know this device any more - pair again".
pub fn refused_text(device: &str) -> String {
    format!("{device} does not know this device any more - pair again")
}

/// What the app tells the user besides the status, most urgent first: the
/// last thing that did not work (worded already, see [`not_saved`]), a device that forgot this one, a
/// password that was held back (also kept here because the OS notification
/// can be missed or not shown).
pub fn notices(s: &Status, error: Option<&str>, held_back: Option<&str>) -> Vec<String> {
    let mut out = Vec::new();
    if let Some(e) = error {
        out.push(e.to_owned());
    }
    if let Some(device) = &s.refused_by {
        out.push(refused_text(device));
    }
    if let Some(h) = held_back {
        out.push(h.to_owned());
    }
    // The last thing another device changed here, e.g. "Tablet added
    // (introduced by Laptop)"; stays until the engine replaces it.
    if let Some(n) = &s.notice {
        out.push(n.clone());
    }
    out
}

/// Whether a held-back notice still holds: passwords on here, and the device
/// it names is still connected and still may not get them (its switch here
/// is off, or it does not accept them).
pub fn held_back_holds(s: &Status) -> bool {
    s.passwords
        && s.held_back_id.is_some_and(|id| {
            s.devices.iter().any(|d| {
                d.id == id
                    && d.connected
                    && !(d.passwords_allowed && d.peer_passwords == Some(true))
            })
        })
}

/// Lets a notification through at most once per `gap`.
#[derive(Debug)]
pub struct RateLimit {
    gap: Duration,
    last: Option<Instant>,
}

impl RateLimit {
    pub const fn new(gap: Duration) -> Self {
        Self { gap, last: None }
    }

    /// True (and counted) if the last allowed one was at least `gap` ago.
    pub fn allow(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|last| now.saturating_duration_since(last) < self.gap)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

impl StatusDto {
    pub fn new(
        s: &Status,
        start_error: Option<&str>,
        notices: Vec<String>,
        shortcut_note: Option<String>,
    ) -> Self {
        let (pairing, pairing_detail) = match &s.pairing {
            PairingState::Idle => ("idle", None),
            PairingState::Waiting => ("waiting", None),
            PairingState::Joining => ("joining", None),
            PairingState::Paired(name) => ("paired", Some(name.clone())),
            PairingState::Failed(why) => ("failed", Some(why.clone())),
        };
        let line = passwords_line(s);
        Self {
            connected: s.connected.clone(),
            devices: s
                .devices
                .iter()
                .map(|d| DeviceDto {
                    id: d.id.to_string(),
                    name: d.name.clone(),
                    state: state_label(d.state),
                    paired: d.state != DeviceState::NearbyUnpaired,
                    connected: d.connected,
                    owner: owner_label(d.owner),
                    auto: d.auto,
                    passwords_allowed: d.passwords_allowed,
                })
                .collect(),
            connected_count: s.connected_count,
            ask_owner: s
                .devices
                .iter()
                .filter(|d| d.state != DeviceState::NearbyUnpaired && d.owner == Owner::Unasked)
                .map(|d| d.id.to_string())
                .collect(),
            paused: s.paused,
            passwords: s.passwords,
            peer_passwords: s.peer_passwords,
            passwords_line: line.as_ref().map(|(t, _)| t.clone()),
            passwords_warn: line.as_ref().is_some_and(|(_, w)| *w),
            headline: headline(s, start_error),
            pairing,
            pairing_detail,
            notices,
            held_suspect: s.held_suspect.is_some(),
            last_copy_app: s.last_copy_app.clone(),
            exclude_label: exclude_offer(s).map(exclude_label),
            ignore_apps: s.ignore_apps.clone(),
            pause_label: pause_label(s, Instant::now()),
            pause_left: s.pause_ends.map(|_| pause_label(s, Instant::now())),
            shortcut_note,
            skipped_note: s.last_copy_ignored.then_some(SKIPPED_TEXT),
            seq: 0,
        }
    }
}

/// Menu text is not markup, but on Windows `&` marks a keyboard shortcut, and
/// device names come from other devices: shown literally, on one line.
pub fn menu_text(text: &str) -> String {
    text.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .replace('&', "&&")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> iroh::EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn running() -> Status {
        Status {
            phase: Phase::Online,
            ..Status::default()
        }
    }

    #[test]
    fn headline_says_what_matters_most() {
        let mut s = running();
        assert_eq!(headline(&s, None), "No devices paired yet");
        s.devices.push(DeviceStatus {
            id: id(1),
            name: "Mac".into(),
            state: DeviceState::NotNearby,
            peer_passwords: None,
            connected: false,
            owner: Owner::Mine,
            auto: true,
            passwords_allowed: true,
        });
        assert_eq!(headline(&s, None), "Waiting for your devices");
        s.connected = Some("Mac".into());
        assert_eq!(headline(&s, None), "Syncing with Mac");
        s.paused = true;
        assert_eq!(headline(&s, None), "Paused");
        assert!(headline(&s, Some("already running")).contains("already running"));
        s.phase = Phase::Failed("boom".into());
        assert_eq!(headline(&s, None), "Stopped: boom");
    }

    #[test]
    fn only_paired_devices_can_be_forgotten() {
        let mut s = running();
        s.devices = vec![
            DeviceStatus {
                id: id(1),
                name: "Mac".into(),
                state: DeviceState::Connected,
                peer_passwords: Some(false),
                connected: true,
                owner: Owner::Mine,
                auto: true,
                passwords_allowed: true,
            },
            DeviceStatus {
                id: id(2),
                name: "device 1a2b3c".into(),
                state: DeviceState::NearbyUnpaired,
                peer_passwords: None,
                connected: false,
                owner: Owner::Unasked,
                auto: false,
                passwords_allowed: false,
            },
        ];
        s.pairing = PairingState::Paired("Mac".into());
        let dto = StatusDto::new(&s, None, Vec::new(), None);
        assert!(dto.devices[0].paired);
        assert!(!dto.devices[1].paired);
        assert_eq!(dto.devices[1].state, "nearby, not paired");
        assert_eq!(dto.pairing, "paired");
        assert_eq!(dto.pairing_detail.as_deref(), Some("Mac"));
    }

    /// A connected device with "Also receives my passwords" on here, that
    /// announced `accepts`.
    fn pw_dev(n: u8, name: &str, accepts: Option<bool>) -> DeviceStatus {
        let mut d = dev(n, name, true, Owner::Mine);
        d.passwords_allowed = true;
        d.peer_passwords = accepts;
        d
    }

    #[test]
    fn password_line_with_nobody_connected() {
        let mut s = running();
        s.devices = vec![dev(1, "Mac", false, Owner::Mine)];
        assert_eq!(passwords_line(&s), None, "off here: no line");
        let dto = StatusDto::new(&s, None, Vec::new(), None);
        assert!(!dto.passwords && dto.passwords_line.is_none() && !dto.passwords_warn);
        s.passwords = true;
        assert_eq!(
            passwords_line(&s),
            Some(("Passwords: on here, no device connected".to_owned(), false))
        );
    }

    #[test]
    fn password_line_with_one_connected() {
        let mut s = running();
        s.passwords = true;
        s.devices = vec![
            pw_dev(1, "Mac", Some(true)),
            dev(2, "Tablet", false, Owner::Mine),
        ];
        s.connected_count = 1;
        assert_eq!(
            passwords_line(&s),
            Some(("Passwords: syncing with Mac".to_owned(), false))
        );
        // On here, off there: a warning naming the device.
        s.devices[0].peer_passwords = Some(false);
        let dto = StatusDto::new(&s, None, Vec::new(), None);
        assert_eq!(
            dto.passwords_line.as_deref(),
            Some("Passwords: on here, off on Mac - turn it on there too")
        );
        assert!(dto.passwords_warn);
        // Not allowed to receive them here: no warning about the device.
        s.devices[0].passwords_allowed = false;
        assert_eq!(
            passwords_line(&s),
            Some((
                "Passwords: on here, Mac does not receive them".to_owned(),
                false
            ))
        );
    }

    #[test]
    fn password_line_with_three_connected() {
        let mut s = running();
        s.passwords = true;
        let mut phone = pw_dev(3, "Phone", Some(true));
        phone.passwords_allowed = false;
        s.devices = vec![
            pw_dev(1, "Mac", Some(true)),
            pw_dev(2, "Tablet", Some(false)),
            phone,
        ];
        s.connected_count = 3;
        // The single-device fields are empty with several connected.
        assert!(s.connected.is_none() && s.peer_passwords.is_none());
        assert_eq!(
            passwords_line(&s),
            Some((
                "Passwords: syncing with Mac; off on Tablet - turn it on there too".to_owned(),
                true
            ))
        );
        s.devices[1].peer_passwords = Some(true);
        assert_eq!(
            passwords_line(&s),
            Some(("Passwords: syncing with Mac, Tablet".to_owned(), false))
        );
    }

    #[test]
    fn held_back_notice_follows_the_device_it_names() {
        let mut s = running();
        s.passwords = true;
        s.held_back_id = Some(id(2));
        s.held_back_by = Some("Tablet".into());
        // Nobody connected: the notice is no longer about a live device.
        s.devices = vec![
            dev(1, "Mac", false, Owner::Mine),
            dev(2, "Tablet", false, Owner::Mine),
        ];
        assert!(!held_back_holds(&s));
        // One connected (the one it names), not accepting: holds.
        s.devices[1] = pw_dev(2, "Tablet", Some(false));
        s.connected_count = 1;
        assert!(held_back_holds(&s));
        // Its switch here off: still not allowed, holds.
        s.devices[1].peer_passwords = Some(true);
        s.devices[1].passwords_allowed = false;
        assert!(held_back_holds(&s));
        s.devices[1].passwords_allowed = true;
        assert!(!held_back_holds(&s), "allowed on both sides now");
        // Three connected: only the named device counts.
        s.devices = vec![
            pw_dev(1, "Mac", Some(true)),
            pw_dev(2, "Tablet", Some(false)),
            pw_dev(3, "Phone", Some(true)),
        ];
        s.connected_count = 3;
        assert!(held_back_holds(&s));
        s.devices[1].peer_passwords = Some(true);
        assert!(!held_back_holds(&s));
        s.devices[1].peer_passwords = Some(false);
        s.passwords = false;
        assert!(!held_back_holds(&s), "off here: nothing is held back");
    }

    #[test]
    fn held_back_notice_names_the_device_and_is_rate_limited() {
        let mut s = running();
        s.passwords = true;
        assert!(held_back_text(&s).contains("the other device"));
        s.held_back_by = Some("Mac".into());
        s.held_back_id = Some(id(1));
        s.devices = vec![dev(1, "Mac", true, Owner::Mine)];
        s.devices[0].passwords_allowed = true;
        assert_eq!(
            held_back_text(&s),
            "Password not sent: Mac does not accept passwords"
        );
        // The cause is this device's own switch for it.
        s.devices[0].passwords_allowed = false;
        assert_eq!(
            held_back_text(&s),
            "Password not sent: Mac may not receive passwords (its switch here is off)"
        );
        // The cause is this device's own "Also sync passwords".
        s.passwords = false;
        assert_eq!(
            held_back_text(&s),
            "Password not sent to Mac: \"Also sync passwords\" is off on this device"
        );
        let mut limit = RateLimit::new(NOTICE_GAP);
        let t0 = Instant::now();
        assert!(limit.allow(t0));
        assert!(!limit.allow(t0 + Duration::from_secs(5)));
        assert!(!limit.allow(t0 + NOTICE_GAP - Duration::from_millis(1)));
        assert!(limit.allow(t0 + NOTICE_GAP));
        assert!(!limit.allow(t0 + NOTICE_GAP + Duration::from_secs(1)));
    }

    #[test]
    fn notices_say_what_went_wrong_most_urgent_first() {
        let mut s = running();
        assert!(notices(&s, None, None).is_empty());
        s.refused_by = Some("Mac".into());
        s.held_back_by = Some("Mac".into());
        s.passwords = true;
        let held = held_back_text(&s);
        let error = not_saved("passwords are off now, but the setting could not be saved");
        let n = notices(&s, Some(&error), Some(&held));
        assert_eq!(n.len(), 3);
        assert!(n[0].starts_with("Not saved: passwords are off now"));
        assert_eq!(n[1], "Mac does not know this device any more - pair again");
        assert_eq!(n[2], "Password not sent: Mac does not accept passwords");
        let dto = StatusDto::new(&s, None, n.clone(), None);
        assert_eq!(dto.notices, n);
        // Not every error is a failed save.
        let e = not_sent("that device is not connected right now");
        assert_eq!(
            notices(&running(), Some(&e), None),
            vec!["Not sent: that device is not connected right now".to_owned()]
        );
    }

    #[test]
    fn only_a_failed_send_is_over_after_the_next_send() {
        assert_eq!(not_sent("no text"), "Not sent: no text");
        assert!(is_not_sent(&not_sent("no text")));
        assert!(!is_not_sent(&not_saved("disk full")));
    }

    #[test]
    fn menu_text_is_literal() {
        assert_eq!(menu_text("Tom & Jerry\u{1b}[2J\n"), "Tom && Jerry[2J");
    }

    #[test]
    fn exclude_label_is_friendly() {
        assert_eq!(exclude_label("notepad++.exe"), "Exclude notepad++");
        assert_eq!(exclude_label("com.microsoft.VSCode"), "Exclude VSCode");
        assert_eq!(exclude_label("KeePassXC.EXE"), "Exclude KeePassXC");
        assert_eq!(exclude_label("code"), "Exclude code");
    }

    #[test]
    fn shortcut_avoids_altgr_and_finder() {
        // AltGr is Ctrl+Alt on German layouts; Cmd+Option+P is Finder's.
        let name = shortcut_name();
        assert!(name == "Ctrl+Shift+Alt+P" || name == "\u{2318}\u{21e7}\u{2325}P");
    }

    #[test]
    fn suspect_notices_have_their_own_short_limit() {
        let t0 = Instant::now();
        let mut held_back = RateLimit::new(NOTICE_GAP);
        let mut suspect = RateLimit::new(SUSPECT_NOTICE_GAP);
        assert!(held_back.allow(t0));
        // A "Password not sent" just now does not hide a held-back suspect.
        assert!(suspect.allow(t0 + Duration::from_secs(1)));
        // A second suspect a few seconds later is shown too.
        assert!(suspect.allow(t0 + Duration::from_secs(1) + SUSPECT_NOTICE_GAP));
        assert!(SUSPECT_NOTICE_GAP < NOTICE_GAP);
    }

    #[test]
    fn window_gets_the_pause_countdown_only_for_a_timed_pause() {
        let mut s = Status::default();
        assert_eq!(StatusDto::new(&s, None, Vec::new(), None).pause_left, None);
        s.paused = true;
        assert_eq!(
            StatusDto::new(&s, None, Vec::new(), None).pause_left,
            None,
            "a pause set by hand has no countdown"
        );
        s.pause_ends = Some(Instant::now() + Duration::from_secs(42));
        let left = StatusDto::new(&s, None, Vec::new(), None)
            .pause_left
            .expect("countdown");
        assert!(
            left.starts_with("Paused - ") && left.ends_with(" s left"),
            "{left}"
        );
    }

    #[test]
    fn pause_label_counts_down() {
        let now = Instant::now();
        let mut s = running();
        assert_eq!(pause_label(&s, now), "Pause 60 s");
        s.paused = true;
        s.pause_ends = Some(now + Duration::from_secs(42));
        assert_eq!(pause_label(&s, now), "Paused - 42 s left");
        // Part of a second still counts as a second; never "0 s" before the end.
        s.pause_ends = Some(now + Duration::from_millis(1500));
        assert_eq!(pause_label(&s, now), "Paused - 2 s left");
        // A pause set by hand has no countdown.
        s.pause_ends = None;
        assert_eq!(pause_label(&s, now), "Pause 60 s");
    }

    #[test]
    fn an_ignored_copy_shows_as_skipped_until_a_newer_copy() {
        let mut s = running();
        let note = |s: &Status| StatusDto::new(s, None, vec![], None).skipped_note;
        assert_eq!(note(&s), None);
        s.last_copy_ignored = true;
        s.last_copy_app = Some("code.exe".into());
        assert_eq!(note(&s), Some("Skipped (ignored app)"));
        s.last_copy_ignored = false;
        assert_eq!(note(&s), None);
    }

    #[test]
    fn held_notice_never_contains_text() {
        assert_eq!(
            held_text(),
            "Held back: looks like a password - open omnihand to send it"
        );
        assert_eq!(SEND_HELD_LABEL, "Send held copy as normal text");
    }

    #[test]
    fn the_view_names_apps_but_never_text() {
        let mut s = running();
        s.held_suspect = Some(core_app::engine::HeldSuspect {
            app: Some("msedge.exe".into()),
        });
        s.last_copy_app = Some("notepad++.exe".into());
        s.ignore_apps = vec!["code.exe".into()];
        let dto = StatusDto::new(&s, None, Vec::new(), None);
        assert!(dto.held_suspect);
        assert_eq!(dto.last_copy_app.as_deref(), Some("notepad++.exe"));
        assert_eq!(dto.ignore_apps, ["code.exe"]);
        // Already ignored: no "Exclude" offer.
        assert_eq!(
            dto.exclude_label.as_deref(),
            Some("Exclude notepad++"),
            "offered for the last copy's app"
        );
        s.ignore_apps.push("Notepad++.exe".into());
        assert!(
            StatusDto::new(&s, None, Vec::new(), None)
                .exclude_label
                .is_none()
        );
        assert_eq!(exclude_offer(&s), None);
    }

    #[test]
    fn shortcut_text_names_the_keys() {
        let t = shortcut_taken_text();
        assert!(t.starts_with("Shortcut ") && t.ends_with(" is used by another app"));
    }

    fn dev(n: u8, name: &str, connected: bool, owner: Owner) -> DeviceStatus {
        DeviceStatus {
            id: id(n),
            name: name.into(),
            state: if connected {
                DeviceState::Connected
            } else {
                DeviceState::NotNearby
            },
            peer_passwords: None,
            connected,
            owner,
            auto: owner == Owner::Mine,
            passwords_allowed: false,
        }
    }

    #[test]
    fn tooltip_counts_devices() {
        let mut s = running();
        s.devices = vec![
            dev(1, "Mac", true, Owner::Mine),
            dev(2, "Tablet", true, Owner::Mine),
        ];
        s.connected = Some("Mac".into());
        s.connected_count = 1;
        assert_eq!(tooltip(&s, None), "omnihand - Syncing with Mac");
        s.connected = None;
        s.connected_count = 2;
        assert_eq!(tooltip(&s, None), "omnihand - Syncing with 2 devices");
        assert_eq!(headline(&s, None), "Syncing with 2 devices");
        s.connected_count = 0;
        assert_eq!(tooltip(&s, None), "omnihand - Waiting for your devices");
    }

    #[test]
    fn dto_carries_switches_per_device() {
        let mut s = running();
        let mut tablet = dev(2, "Tablet", false, Owner::Others);
        tablet.passwords_allowed = true;
        s.devices = vec![dev(1, "Mac", true, Owner::Mine), tablet];
        s.connected_count = 1;
        s.notice = Some("Tablet added (introduced by Mac)".into());
        let dto = StatusDto::new(&s, None, notices(&s, None, None), None);
        assert!(dto.devices[0].connected && dto.devices[0].auto);
        assert_eq!(dto.devices[0].owner, "mine");
        assert!(!dto.devices[0].passwords_allowed);
        assert!(!dto.devices[1].connected && !dto.devices[1].auto);
        assert_eq!(dto.devices[1].owner, "others");
        assert!(dto.devices[1].passwords_allowed);
        assert_eq!(dto.connected_count, 1);
        assert!(
            dto.notices
                .contains(&"Tablet added (introduced by Mac)".to_owned())
        );
    }

    #[test]
    fn unasked_device_shows_the_question() {
        let mut s = running();
        let mut unpaired = dev(3, "device 1a2b3c", false, Owner::Unasked);
        unpaired.state = DeviceState::NearbyUnpaired;
        s.devices = vec![
            dev(1, "Mac", true, Owner::Mine),
            dev(2, "Phone", true, Owner::Unasked),
            unpaired,
        ];
        let dto = StatusDto::new(&s, None, Vec::new(), None);
        // Only paired devices are asked, and derived from the status alone
        // (so it comes back after an app restart).
        assert_eq!(dto.ask_owner, vec![id(2).to_string()]);
        s.devices[1].owner = Owner::Others;
        assert!(
            StatusDto::new(&s, None, Vec::new(), None)
                .ask_owner
                .is_empty()
        );
    }
}
