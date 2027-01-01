# 2j — Open link on another device (design)

Status: **draft for owner approval**, 2027-01-01. Small slice, built after 2g
is merged. Code references: branch `2g-several-devices` at 82adc20.

## 1. Intent

"Open this in the kitchen": copy a link on one device, choose another device,
and the link opens there in the default browser. The owner wants the devices at
home to feel like one Apple setup, starting with two Windows tablets and a PC.

The roadmap already has this as Phase 10 "Send tab" (browser extension). This
slice moves the part every version needs (send, check, open) forward and puts
the simplest buttons on it. The extension stays in Phase 10 and the iPhone
trigger in Phase 4; both can reuse the channel below.

**Done when:** with a YouTube link copied on the PC, "Open link on ▸ Kitchen"
opens it in the tablet's browser, and the same works from a tablet's window.

## 2. Goals, non-goals, anti-goals

**Goals**
- Tray menu "Open link on ▸ <device>" and an "Open link" button per device in
  the window (small tray menus are hard to use by touch).
- Opens at once, without a question, between the user's own devices.
- Each device can switch off being opened on.
- A clear reason whenever nothing was opened.

**Non-goals**
- Browser extension, iPhone/Siri, full screen, autoplay, media control.
- Waking a sleeping device: it is offline, so it is not offered.
- Keeping a link for an offline device and opening it later.
- Renaming devices inside omnihand (see 4.5).

**Anti-goals (a failure even if it "works")**
- A device that is not marked "my device" opens anything here.
- Anything other than an `http`/`https` link is opened: no files, programs or
  other app links (`file:`, `ms-settings:`, `javascript:` ...).
- A received link passes through a shell or command line.
- Older omnihand versions lose their clipboard session because of this.

## 3. Approaches

- **A. Tray menu + window button, using the copied link (picked by the owner,
  2027-01-01).** Smallest; works with links from every app. Costs one extra
  step: copy first. The window button was added for touch use.
- B. Browser extension now. One click on the open page, but it needs the same
  receiving side plus an extension to build and maintain. Stays in Phase 10.
- C. Only "Send clipboard to". Nothing to build, but someone must paste the
  link on the tablet, which is not "open in the kitchen".

## 4. Design

### 4.1 Sending
- New `LinkCmd::OpenLink` next to `SendTo`: the hub reads the clipboard with
  the same checks (changed meanwhile, ignored app, marked password) and returns
  the text. Nothing is put on the clip channel.
- The text, trimmed, must be exactly one link: `http` or `https`, with a host,
  no user name or password in it, no control characters, at most 2,048 bytes.
  Otherwise: "The clipboard does not hold a web link".
- Works while this device is paused (a deliberate click), like "Send clipboard
  to".
- The copy itself still syncs as usual; this slice does not change that.

### 4.2 Channel
- Own protocol `omnihand/open/1`, built like the mesh channel (`meshchan.rs`):
  one connection, one frame with the link, one answer. A separate protocol
  because v0.2.0 ends a clip session on a frame kind it does not know.
- Answers: `ok` (handed to the browser), `off` (switched off there), `paused`,
  `busy` (limit in 4.3), `bad` (not an allowed link), `failed` (the system
  could not open it).
- A device without the protocol gives an error, shown as: "Could not open it on
  <device>. It may be offline or need a newer omnihand".

### 4.3 Receiving
- Accepted only from devices marked "my device" (`mesh::my_device`, as for
  introductions); anyone else is refused before anything is read.
- The receiver checks the link again with the same function. It never trusts
  the sender's check.
- New setting **"My devices can open links here"** in the window, saved in
  `settings.txt`, **on by default**.
- While paused, nothing is opened: pause means "leave this device alone".
- At most 5 links in 10 seconds, so a fault cannot flood the screen with tabs.
- Opened through the system call for links (Windows `ShellExecuteW`, macOS
  `NSWorkspace openURL`), using the parsed and re-written link, not the raw
  text.
- A notification names the sender and the site only: "PC opened a link:
  youtube.com". The full link is never logged, because links can hold secrets.
- Opening belongs to the tray app; the engine asks it through a callback.
  `clipd` has none and answers `off`.

### 4.4 Tray and window
```
Tray                                  Window
  Send clipboard to ▸ Kitchen           Kitchen        syncing
  Open link on      ▸ Kitchen           [Send copy] [Open link] [Forget]
```
- Offered for connected devices that are marked "my device".
- Always enabled, without reading the clipboard to grey it out; a click
  without a link says why, in the same places as "Send copy" errors.

### 4.5 Room names
omnihand shows the computer's own name and cannot rename devices. For the menu
to say "Kitchen", name the tablet "Kitchen" in Windows **before** pairing it.
Renaming inside omnihand is a possible later addition.

## 5. Risk accepted
A device marked "my device" can open any web page on the others. It already
receives every copy, and may add devices, so it is fully trusted. The switch,
the limit and the notification keep this visible. SECURITY.md gets a paragraph.

## 6. Tests
- Link check: accepts normal `http`/`https` links, including umlaut domains;
  refuses other schemes, two links, text around a link, a user name or
  password, control characters, no host, more than 2,048 bytes.
- Only the chosen device gets the link; its clipboard does not change.
- Refused from "someone else's" and unanswered devices; nothing is opened.
- Each answer (`off`, `paused`, `busy`, `bad`, `failed`) reaches the sender as
  its own message. Tests use a fake opener and never start a browser.
- A device without the protocol gives the error, and its clipboard sync goes on.
- An old `settings.txt` loads with the switch on; the setting round-trips.
- Marked passwords and copies from ignored apps are not sent.
- **Owner live check:** PC → tablet, tablet → PC, tablet → tablet, switch off,
  pause.

## 7. Docs and roadmap
- Design spec §6.1: add row 2j. §6.2 and Phase 10: the extension reuses this.
- README, SECURITY.md and the release notes of the version that ships it.

## 8. Left to the builder
- Names in code, how the callback is wired, and exact wording of messages.
- `url` crate or an equivalent parser already in the dependency tree.

## 9. Calls made for the owner (please check)
1. The switch is on by default.
2. A paused device opens nothing.
3. A notification appears for each opened link.
4. It is built after 2g and **before** images (2h), because it is smaller.
