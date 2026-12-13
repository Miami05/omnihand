# 2f — Password detection beyond markers: Design

**Owner:** Miami05 · **Date:** 2026-12-08 · **Status:** approved by owner 2026-12-08; in progress (docs written, owner live checks open)
**Roadmap:** spec `2026-12-01-omnihand-design.md` §6.1 (2f). Builds on 2b (markers),
2b.1 (macOS password apps), 2e (optional password sync, receiver marks + 30 s wipe),
2d.3 (tray "Password not sent" notice).

## 1. Intent

omnihand promises that passwords stay on the device unless the user switches
*Also sync passwords* on, on both devices. Today that holds only for copies that
carry an OS marker or (macOS) come from a known password app. Copies from
**Microsoft Edge's password page** (no marker, tested 2026-12-04) and from
**password-manager browser extensions** (cannot set markers at all) are synced as
plain text. 2f closes as much of that gap as possible without slowing the
computer or asking for scary permissions, and says honestly what cannot be closed.

Success: on Windows and macOS, a password copied from Edge's password page or a
desktop password manager never reaches the other device with passwords off; most
generated passwords copied from a browser (incl. extensions) are held back; a
false alarm costs the user one click; nothing normal is blocked outside browsers.

## 2. Findings this design rests on (2026-12-08)

- **Chromium** (Playwright Chromium 149 ≈ Chrome/Brave/Opera/Vivaldi/Helium):
  password-manager copy carries `CanIncludeInClipboardHistory = 0` and
  `CanUploadToCloudClipboard = 0` → already held back today (verified live: did not
  reach the Mac).
- **Edge** Wallet password page: plain text, no marker (owner test 2026-12-04).
- **Firefox ≥ 94**: reported to mark `about:logins` copies; **Safari**: unknown.
  Owner tests both on the Mac during 2f (§8).
- **Browser extensions** (1Password, Bitwarden, …) cannot attach OS markers; the
  web clipboard API has no sensitive flag (w3c/clipboard-apis#154, still open;
  omnihand commented 2026-12-08). If browsers ship it, they will map it to the same
  OS markers omnihand already reads — nothing to build for that.
- Established tools (CopyQ, Ditto, Maccy, Klipper, Windows clipboard history) use
  markers + per-app ignore lists + pause; none reliably detects unmarked passwords.
- **Do not** use Windows UI Automation on browsers (puts Chromium into a sticky
  accessibility mode that can lag the desktop) or macOS Screen Recording /
  Accessibility permissions.

## 3. Goals / non-goals / anti-goals

**Goals**
1. Windows: know which program a copy was made in (like macOS already does).
2. A built-in list of password apps on Windows and macOS, plus the user's own list.
3. Edge's password page recognised (program + window title).
4. In browsers only: a "looks like a password" check, and known secret-key formats
   everywhere; held-back items can be sent as normal text with one click (owner: A).
5. Pause for 60 s from the tray and a global shortcut; "Exclude this app".
6. README / SECURITY: what is caught, what is not, and what the user should do.

**Non-goals**
- Catching user-chosen passwords or passphrases copied from browser extensions.
- Linux (marker `x-kde-passwordManagerHint` comes with Phase 3).
- A browser extension, UI Automation, Screen Recording, clearing Win+V history.
- A global (non-browser) look-check ("strict mode") — maybe later.

**Anti-goals (failure even if it works)**
- Normal copies outside browsers held back (IDE, terminal, Office, file paths).
- Any password text shown in a notification, the tray, the window or a log.
- Held-back text written to disk.
- The 2e consent rule weakened: a device with passwords off never receives a clip
  marked as a password.

## 4. Approaches considered

| Approach | Trade-off | Decision |
|---|---|---|
| A. Markers only (status quo) | zero false alarms; Edge + extensions leak | rejected |
| B. Markers + app identity + Edge title + browser-only look-check + user list + pause | catches labelled, password apps, Edge page, generated passwords; misses chosen passwords from extensions | **chosen** |
| C. B + UI Automation / Screen Recording to read browser URLs | finds the page exactly; desktop lag risk, scary permissions | rejected |
| D. B + own browser extension (native messaging) | install friction; still cannot see other extensions' popups | rejected for now |

Held-back look-check button: **A — "Not a password, send it" sends it as normal
text** (owner, 2026-12-08). B (send marked as password) was rejected because it
cannot work when the other device has passwords off, and it would bypass the 2e
consent rule.

## 5. Design

### 5.1 Verdicts
Every local copy gets exactly one verdict, decided **before the text is read**
where possible (markers, app), otherwise right after:

| Verdict | Sources | Passwords off (either side) | Passwords on (both sides) |
|---|---|---|---|
| **Sensitive** | OS marker; built-in or user password app; Edge password page | held back, notice "Password not sent" (as today) | sent marked as password (as 2e) |
| **Suspect** | look-check in a browser; known secret-key format anywhere | held back, notice "Held back: looks like a password", button **Send as normal text** | sent marked as password (safe default) |
| **Ignored** | app on the user's ignore list; Pause active | never sent, no notification; tray/window shows "Skipped (ignored app)" / "Paused" | same |
| **Normal** | everything else | sent | sent |

### 5.2 App identity
- **Windows (new):** `GetForegroundWindow` → `GetWindowThreadProcessId` →
  `QueryFullProcessImageNameW` → lower-case exe name; `GetClipboardOwner` as a
  secondary hint when non-null. Window title (`GetWindowTextW`) is read **only** when
  the exe is a browser (for the Edge check) — never UI Automation.
- **macOS (exists):** `lsappinfo` front app; add `org.nspasteboard.source` when present.
- Lookup failure: same rule as macOS today (fail closed → Sensitive), rate-limited.

### 5.3 Built-in lists (data, easy to extend)
- **Password apps:** Windows exe names and macOS bundle ids for KeePass, KeePassXC,
  Bitwarden, 1Password, Enpass, Proton Pass, Strongbox (mac), Apple Passwords,
  Keychain Access, plus the five existing macOS ids. *(Exact exe names / bundle ids
  verified by the builder.)*
- **Extra macOS marker types:** `de.petermaurer.TransientPasteboardType`,
  `com.typeit4me.clipping`, `Pasteboard generator type`,
  `application/x-nspasteboard-concealed-type`.
- **Browsers:** chrome, msedge, brave, opera, vivaldi, firefox, helium, arc (Windows
  exe) and the matching macOS bundle ids incl. Safari.

### 5.4 Edge password page
Sensitive when the exe is `msedge.exe` **and** the window title starts with
`Settings - ` / `Einstellungen - `. Captured 2026-12-08: the password page
(`edge://wallet/passwords` redirects to `edge://settings/autofill/passwords`) has only
the generic settings title, so every Edge settings page counts (copies there are rare).

### 5.5 Look-check (browsers only) and known keys (everywhere)
Pure, platform-neutral function, unit-tested with a table of examples.
1. **Allow list → Normal:** contains whitespace or a line break; URL; email; only
   digits/separators; date; UUID; hex 7–64 chars; file path; semver (`v1.2.3-rc1`);
   IBAN; common parcel tracking numbers.
2. **Known secret keys → Suspect (any app):** `ghp_`/`gho_`/`github_pat_`, `glpat-`,
   `sk-` (OpenAI-style length), `AKIA` + 16, `xox[abprs]-`, JWT (`eyJ…` with two
   dots), `-----BEGIN … PRIVATE KEY-----`.
3. **Browser copy → Suspect if:** one token, 8–64 chars, ≥ 3 character classes,
   Shannon entropy ≥ 2.7 bits/char (was 3.0; PR #16) and ≥ 32 bits total.
   Generated passphrases and Apple's 6-6-6 shape are Suspect before the allow list.
   Measured on 4,000 random passwords per length (PR #16): at most 1 % pass as
   Normal at 12 chars or with symbols, at most 0.5 % at 14-20 chars
   (`each_password_length_is_almost_always_suspect`). Known gaps: passwords under
   about 11 chars, passwords with only two character kinds, and all-lower-case
   word phrases without a number.
Thresholds are starting values; the builder tunes them against the example table,
which must include the false-alarm cases from the research (voucher codes, UUIDs,
Git SHAs, tracking numbers, IBANs, camelCase identifiers, German nouns).

### 5.6 Held-back item and "Send as normal text"
- Only the **latest** Suspect item is kept, **in memory only**, for 2 minutes, then
  dropped. Never logged, never on disk.
- Tray menu and window: "Held back: 1 copy (looks like a password) — Send as normal
  text". The OS notification only points to the tray (desktop notifications cannot
  reliably carry buttons). No text or preview is shown anywhere.
- Clicking sends it as a normal clip (no password flag, no wipe), then drops it.

### 5.7 Ignore list, Exclude this app, Pause 60 s
- Per-device config: `ignore_apps` (exe names / bundle ids). Window section
  "Never sync copies from…" with remove buttons.
- **Exclude this app:** offered for the app of the **last copy** (the tray itself is
  in front when clicked), e.g. "Exclude Notepad++".
- **Pause 60 s:** tray item + global shortcut (default Ctrl+Shift+Alt+P / ⌘⇧⌥P, changed from Ctrl+Alt+P because AltGr is Ctrl+Alt on German layouts and ⌘⌥P is Finder's; if taken,
  the window says so). Existing Pause stays as the indefinite pause.

### 5.8 Wire and receiver
No protocol change: Suspect items sent with passwords on use the existing password
frame; "Send as normal text" uses the normal frame. Receiver marking + 30 s wipe
(2e) stay as they are.

### 5.9 Docs
README section "What omnihand treats as a password" (caught / not caught / what to
do: autofill, desktop app instead of extension, Pause 60 s, Exclude this app);
SECURITY.md updated; release notes.

## 6. Testing
- Unit: look-check/allow-list/key table; title matching; list lookups; verdict
  table §5.1 incl. both password settings.
- Engine with fake clipboard + fake app source: Suspect held/sent, Send as normal
  text, 2-minute expiry, Ignored, Pause 60 s expiry.
- Windows live (owner PC): Edge password page copy held back; KeePass/Bitwarden
  desktop if installed; normal Edge copies (sentence, URL) still sync.
- macOS live (owner Mac): Firefox `about:logins` and Safari password copies; one
  generated password from a browser; normal copies.

## 7. Decided vs left to the builder
**Decided by owner:** full scope incl. extras (3–4 weeks); held-back button = send as
normal text (A); browsers-only look-check; no UIA / Screen Recording.
**Builder's calls (correctable):** Suspect + passwords on → sent marked as
password; 2-minute memory-only hold of the latest item; no notification for
Ignored; shortcut Ctrl+Shift+Alt+P / ⌘⇧⌥P; fail closed on app lookup errors; known keys
are Suspect (not Sensitive) so a false match can still be sent.
**Left to the builder:** exact exe names/bundle ids, Edge titles, thresholds,
module layout, config format details.

### 7.1 Builder-check answers (builder's calls, correctable)
1. **Where the verdict lives:** core-clip gets a `Verdict` enum (`Normal`,
   `Sensitive`, `Suspect`, `Ignored`) and `Clipboard::classify(&text, app)` with a
   default that maps `is_sensitive()` → Sensitive/Normal, so existing fakes keep
   compiling; core-app supplies the real classifier (lists, look-check, ignore list,
   pause). App info travels as `Option<SourceApp { id, is_browser }>`.
2. **Sync-loop interplay:** a Suspect copy goes through the same "confirm on a
   second look" delay as every copy. A held Suspect item is recorded like a held
   password, so copying it again re-arms it. **Send as normal text** sends through
   a path that bypasses `was_secret`/`LoopGuard` re-flagging for that one text.
3. **Pause 60 s** reuses the existing Pause (nothing sent *or applied*, reseed
   after) with a timer that ends it; the indefinite Pause is unchanged. **Ignored
   apps** affect sending only; received clips are applied as usual.
4. **Windows app identity:** the foreground window's process wins;
   `GetClipboardOwner` is used only when the foreground lookup fails. **Windows
   lookup failure = "unknown app"** (not a password app, not a browser), so only
   markers and known keys apply. It does **not** fail closed, because UAC, the lock
   screen and elevated processes would otherwise hold back every copy. macOS keeps
   its current fail-closed rule (`lsappinfo` failures are rare there).
5. **`ignore_apps`** lives in the per-device config (`core-app/src/config.rs`);
   Status exposes `last_copy_app` (exe name / bundle id, never text) for *Exclude
   this app*.
6. **Held item:** the engine keeps the latest Suspect text in memory (2 min);
   `EngineHandle::send_held()`; Status gets `held_suspect: Option<{app, since}>`.
   Notification text is distinct: "Held back: looks like a password — open omnihand
   to send it".
7. **Global shortcut:** `tauri-plugin-global-shortcut` is an acceptable new
   dependency. If registration fails, the tray item still works and the window
   says the shortcut is taken. No custom shortcut in 2f.
8. **macOS browser test:** matching the front app's main bundle id (what
   `lsappinfo front` returns) is enough; helper processes are not front apps.

## 8. Owner checks during 2f
Mac: Firefox and Safari fake-password copy (`example.com` / `test` /
`Test-Pass-123!`) — does it reach the PC? Results go into this doc and decide
whether Firefox/Safari need anything beyond the existing markers.

### Results (13.12.2026, PR #16, merged as b6e8478)
Mac (PR build 37ddc79), all 9 checks passed:
- 1-2 Firefox `about:logins` and Safari/Passwords copy: not sent (marker or
  password app). Run with fake texts, not a real saved login.
- 3 Safari-suggested password (6-6-6): held back; "Send" sends it as normal text.
- 4 Normal copies (link, sentence, `Rechnung_2026-12.pdf`, `iPhone16Pro`,
  `Jane.Doe@GitHub.com`): synced.
- 5 Cmd+Shift+Option+P: pauses 60 s with a countdown.
- 6 Held copy while paused: Send disabled. Checked in the tray menu, not in the
  window.
- 7-8 ChatGPT Copy button (website in Chrome, and the ChatGPT app): arrives on
  the PC. ChatGPT itself drops the line breaks in code blocks (CodeMirror),
  before omnihand reads the clipboard. An earlier "did not work" was a click
  that never changed the Mac clipboard.
- 9 Copy button on a GitHub code block: arrives on the PC.
Firefox and Safari need nothing beyond the existing markers and app list.

Found during the test and fixed in PR #16: a restarted device was refused as
"busy" for about 30 s (until QUIC's idle timeout). Now its new connection
replaces the old session at once. Live recheck passed (PC on 37ddc79, Mac on
main b6e8478): Mac app quit and restarted at 01:30:39 (twice) and 01:48:54,
syncing again after 1-2 s with no "busy" refusals (before: about 30 s and
27-28 refusals).

PC (Windows, build 37ddc79), all passed:
- AltGr+P (Ctrl+Alt+P) does not pause: the tray stays "Syncing with ...".
- Ctrl+Shift+Alt+P pauses: tray "Paused", menu counts down live
  ("49 s left", then "48 s left").
- A random 19-char value copied in Edge's settings window
  (`edge://settings/autofill/passwords`), with another window brought to the
  front right after the copy: never reached the Mac (Mac clipboard counter
  unchanged). Control: a normal PC copy right after did arrive.
