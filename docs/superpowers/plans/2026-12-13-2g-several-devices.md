# 2g — Several Devices at Once: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Every online paired device syncs live at the same time (full mesh, tested with 10), with per-device trust switches, a deliberate "Send clipboard to ▸ device", and pair-once introductions among the user's own devices.

**Architecture:** The clipboard loop of `core-clip::sync` becomes one *hub* per engine that owns the clipboard, the loop guard, the received-password timer and the held suspect, and talks to any number of peer *links* (one writer task + one reader task per link). `core-app::engine::serve` becomes a connection manager holding one session per paired device instead of one in total. Trust switches live in a new `trust` file next to the paired-devices file. Introductions and spread forgets travel over a new, separate ALPN `omnihand/mesh/1`, so v0.2.0 devices (whose clip reader fails on unknown frame kinds) never see them.

**Tech Stack:** Rust 2024, tokio, iroh (QUIC), Tauri 2 tray + plain JS UI. Existing crates: `core-net`, `core-clip`, `core-app`, `clipd`, `apps/tray`.

**Spec:** `docs/superpowers/specs/2026-12-13-2g-several-devices-design.md` (approved 2026-12-13). Read it before every task.

## Global Constraints

- **No Claude attribution** in commits or PRs (no `Co-Authored-By`, no "Generated with"). Owner rule for this repo.
- Work on branch `2g-several-devices`; push / open a PR only when the owner asks.
- Tests use only fake secrets (e.g. `Test-Pass-123!`).
- No limit on the number of paired devices; design target 10 ("must work, not just not crash").
- Wire compatibility: `omnihand/clip/1` framing is unchanged (kinds `t`, `p`, `a`). A v0.2.0 peer still gets at most one session and may answer "busy" (close code 4); that must behave as today.
- Old files: a paired device with no `trust` line = "my device", both switches on.
- Received passwords are still cleared after `SECRET_TTL` (30 s); held suspects still expire after `HELD_TTL` (120 s).
- Existing privacy rules stay: pause, ignored apps, OS/password-app markers, 2f look-check.
- `cargo fmt --check`, `cargo clippy --workspace --all-targets -- -D warnings` and `cargo test --workspace` pass before every commit (Linux: `--exclude omnihand-tray`).

## Review Focus

1. **A slow or dead peer must not stall the others.** A link whose writer is blocked (peer asleep, relay slow) must not delay copies to other peers or the local loop. Test in Task 3: `a_stuck_link_does_not_delay_the_others`.
2. **Two devices copy at the same moment.** Each device ends with one of the two texts; nothing ping-pongs. Test in Task 4: `simultaneous_copies_settle_without_echo`.
3. **A device is forgotten while introductions to it are still queued.** The queued introduction is dropped, never delivered later. Test in Task 7: `a_forget_cancels_pending_introductions`.
4. **The pairing question is never answered (window closed, app restarted).** The device stays "unasked" (no automatic copies, no passwords) across a restart, and the question comes back. Test in Task 6: `an_unasked_device_stays_private_after_restart`.
5. **Password switch on for a device that does not accept passwords.** Nothing is sent; the held-back notice names it. Test in Task 3: `password_switch_on_but_peer_refuses_passwords`.

---

### Task 1: Trust file (per-device switches, forgotten marks)

**Files:**
- Modify: `crates/core-app/src/config.rs` (new `Owner`, `DeviceTrust`, `Trust`)
- Test: `crates/core-app/src/config.rs` (`mod tests`)

**Interfaces:**
- Produces:
  - `pub enum Owner { Mine, Others, Unasked }`
  - `pub struct DeviceTrust { pub owner: Owner, pub auto: bool, pub passwords: bool }` with `mine()` (Mine, true, true), `others()` (Others, false, false), `unasked()` (Unasked, false, false).
  - `pub struct Trust` with `load(dir) -> anyhow::Result<Trust>`, `get(&self, &EndpointId) -> DeviceTrust` (no line → `mine()`), `set(&mut self, EndpointId, DeviceTrust)`, `remove(&mut self, &EndpointId)`, `mark_forgotten(&mut self, EndpointId)`, `is_forgotten(&self, &EndpointId) -> bool`, `clear_forgotten(&mut self, &EndpointId)`, `update<T>(dir, impl FnOnce(&mut Self) -> (T, bool)) -> anyhow::Result<T>`.
- File `<dir>/trust`, one line per device: `<id> owner=mine|others|unasked auto=0|1 passwords=0|1` or `<id> forgotten`. Written with `write_private`, under the same `files_lock` as `Paired`.

- [ ] **Step 1: Write the failing tests**
  - `trust_defaults_to_mine_for_old_pairings`: empty dir → `get(id(1)) == DeviceTrust::mine()`.
  - `trust_round_trips`: `id(1)` = `others()`, `id(2)` = `{Mine, auto: true, passwords: false}`, `id(3)` forgotten; reload; equal, `is_forgotten(id(3))`.
  - `broken_trust_line_is_not_more_trusting`: line `"<id> owner=others auto=banana"` → `others()` with both off; a broken owner value reads as `Unasked`.
  - `trust_updates_do_not_race`: like `concurrent_updates_are_not_lost`, for `Trust::update`.
- [ ] **Step 2: Run** `cargo test -p core-app trust_` — expect FAIL (types missing).
- [ ] **Step 3: Implement** in `config.rs`.
- [ ] **Step 4: Run** `cargo test -p core-app trust_` — expect PASS.
- [ ] **Step 5: Commit** `feat(config): per-device trust switches`.

---

### Task 2: Mesh channel (introductions and forgets)

**Files:**
- Create: `crates/core-net/src/meshchan.rs`
- Modify: `crates/core-net/src/lib.rs` (export), `crates/core-net/src/node.rs` (add `MESH_ALPN` to the endpoint's ALPN list)
- Test: `crates/core-net/src/meshchan.rs` (`mod tests`, two in-process nodes)

**Interfaces:**
- Produces:
  - `pub const MESH_ALPN: &[u8] = b"omnihand/mesh/1";`
  - `pub enum MeshMsg { Introduce { id: EndpointId, name: String }, Forget { id: EndpointId } }`
  - `impl Node { pub async fn send_mesh(&self, to: EndpointId, msgs: &[MeshMsg]) -> anyhow::Result<()> }` — one connection, frames `i<id> <name>` / `f<id>`, waits for one `ok` frame; bounded by `PAIR_TIMEOUT`.
  - `impl Accepted { pub async fn mesh_msgs(self, allowed: impl Fn(&EndpointId) -> bool) -> anyhow::Result<(EndpointId, Vec<MeshMsg>)> }` — refuses (close, as `clip_channel_from` does) when `allowed(remote)` is false; else reads frames until the sender finishes, answers `ok`. Names through `pairchan::clean_name`; at most 64 messages per connection.

- [ ] **Step 1: Write the failing tests**
  - `mesh_messages_round_trip`: A `send_mesh(B, [Introduce{id(5),"Tablet"}, Forget{id(6)}])` → B returns `(A, same msgs)`; A gets `Ok`.
  - `mesh_from_an_unknown_device_is_refused`: `allowed` false → A's `Err` satisfies `is_refusal`.
  - `a_peer_without_mesh_fails_cleanly`: B bound without `MESH_ALPN` (test-only `Node::bind_with_alpns`) → A gets `Err` within `PAIR_TIMEOUT` (the v0.2.0 case).
- [ ] **Step 2: Run** `cargo test -p core-net mesh_` — expect FAIL.
- [ ] **Step 3: Implement** with `frame::encode` / `read_frame`.
- [ ] **Step 4: Run** `cargo test -p core-net` — expect PASS.
- [ ] **Step 5: Commit** `feat(net): mesh channel for introductions and forgets`.

---

### Task 3: Sync hub — one clipboard, many links

**Files:**
- Create: `crates/core-clip/src/hub.rs`
- Modify: `crates/core-clip/src/sync.rs` (the loop moves into the hub; `run_sync_events` becomes a wrapper running a hub with exactly one link), `crates/core-clip/src/lib.rs`
- Test: `crates/core-clip/src/hub.rs`; every existing `sync.rs` test passes unchanged.

**Interfaces:**
- Consumes: `ClipTx`, `ClipRx` (unchanged), `Control`, `SyncOptions`, `SyncEvent`, `LoopGuard`.
- Produces:
  - `pub struct LinkPolicy { pub auto: bool, pub passwords: bool }`
  - `pub enum LinkCmd { Up { peer: EndpointId, tx: ClipTx, rx: ClipRx, policy: LinkPolicy }, Policy { peer: EndpointId, policy: LinkPolicy }, Down { peer: EndpointId }, SendTo { peer: EndpointId } }`
  - `pub enum HubEvent { Sync(EndpointId, SyncEvent), LinkEnded { peer: EndpointId, error: Option<String> } }` — hub-wide events (`SuspectHeld`, `HeldCleared`, `CopyIgnored`, `LocalCopy`) use the local id.
  - `pub async fn run_hub<C: Clipboard>(clip: C, opts: SyncOptions, ctl: watch::Receiver<Control>, links: mpsc::Receiver<LinkCmd>, events: Option<mpsc::UnboundedSender<HubEvent>>) -> anyhow::Result<()>` — returns when `links` closes; wipes a received password on return.
- Rules per local copy, per Up link (spec 5.2–5.4):
  - only if `policy.auto`;
  - normal text → send;
  - marked password → as a password only if `ctl.passwords && policy.passwords && tx.peer_accepts_passwords()`, else `PasswordHeldBack` for that peer;
  - look-alike (2f) → as a password to links passing that test; `Held { text, until, for_peers: HashSet<EndpointId> }` records the other auto links; `send_held` sends normal text only to `for_peers` still Up;
  - `SendTo{peer}` reads the clipboard now, ignores `auto`, works while paused; ignored app → nothing (`CopyIgnored`); marked password → only if the password test passes, else `PasswordHeldBack`; look-alike → normal text.
- Each link: writer task with a bounded queue of 8; full queue → that frame is dropped for that peer and logged, the hub never blocks. Reader/writer error ends only that link (`LinkEnded`).
- Received clips: same apply rules as today (pause, `p` refused with passwords off, flush pending local copy first, readback into `LoopGuard`); never forwarded.
- `announce(passwords)` on each link when it comes Up and on each change of `ctl.passwords`.

- [ ] **Step 1: Write the failing tests** (`hub.rs`)
  - `a_copy_goes_to_every_auto_link_once`: 3 links; local copy → each peer gets exactly one `t hello`; no echo.
  - `a_received_copy_is_not_forwarded`: A delivers `t from-a` → clipboard `from-a`; B and C get nothing within 2 polls.
  - `auto_off_link_gets_nothing_but_send_to_reaches_it`: copy reaches A only; `SendTo{B}` → B gets it once, A nothing more.
  - `passwords_go_only_where_allowed`: `ctl.passwords`; A (switch on, accepts), B (switch off), C (switch on, peer `a0`); marked `Test-Pass-123!` → only A gets `p…`; `PasswordHeldBack` for B and C.
  - `password_switch_on_but_peer_refuses_passwords` (Review Focus 5): C alone → nothing sent, one `PasswordHeldBack(C)`.
  - `a_look_alike_is_held_only_for_the_rest`: A accepts, B not → A gets `p…` at once; `send_held` → B gets `t…` once, A nothing more.
  - `send_to_works_while_paused_but_not_for_ignored_apps`.
  - `a_stuck_link_does_not_delay_the_others` (Review Focus 1): B never reads; 20 copies → A gets all 20 in order within 20 polls; hub keeps running.
  - `one_link_failing_ends_only_that_link`: drop B's far side → `LinkEnded{B}`; later copy reaches A.
- [ ] **Step 2: Run** `cargo test -p core-clip hub` — expect FAIL.
- [ ] **Step 3: Implement** `run_hub` from today's loop; `run_sync_events` = hub + one `Up` with `LinkPolicy { auto: true, passwords: true }`, events mapped back, returns when that link ends.
- [ ] **Step 4: Run** `cargo test -p core-clip` — expect PASS incl. all old `sync.rs` tests.
- [ ] **Step 5: Commit** `feat(clip): sync hub for many links`.

---

### Task 4: Engine — one session per paired device

**Files:**
- Modify: `crates/core-app/src/engine.rs` (`serve`, `Status`, `DeviceStatus`, `device_states`, `clear_connected`, `watch_peer`, `report_events`; remove `turn_away_others`), `crates/clipd/src/main.rs` (several "connected")
- Test: `crates/core-app/tests/engine.rs`

**Interfaces:**
- Consumes: `run_hub`, `LinkCmd`, `HubEvent`, `LinkPolicy` (Task 3); `Trust` (Task 1).
- Produces:
  - `serve` keeps one session per peer and feeds one hub started in `run`. Dial rule per pair unchanged (smaller key dials); each round dials every trusted, not-connected, not-refused device in parallel (`JoinSet`).
  - A new connection from a peer that has a session replaces that session (PR #16 rule, per peer). Untrusted ids are closed as today. No "busy" between 2g devices.
  - A peer answering "busy" (v0.2.0 with another session) is retried with the existing back-off, never shown connected.
  - `DeviceStatus` gains `connected: bool`, `owner: config::Owner`, `auto: bool`, `passwords_allowed: bool`.
  - `Status.connected` / `connected_id` / `peer_passwords` become derived (set only when exactly one device is connected); new `connected_count: usize`; `held_back_by` = last peer a password was held back for.
- Rewrite (keep the intent, new expectation): `a_busy_device_does_not_look_connected_to_a_second_one` → `a_third_device_connects_too`; `another_paired_device_gets_busy_during_a_session` → `a_third_device_joins_without_disturbing_the_first`.

- [ ] **Step 1: Write the failing tests** (existing helpers `dev`, `pair`, `connected`, `wait_clip`; new `write_pairing(&a, &b)` writes both `paired` files + `trust` lines directly)
  - `three_devices_sync_all_ways`: each copies once; each text reaches the two others exactly once (write counter on `TestClip`); `connected_count == 2` everywhere.
  - `a_device_going_offline_does_not_stop_the_others`: 4 devices; stop D; A's copy reaches B, C; restart D from its dir; it gets the next copy.
  - `simultaneous_copies_settle_without_echo` (Review Focus 2): A and B copy in the same poll; after 3 s each clipboard holds one of the two texts; total deliveries ≤ 4.
  - `ten_devices_all_connect_and_one_copy_reaches_all`: `connected_count == 9` on all within 30 s; one copy reaches 9 within 5 s. `#[ignore]` only if a CI runner needs > 60 s, stated in the commit.
  - `an_old_device_that_says_busy_is_not_shown_connected`: test node C accepts the clip ALPN and calls `turn_away("busy")`; A never shows C connected and keeps syncing with B.
  - the two rewritten tests.
- [ ] **Step 2: Run** `cargo test -p core-app --test engine` — new tests FAIL.
- [ ] **Step 3: Implement** the connection manager.
- [ ] **Step 4: Run** `cargo test -p core-app` and `cargo test -p clipd` — PASS.
- [ ] **Step 5: Commit** `feat(engine): one session per paired device`.

---

### Task 5: Engine — trust switches and "Send clipboard to"

**Files:**
- Modify: `crates/core-app/src/engine.rs` (`EngineHandle`, `Cmd`, policy wiring)
- Test: `crates/core-app/tests/engine.rs`

**Interfaces:**
- Consumes: Task 1 types; `LinkCmd::Policy`, `LinkCmd::SendTo`.
- Produces: `EngineHandle::set_trust(&self, id: EndpointId, t: config::DeviceTrust) -> anyhow::Result<()>` (saves, then `Policy` for a live link); `EngineHandle::send_to(&self, id: EndpointId) -> anyhow::Result<()>` (error if not connected). The password confirmation is the tray's job.

- [ ] **Step 1: Write the failing tests**
  - `someone_elses_device_gets_nothing_automatically`: C = `others()` on A; A's copy reaches B, not C (2 s).
  - `send_to_reaches_only_the_chosen_device`.
  - `turning_auto_on_for_a_friend_takes_effect_live`: `{Others, auto: true, passwords: false}` → next normal copy reaches C, a marked password does not.
  - `trust_survives_a_restart`.
- [ ] **Step 2: Run** — FAIL.
- [ ] **Step 3: Implement** (`Up` takes `Trust::get` at session start).
- [ ] **Step 4: Run** `cargo test -p core-app` — PASS.
- [ ] **Step 5: Commit** `feat(engine): per-device trust and send-to`.

---

### Task 6: Pairing asks "my device or someone else's?" on both sides

**Files:**
- Modify: `crates/core-app/src/pair.rs` (`FileStore::keep`: new device → `DeviceTrust::unasked()`; known device keeps its trust; clears a `forgotten` mark)
- Modify: `crates/core-app/src/engine.rs` (`EngineHandle::answer_owner(&self, id: EndpointId, mine: bool) -> anyhow::Result<()>` = `set_trust(id, mine() | others())`)
- Modify: `crates/clipd/src/main.rs`, `crates/clipd/src/pair.rs` (`--mine` / `--others`; without either, ask on stdin `Is <name> your device or someone else's? [m/o]`)
- Test: `crates/core-app/tests/engine.rs`, `crates/clipd/tests/cli.rs`

- [ ] **Step 1: Write the failing tests**
  - `a_new_pairing_is_unasked_on_both_sides`: both `owner == Unasked`, `auto == false`; no copy travels until the sender answers `mine`.
  - `an_unasked_device_stays_private_after_restart` (Review Focus 4).
  - `repairing_a_known_device_keeps_its_switches`.
  - CLI `pair_flags_set_the_owner`: `--others` → trust file `owner=others`.
- [ ] **Step 2: Run** — FAIL.
- [ ] **Step 3: Implement.** Existing tests that pair and expect sync use a new helper `pair_mine` (pair + `answer_owner(.., true)` on both); the raw `pair` stays for the new tests.
- [ ] **Step 4: Run** `cargo test --workspace --exclude omnihand-tray` — PASS.
- [ ] **Step 5: Commit** `feat(pair): ask whose device it is on both sides`.

---

### Task 7: Pair once — introductions and spread forgets

**Files:**
- Create: `crates/core-app/src/mesh.rs` (outbox + accept rules)
- Modify: `crates/core-app/src/engine.rs` (`accept_loop` routes `MESH_ALPN`; delivery when a peer comes Up; handle methods), `crates/core-app/src/lib.rs`
- Test: `crates/core-app/src/mesh.rs` (unit), `crates/core-app/tests/engine.rs`

**Interfaces:**
- Consumes: Task 2 (`MeshMsg`, `send_mesh`, `mesh_msgs`), Task 1, Task 6.
- Produces:
  - File `<dir>/mesh-outbox`: `<to> i <id> <name>` / `<to> f <id>`, private, under `files_lock`.
  - `EngineHandle::introduce(&self, new: EndpointId) -> anyhow::Result<usize>` — only if `new` is `Mine`; queues `Introduce{new}` to every other `Mine` peer and `Introduce{peer}` for each of them to `new`.
  - `EngineHandle::forget_everywhere(&self, id: EndpointId) -> anyhow::Result<usize>` — local forget + `mark_forgotten`; queues `Forget{id}` to every `Mine` peer; drops queued messages to or about `id`.
  - Delivery: when P comes Up, and every 60 s while P is connected with a non-empty queue, `send_mesh(P, …)`; `Ok` removes them, `Err` keeps them (v0.2.0 peer: stays queued, harmless).
  - Accept (receiver R, sender S): refuse unless `Trust::get(S).owner == Mine`. `Introduce{id,name}`: ignore if `id` is R, already paired, or forgotten; else `Paired::add` + `Trust::set(id, mine())` + `Status.notice = "<name> added (introduced by <S>)"`. `Forget{id}`: forget + mark forgotten. Received messages are never queued on.
  - New `Status.notice: Option<String>`.

- [ ] **Step 1: Write the failing tests**
  - `pairing_once_joins_the_whole_group`: A–B, A–C `Mine`; N `pair_mine` with A; `introduce(N)` → within 15 s N ↔ B and N ↔ C connected; N's copy reaches A, B, C.
  - `a_friend_cannot_introduce`: C is `others()` on B; C's `Introduce{X}` refused; B's list unchanged.
  - `an_offline_device_is_introduced_when_it_comes_back`.
  - `forgetting_spreads`: B and C drop N and end their sessions; N cannot reconnect to B.
  - `a_forget_cancels_pending_introductions` (Review Focus 3).
  - `a_forgotten_device_is_not_reintroduced`: old `Introduce{N}` ignored; a direct new pairing B–N works and clears the mark.
- [ ] **Step 2: Run** — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p core-app` — PASS.
- [ ] **Step 5: Commit** `feat(engine): pair once, introduce to my other devices`.

---

### Task 8: Tray — device list, switches, send-to, questions

**Files:**
- Modify: `apps/tray/src/status.rs` (DTO per device: `connected`, `owner`, `auto`, `passwords_allowed`; `ask_owner: Vec<String>`; tooltip), `apps/tray/src/main.rs` (menu, commands), `apps/tray/ui/index.html`, `apps/tray/ui/app.js`
- Test: `apps/tray/src/status.rs`

**Interfaces:**
- Tauri commands: `send_to(id: String)`, `set_trust(id: String, auto: bool, passwords: bool)`, `answer_owner(id: String, mine: bool)`, `introduce(id: String)`, `forget(id: String, everywhere: bool)`.
- Exact copy:
  - Tooltip `omnihand - Syncing with <name>` (one) / `omnihand - Syncing with <n> devices` (more).
  - Menu submenu `Send clipboard to` → one entry per connected device.
  - `Is <name> your device or someone else's?` → `My device` / `Someone else's`.
  - After `My device` (if there are others): `Also connect <name> with your other devices: <list>?` → `Connect` / `Not now`.
  - Device list switches `Receives my copies automatically`, `Also receives my passwords`.
  - Passwords on for an `Others` device: `<name> will receive your passwords. Continue?`
  - Forget: `Also remove <name> from your other devices?` (default Yes).
  - Notice `Password not sent: <device> does not accept passwords`.

- [ ] **Step 1: Write the failing tests**: `tooltip_counts_devices`, `dto_carries_switches_per_device`, `unasked_device_shows_the_question`.
- [ ] **Step 2: Run** `cargo test -p omnihand-tray` — FAIL.
- [ ] **Step 3: Implement.**
- [ ] **Step 4: Run** `cargo test -p omnihand-tray`; `cargo build -p omnihand-tray --release`; check by hand on the PC: tooltip, submenu, switches, the three questions.
- [ ] **Step 5: Commit** `feat(tray): device list, trust switches, send-to`.

---

### Task 9: Docs

**Files:** `README.md` (several devices, pair once, trust switches); `docs/superpowers/specs/2026-12-01-omnihand-design.md` §6.1 (2g status); new `docs/release-notes/v0.3.0.md` draft (incl. "a v0.2.0 device syncs with one device of the group until it is updated").

- [ ] **Step 1:** Write the docs.
- [ ] **Step 2:** `cargo test --workspace --exclude omnihand-tray` passes.
- [ ] **Step 3: Commit** `docs(2g): several devices`.

**Owner live checks** (after the branch is pushed; PC + Mac + a third device): three devices sync all ways; "someone else's" gets nothing until sent; pair once introduces; forget spreads; a v0.2.0 device still syncs with one.
