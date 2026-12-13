# omnihand

[![CI](https://github.com/Miami05/omnihand/actions/workflows/ci.yml/badge.svg)](https://github.com/Miami05/omnihand/actions/workflows/ci.yml)

**Copy on one computer, paste on the other.** omnihand keeps the clipboard of your Windows PC and
your Mac in sync. It is open source and end-to-end encrypted, needs no account, and uses no cloud
that could read what you copy.

*Formerly **clipmesh**. Renamed in v0.1.1, because several other projects already use that name.*

**Status: v0.1 alpha.** Text syncs between two paired computers (Windows ↔ macOS). This is
Phase 2 of a [16-phase roadmap](docs/superpowers/specs/2026-12-01-omnihand-design.md) toward full
continuity across Windows, macOS, iPhone and Android: files, then screens.

## Install

Download the installer from the [latest release](https://github.com/Miami05/omnihand/releases):

| System | File |
|---|---|
| Windows 10/11 (64-bit) | `omnihand_0.1.1_x64-setup.exe` (installs for your user, no admin needed) |
| macOS 11 or later (Apple silicon and Intel) | `omnihand_0.1.1_universal.dmg` |

The builds are **not signed** yet, so both systems warn once:

- **Windows:** "Windows protected your PC" → click **More info** → **Run anyway**.
- **macOS:** open the `.dmg` and drag **omnihand** into **Applications**, then start it. When macOS
  says it cannot check the app, open **System Settings → Privacy & Security**, scroll down to
  *"omnihand" was blocked…*, and click **Open Anyway**.

You can check the download against `SHA256SUMS.txt` in the release:
`certutil -hashfile omnihand_0.1.1_x64-setup.exe SHA256` (Windows) or
`shasum -a 256 omnihand_0.1.1_universal.dmg` (macOS).

## Use

1. Start omnihand on both computers. It lives in the tray (Windows) or the menu bar (macOS). The
   icon is **green** while syncing and grey otherwise.
2. **Pair once:** on one computer choose **Pair a new device… → Show code**. On the other, choose
   **Pair a new device… → Enter code** and type the 6 digits. On different networks, also type the
   connection code shown with the digits.
3. Copy on one computer and paste on the other. Paired computers find each other by themselves
   from then on, at home or through an encrypted relay when they are apart.

The menu shows each paired device (connected, nearby or not nearby), and has:
- **Pause** and **Pause 60 s:** nothing is sent or received. Copies made while paused stay on that
  computer. Pause 60 s ends by itself.
- **Also sync passwords:** off by default. Passwords from a password manager are sent only when
  this is on on **both** computers. The receiving computer keeps them out of clipboard history and
  clears them after 30 seconds, and also on Quit, logout and sleep.
- **Start at login** and **Quit**.

## What omnihand treats as a password

With *Also sync passwords* off, a copy that looks like a password stays on the computer where you
made it.

**Caught**
- Copies that carry a password marker: desktop password managers, and the browsers that set one
  (Chrome and other Chromium browsers such as Brave and Opera). Firefox is reported to mark the copies from its password page; this is still being checked.
- Copies made in a password app: KeePass, KeePassXC, Bitwarden, 1Password, Enpass and Proton Pass
  on Windows; on macOS also Apple Passwords, Keychain Access and Strongbox.
- The password page of Edge on Windows (every Edge settings page counts).
- A random-looking copy from a browser: one word of 8 to 64 characters that mixes letters,
  digits and symbols, like a generated password.
- Known keys, from any app: GitHub, GitLab, OpenAI, AWS and Slack keys, JWT tokens and private
  keys.

A copy that only looks like a password (the last two points) is held back, and omnihand tells
you. If it was a false alarm, choose **Send held copy as normal text** in the tray menu or the
window. The
held copy lives in memory only, for 2 minutes, and omnihand never shows it.

**Not caught**
- A password you chose yourself, copied from a browser extension (1Password, Bitwarden and the
  like). Extensions cannot mark their copies, and a password you made up does not look random.
  omnihand commented on [w3c/clipboard-apis#154](https://github.com/w3c/clipboard-apis/issues/154),
  which asks for a standard marker.
- Copies from an app that omnihand does not know and that sets no marker.

**What to do**
- Use autofill instead of copying.
- Copy from the desktop app of your password manager, not from its browser extension.
- Press **Pause 60 s** (tray menu, or **Ctrl+Shift+Alt+P** on Windows, **⌘⇧⌥P** on macOS) before you
  copy a password. Sync resumes by itself after 60 seconds.
- Choose **Exclude** + the app name (for the app of your last copy) in the tray menu to never sync
  copies from that app. The window lists these under *Never sync copies from...* and lets you remove them again.

## Limits

- Passwords you chose yourself and copy from a browser extension are **not** recognised as
  passwords (see [above](#what-omnihand-treats-as-a-password)): use Pause 60 s first.
- One other computer at a time.
- Text only: no images or files yet.
- iPhone only through a Mac (Apple's Universal Clipboard). No iPhone, Android or Linux app yet.
- Each computer announces itself on its local network (device key only, no name), also on public
  Wi-Fi. A setting to turn this off is planned.
- More in the [release notes](docs/release-notes/v0.1.1.md).

## How it works

Each computer has its own key. Pairing checks the 6-digit code with SPAKE2, so the code itself
never crosses the network, and a wrong guess costs one of only 5 tries. After that, the computers
talk over [iroh](https://iroh.computer) (QUIC, encrypted end to end with those keys), directly when
possible or through a relay that only sees encrypted traffic. See [SECURITY.md](SECURITY.md).

## Command line

`clipd` is the same engine without a window:

```sh
cargo build --release -p clipd
# computer A                    # computer B
clipd pair                      clipd pair <6-digit code shown on A>
clipd sync                      clipd sync
clipd devices                   # who is paired / nearby
```

`clipd sync --with-passwords` also syncs passwords (both sides must opt in). Only one omnihand
runs per computer, so `clipd sync` refuses to start while the app runs.

## Build from source

```sh
cargo run --release -p omnihand-tray   # the app
cargo test --workspace                 # all tests
```

On Linux, leave the app out (it needs webkit2gtk; the Linux app is Phase 3):
`cargo test --workspace --exclude omnihand-tray`. Installers are built by
[`release.yml`](.github/workflows/release.yml) on a `v*` tag.

## License

Licensed under either of [Apache License 2.0](LICENSE-APACHE) or [MIT](LICENSE-MIT), at your option.
