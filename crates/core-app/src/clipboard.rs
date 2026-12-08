//! The real system clipboard: reads, writes (passwords marked "do not keep"),
//! and the password-manager detection from [`crate::sensitive`].

use std::sync::{Arc, RwLock};

use core_clip::Clipboard;

use crate::{classify, sensitive};

/// The apps the user never wants copies from (exe names / bundle ids), shared
/// between the engine (which edits it) and the clipboard (which reads it).
pub type IgnoreList = Arc<RwLock<Vec<String>>>;

/// The real system clipboard (text only).
pub struct SystemClipboard {
    cb: arboard::Clipboard,
    /// Which app the current clip was copied in (Apple Passwords adds no marker).
    source: sensitive::SourceTracker,
    /// Hash of the last password received from a peer, so it can be cleared when
    /// sync stops even if the 30 s timer did not run out yet.
    secret: Option<blake3::Hash>,
    /// Apps whose copies are never sent.
    ignore: IgnoreList,
}

impl SystemClipboard {
    /// The app the current clip was copied in, if known.
    pub fn source_app(&self) -> Option<&sensitive::FrontApp> {
        self.source.app()
    }

    /// Opens the system clipboard (no ignored apps).
    pub fn open() -> anyhow::Result<Self> {
        Self::open_with(IgnoreList::default())
    }

    /// Opens the system clipboard; copies from the apps in `ignore` are never
    /// sent. The list is read at every copy, so edits apply at once.
    pub fn open_with(ignore: IgnoreList) -> anyhow::Result<Self> {
        let cb = arboard::Clipboard::new()
            .map_err(|e| anyhow::anyhow!("cannot open the clipboard: {e}"))?;
        Ok(Self {
            cb,
            source: sensitive::SourceTracker::default(),
            secret: None,
            ignore,
        })
    }

    /// Looks up the app of the current copy (once per change) and says whether
    /// it is a password app or Edge's password page, or the lookup failed.
    fn track_source(&mut self) -> bool {
        self.source
            .update(sensitive::change_token(), sensitive::frontmost_app)
    }

    /// Writes `text`, retrying while another app (e.g. a Windows clipboard
    /// manager) holds the clipboard for a moment. `secret` marks it so clipboard
    /// history, cloud clipboard and clipboard managers skip it.
    fn write(&mut self, text: &str, secret: bool) -> anyhow::Result<()> {
        let mut last_err = None;
        for attempt in 0..5u64 {
            match set_marked(self.cb.set(), secret).text(text.to_owned()) {
                Ok(()) => {
                    // Hash what the clipboard really holds (Windows cuts at NUL),
                    // so the clean-up on exit recognises it.
                    self.secret = secret.then(|| {
                        let now = self.cb.get_text().unwrap_or_else(|_| text.to_owned());
                        blake3::hash(now.as_bytes())
                    });
                    return Ok(());
                }
                Err(arboard::Error::ClipboardOccupied) => {
                    last_err = Some(arboard::Error::ClipboardOccupied);
                    std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
                }
                Err(e) => return Err(anyhow::anyhow!("cannot write the clipboard: {e}")),
            }
        }
        Err(anyhow::anyhow!(
            "cannot write the clipboard: {}",
            last_err.map(|e| e.to_string()).unwrap_or_default()
        ))
    }

    /// Clears a received password that is still on the clipboard (sync stopping).
    /// Retries a few times while another app holds the clipboard.
    pub fn wipe_secret(&mut self) {
        let Some(h) = self.secret else { return };
        for attempt in 0..5u64 {
            let token = sensitive::change_token();
            match self.cb.get_text() {
                Ok(t) if blake3::hash(t.as_bytes()) == h => {}
                Ok(_) | Err(arboard::Error::ContentNotAvailable) => {
                    self.secret = None; // replaced or emptied
                    return;
                }
                Err(_) => {
                    std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
                    continue;
                }
            }
            if sensitive::change_token() != token {
                continue; // a new copy arrived: look again
            }
            if self.cb.clear().is_ok() {
                self.secret = None;
                eprintln!("cleared the received password from the clipboard");
                return;
            }
            std::thread::sleep(std::time::Duration::from_millis(100 * (attempt + 1)));
        }
        eprintln!("could not clear the received password - clear the clipboard yourself");
    }
}

/// Whether `id` is in the list (case-insensitive: Windows exe names are).
fn in_list(list: &IgnoreList, id: &str) -> bool {
    list.read()
        .unwrap_or_else(|p| p.into_inner())
        .iter()
        .any(|listed| listed.eq_ignore_ascii_case(id))
}

/// Adds the platform's "do not keep this" markers to a clipboard write.
fn set_marked(set: arboard::Set<'_>, secret: bool) -> arboard::Set<'_> {
    if !secret {
        return set;
    }
    #[cfg(windows)]
    {
        use arboard::SetExtWindows;
        set.exclude_from_history()
            .exclude_from_cloud()
            .exclude_from_monitoring()
    }
    #[cfg(target_os = "macos")]
    {
        use arboard::SetExtApple;
        set.exclude_from_history()
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        use arboard::SetExtLinux;
        set.exclude_from_history()
    }
}

impl Clipboard for SystemClipboard {
    fn is_sensitive(&mut self) -> bool {
        // Both checks always run, so the tracker sees every change.
        let marked = sensitive::current_clip_is_sensitive();
        let from_password_app = self.track_source();
        marked || from_password_app
    }

    fn ignored(&mut self) -> bool {
        // Same lookup as `is_sensitive`: both see the same copy.
        self.track_source();
        let Some(app) = self.source.app() else {
            return false;
        };
        in_list(&self.ignore, &app.id)
    }

    fn suspect(&mut self, text: &str) -> bool {
        let from_browser = self
            .source
            .app()
            .is_some_and(|app| classify::is_browser(&app.id));
        classify::is_suspect(text, from_browser)
    }

    fn source_app(&self) -> Option<String> {
        self.source.app().map(|app| app.id.clone())
    }

    fn change_token(&mut self) -> Option<u64> {
        sensitive::change_token()
    }

    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        match self.cb.get_text() {
            Ok(t) => Ok(Some(t)),
            Err(arboard::Error::ContentNotAvailable) => Ok(None),
            Err(e) => Err(anyhow::anyhow!("cannot read the clipboard: {e}")),
        }
    }

    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.write(text, false)
    }

    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        self.write(text, true)
    }

    fn clear(&mut self) -> anyhow::Result<()> {
        // Forget the password only once it is really gone, so the exit wipe can
        // still try if this fails.
        self.cb
            .clear()
            .map_err(|e| anyhow::anyhow!("cannot clear the clipboard: {e}"))?;
        self.secret = None;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignore_list_matches_case_insensitively_and_follows_edits() {
        let list = IgnoreList::default();
        assert!(!in_list(&list, "notepad++.exe"));
        list.write().unwrap().push("Notepad++.exe".into());
        assert!(in_list(&list, "notepad++.exe"));
        assert!(!in_list(&list, "code.exe"));
        list.write().unwrap().clear();
        assert!(!in_list(&list, "notepad++.exe"));
    }
}
