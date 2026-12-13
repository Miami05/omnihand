# Security Policy

omnihand handles clipboard contents, which can include sensitive data. Please **do not** open public
issues for security problems.

Report vulnerabilities privately through
[GitHub Security Advisories](https://github.com/Miami05/omnihand/security/advisories/new).
You will get a reply as soon as possible.

omnihand is an **alpha**. It has not had an external security audit.

## How omnihand protects your clipboard

**Device keys.** Each computer creates its own Ed25519 key on first start (`device.key` in the
omnihand config folder). Its public half is the device's identity. Nothing is stored in a cloud
and there is no account.

**Pairing.** One computer shows a 6-digit code and the other types it. The two check the code with
**SPAKE2** (a password-authenticated key exchange): the code never crosses the network, and someone
listening cannot test guesses offline. The showing computer allows at most **5 guesses** per code.
Both computers store each other's key only after both confirmed. A pairing that is cut off half
way is taken back, so it never syncs.

**Sync.** Paired computers connect over [iroh](https://iroh.computer): QUIC with TLS 1.3, where
each side proves it holds its device key. A computer accepts clipboard connections **only from
devices it paired with**. Connections are direct when possible, or go through an iroh relay
server, which forwards encrypted packets it cannot read. By default these are the public relays
run by n0, the iroh maintainers.

**Passwords** are never sent unless *Also sync passwords* is turned on on **both** computers. A
copy counts as a password in these cases:
- The clipboard is marked as one. Password managers mark their copies
  (`ExcludeClipboardContentFromMonitorProcessing` and related formats on Windows, the
  nspasteboard.org types on macOS), and so do Chromium browsers. Firefox is reported to mark copies from its password page; this is not yet confirmed.
- It was copied in a known password app: KeePass, KeePassXC, Bitwarden, 1Password, Enpass,
  Proton Pass (Windows, macOS), Apple Passwords, Keychain Access, Strongbox (macOS). The list is
  built in. *Exclude* in the tray menu goes further for one app: nothing copied there is synced.
- It was copied on Edge's settings pages on Windows, which include the password page (Edge sets no marker
  there).
- It contains a known secret key (GitHub, GitLab, OpenAI, AWS, Slack, JWT, private keys), in any
  app. Such a copy is handled as *suspect*, below.
- It was copied in a browser and looks like a generated password: a single word of 8 to 64
  characters with at least 3 kinds of characters and high randomness. Words, URLs, e-mail
  addresses, UUIDs, Git hashes, dates, file paths and the like count as normal text.

A **suspect** copy (the last two cases) is held back, not thrown away. omnihand keeps only the
latest one, in memory, for 2 minutes. It is never written to disk, logged, or shown in the tray, a
notification or the window; only the app name is reported. The notification says
"Held back: looks like a password". **Send held copy as normal text** sends exactly that held
text, as a normal copy, if it was a false alarm. With *Also sync passwords* on on both computers,
a suspect copy is sent marked as a password, like any other. If omnihand cannot tell which app
copied on macOS, it treats the copy as a password. On Windows an unknown app is not treated as a
password app, so that elevated programs and the lock screen do not hold back every copy; markers
and known keys still apply.

**Pause 60 s** (tray menu, Ctrl+Shift+Alt+P / ⌘⇧⌥P) stops sending and receiving for exactly 60 seconds,
then ends by itself. It never ends a Pause you set by hand.

The receiving computer writes a received password with the same markers, so it stays out of
Windows clipboard history and cloud clipboard. It clears it after 30 seconds if it is still there,
and also on Quit, logout, sleep, and when the session ends.

## What omnihand does not protect against

- **Passwords it does not recognise.** omnihand cannot see inside the browser. A password you
  chose yourself and copy from a **browser extension** (1Password, Bitwarden and the like) cannot
  be marked by the extension and does not look random, so it is synced as normal text, even with
  *Also sync passwords* off, and it is not cleared after 30 seconds. The same goes for copies from
  an unknown app that sets no marker, and for a generated password copied from a browser that
  does not look random enough. Use autofill, copy from the desktop app instead of the extension,
  or press Pause 60 s before copying one. The look-check can also hold back a copy that is not a
  password (a false alarm); you can send it as normal text. omnihand commented on
  [w3c/clipboard-apis#154](https://github.com/w3c/clipboard-apis/issues/154) to ask for a standard
  marker.
- **Anyone or anything already on your computer.** Malware or another program running as you can
  read the clipboard and the omnihand config folder, as on any computer without omnihand. On
  Windows, the config folder (`%APPDATA%\omnihand`) keeps the default permissions of your user
  profile; omnihand does not tighten them further yet. On macOS and Linux it is 0700/0600.
- **A paired device.** It gets everything you copy while connected. Forget a device you no longer
  trust, on both sides.
- **The local network sees that you run omnihand.** Every computer announces its device key (not
  its name) on the local network (mDNS), including public Wi-Fi, so it can be recognised there.
  iroh also publishes the key with the relay it uses to n0's lookup service, so that paired
  devices can find each other from anywhere.
- **Relays see metadata:** which device keys talk to each other, when, and how much, but not the
  contents.
- **Unsigned builds.** v0.1 installers are not code-signed. Download them only from this
  repository's releases and compare them with `SHA256SUMS.txt`.
