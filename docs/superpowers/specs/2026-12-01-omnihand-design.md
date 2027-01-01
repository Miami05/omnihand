# omnihand — Design

*Formerly "clipmesh"; renamed to omnihand in v0.1.1 (2026-12-07).*
**Owner:** Miami05 (solo) · **Date:** 2026-12-01 · **Status:** approved; Phase 2 built, v0.1.1 alpha released (2026-12-07); roadmap additions 2026-12-08 (§6.1–6.4)

## 1. Intent — why this exists

One open-source, end-to-end encrypted "continuity" layer that makes Windows,
macOS, iPhone, Android (and later Linux) work together the way Apple devices
work with each other: copy on one device, paste on another; drop files
between them; later mirror screens and use a tablet as an extra display.

Why now: Intel Unison is dead, Microsoft Phone Link has no iPhone clipboard,
Google's universal clipboard is Android-only, and Apple's EU DMA iPhone
clipboard API (expected late 2027 / early 2028) will open the last gap. No
open tool covers all platforms well.

The owner's daily setup is **Windows PC + iPhone**; he also has a Mac and an
Android phone. Success = his own daily setup works without thinking about it,
then other people use it.

## 2. Goals / non-goals / anti-goals

**Goals**
- Clipboard sync (text, then images) across Windows, macOS, iPhone, Android.
- File drop between all of them.
- Later: searchable history, Linux, screen mirroring, extra display,
  automatic iPhone sync via Apple's EU API.
- Fully open source; works with zero accounts and zero cloud by default.

**Non-goals (for now)**
- AI in the core. The core (sync, pairing, crypto, files) stays AI-free, also
  because NLnet Restack excludes AI. AI is only an optional add-on, off by
  default (§6.4).
- A Siri replacement on the Side Button (Apple allows that only in Japan).
  omnihand offers actions that the Action Button, Back Tap, Shortcuts and
  Siri can call (§6.3), and an optional AI add-on (§6.4).

*Shared mouse/keyboard was a non-goal here until 2026-12-04; it is now on the
roadmap (§6.2).*
- Reverse-engineering Apple protocols (AWDL, iCloud Universal Clipboard).

**Anti-goals — failure even if it "works"**
- Clipboard content readable by any server, including ours.
- Passwords from password managers leaving the device without the owner's explicit opt-in (2e: `--with-passwords` on BOTH devices; received passwords are excluded from clipboard history and cleared after 30 s; they never enter omnihand history in Phase 12).
- Tricks that get the app banned from App Store / Play Store
  (background-audio hacks, AccessibilityService clipboard spying).
- Built on employer time/equipment in a way that clouds ownership.

## 3. Constraints

- Solo developer, part-time (~10 h/week). Phases must each end in something
  working and demo-able.
- iOS can only be built on the Mac. iPhone apps cannot read the clipboard in
  the background today → sending from iPhone needs one tap (Action Button /
  Back Tap / Share) until Apple's EU API ships.
- Android 10+ blocks background clipboard reads for normal apps → Quick
  Settings tile / Share target.
- Windows dev machine has no admin rights → Rust GNU toolchain + WinLibs for
  local dev; release builds (MSVC) are produced by GitHub Actions CI.
- License: MIT OR Apache-2.0 (required for NLnet-style grants; keeps
  GPL AirPlay code out of the core — if ever used, as a separate process).

## 4. Approaches considered

| Approach | Trade-off | Decision |
|---|---|---|
| **A. Rust shared core + thin native shells** (Tauri on desktop, Swift on iOS, Kotlin on Android, via UniFFI) | One implementation of crypto/network; native OS hooks everywhere; must learn Rust + Swift + Kotlin over time | **Chosen** |
| B. Go core (gomobile) | Easier language; weak mobile FFI, no async to Swift/Kotlin, CGO pain | Rejected |
| C. Flutter / web-wrapper everywhere | One UI codebase; cannot reach clipboard/keyboard/share extensions natively | Rejected — breaks "native" goal |

## 5. Architecture (decided)

```
            ┌───────────── Rust core (crates/) ─────────────┐
            │ core-net    iroh QUIC: LAN (mDNS) → hole-punch  │
            │             → relay fallback (self-hostable)    │
            │ core-crypto pairing (6-digit code, SPAKE2),     │
            │             per-device keys, revocation         │
            │ core-clip   clip model, dedupe, privacy filter  │
            │ core-store  SQLite history (encrypted)  [Ph.12] │
            └──────┬──────────────┬──────────────┬────────────┘
                   │              │              │ UniFFI (one façade crate)
   Windows: Win32 clipboard   macOS: NSPasteboard   iOS: Swift app      Android: Kotlin app
   listener (Rust)            polling (Rust)        + keyboard ext.     + QS tile, share
   └── Tauri tray app ──────┘                      + App Intent        target
```

Privacy filter (day 1): skip clips flagged by password managers —
Windows `ExcludeClipboardContentFromMonitorProcessing` / `CanUploadToCloudClipboard=0`,
macOS `org.nspasteboard.ConcealedType` / `TransientType`,
Android `EXTRA_IS_SENSITIVE`, Linux `x-kde-passwordManagerHint`.

## 6. Phases

| # | Phase | Done when | Est. |
|---|---|---|---|
| 0 | Setup: repo, licence, Rust on Windows + Mac, CI skeleton | empty workspace builds on both machines and in CI | 1–2 wk |
| 1 | First connection: two CLI programs, text over iroh, same Wi-Fi | a line typed on Windows appears on the Mac | 3–4 wk |
| 2 | Desktop clipboard: background watcher both sides, 6-digit pairing, privacy filter, Tauri tray | Ctrl+C on Windows → Cmd+V on Mac. **Release v0.1 alpha** | 4–6 wk |
| 2f–2i | v0.1.x follow-ups, see §6.1 | each one ships as a small update | 1–2 wk each |
| 3 | Linux: clipboard on X11 and Wayland (wl-clipboard-rs, GNOME extension where needed), password marker `x-kde-passwordManagerHint`, tray app (webkit2gtk), packages | Linux joins the mesh as the third desktop | 4–6 wk |
| 4 | iPhone: Swift app over UniFFI, QR pairing, receive clips, keyboard ext. paste, send via App Intents (Action Button, Back Tap, Control Center, Lock Screen, Shortcuts, Siri phrases EN/DE; Siri never required), share sheet (§6.3) | Windows ↔ iPhone works both ways | 6–8 wk |
| 5 | Android: Kotlin app over the same UniFFI bridge, QR pairing, Quick Settings tile, share target, home-screen shortcuts | Android joins the mesh | 4–6 wk |
| 6a | AI bridge: AI assistants on paired devices exchange messages over omnihand's encrypted link, through a local MCP server (§6.5) | an assistant on the PC asks the one on the Mac to run a check and gets the answer back | 2–3 wk |
| 6 | Bring your own AI: optional add-on, open model on the user's own devices, automatic model choice, "use my strongest device" (§6.4) | Action Button → own Mac answers → answer on the phone and the PC clipboard | 3–4 wk |
| 7 | File drop: photos/files/folders between all devices | file sent Windows → iPhone → Mac | 3–4 wk |
| 8 | v1.0: signed installers, docs, website, grant application | public v1.0 | 3–4 wk |
| 9 | Send without the app via QR: a web page receives one clip or file (§6.2) | a phone without omnihand sends a photo to the PC | 2–3 wk |
| 10 | Send tab: browser extension opens the current link on the other device (§6.2) | a link opens on the other device with one click | 1–2 wk |
| 11 | Shared mouse & keyboard: pointer across the screen edge, drag files (§6.2) | one mouse and keyboard drive Windows and the Mac | 6–8 wk |
| 12 | Searchable history (encrypted SQLite + full-text search) | find a clip from last week on any device | 3–4 wk |
| 13 | Screen mirroring (desktop↔desktop, Android→PC, iPhone→PC) | phone screen visible on PC | 6–10 wk |
| 14 | Tablet as extra screen (virtual display driver on Windows, macOS virtual display) | iPad/Android tablet extends the PC desktop | 8–12 wk |
| 15 | Automatic iPhone sync via Apple's EU DMA API | EU iPhone syncs with no tap | when Apple ships (≈ late 2027–2028) |

Estimates are rough, at ~10 h/week.

**Agreed order (owner, 2026-12-08):** 2f → 2g → 2h → 3 Linux → 4 iPhone →
5 Android → 6a AI bridge → 6 own AI → 7 files → 8 v1.0 → 9 → 10 → 11 → 12 → 13 → 14 → 15.
*Renumbered 2026-12-08: Linux moved up from 8 to 3, Android to right after the
iPhone (same UniFFI bridge and QR pairing), the extras of §6.2 got their own
numbers. Older plans and release notes use the old numbers. 6a (AI bridge)
added 2026-12-13.*

### 6.1 v0.1.x follow-ups (owner, 2026-12-04)

| # | What | Status |
|---|---|---|
| 2i | **Different networks:** sync works when the devices are on different networks, through the encrypted n0 relay | ✅ **Passed 2026-12-08** with v0.1.1: Mac on a phone hotspot, Windows on home Wi-Fi, copies in both directions |
| 2f | **Browser passwords:** recognise passwords copied from the password managers of Edge, Chrome, Firefox and Safari, and from websites. Spec: `specs/2026-12-08-2f-password-detection-design.md`; plan: `plans/2026-12-08-2f-password-detection.md` | **in progress** (branch `2f-password-detection`; docs written, owner live checks open) |
| 2g | **Several devices at once:** more than one paired device in a live session (today a third device waits) | **built** on branch `2g-several-devices`; release target v0.3.0; owner live checks open |
| 2h | **Images** in the clipboard | after 2g |

### 6.2 Later additions (owner, 2026-12-04)

- **QR pairing** for phones (Phase 4 iPhone, Phase 5 Android): the desktop
  shows a QR code with its device id and a one-time secret, and the phone
  scans it. Between computers the 6-digit code stays. The one-time code
  confirmation is kept everywhere: no pairing without the user confirming it.
- **Send without the app, via QR** (Phase 9, after file drop): a device without omnihand
  scans a QR and a web page receives one clip or file, end-to-end encrypted.
- **Send tab:** a browser extension opens the current link on the other
  device. Small; Phase 10.
- **Shared mouse & keyboard:** move the pointer across the screen edge to the
  other computer (Universal-Control style), Phase 11; drag files across using
  the Phase 7 file drop.
  Moving running windows between operating systems is not possible, so
  Phase 13 mirroring covers that need.

### 6.3 Siri, Shortcuts and AI assistants (owner, 2026-12-08)

Why it fits: on the iPhone, sending always needs one action (§3), and voice
assistants are now where people start such actions. omnihand does not replace
Siri (§2); it offers a few **App Intents** that every trigger can call. Siri is
never required: the Action Button, Back Tap and Lock Screen reach the same
actions.

**Phase 4 intents:**
- **Send clipboard** to a paired device (default: the last one used).
- **Get latest clip** from a paired device, returned as text so other actions
  can use it.
- **Send text** given as a parameter (from Shortcuts or a share sheet).

**Where they show up:** Siri by voice ("Send my clipboard with omnihand"),
the Shortcuts app, the Action Button, Back Tap (Settings → Accessibility →
Touch), a Control Center / Lock Screen control, and widgets.

**"Send a clip to your AI":** without any AI in omnihand, Shortcuts already chains
intents: *Get latest clip* → *Ask ChatGPT* / *Ask Claude* / Gemini → *Send
text* back to the PC. A copy on the PC can then be answered on the iPhone,
and the answer comes back to the PC clipboard. We document ready-made
shortcuts for this. omnihand's own optional AI is §6.4.

**Design rules from the state of Siri in late 2026** (owner's research; Apple
details change often, so check them again when Phase 4 starts):
- **Do not depend on the new LLM "Siri AI".** On EU iPhones it is held back
  by the DMA dispute, German is not a supported language yet, it needs recent
  iPhones, and free cloud use is limited. Every intent must work with
  **Classic Siri, Shortcuts and the hardware buttons**, with no Apple
  Intelligence needed.
- **Intents run on the device.** They talk to the paired PC over omnihand's
  own end-to-end encrypted connection, so they need no cloud and use no Siri
  cloud quota. Text never goes to Apple or an AI provider unless the user
  chains one in.
- **Short spoken phrases.** Classic Siri is turn-based and cuts users off,
  so phrases stay short and fixed. Add a Vocal Shortcut hint in the docs.
- **App Skills / Siri AI app control** (multi-step actions, App Store from
  spring 2027) is a later extra once it is available in the EU, not a
  requirement for Phase 4.
- **Password rule stays:** an intent never sends a clip that iOS or a
  password manager marks as sensitive unless *Also sync passwords* is on on
  both devices.

**The phone as a control and paste point (owner, 2026-12-13).** With 2g a
phone is one more device in the user's group, so Phase 4 (iPhone) and Phase 5
(Android) also cover:
- **Paste anywhere on the phone:** the omnihand keyboard pastes the latest
  copy from any of the user's devices into any app or web page.
- **Send from any app or the browser** through the share sheet / share target.
- **Control from the phone:** see the device list and who is syncing, pause
  and resume, "Send clipboard to <device>", and the per-device switches of 2g
  ("Receives my copies automatically", "Also receives my passwords").
- A device **without** omnihand still uses the QR web page (Phase 9).

### 6.4 Bring your own AI — Phase 6 (owner, 2026-12-08)

An optional AI add-on: off by default, outside the core, the same for every
user, and with **no server run by the project**. Each user's AI runs on that
user's own devices.

- **Model:** an open-weight model (e.g. Qwen, Llama, Gemma or Mistral class),
  downloaded once when the user switches AI on, then used offline. Runtime:
  llama.cpp, or MLX on Apple silicon (Ollama / LM Studio can be used as
  existing backends).
- **On a computer:** runs locally. Reference machine: the owner's **M3 Mac,
  16 GB** → 7–8B models at 4-bit (~5 GB), roughly 20–30 tokens/s. 8 GB
  machines get a 3–4B model.
- **On the iPhone:** two modes. (1) Ask your own computer: the question goes
  over omnihand's end-to-end encrypted link to the user's computer, which
  answers; this works away from home through the relay, and the computer must
  be awake. (2) A small on-device model (1–3B) for short jobs, offline.
  Android (Phase 5) works the same way.
- **Triggers:** the Phase 4 App Intents (§6.3), e.g. a new *Ask AI about this
  clip* intent on the Action Button: PC clip → own model → answer on the
  iPhone and copied to the PC clipboard. No Siri needed.
- **Rules:** never a shared server, and never one user's AI serving other
  users (privacy, cost, liability). Text never leaves the user's devices.
  Passwords and other sensitive clips are never given to the AI. Model
  licences are checked before a model is offered.
- **ChatGPT / Claude / Gemini** stay available through Shortcuts (§6.3) for
  harder questions.

**Automatic model choice (owner, 2026-12-08).** When the user switches AI on,
omnihand checks the device itself and picks the model; the user never has to
know model sizes.

- **What is read:** total memory, graphics card and its memory (Windows,
  Linux), Apple silicon unified memory (Mac), device memory (iPhone), and free
  disk space. Laptops on battery get a warning before heavy use.
- **Starting tiers** (4-bit models; checked again when built, models change):

| Device | Memory | Model |
|---|---|---|
| iPhone | 6 GB | ask a computer (or a tiny 1B model) |
| iPhone | 8 GB (15 Pro, 16) | 3B |
| iPhone | 12 GB | 3–4B |
| Mac (Apple silicon) | 8 GB | 3–4B |
| Mac (Apple silicon) | 16 GB | 7–8B |
| Mac (Apple silicon) | 24–32 GB | 14B |
| Mac (Apple silicon) | 64 GB+ | 30B+ |
| Windows / Linux | GPU 8 GB | 7–8B |
| Windows / Linux | GPU 12 GB | 14B |
| Windows / Linux | GPU 24 GB | 30B |
| Windows / Linux | no usable GPU | small model on the CPU, or ask a stronger device |

- **Speed test:** after the download, a short test measures the real speed;
  if it is too slow to feel like a chat, omnihand steps down one tier.
- **Use my strongest device:** a device that is too weak (or has no space)
  sends its questions to the strongest paired device that has AI on, over
  the end-to-end encrypted link. Only the user's own paired devices, never
  someone else's.
- **Disk check first:** nothing is downloaded when there is not enough space;
  omnihand says how much is needed.
- **User override:** a bigger or smaller model, or "always ask my <device>".

### 6.5 AI bridge between devices — Phase 6a (owner, 2026-12-13)

AI assistants on the user's paired devices talk to each other over omnihand,
with no cloud service and no account. Idea from the 2f live test, where a
Claude session on the PC and one on the Mac had to pass reports through the
owner by copy and paste.

- **How:** omnihand ships a small local **MCP server**, the standard way AI
  tools get extra tools. Any assistant that supports MCP can use it (Claude
  Code, Codex, ChatGPT desktop and others); no assistant is built in.
- **Tools (first cut):** `list_devices`, `send_to_device(device, text)` and
  `read_messages()`. Messages travel as a new message kind on the existing
  end-to-end encrypted link, next to clipboard text.
- **Example:** the assistant on the PC asks the one on the Mac "run test 3
  and report"; the answer comes back the same way, whichever assistant each
  side uses.
- **Security (an assistant that takes requests from another device is close
  to remote control of that computer):**
  - paired devices only, and off by default: switched on per device;
  - incoming messages are **information, never commands**: the receiving
    assistant shows the user what was asked, and its own permission rules
    still apply (so a manipulated web page on one device cannot steer the
    assistant on another);
  - a visible log in the omnihand window of what was sent and received;
  - passwords and other sensitive clips are never passed to the bridge.
- **Relation to §6.4:** the bridge is the transport; "Bring your own AI"
  later uses the same link to ask the strongest device.

## 7. Repo layout (Phase 0)

```
omnihand/
  Cargo.toml            # workspace
  crates/core-net, core-crypto, core-clip, clipd (CLI/daemon)
  apps/tray (Tauri, Ph.2)  apps/ios (Ph.4)  apps/android (Ph.5)
  docs/  .github/workflows/ci.yml
  LICENSE-MIT  LICENSE-APACHE  README.md  SECURITY.md
```

## 8. Decided vs. left to the builder

**Decided by owner:** all phases (16 since 2026-12-08) including the add-ons; Windows + iPhone is
the target pair; open source on GitHub `Miami05`; solo; work on both the
Windows laptop and the Mac.

**Builder's calls (correctable):** working name `omnihand`; repo private
until Phase 2 works, then public; MIT/Apache-2.0; Mac before iPhone (desktop
pair proves the core first); GNU toolchain locally, MSVC in CI; iroh for
transport; Tauri for desktop UI.

**Left to the builder:** crate internals, wire message format, test strategy
per phase (defined in each phase's plan).
