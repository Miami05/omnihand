# 2g — Several devices at once (design)

Status: draft for owner approval, 2026-12-13. Slice 2g of the v0.x follow-ups
(design spec §6.1). Builds on v0.2.0 (`main` at 8e712c1 or later).

## 1. Intent

Today the engine syncs with **one** paired device at a time; every other
device is turned away as "busy" until that session ends. Real users have more
than two devices: one person with two computers, a phone and a tablet, or two
people who share a few devices. omnihand should keep **every paired device
that is online in sync at the same time**, with no fixed limit (the owner
expects up to about 10), while keeping copies private when two people pair
their devices with each other.

Success: with three or more paired devices online, a copy on any of them
appears on all of that user's own devices within the same time as today's
one-to-one sync; a partner's device gets nothing unless it is sent on purpose.

## 2. Goals, non-goals, anti-goals

**Goals**
- All online paired devices sync live at once. No limit on the number of
  devices (design target: 10; must work, not just "not crash").
- One person: nothing to set up; behaves like today, just for more devices.
- Two people: at pairing, each device is marked **"my device"** or
  **"someone else's"**. Own devices receive copies automatically; someone
  else's device receives nothing automatically, unless the user trusts it
  and turns that on (5.3).
- **Pair once:** a new device is paired with any one of the user's devices
  and is then introduced to the user's other devices (5.6), so 10 devices do
  not need 45 pairings.
- **"Send clipboard to ▸ <device>"** in the tray: sends the current copy to one
  chosen device on purpose (the way to share with someone else's device).
- One device going offline never stops the others syncing.

**Non-goals (2g)**
- Images (2h), files (Phase 7), history (Phase 12).
- Phone-specific connection saving (Phase 4 may let a phone connect only to
  computers; the design must allow it, 2g does not build it).
- A "people" or account concept, groups, or shared keys between people.
- Ordering guarantees when two devices copy at the same moment (each device
  ends with whichever copy arrived last).

**Anti-goals (a failure even if it "works")**
- A copy reaching a device marked "someone else's" without the user sending it.
- A password reaching a device that does not accept passwords, or reaching any
  device when the sender's "Also sync passwords" is off.
- A copy bouncing back and forth or being sent twice to the same device.
- A third device being able to take over or disturb another device's session
  (the reconnect rule of PR #16 stays: only a device itself replaces its own
  dead connection).

## 3. Constraints

- No server run by the project; devices talk directly or through the n0 relay
  (existing iroh setup), end-to-end encrypted.
- Mixed versions must keep working: a v0.2.0 device still does one session at
  a time and turns others away with "busy" (close code 4). A 2g device talking
  to it gets at most that one session, as today.
- Existing pairings (paired-devices file) must keep working after the update,
  all treated as "my device".
- Privacy rules of 2b/2e/2f stay unchanged per link: sensitive copies,
  ignored apps, held-back suspects, pause.
- Rust, Tauri tray, Windows + macOS (Linux CLI in CI), as today.

## 4. Approaches (owner picked A, 2026-12-13)

- **A. Full mesh (picked).** Each device keeps one live connection to every
  online paired device (10 devices: 9 links each, 45 in total; idle QUIC
  links cost almost nothing). A copy goes directly from the copying device to
  each recipient; nobody forwards, so nothing can loop. Per-recipient rules
  ("my device / someone else's", passwords) are applied by the sender.
  No single point of failure.
- B. Star with one hub device that forwards everything. Fewer links, but no
  sync when the hub is off, and the hub would have to apply every sender's
  rules. Rejected.
- C. Partial mesh with forwarding (gossip). Scales to hundreds, but needs
  dedup ids and forwarding rules; overkill for ~10. Rejected.

## 5. Design

### 5.1 Connections
- The engine keeps **one session per paired device** instead of one in total.
  The existing dial rule stays per pair: of two devices, the one with the
  smaller key dials, the other waits; so each pair has at most one link.
- "Busy" is no longer sent between 2g devices. The take-over rule of PR #16
  stays per device: a new connection from device X replaces only X's own
  session.
- A link that drops is retried with the existing back-off; the others carry
  on.
- Forgetting a device or a pairing in flight ends only that device's session
  (today's `untrusted` check, per session).

### 5.2 One clipboard, many links
- **One clipboard watcher** per engine (today each session polls on its own).
  It produces local copies once and hands them to every session.
- **Sending a local copy:** to every connected device marked "my device",
  applying per recipient: pause (global), ignored apps (global), sensitive /
  password rules (sender's setting AND that recipient's live "accepts
  passwords"), held-back suspects (global, see 5.4).
- **Receiving:** a copy from any device is written to the local clipboard and
  marked as seen by the one shared loop guard, so the watcher never sends it
  on. Not forwarded to other devices (full mesh: the sender already sent it to
  everyone who should have it).
- A received password is still cleared after 30 s, whichever device sent it.

### 5.3 "My device" / "someone else's", and trust switches
- **Asked at pairing on both sides** (the device showing the code and the one
  typing it), in the tray window and as a `clipd pair` option: "Is <name>
  your device or someone else's?" Default answer: my device. Each person
  answers for their own device; a side that was not asked must not fall back
  to "my device" silently, because it would then send everything to the
  partner. *(Builder check, my call.)*
- The answer sets two **switches per paired device**, stored in the
  paired-devices file (new optional fields; lines without them read as "my
  device" with both on, so old files and old versions keep working):

  | Switch | My device | Someone else's |
  |---|---|---|
  | Receives my copies automatically | on | off |
  | Also receives my passwords | on | off |

- Both switches can be changed later in the window's device list. **Trusting
  a friend** = turning one or both on for their device. Turning on passwords
  for a device marked "someone else's" asks once: "<name> will receive your
  passwords. Continue?" *(Owner, 2026-12-13.)*
- Passwords still move only when this device's "Also sync passwords" is on,
  the recipient's switch is on, **and** the recipient accepts passwords (its
  own "Also sync passwords"). Each side decides for itself.
- The switches only control what **this** device sends. Receiving is the
  other side's decision.
- Only devices marked "my device" take part in introductions (5.6).

### 5.4 Held-back suspect, manual send *(builder check, my calls)*
- **A copy that only looks like a password (2f) with mixed recipients:**
  recipients that may get passwords (5.3) get it at once as a password
  (cleared after 30 s there). It is held back only for the others. "Send as
  normal text" then sends it only to those it was held for, never a second
  time to a device that already has it. The held item remembers who it is
  held for; the tray still shows one held item.
- **"Send clipboard to ▸ <device>"** (tray submenu, one entry per connected
  paired device; also in the window): sends the current clipboard text once
  to that device, ignoring "Receives my copies automatically".
  - Works while paused (a deliberate click).
  - A copy from an ignored app stays blocked.
  - A real password (marked by the OS or a password app) is sent only as a
    password and only if that device may get passwords (5.3); otherwise the
    usual "not sent" notice.
  - A copy that only looks like a password is sent as normal text: the user
    chose the device on purpose.

### 5.5 Status, tray and window
- Status holds a list: per paired device its state (syncing / nearby /
  offline / refused), whether it accepts passwords, and whether it is "my
  device". `connected`, `connected_id` and `peer_passwords` become per-device
  fields (or derived helpers for the old single-device uses).
- Tray tooltip: "Syncing with Mac" for one, "Syncing with 3 devices" for more.
- Window: the device list shows each device's state and the switch from 5.3.
- Notices name the device: "Password not sent: <device> does not accept
  passwords".

### 5.6 Pair once, introduce to my other devices *(owner, 2026-12-13)*
- After a new device N is paired with one of the user's devices M, and both
  sides marked each other "my device", M asks: "Also connect <N> with your
  other devices: <list>?" Default yes.
- On yes, M sends over its trusted links:
  - to each of its other "my device" peers: N's key and name;
  - to N: the keys and names of those peers.
- A device accepts an introduction **only from a peer it marks "my device"**,
  and adds the introduced device as "my device" with both switches on. It
  shows a notice: "<N> added (introduced by <M>)".
- Introductions are one step only: a device that was introduced, or that
  received an introduction, does not pass it on. With a full mesh of own
  devices, one step from M reaches everyone.
- A peer that is offline gets the introduction when it next connects to M
  (M keeps pending introductions in its own state).
- Devices marked "someone else's" never send or receive introductions, and
  are never introduced to anyone.
- **Forgetting spreads the same way:** forgetting device D asks "Also remove
  <D> from your other devices?" Default yes. On yes, each "my device" peer
  drops D and ends its session with it (offline peers when they next
  connect). This shuts a lost or stolen device out everywhere in one step.
- An introduction for a key that is already paired changes nothing; an
  introduction for a key the receiver forgot on purpose is accepted only if
  it comes again from a new pairing (a forget beats an older introduction).
- Risk accepted: a "my device" can add devices to the user's other devices.
  That device is already fully trusted (it gets every copy), so this adds no
  new trust.

## 6. Tests the builder must add
- Engine, 3 devices: a copy on any one reaches the other two; no device
  receives it twice; nothing comes back to the sender.
- Engine, 4 devices: one goes offline, the other three keep syncing; it comes
  back and syncs again.
- "Someone else's": a copy does not reach it automatically; "Send clipboard
  to" does reach it, and only it.
- Passwords: sender on, recipient A accepts, B does not: only A gets it, B is
  counted as held back.
- Pairing asks on both sides; neither side defaults silently.
- Mixed versions: a 2g device with a device that sends "busy" behaves as today.
  Accepted until all devices are updated: a v0.2.0 device in a group syncs
  with one 2g device only and misses copies made on the others (nobody
  forwards); the release notes say so. *(Builder check, my call.)*
- Introductions: pairing N with M adds N on M's other "my devices" and them
  on N; an introduction from a device marked "someone else's" is refused;
  an offline peer gets it when it reconnects; forgetting spreads.
- Mixed look-alike: passwords on, A may get passwords, B not: A gets it as a
  password, it is held for B only, "Send as normal text" reaches B only.
- Trust switches: someone else's device with "receives copies" on gets
  copies but no passwords until the password switch is on.
- Paired-devices file: old lines load as "my device"; the new field
  round-trips.
- 10 devices in one test process (or the largest number CI can run quickly):
  all connected, one copy reaches all.

## 7. Left to the builder
- How the shared watcher and the sessions talk (channels, broadcast).
- The exact file format of the new field.
- The tray submenu layout and window wording, within 5.5.
- Whether `clipd sync` gets a multi-device mode in 2g or stays one peer
  (the CLI is for testing; the tray is the product).
