# 2f — Password detection beyond markers: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Hold back passwords that carry no OS marker (Edge password page, desktop
password apps on Windows, random-looking copies in browsers, known secret keys),
let the user send a false alarm as normal text with one click, and add an ignore
list, "Exclude this app" and Pause 60 s.

**Architecture:** A new pure module `core-app/src/classify.rs` holds the app lists,
the Edge-title check, the known-key check and the browser look-check. The platform
code in `sensitive.rs` reports the front app (now also on Windows, plus the window
title for browsers). The platform-neutral sync loop in `core-clip` learns two more
verdicts, **Ignored** and **Suspect**, through new default trait methods, so the
existing fakes still compile. It keeps the latest Suspect text in memory for 2
minutes and sends it as normal text when the control counter `send_held` moves.
The engine and the tray show these states and offer the actions.

**Tech Stack:** Rust 2024 workspace, tokio, arboard, windows-sys, objc2 (macOS),
Tauri 2 (+ new `tauri-plugin-global-shortcut = "2"`).

**Spec:** `docs/superpowers/specs/2026-12-08-2f-password-detection-design.md`
(approved by the owner 2026-12-08). Read §5, §7 and §7.1 before starting.

## Global Constraints

- **No Claude attribution anywhere:** no `Co-Authored-By: Claude`, no
  `Claude-Session:`, no "Generated with Claude Code" in commits, PR bodies or files.
- Work on branch `2f-password-detection` from `main` (c49443f). One PR at the end.
- A held-back or suspect text is **never** logged, written to disk, put in `Status`,
  in an event, a notification, the tray or the window. Only app ids and counts are.
- Use only fake secrets in tests and live checks (`Test-Pass-123!`, `k7#Qp!2xLm9vR`, made-up keys).
- The 2e consent rule stays: a clip marked as a password is sent only when passwords
  are on here **and** the peer accepts them.
- No UI Automation, no Screen Recording / Accessibility permission, no clearing Win+V.
- Windows front-app lookup failure → unknown app (not sensitive). The macOS lookup
  failure stays fail-closed (sensitive), as today.
- Look-check runs only when the source app is a browser. Known keys apply to every app.
- Pause 60 s = 60 seconds exactly. Held Suspect item lives 120 s exactly.
- Shortcut: Ctrl+Shift+Alt+P on Windows, ⌘⇧⌥P on macOS (was Ctrl+Alt+P; AltGr clash).
- Notification copy (exact): `Held back: looks like a password - open omnihand to send it`.
  Tray item (exact): `Send held copy as normal text`.
- Gate for every task: `cargo fmt --all --check`, `cargo clippy --workspace --all-targets -- -D warnings`,
  `cargo test --workspace` all pass.

## Review Focus

1. **Send as normal text after the user copied something new.** If a newer copy
   replaced the held one, the button must send the *held* text, never the current
   clipboard, and must not resend after expiry. Test in Task 3
   (`send_held_after_expiry_sends_nothing`).
2. **Normal copies in a browser that look random-ish** (UUIDs, Git SHAs, URLs with
   tokens, voucher codes with dashes, German nouns, emails). These must stay Normal,
   or users learn to click through. Table test in Task 1.
3. **Same suspect text copied twice.** The second copy must be held again (and
   notify again), not silently dropped or sent. Test in Task 3
   (`recopying_a_held_suspect_holds_it_again`).
4. **Pause 60 s pressed while a manual Pause is on, or Pause turned off by hand
   during the 60 s.** The timer must never resume a pause the user set by hand, or
   leave the app paused forever. Test in Task 5 (`timed_pause_never_ends_a_manual_pause`).
5. **Saving the ignore list must not lose "Also sync passwords"** (and vice versa),
   because both live in `settings.txt`. Test in Task 4 (`settings_round_trip_keeps_both`).

---

### Task 1: `classify.rs` — lists, Edge title, known keys, browser look-check

**Files:**
- Create: `crates/core-app/src/classify.rs`
- Modify: `crates/core-app/src/lib.rs` (add `pub mod classify;`)
- Modify: `crates/core-app/src/sensitive.rs` (remove `PASSWORD_APPS` / `is_password_app`, re-point callers to `classify`; extend macOS `MARKERS`)

**Interfaces:**
- Produces:
  - `pub fn is_password_app(id: &str) -> bool` — case-insensitive; Windows exe names
    (lower-case basename incl. `.exe`) and macOS bundle ids.
  - `pub fn is_browser(id: &str) -> bool`
  - `pub fn is_edge_password_page(id: &str, title: &str) -> bool`
  - `pub fn known_key(text: &str) -> bool`
  - `pub fn looks_like_password(text: &str) -> bool` (allow list + threshold, no app logic)
  - `pub fn is_suspect(text: &str, from_browser: bool) -> bool` = `known_key(text) || (from_browser && looks_like_password(text))`

- [ ] **Step 1: Write the failing tests** (in `classify.rs` `#[cfg(test)]`)

```rust
#[test]
fn password_apps_on_both_platforms() {
    for id in ["keepass.exe", "KeePassXC.exe", "bitwarden.exe", "1password.exe",
               "com.apple.Passwords", "org.keepassxc.keepassxc", "com.bitwarden.desktop"] {
        assert!(is_password_app(id), "{id}");
    }
    assert!(!is_password_app("notepad.exe"));
    assert!(!is_password_app("msedge.exe"));
}

#[test]
fn browsers_are_known() {
    for id in ["msedge.exe", "chrome.exe", "firefox.exe", "brave.exe", "opera.exe",
               "vivaldi.exe", "com.apple.Safari", "com.google.Chrome", "org.mozilla.firefox"] {
        assert!(is_browser(id), "{id}");
    }
    assert!(!is_browser("code.exe"));
}

#[test]
fn edge_password_page_needs_edge_and_title() {
    assert!(is_edge_password_page("msedge.exe", "Einstellungen - Geschäftlich – Microsoft\u{200B} Edge"));
    assert!(is_edge_password_page("msedge.exe", "Settings - Personal - Microsoft Edge"));
    assert!(!is_edge_password_page("msedge.exe", "Settings · GitHub - Microsoft Edge"));
    assert!(!is_edge_password_page("chrome.exe", "Settings - Personal - Google Chrome"));
    assert!(!is_edge_password_page("msedge.exe", "How to reset your password - Bing"));
}

#[test]
fn known_keys_anywhere() {
    for k in ["ghp_aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa", "github_pat_11AAAAAAA0aaaaaaaaaaaa_bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb",
              "glpat-aaaaaaaaaaaaaaaaaaaa", "sk-proj-aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
              "AKIAABCDEFGHIJKLMNOP", concat!("xoxb-", "1111111111-2222222222-aaaaaaaaaaaaaaaaaaaaaaaa"),
              "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxIn0.c2lnbmF0dXJlc2lnbmF0dXJl",
              "-----BEGIN OPENSSH PRIVATE KEY-----\nabc\n-----END OPENSSH PRIVATE KEY-----"] {
        assert!(known_key(k), "{k}");
        assert!(is_suspect(k, false), "{k}");
    }
    assert!(!known_key("sk-1")); // too short
}

#[test]
fn generated_passwords_from_a_browser_are_suspect() {
    for p in ["k7#Qp!2xLm9vR", "Test-Pass-123!", "Vb8$wq2Lz!eR4n", "hT3xQ9mPz2Lk7wB4"] {
        assert!(is_suspect(p, true), "{p}");
        assert!(!is_suspect(p, false), "{p}");
    }
}

#[test]
fn normal_browser_copies_stay_normal() {
    for t in [
        "Hello world", "https://example.com/a?b=c&token=Ab3dEf9", "max.mustermann@example.de",
        "123456", "2026-12-08", "550e8400-e29b-41d4-a716-446655440000",
        "c49443f", "3f786850e387550fdab836ed7e6dc881de23001b", "C:\\Users\\me\\AppData",
        "/usr/local/bin", "v1.24.6-rc1", "DE89370400440532013000", "1Z999AA10123456784",
        "SUMMER2026-AX7", "getForegroundWindow2", "Passwortmanager",
        "mein hund heisst bello",
    ] {
        assert!(!is_suspect(t, true), "{t}");
    }
}

/// Accepted false alarm (spec §5.5): indistinguishable from a password without
/// context; costs one click on "Send held copy as normal text".
#[test]
fn mixed_order_ids_are_an_accepted_false_alarm() {
    assert!(is_suspect("Order#AB-9921c", true));
}
```

`EDGE_TITLE_EN` / `EDGE_TITLE_DE` are `pub(crate) const` title prefixes (see Step 3).

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p core-app classify`
Expected: FAIL (module does not exist).

- [ ] **Step 3: Edge titles (captured 2026-12-08, done)**

`edge://wallet/passwords` redirects to `edge://settings/autofill/passwords`, and the
window title is only the generic settings title, the same for **every** Edge settings
page: `Einstellungen - Geschäftlich – Microsoft\u{200B} Edge` (German; profile name in
the middle, en dash U+2013, zero-width space U+200B before "Edge"). The check is:
exe `msedge.exe` **and** the title starts with `EDGE_TITLE_DE = "Einstellungen - "` or
`EDGE_TITLE_EN = "Settings - "`. Every copy from any Edge settings page is held back
as a password (trade-off: copies from Edge settings are rare).

- [ ] **Step 4: Implement `classify.rs`**

Lists as `const &[&str]`:
- Password apps: Windows `keepass.exe`, `keepassxc.exe`, `bitwarden.exe`,
  `1password.exe`, `enpass.exe`, `proton pass.exe`; macOS the five existing ids plus
  `com.agilebits.onepassword7`, `in.sinew.Enpass-Desktop`, `me.proton.pass.electron`,
  `com.maxmilian.strongbox` *(verify each id on its vendor's site or an install)*.
- Browsers: `msedge.exe chrome.exe brave.exe opera.exe vivaldi.exe firefox.exe
  helium.exe arc.exe`; `com.microsoft.edgemac com.google.Chrome com.brave.Browser
  com.operasoftware.Opera com.vivaldi.Vivaldi org.mozilla.firefox com.apple.Safari
  company.thebrowser.Browser net.imput.helium`.

`looks_like_password`, in this order:
1. Allow list → false: any whitespace; `://`; `@` with a `.` after it; only digits
   and `-./: `; UUID; only hex chars and 7–64 long; starts with a drive letter + `:\`
   or `/`; semver `^v?\d+\.\d+\.\d+`; IBAN (2 letters + 2 digits + 11–30 alnum);
   UPS `1Z` + 16 alnum.
2. Length 8–64, ≥ 3 of {lower, upper, digit, symbol}.
3. Shannon entropy ≥ 3.0 bits/char and `entropy * len ≥ 32`.
4. **Structured-ID guards:** false if the text has no lower-case letter and its only
   symbols are `-`/`_` (`SUMMER2026-AX7`); false if it has no symbol and contains a
   run of ≥ 5 lower-case letters (camelCase identifiers like `getForegroundWindow2`).
   Tune thresholds against the two tables only; both must pass.

`known_key`: prefixes `ghp_ gho_ ghu_ ghs_ ghr_` (+ ≥ 30 more), `github_pat_` (+ ≥ 40),
`glpat-` (+ ≥ 20), `sk-` (+ ≥ 32, no whitespace), `AKIA`/`ASIA` + 16 `[A-Z0-9]`,
`xox[abprs]-` (+ ≥ 10), JWT = 3 base64url parts split by `.` with the first starting
`eyJ`, and any line `-----BEGIN ` … `PRIVATE KEY-----`. Plain string code, no new crate.

Also in `sensitive.rs`, macOS `MARKERS` gains `de.petermaurer.TransientPasteboardType`,
`com.typeit4me.clipping`, `Pasteboard generator type`,
`application/x-nspasteboard-concealed-type` (array length 8).

- [ ] **Step 5: Run the tests**

Run: `cargo test -p core-app classify` → PASS; then the global gate.

- [ ] **Step 6: Commit**

```bash
git add crates/core-app/src/classify.rs crates/core-app/src/lib.rs crates/core-app/src/sensitive.rs
git commit -m "feat(2f): app lists, Edge password page, known keys and browser look-check"
```

---

### Task 2: Front app on Windows, Edge page → sensitive

**Files:**
- Modify: `crates/core-app/src/sensitive.rs` (Windows `imp::frontmost_app`, `SourceTracker`)
- Modify: `crates/core-app/src/clipboard.rs` (`source_app` return type)
- Modify: `crates/core-app/Cargo.toml` (windows-sys features `Win32_UI_WindowsAndMessaging`, `Win32_System_Threading`, `Win32_Foundation` as needed)

**Interfaces:**
- Consumes: `classify::{is_password_app, is_browser, is_edge_password_page}`.
- Produces:
  - `pub struct FrontApp { pub id: String, pub title: Option<String> }` (Clone, Debug, PartialEq, Eq). `title` is filled only when `is_browser(&id)`; never logged.
  - `pub fn frontmost_app() -> Result<Option<FrontApp>, ()>` — Windows: `Ok(None)` on any failure (never `Err`); macOS: unchanged semantics (`Err` on failure, title always `None`).
  - `SourceTracker::update(&mut self, token, front: impl FnOnce() -> Result<Option<FrontApp>, ()>) -> bool` — true if password app **or** Edge password page **or** (`Err` → fail closed).
  - `SourceTracker::app(&self) -> Option<&FrontApp>`
  - `SystemClipboard::source_app(&self) -> Option<&FrontApp>`
  - `fn exe_name(path: &str) -> String` (Windows helper, lower-cased basename) — tested on all platforms.

- [ ] **Step 1: Write the failing tests** (`sensitive.rs` tests module)

```rust
fn front(id: &str, title: Option<&str>) -> Result<Option<FrontApp>, ()> {
    Ok(Some(FrontApp { id: id.into(), title: title.map(Into::into) }))
}

#[test]
fn edge_password_page_counts_as_password_app() {
    let mut t = SourceTracker::default();
    assert!(t.update(Some(1), || front("msedge.exe", Some("Settings - Personal - Microsoft Edge"))));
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
fn exe_name_is_the_lower_case_basename() {
    assert_eq!(exe_name(r"C:\Program Files\KeePassXC\KeePassXC.exe"), "keepassxc.exe");
    assert_eq!(exe_name("msedge.exe"), "msedge.exe");
}
```

- [ ] **Step 2: Run to verify they fail**

Run: `cargo test -p core-app sensitive` → FAIL (`FrontApp` missing).

- [ ] **Step 3: Implement**

Windows `frontmost_app`: `GetForegroundWindow` (null → `GetClipboardOwner`, null →
`Ok(None)`), `GetWindowThreadProcessId`, `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)`,
`QueryFullProcessImageNameW`, `CloseHandle`; `exe_name` of the path. Only if
`is_browser(&id)`, read `GetWindowTextW` of the same window into `title`. Every
failure → `Ok(None)`. No UI Automation. macOS: wrap the bundle id in `FrontApp`.

- [ ] **Step 4: Run the tests** → PASS; global gate (Windows + CI covers macOS).

- [ ] **Step 5: Commit**

```bash
git commit -am "feat(2f): front app on Windows; Edge password page held back"
```

---

### Task 3: Sync loop — Ignored and Suspect verdicts, held item, send as normal text

**Files:**
- Modify: `crates/core-clip/src/lib.rs` (trait `Clipboard`, `MemClipboard`)
- Modify: `crates/core-clip/src/sync.rs`
- Test: `crates/core-clip/tests/sync_fake.rs`

**Interfaces:**
- Produces (core-clip):
  - `trait Clipboard`: `fn ignored(&mut self) -> bool { false }`, `fn suspect(&mut self, _text: &str) -> bool { false }`, `fn source_app(&self) -> Option<String> { None }` (app id only).
  - `MemClipboard::set_ignored(&self, on: bool)`, `MemClipboard::set_suspect(&self, on: bool)` (test switches, shared like `set_sensitive`).
  - `Control.send_held: u64` and `Control::request_send_held(&mut self)` (wrapping +1).
  - `pub const HELD_TTL: Duration = Duration::from_secs(120);` and `SyncOptions.held_ttl: Duration` (default `HELD_TTL`).
  - `SyncEvent` loses `Copy` (keeps `Clone, Debug, PartialEq, Eq`) and gains:
    `SuspectHeld { app: Option<String> }`, `HeldCleared`, `CopyIgnored { app: Option<String> }`, `LocalCopy { app: Option<String> }` (sent once per new local copy, any verdict).

Behaviour (spec §5.1, §7.1-2):
- `observe` returns `Seen::Ignored(text)` when `clip.ignored()` is true before or after the read — **checked first**, beats Sensitive. Record `guard.local_change(text)`; report `CopyIgnored`; nothing sent.
- A Clean copy that is confirmed (both existing send paths, incl. the flush path) is checked with `clip.suspect(&text)` **right before sending**:
  - passwords on and peer accepts → send as password (reuse `sensitive_copy`);
  - passwords on and peer not answered yet → wait for the next tick, as `sensitive_copy` does;
  - otherwise → `guard.sent(text)` (**not** `handled_secret`), keep `Held { text, until: now + held_ttl }` (replacing any older one), report `SuspectHeld`.
- `send_held` moved (seen in the `ctl.changed()` branch): if a non-expired `Held` exists and `!out.hold()`, `send_now(text, false, ..)`, drop it, report `HeldCleared`. Otherwise do nothing (and drop it if expired).
- On each tick, an expired `Held` is dropped and `HeldCleared` reported. Pausing keeps `Held`; leaving `run_sync_events` drops it.

- [ ] **Step 1: Write the failing tests** in `sync_fake.rs` (use the file's existing harness for two fake peers)

- `suspect_copy_is_held_and_not_sent` — `set_suspect(true)`, copy `"k7#Qp!2xLm9vR"`, passwords off: peer receives nothing; events contain `SuspectHeld { app: None }`.
- `send_held_sends_it_as_normal_text` — after the above, `ctl.send_modify(|c| c.request_send_held())`: peer receives `"k7#Qp!2xLm9vR"` with `sensitive == false`; event `HeldCleared`.
- `send_held_after_expiry_sends_nothing` — `held_ttl = 200 ms`, wait 400 ms, request: peer receives nothing; `HeldCleared` was reported once.
- `send_held_sends_the_held_text_not_the_newer_copy` — hold `"k7#Qp!2xLm9vR"`, then (suspect off) copy `"hello"` (sent normally), then request: peer gets `"hello"` then `"k7#Qp!2xLm9vR"`, exactly once each.
- `recopying_a_held_suspect_holds_it_again` — copy, held; copy the same text again (new token): a second `SuspectHeld`, still nothing sent.
- `suspect_with_passwords_on_both_sides_goes_as_password` — both sides passwords on: peer receives it with `sensitive == true`.
- `ignored_copy_is_never_sent_even_if_marked` — `set_ignored(true)` and `set_sensitive(true)`: nothing sent, `CopyIgnored` reported, no `PasswordHeldBack`.
- `local_copy_event_names_the_app` — a normal copy reports `LocalCopy { app: None }` once.

- [ ] **Step 2: Run** `cargo test -p core-clip` → the new tests FAIL.

- [ ] **Step 3: Implement** in `lib.rs` and `sync.rs` as specified above. Update the
  existing `SyncEvent` match sites (`core-app/src/engine.rs` `report_events`, and the
  `clipd` CLI if it matches) so the workspace compiles. They may ignore the new
  variants until Task 5.

- [ ] **Step 4: Run** `cargo test --workspace` → PASS (old tests unchanged); global gate.

- [ ] **Step 5: Commit**

```bash
git commit -am "feat(2f): sync loop holds suspect copies, skips ignored apps, sends held copy on request"
```

---

### Task 4: Ignore list in settings, real clipboard verdicts

**Files:**
- Modify: `crates/core-app/src/config.rs` (`Settings`)
- Modify: `crates/core-app/src/clipboard.rs` (`ignored`, `suspect`, `source_app`)
- Modify: `crates/core-app/src/engine.rs` (`set_passwords` keeps the list; shared ignore list)

**Interfaces:**
- Consumes: `classify::{is_suspect, is_browser}`, `FrontApp`, trait methods from Task 3.
- Produces:
  - `Settings { passwords: bool, ignore_apps: Vec<String> }`. File lines: `passwords=on|off`, one `ignore=<id>` per app. Ids are trimmed, de-duplicated case-insensitively, and lines with a newline or an empty id are rejected.
  - `pub type IgnoreList = std::sync::Arc<std::sync::RwLock<Vec<String>>>;`
  - `SystemClipboard::open_with(ignore: IgnoreList) -> anyhow::Result<Self>` (`open()` = empty list).
  - `Clipboard for SystemClipboard`: `ignored()` = the current source app id is in the list (case-insensitive); `suspect(text)` = `is_suspect(text, source is a browser)`; `source_app()` = the id. `ignored()` must call the same `SourceTracker::update` as `is_sensitive` so both see the same copy.
  - `EngineHandle::set_ignore_apps(&self, apps: Vec<String>) -> anyhow::Result<()>` and `EngineHandle::exclude_app(&self, id: &str) -> anyhow::Result<()>`. Both save first, then update the shared list. `Status.ignore_apps: Vec<String>`.

- [ ] **Step 1: Write the failing tests**
  - config.rs: `settings_round_trip_keeps_both` — save `{passwords: true, ignore_apps: ["notepad++.exe","com.example.App"]}`, load → equal; then `set_passwords`-style save with the loaded list keeps the list.
  - config.rs: `ignore_lines_are_cleaned` — parse `"ignore= Notepad++.exe \nignore=notepad++.exe\nignore=\n"` → `["Notepad++.exe"]`.
  - engine tests (existing fake-clipboard harness): `exclude_app_is_saved_and_shown` — `exclude_app("code.exe")` → `status().ignore_apps == ["code.exe"]`, and `Settings::load(dir)` has it; `set_passwords(true)` afterwards keeps it.

- [ ] **Step 2: Run** `cargo test -p core-app config engine` → FAIL.

- [ ] **Step 3: Implement.** `set_passwords` saves `Settings { passwords: on, ignore_apps: <current list> }`. The engine loads `ignore_apps` at start, puts them into the `IgnoreList` it hands to `SystemClipboard::open_with`, and copies them into `Status`.

- [ ] **Step 4: Run** → PASS; global gate.

- [ ] **Step 5: Commit**

```bash
git commit -am "feat(2f): per-device ignore list and real-clipboard ignored/suspect verdicts"
```

---

### Task 5: Engine — status for held/ignored/last app, send_held, Pause 60 s

**Files:**
- Modify: `crates/core-app/src/engine.rs`
- Test: `crates/core-app/tests/engine.rs` (or the engine's existing test module)

**Interfaces:**
- Consumes: `SyncEvent` variants and `Control::request_send_held` (Task 3).
- Produces:
  - `Status.held_suspect: Option<HeldSuspect>`, `pub struct HeldSuspect { pub app: Option<String> }`
  - `Status.ignored_copies: u64` (grows per `CopyIgnored`)
  - `Status.last_copy_app: Option<String>` (from `LocalCopy` and `CopyIgnored`)
  - `Status.pause_ends: Option<std::time::Instant>` (`Some` only during a timed pause)
  - `EngineHandle::send_held(&self)` → `ctl.send_modify(|c| c.request_send_held())`
  - `EngineHandle::pause_for(&self, d: Duration)` and `pub const SHORT_PAUSE: Duration = Duration::from_secs(60);`

Rules: `pause_for` does nothing if a manual pause is on. Otherwise it pauses, sets
`pause_ends`, and starts a timer (`Cmd::PauseFor` handled in `commands`, which spawns
a tokio sleep) carrying a generation number. When the timer ends, it resumes only if
`pause_ends` is still set and the generation is the same. `pause(false)` clears
`pause_ends`. `pause(true)` during a timed pause turns it into a manual pause: clear
`pause_ends`, so the timer does nothing. `pause_for` again during a timed pause
restarts the 60 s. A session ending clears `held_suspect`.

- [ ] **Step 1: Write the failing tests**
  - `timed_pause_ends_by_itself` (tokio paused time): `pause_for(SHORT_PAUSE)` → `paused && pause_ends.is_some()`; advance 61 s → `!paused && pause_ends.is_none()`.
  - `timed_pause_never_ends_a_manual_pause` — `pause(true)`, `pause_for(..)`, advance 61 s → still paused; and: `pause_for`, then `pause(true)`, advance 61 s → still paused.
  - `manual_resume_during_timed_pause_stays_resumed` — `pause_for`, `pause(false)`, `pause(true)` at 30 s, advance 31 s → still paused.
  - `held_suspect_and_last_app_show_in_status` — a fake session emitting `SuspectHeld{app:Some("msedge.exe")}` → `held_suspect.app == Some("msedge.exe")`, `last_copy_app` set; `HeldCleared` → `None`. `held_suspect` text never appears in `format!("{status:?}")` (assert it does not contain the copied text).

- [ ] **Step 2: Run** → FAIL. **Step 3: Implement.** **Step 4: Run** → PASS; global gate.

- [ ] **Step 5: Commit**

```bash
git commit -am "feat(2f): engine reports held/ignored copies, send_held, 60 s pause"
```

---

### Task 6: Tray and window — held copy, Pause 60 s, Exclude this app, ignore list, shortcut

**Files:**
- Modify: `apps/tray/src/main.rs`, `apps/tray/src/status.rs`, `apps/tray/ui/index.html`, `apps/tray/ui/app.js`, `apps/tray/ui/style.css`
- Modify: `apps/tray/Cargo.toml` (`tauri-plugin-global-shortcut = "2"`), `apps/tray/capabilities/*` only if the plugin requires it

**Interfaces:**
- Consumes: `EngineHandle::{send_held, pause_for, exclude_app, set_ignore_apps}`, `Status` fields from Tasks 4–5.
- Produces (status.rs, pure + tested): `pub fn held_text() -> &'static str` (the exact notification copy), `pub fn exclude_label(app: &str) -> String` → `"Exclude {friendly}"`, where friendly drops a trailing `.exe` and uses the last segment of a bundle id; `pub fn pause_label(s: &Status, now: Instant) -> String` → `"Pause 60 s"` or `"Paused - {n} s left"`. Tauri commands `send_held`, `remove_ignored(id: String)`, `ignore_list() -> Vec<String>`.

Menu, in order after the existing Pause item: `Pause 60 s` (label from `pause_label`);
`Send held copy as normal text` (only while `held_suspect.is_some()`);
`Exclude <app>` (only while `last_copy_app` is set and not already ignored).
Notification on each new `held_suspect` uses the existing rate limiter and
`held_text()`. Window gets a section "Never sync copies from…" listing
`ignore_apps` with a Remove button each. Register `CmdOrCtrl+Alt+P` → `pause_for(SHORT_PAUSE)`.
If registration fails, log it and show the line `Shortcut Ctrl+Alt+P is used by another app`
(macOS: `⌘⌥P`) in the window. The menu item keeps working.

- [ ] **Step 1: Write the failing tests** (status.rs)
  - `exclude_label_is_friendly`: `"notepad++.exe"` → `"Exclude notepad++"`, `"com.microsoft.VSCode"` → `"Exclude VSCode"`.
  - `pause_label_counts_down`: `pause_ends = now + 42 s` → `"Paused - 42 s left"`; none → `"Pause 60 s"`.
  - `held_notice_never_contains_text`: `held_text()` equals the exact copy from Global Constraints.
- [ ] **Step 2: Run** `cargo test -p omnihand-tray` (crate name per `apps/tray/Cargo.toml`) → FAIL.
- [ ] **Step 3: Implement** the menu, commands, window section and shortcut.
- [ ] **Step 4: Run** → PASS; global gate; `cargo tauri build --debug` (or the repo's documented tray build) succeeds on Windows.
- [ ] **Step 5: Manual check on Windows:** copy `k7#Qp!2xLm9vR` in Edge on a normal page. Expect the notification, then the tray item; clicking it sends the text to the Mac. Copying a URL in Edge syncs normally. Ctrl+Alt+P pauses for 60 s.
- [ ] **Step 6: Commit**

```bash
git commit -am "feat(2f): tray and window for held copies, 60 s pause, excluded apps"
```

---

### Task 7: Docs, release notes, live checks, PR

**Files:**
- Modify: `README.md` (section "What omnihand treats as a password"), `SECURITY.md`, `docs/release-notes/` (new `v0.2.0.md` draft, or the repo's next-version convention), spec status line + §8 results, `docs/superpowers/specs/2026-12-01-omnihand-design.md` §6.1 (2f done)

- [ ] **Step 1: README section:**
  - **Caught:** OS-marked copies (Chrome, Brave, Opera and other Chromium browsers, Firefox, desktop password managers); password apps on Windows and macOS; Edge's password page; random-looking copies from a browser; known keys (GitHub, GitLab, OpenAI, AWS, Slack, JWT, private keys).
  - **Not caught:** passwords you chose yourself, copied from a browser extension (1Password, Bitwarden …), because extensions cannot mark copies; omnihand commented on w3c/clipboard-apis#154.
  - **What to do:** use autofill, copy from the desktop app instead of the extension, Pause 60 s (Ctrl+Alt+P / ⌘⌥P), Exclude this app.
  - Keep it plain and short.
- [ ] **Step 2:** SECURITY.md threat model gets the same caught / not caught lines. Add release notes.
- [ ] **Step 3: Owner live checks** (spec §6 and §8), with fake data only:
  - Edge password page copy held back with passwords off.
  - Mac: Firefox `about:logins` and Safari password copy.
  - A generated password from a browser on the Mac is held back.
  - Normal copies still sync both ways.
  - Record the results in spec §8.
- [ ] **Step 4:** Push the branch and open the PR (body with no Claude lines). Wait for CI on Windows, macOS and Ubuntu, rerunning a macOS job that timed out. Then a Codex review. Merge after the owner's OK.

```bash
git commit -am "docs(2f): what omnihand treats as a password; release notes"
git push -u origin 2f-password-detection
```
