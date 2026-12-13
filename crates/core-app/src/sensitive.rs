//! Detects clips that password managers mark as sensitive, so they are never sent.
//!
//! macOS: pasteboard types from nspasteboard.org (used by 1Password, Bitwarden, KeePassXC).
//! Windows: clipboard formats that tell clipboard managers and cloud sync to stay away.
//!
//! Every "could not tell" path answers *sensitive* (fail closed): a missed normal
//! copy is harmless, a leaked password is not.

use crate::classify;

/// True if the clip currently on the system clipboard is marked sensitive.
pub fn current_clip_is_sensitive() -> bool {
    imp::is_sensitive()
}

/// A number that changes whenever the system clipboard changes (`None` if unknown).
/// Used to detect a copy that happened while we were reading.
pub fn change_token() -> Option<u64> {
    imp::change_token()
}

/// The app in front when something was copied.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrontApp {
    /// Windows: lower-case exe name (`msedge.exe`). macOS: bundle id.
    pub id: String,
    /// Window title, read only when the app is a browser. Never logged.
    pub title: Option<String>,
}

/// The app in front right now. Windows: `Ok(None)` when it cannot be told (never
/// `Err`, so UAC or the lock screen do not hold back every copy). macOS: `Err(())`
/// if the lookup failed (fail closed).
#[allow(clippy::result_unit_err)] // the only failure is cannot tell, nothing to report
pub fn frontmost_app() -> Result<Option<FrontApp>, ()> {
    imp::frontmost_app()
}

/// Lower-case file name of an executable path (either kind of separator).
#[cfg_attr(not(windows), allow(dead_code))]
fn exe_name(path: &str) -> String {
    path.rsplit(['\\', '/'])
        .next()
        .unwrap_or(path)
        .to_ascii_lowercase()
}

/// Reads the bundle id from `lsappinfo info -only bundleid` output, e.g.
/// `"CFBundleIdentifier"="com.apple.Passwords"`. Newer macOS versions may print a
/// multi-line record, so the line whose key mentions the bundle id is used.
#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn parse_bundle_id(out: &str) -> Option<String> {
    out.lines().find_map(|line| {
        let (key, value) = line.split_once('=')?;
        if !key.to_ascii_lowercase().contains("bundle") {
            return None;
        }
        let id = value.trim().trim_matches('"').trim();
        (!id.is_empty() && !id.contains("NULL")).then(|| id.to_owned())
    })
}

/// How careful a copy from this app must be treated: 2 = password app or
/// Edge's password page, 1 = browser (look-check), 0 = anything else.
#[cfg_attr(not(windows), allow(dead_code))]
fn risk(a: &FrontApp) -> u8 {
    if classify::is_password_app(&a.id)
        || classify::is_edge_password_page(&a.id, a.title.as_deref().unwrap_or(""))
    {
        2
    } else if classify::is_browser(&a.id) {
        1
    } else {
        0
    }
}

/// Which app a copy is attributed to: the foreground app and the clipboard owner
/// (the app that wrote the clip) are both asked, and the riskier one wins. The
/// owner closes the gap when the user switches window right after copying (the
/// foreground is read up to one poll later); the foreground keeps the window
/// title, which the owner's hidden clipboard window does not have. On a tie the
/// owner wins if it is another app (it really wrote the clip), else the
/// foreground (same app, with its title).
#[cfg_attr(not(windows), allow(dead_code))]
fn pick_app(foreground: Option<FrontApp>, owner: Option<FrontApp>) -> Option<FrontApp> {
    match (foreground, owner) {
        (Some(f), Some(o)) => {
            if risk(&f) > risk(&o) || (risk(&f) == risk(&o) && f.id == o.id) {
                Some(f)
            } else {
                Some(o)
            }
        }
        (f, o) => f.or(o),
    }
}

/// Remembers which app was in front when the clipboard last changed.
#[derive(Default)]
pub struct SourceTracker {
    token: Option<u64>,
    app: Option<FrontApp>,
    /// The lookup failed for the current clip: treat it as sensitive (fail closed).
    unknown: bool,
}

impl SourceTracker {
    /// Call with the current change token. `front` is asked only when the token
    /// changed, so a copy is attributed to the app in front at that moment.
    /// Returns true if the current clip came from a password manager or Edge's
    /// password page, or if the lookup failed.
    pub fn update(
        &mut self,
        token: Option<u64>,
        front: impl FnOnce() -> Result<Option<FrontApp>, ()>,
    ) -> bool {
        if token.is_some() && token != self.token {
            self.token = token;
            let found = front();
            self.unknown = found.is_err();
            self.app = found.ok().flatten();
        }
        self.unknown
            || self.app.as_ref().is_some_and(|a| {
                classify::is_password_app(&a.id)
                    || classify::is_edge_password_page(&a.id, a.title.as_deref().unwrap_or(""))
            })
    }

    /// The app the current clip was copied in, if known.
    pub fn app(&self) -> Option<&FrontApp> {
        self.app.as_ref()
    }
}

#[cfg(target_os = "macos")]
mod imp {
    use objc2_app_kit::NSPasteboard;

    const MARKERS: [&str; 8] = [
        "org.nspasteboard.ConcealedType",
        "org.nspasteboard.TransientType",
        "org.nspasteboard.AutoGeneratedType",
        "com.agilebits.onepassword",
        "de.petermaurer.TransientPasteboardType",
        "com.typeit4me.clipping",
        "Pasteboard generator type",
        "application/x-nspasteboard-concealed-type",
    ];

    pub fn is_sensitive() -> bool {
        // generalPasteboard can be nil in some launch contexts (objc2 then panics):
        // treat that, and a nil type list, as "cannot tell" = sensitive.
        std::panic::catch_unwind(|| {
            objc2::rc::autoreleasepool(|_| {
                let pb = NSPasteboard::generalPasteboard();
                match pb.types() {
                    None => true,
                    Some(types) => types
                        .iter()
                        .any(|t| MARKERS.contains(&t.to_string().as_str())),
                }
            })
        })
        .unwrap_or(true)
    }

    pub fn change_token() -> Option<u64> {
        std::panic::catch_unwind(|| {
            objc2::rc::autoreleasepool(|_| NSPasteboard::generalPasteboard().changeCount() as u64)
        })
        .ok()
    }

    /// Asks LaunchServices directly: NSWorkspace's frontmostApplication goes stale
    /// in a command-line process that runs no main run loop.
    #[allow(clippy::result_unit_err)] // the only failure is cannot tell, nothing to report
    pub fn frontmost_app() -> Result<Option<super::FrontApp>, ()> {
        let asn = lsappinfo(&["front"]).ok_or(())?;
        let asn = asn.trim();
        if asn.is_empty() {
            return Err(());
        }
        let info = lsappinfo(&["info", "-only", "bundleid", asn]).ok_or(())?;
        // A front app without a bundle id (e.g. a bare command-line tool) is fine.
        Ok(super::parse_bundle_id(&info).map(|id| super::FrontApp { id, title: None }))
    }

    /// Runs lsappinfo with a 1 s limit, so a hung lookup cannot stall the sync loop.
    fn lsappinfo(args: &[&str]) -> Option<String> {
        use std::io::Read;
        use std::process::{Command, Stdio};
        use std::time::{Duration, Instant};
        let mut child = Command::new("/usr/bin/lsappinfo")
            .args(args)
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .ok()?;
        let deadline = Instant::now() + Duration::from_secs(1);
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) if Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(5))
                }
                _ => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return None;
                }
            }
        };
        let mut out = String::new();
        child.stdout.take()?.read_to_string(&mut out).ok()?;
        status.success().then_some(out)
    }
}

#[cfg(windows)]
mod imp {
    use super::classify;
    use windows_sys::Win32::Foundation::{CloseHandle, HWND};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, GetClipboardOwner, GetClipboardSequenceNumber,
        IsClipboardFormatAvailable, OpenClipboard, RegisterClipboardFormatW,
    };
    use windows_sys::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        GetForegroundWindow, GetWindowTextW, GetWindowThreadProcessId,
    };

    /// Presence alone means "do not touch".
    const EXCLUDE: [&str; 2] = [
        "ExcludeClipboardContentFromMonitorProcessing",
        "Clipboard Viewer Ignore",
    ];
    /// Sensitive when present with the DWORD value 0.
    const ZERO_MEANS_NO: [&str; 2] = ["CanIncludeInClipboardHistory", "CanUploadToCloudClipboard"];

    /// Clipboard format id; 0 means registration failed.
    fn format_id(name: &str) -> u32 {
        let wide: Vec<u16> = name.encode_utf16().chain(Some(0)).collect();
        // SAFETY: `wide` is a NUL-terminated UTF-16 string that outlives the call.
        unsafe { RegisterClipboardFormatW(wide.as_ptr()) }
    }

    fn available(fmt: u32) -> bool {
        // SAFETY: plain query, no pointers involved.
        unsafe { IsClipboardFormatAvailable(fmt) != 0 }
    }

    pub fn is_sensitive() -> bool {
        for name in EXCLUDE {
            let fmt = format_id(name);
            if fmt == 0 || available(fmt) {
                return true; // registration failed (cannot tell) or marker present
            }
        }
        for name in ZERO_MEANS_NO {
            let fmt = format_id(name);
            if fmt == 0 {
                return true;
            }
            if available(fmt) && dword_is_zero(fmt).unwrap_or(true) {
                return true;
            }
        }
        false
    }

    pub fn change_token() -> Option<u64> {
        // SAFETY: plain query, no pointers involved.
        Some(u64::from(unsafe { GetClipboardSequenceNumber() }))
    }

    /// The program that owns the foreground window (or, failing that, the
    /// clipboard). Any failure is "unknown app" (`Ok(None)`), never `Err`. The window
    /// title is read only for browsers, with plain `GetWindowTextW` (no UI Automation).
    #[allow(clippy::result_unit_err)] // keeps the same signature as macOS
    pub fn frontmost_app() -> Result<Option<super::FrontApp>, ()> {
        // Both the foreground window and the clipboard owner are asked; the
        // riskier app wins (see `pick_app`).
        // SAFETY: plain queries, no pointers involved.
        let foreground = identify(unsafe { GetForegroundWindow() });
        let owner = identify(unsafe { GetClipboardOwner() });
        Ok(super::pick_app(foreground, owner))
    }

    /// The app behind a window, with its title when it is a browser.
    fn identify(hwnd: HWND) -> Option<super::FrontApp> {
        if hwnd.is_null() {
            return None;
        }
        let path = exe_path_of_window(hwnd)?;
        let id = super::exe_name(&path);
        let title = classify::is_browser(&id).then(|| window_title(hwnd));
        Some(super::FrontApp { id, title })
    }

    fn exe_path_of_window(hwnd: HWND) -> Option<String> {
        // SAFETY: `pid` is a valid out pointer; the process handle is closed on every
        // path; `buf` and `len` describe a writable buffer of `len` UTF-16 units.
        unsafe {
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, &mut pid);
            if pid == 0 {
                return None;
            }
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                return None;
            }
            let mut buf = [0u16; 1024];
            let mut len = buf.len() as u32;
            let ok = QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0;
            CloseHandle(h);
            ok.then(|| String::from_utf16_lossy(&buf[..len as usize]))
        }
    }

    fn window_title(hwnd: HWND) -> String {
        let mut buf = [0u16; 512];
        // SAFETY: `buf` is writable for the length given.
        let n = unsafe { GetWindowTextW(hwnd, buf.as_mut_ptr(), buf.len() as i32) };
        String::from_utf16_lossy(&buf[..n.max(0) as usize])
    }

    /// Reads a DWORD clipboard format. `None` if it could not be read for any reason.
    fn dword_is_zero(fmt: u32) -> Option<bool> {
        for attempt in 0..3u64 {
            // SAFETY: OpenClipboard/CloseClipboard are paired on every path below; the
            // global handle is only dereferenced while locked and only for 4 bytes after
            // checking its size.
            unsafe {
                if OpenClipboard(std::ptr::null_mut()) == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(20 * (attempt + 1)));
                    continue;
                }
                let mut result = None;
                let h = GetClipboardData(fmt);
                if !h.is_null() {
                    let p = GlobalLock(h) as *const u32;
                    if !p.is_null() {
                        if GlobalSize(h) >= 4 {
                            result = Some(p.read_unaligned() == 0);
                        }
                        GlobalUnlock(h);
                    }
                }
                CloseClipboard();
                return result;
            }
        }
        None
    }
}

#[cfg(not(any(target_os = "macos", windows)))]
mod imp {
    /// Linux marker (`x-kde-passwordManagerHint`) comes with Linux support (Phase 3).
    pub fn is_sensitive() -> bool {
        false
    }

    pub fn change_token() -> Option<u64> {
        None
    }

    #[allow(clippy::result_unit_err)] // the only failure is cannot tell, nothing to report
    pub fn frontmost_app() -> Result<Option<super::FrontApp>, ()> {
        Ok(None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_lsappinfo_output() {
        assert_eq!(
            parse_bundle_id("\"CFBundleIdentifier\"=\"com.apple.Passwords\"\n").as_deref(),
            Some("com.apple.Passwords")
        );
        assert_eq!(parse_bundle_id(""), None);
        assert_eq!(parse_bundle_id("\"CFBundleIdentifier\"=[ NULL ]"), None);
        // Multi-line record: the bundle id line is found, other keys ignored.
        assert_eq!(
            parse_bundle_id("\"ASN\"=\"0x0-0x1\"\n  \"bundleID\" = \"com.apple.Passwords\"\n")
                .as_deref(),
            Some("com.apple.Passwords")
        );
    }

    fn front(id: &str, title: Option<&str>) -> Result<Option<FrontApp>, ()> {
        Ok(Some(FrontApp {
            id: id.into(),
            title: title.map(Into::into),
        }))
    }

    #[test]
    fn copy_in_password_app_is_sensitive() {
        let mut t = SourceTracker::default();
        assert!(!t.update(Some(1), || front("com.apple.Terminal", None)));
        assert!(t.update(Some(2), || front("com.apple.Passwords", None)));
        // Same clip, now another app is in front: still from the Passwords app.
        assert!(t.update(Some(2), || panic!("must not ask again")));
        assert!(!t.update(Some(3), || front("com.apple.Safari", None)));
        assert!(!t.update(Some(4), || Ok(None)));
        // Lookup failed: fail closed until the next copy.
        assert!(t.update(Some(5), || Err(())));
        assert!(!t.update(Some(6), || Ok(None)));
    }

    #[test]
    fn unknown_token_never_asks() {
        let mut t = SourceTracker::default();
        assert!(!t.update(None, || panic!("must not ask")));
    }

    #[test]
    fn edge_password_page_counts_as_password_app() {
        let mut t = SourceTracker::default();
        assert!(t.update(Some(1), || front(
            "msedge.exe",
            Some("Settings - Personal - Microsoft Edge")
        )));
        assert!(!t.update(Some(2), || front("msedge.exe", Some("News - Bing"))));
    }

    #[test]
    fn windows_password_app_by_exe() {
        let mut t = SourceTracker::default();
        assert!(t.update(Some(1), || front("keepassxc.exe", None)));
    }

    #[test]
    fn unknown_app_is_not_sensitive_but_a_failed_lookup_is() {
        let mut t = SourceTracker::default();
        assert!(!t.update(Some(1), || Ok(None)));
        assert!(t.update(Some(2), || Err(())));
    }

    #[test]
    fn owner_is_used_when_the_foreground_app_cannot_be_identified() {
        let app = |id: &str| FrontApp {
            id: id.into(),
            title: None,
        };
        assert_eq!(
            pick_app(None, Some(app("keepassxc.exe"))),
            Some(app("keepassxc.exe"))
        );
        assert_eq!(pick_app(Some(app("code.exe")), None), Some(app("code.exe")));
        assert_eq!(pick_app(None, None), None);
    }

    /// Copy, then switch window before the next poll: the clipboard owner still
    /// says where the copy came from.
    #[test]
    fn copy_then_switch_is_attributed_to_the_riskier_app() {
        let app = |id: &str, title: Option<&str>| FrontApp {
            id: id.into(),
            title: title.map(Into::into),
        };
        // Copied in KeePassXC, switched to VS Code: still a password app.
        let got = pick_app(
            Some(app("code.exe", None)),
            Some(app("keepassxc.exe", None)),
        );
        assert_eq!(got.map(|a| a.id).as_deref(), Some("keepassxc.exe"));
        // Copied in Edge (any page), switched to Word: the browser look-check applies.
        let got = pick_app(
            Some(app("winword.exe", None)),
            Some(app("msedge.exe", Some(""))),
        );
        assert_eq!(got.map(|a| a.id).as_deref(), Some("msedge.exe"));
        // Copied on Edge's settings page: the foreground keeps the page title.
        let settings = app("msedge.exe", Some("Settings - Personal - Microsoft Edge"));
        let got = pick_app(Some(settings.clone()), Some(app("msedge.exe", Some(""))));
        assert_eq!(got, Some(settings));
        // Copied in Notepad, switched to KeePassXC: held as a password (safe side).
        let got = pick_app(
            Some(app("keepassxc.exe", None)),
            Some(app("notepad.exe", None)),
        );
        assert_eq!(got.map(|a| a.id).as_deref(), Some("keepassxc.exe"));
        // Two ordinary apps: the owner really wrote the clip.
        let got = pick_app(
            Some(app("winword.exe", None)),
            Some(app("notepad.exe", None)),
        );
        assert_eq!(got.map(|a| a.id).as_deref(), Some("notepad.exe"));
    }

    #[test]
    fn exe_name_is_the_lower_case_basename() {
        assert_eq!(
            exe_name(r"C:\Program Files\KeePassXC\KeePassXC.exe"),
            "keepassxc.exe"
        );
        assert_eq!(exe_name("msedge.exe"), "msedge.exe");
    }

    #[test]
    fn tracker_keeps_the_app_for_the_current_clip() {
        let mut t = SourceTracker::default();
        t.update(Some(1), || front("code.exe", None));
        assert_eq!(t.app().map(|a| a.id.as_str()), Some("code.exe"));
    }

    /// Windows never fails closed on the lookup: whatever is in front, it is `Ok`.
    #[cfg(windows)]
    #[test]
    fn windows_lookup_never_errors() {
        assert!(frontmost_app().is_ok());
    }
}
