//! The sync engine: keeps the clipboard in sync with every paired device at
//! once (one session per device, all fed by one sync hub); unknown devices are
//! refused. Pairing runs inside it too, on the same
//! device key and network endpoint, so sync keeps going while a new device is
//! paired. Used by the `clipd` CLI and the tray app.
//!
//! [`start`] takes the device lock, then runs the engine on a thread of its
//! own; the returned [`EngineHandle`] drives it (pause, passwords, pairing,
//! forget, shutdown) and a status watch reports what it is doing.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail};
use core_clip::Clipboard;
use core_clip::hub::{HubEvent, LinkCmd, LinkPolicy, run_hub};
use core_clip::sync::{Control, DEFAULT_POLL, SyncEvent, SyncOptions};
use core_crypto::pairing::{is_pin, new_pin};
use core_net::{Accepted, CLIP_ALPN, ClipLink, ClipRx, ClipTx, MESH_ALPN, Node, PAIR_ALPN, Paired};
use iroh::{EndpointAddr, EndpointId};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;

use crate::clipboard::{IgnoreList, SystemClipboard};
use crate::pair::{self, JoinTarget};
use crate::{config, mesh, printable};

/// What the engine is doing right now.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Status {
    /// Name of the device syncing with us right now, if exactly one does
    /// (derived from [`Status::devices`]; see [`Status::connected_count`]).
    pub connected: Option<String>,
    /// Its device key (exactly one connected only).
    pub connected_id: Option<EndpointId>,
    /// Whether the connected device accepts passwords (its "Also sync
    /// passwords"), as it announced it live; `None` unless exactly one device
    /// is connected (see [`DeviceStatus::peer_passwords`] for each one).
    /// Passwords move only when this and [`Status::passwords`] are both on.
    pub peer_passwords: Option<bool>,
    /// Counts the copied passwords held back because the other device does not
    /// accept passwords (this one has them on). Only grows while the engine runs.
    pub passwords_held_back: u64,
    /// The last device a password was held back for.
    pub held_back_by: Option<String>,
    /// Its device key (to find it in [`Status::devices`]).
    pub held_back_id: Option<EndpointId>,
    /// A paired device that refused us as unknown: it forgot this device, so
    /// the two must pair again. Not dialled for a while (see
    /// [`REFUSED_BACKOFF`]); cleared by a new pairing, a forget, or a session
    /// with it.
    pub refused_by: Option<String>,
    /// Every paired device, then every unpaired omnihand device nearby.
    pub devices: Vec<DeviceStatus>,
    /// How many devices sync with us right now (each really answered).
    pub connected_count: usize,
    /// Pause is on: nothing is sent or applied.
    pub paused: bool,
    /// The pause ends by itself at this moment ([`EngineHandle::pause_for`]);
    /// `None` when there is no pause or the user set it by hand.
    pub pause_ends: Option<std::time::Instant>,
    /// A copy that looks like a password is held back, waiting for the user to
    /// send it as normal text ([`EngineHandle::send_held`]). Names the app
    /// only: the text itself is never put in the status.
    pub held_suspect: Option<HeldSuspect>,
    /// Counts every copy held back as a suspect (copying the same text again
    /// counts again), so the app can tell a new one from the one it knows.
    pub suspects_held: u64,
    /// Counts the copies skipped because they were made in an ignored app.
    pub ignored_copies: u64,
    /// The last local copy was skipped because of its app ("Skipped (ignored
    /// app)"); a newer copy made elsewhere clears it.
    pub last_copy_ignored: bool,
    /// The app the last local copy was made in (exe name or bundle id), if
    /// known: what "Exclude this app" offers. Never text.
    pub last_copy_app: Option<String>,
    /// "Also sync passwords" is on.
    pub passwords: bool,
    /// Apps whose copies are never sent ("Never sync copies from..."), as
    /// saved in the settings. App ids only.
    pub ignore_apps: Vec<String>,
    /// Where the engine is in its life.
    pub phase: Phase,
    /// The pairing in progress or just finished.
    pub pairing: PairingState,
    /// The last thing another device changed here, to show once, e.g.
    /// "Tablet added (introduced by Laptop)".
    pub notice: Option<String>,
}

/// A held-back copy that looks like a password. Deliberately has no text.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeldSuspect {
    /// The app it was copied in (exe name or bundle id), if known.
    pub app: Option<String>,
}

/// An unanswered device is private: both switches off, whatever was asked.
fn private_if_unasked(t: config::DeviceTrust) -> config::DeviceTrust {
    if t.owner == config::Owner::Unasked {
        config::DeviceTrust::unasked()
    } else {
        t
    }
}

/// What [`EngineHandle::update_trust`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustUpdate {
    /// Saved and applied: the device's switches now.
    Saved(config::DeviceTrust),
    /// Nothing saved: passwords would go to a device that is not "my device".
    /// Ask the user, then call again with `confirmed`.
    NeedsConfirm,
}

/// How long "Pause 60 s" pauses.
pub const SHORT_PAUSE: Duration = Duration::from_secs(60);

/// Where the engine is in its life.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    /// Starting the network endpoint.
    #[default]
    Starting,
    /// Running, but the relay network is not reachable (yet): only devices on
    /// this network can connect.
    Offline,
    /// Running and reachable through the relay network.
    Online,
    /// Stopped by [`EngineHandle::shutdown`] (or all handles dropped).
    Stopped,
    /// Stopped because of an error.
    Failed(String),
}

/// The pairing in progress or just finished.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum PairingState {
    #[default]
    Idle,
    /// A code is shown; waiting for the other device to type it.
    Waiting,
    /// Typing a code shown on another device.
    Joining,
    /// Paired with this device (its name).
    Paired(String),
    /// The last pairing failed (why).
    Failed(String),
}

/// Where a device is, as far as this one can tell.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeviceState {
    /// Paired and syncing with us right now.
    Connected,
    /// Paired and seen on this network, but not syncing (yet).
    Nearby,
    /// Paired, but neither syncing nor seen on this network.
    NotNearby,
    /// A omnihand device on this network that is not paired with us.
    NearbyUnpaired,
}

/// One line of the device list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceStatus {
    pub id: EndpointId,
    /// The paired name, or a short form of the key for unpaired devices.
    pub name: String,
    pub state: DeviceState,
    /// Connected only: whether it accepts passwords (see
    /// [`Status::peer_passwords`]).
    pub peer_passwords: Option<bool>,
    /// Syncing with us right now (the device really answered).
    pub connected: bool,
    /// Whose device it is (unpaired devices: `Unasked`).
    pub owner: config::Owner,
    /// Receives this device's copies automatically.
    pub auto: bool,
    /// May receive passwords from this device (its switch here).
    pub passwords_allowed: bool,
}

/// How an engine runs.
#[derive(Clone, Debug)]
pub struct Options {
    /// This device's name as shown to others.
    pub name: String,
    /// `None`: "Also sync passwords" comes from the settings file, and
    /// [`EngineHandle::set_passwords`] saves it there (the app). `Some`: fixed
    /// start value that is never read from or written to the file
    /// (`clipd sync [--with-passwords]`).
    pub passwords: Option<bool>,
    /// Keep the clipboard in sync. `false`: pairing only (`clipd pair`), the
    /// clipboard is not touched.
    pub sync: bool,
    /// Use the relay network (off in tests: direct connections only).
    pub relay: bool,
    /// Announce this device on the local network and look for others (mDNS).
    pub discovery: bool,
    /// UDP port of the pairing announcement; `None` = no announcements and no
    /// network search (tests).
    pub beacon: Option<u16>,
    /// How long a shown code stays valid.
    pub host_window: Duration,
    /// How often the clipboard is checked.
    pub poll: Duration,
    /// Start paused (the app keeps Pause across a restart: sleep and wake).
    pub paused: bool,
    /// Start paused until this moment (a timed "Pause 60 s" that was running
    /// when the app stopped for sleep). Ignored once past, and while
    /// [`Options::paused`] is on (a pause by hand has no end).
    pub pause_until: Option<std::time::Instant>,
    /// Start with passwords off whatever the settings file says: the user's
    /// live choice, kept by the app across a restart, also when turning them
    /// off could not be saved. Turning them on later still saves as usual.
    pub passwords_off: bool,
}

impl Options {
    /// The tray app: everything on, passwords setting from the file.
    pub fn app() -> Self {
        Self {
            name: config::device_name(),
            passwords: None,
            sync: true,
            relay: true,
            discovery: true,
            beacon: Some(pair::BEACON_PORT),
            host_window: pair::HOST_WINDOW,
            poll: DEFAULT_POLL,
            paused: false,
            pause_until: None,
            passwords_off: false,
        }
    }

    /// `clipd sync [--with-passwords]`.
    pub fn sync_cli(passwords: bool) -> Self {
        Self {
            passwords: Some(passwords),
            ..Self::app()
        }
    }

    /// `clipd pair`: no clipboard, no device list.
    pub fn pairing_only() -> Self {
        Self {
            passwords: Some(false),
            sync: false,
            discovery: false,
            ..Self::app()
        }
    }
}

/// A clipboard the engine can use: also clears a received password that is
/// still on it when the engine stops in the middle of a session.
pub trait EngineClipboard: Clipboard {
    /// Clears a received password if it is still on the clipboard.
    fn wipe_secret(&mut self);
}

impl EngineClipboard for SystemClipboard {
    fn wipe_secret(&mut self) {
        SystemClipboard::wipe_secret(self)
    }
}

/// A code shown on this device, and the pairing it waits for.
pub struct HostPairing {
    /// The 6 digits to type on the other device.
    pub pin: String,
    /// This device's connection code (needed by the other device when it is
    /// not on the same network).
    pub code: EndpointId,
    /// The outcome: the device that paired, or why it did not work.
    pub result: oneshot::Receiver<anyhow::Result<Paired>>,
}

enum Cmd {
    Host(oneshot::Sender<anyhow::Result<HostPairing>>),
    Join(JoinTarget, String, oneshot::Sender<anyhow::Result<Paired>>),
    CancelPairing,
    /// Ends the timed pause of this generation at the given moment (the one
    /// the status shows, so a late-running engine does not stretch it).
    PauseFor(u64, std::time::Instant),
    Addr(oneshot::Sender<EndpointAddr>),
    AddAddr(EndpointAddr),
}

/// State shared by the handle and the engine thread.
struct Shared {
    dir: PathBuf,
    opts: Options,
    ctl: watch::Sender<Control>,
    status: watch::Sender<Status>,
    /// The devices syncing with us right now (each really answered), and what
    /// each said about passwords. The source of the "connected" parts of the
    /// status (see [`show_devices`]).
    live: watch::Sender<Live>,
    /// Bumped whenever the paired list changes (pairing, forget).
    paired_rev: watch::Sender<u64>,
    /// Where every pairing of this engine is stored (one store, so a late
    /// rollback of a cancelled attempt cannot undo a newer one).
    store: Arc<pair::FileStore>,
    /// The ignore list the clipboard reads (see [`SystemClipboard::open_with`]).
    ignore: IgnoreList,
    /// Serialises "save the ignore list, then apply it", so two edits at once
    /// cannot leave the running list different from the saved one.
    ignore_edit: Mutex<()>,
    /// Counts every change of the pause (by hand, timed, or a timed one ending).
    /// A timed pause ends only if nothing changed the pause since it began, so
    /// it never ends one the user set by hand.
    pause_gen: Mutex<u64>,
    /// The way to the sync hub's links, once the engine runs one (see
    /// [`EngineHandle::set_trust`], [`EngineHandle::send_to`]).
    links: Mutex<Option<mpsc::Sender<LinkCmd>>>,
    /// Held across "save a device's switches, then tell its link" and across
    /// "read the saved switches, compare, tell the link", so an older policy
    /// is never sent after a newer one. Holds the devices whose switches were
    /// set through the handle since the session manager last looked: it gives
    /// their links the saved switches again whatever it thinks the hub has
    /// (the handle's own message may have raced a new link).
    trust_edit: Mutex<HashSet<EndpointId>>,
    /// Held across every change of the user's set of devices that spans
    /// several files (introduce, forget, a received mesh batch), so two of
    /// them never interleave (e.g. an introduction bringing back a device
    /// forgotten at the same moment).
    mesh_edit: Mutex<()>,
    /// Bumped whenever messages are queued in the mesh outbox: the session
    /// manager delivers to connected devices at once.
    outbox_rev: watch::Sender<u64>,
    /// The mesh deliveries in flight; a forget everywhere waits for them.
    flights: Arc<Flights>,
    /// Devices added here by an introduction, and when. For a while such a
    /// device may not know us yet (its own introduction of us is still on its
    /// way), so its refusals do not count (see [`INTRODUCED_GRACE`]). In
    /// memory only: after a restart refusals count as usual.
    introduced: Mutex<HashMap<EndpointId, std::time::Instant>>,
    /// Devices introduced FROM here ("Also connect <new> with your other
    /// devices"), and when. Such a device may still ask its user whether this
    /// one is "my device" and refuse our news until answered, so a refusal
    /// from it is tried again after [`REDIAL`] for a while (see
    /// [`INTRODUCED_GRACE`]), not after [`MESH_RETRY`]. In memory only.
    introducing: Mutex<HashMap<EndpointId, std::time::Instant>>,
}

/// How long refusals from a device we were introduced to do not count.
const INTRODUCED_GRACE: Duration = Duration::from_secs(5 * 60);

/// The mesh deliveries in flight. A delivery boards before it reads its
/// batch and leaves once it removed what was taken; a forget everywhere
/// closes the gate (no new boarding) and waits until the ones in flight left,
/// so no introduction read before the forget lands after it.
///
/// Plain std sync: the waiting side is an [`EngineHandle`] call from the
/// app's thread, while deliveries run on the engine's own runtime, so the
/// wait never blocks a delivery it waits for.
#[derive(Default)]
struct Flights {
    state: Mutex<FlightState>,
    turn: Condvar,
}

#[derive(Default)]
struct FlightState {
    running: usize,
    closed: bool,
}

/// One delivery in flight; leaving (also when aborted) is dropping it.
struct Ticket(Arc<Flights>);

/// The gate closed by a forget; opens again when dropped.
struct Gate<'a> {
    flights: &'a Flights,
    /// Every delivery in flight left in time.
    waited_out: bool,
}

impl Flights {
    fn lock(&self) -> std::sync::MutexGuard<'_, FlightState> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// A delivery may start; `None` while a forget runs.
    fn board(self: &Arc<Self>) -> Option<Ticket> {
        let mut st = self.lock();
        if st.closed {
            return None;
        }
        st.running += 1;
        Some(Ticket(self.clone()))
    }

    /// Closes the gate and waits (at most `limit`) for the deliveries in
    /// flight. A second forget waits for the first one's gate first.
    fn close(&self, limit: Duration) -> Gate<'_> {
        let end = std::time::Instant::now() + limit;
        let mut st = self.lock();
        let left =
            |end: std::time::Instant| end.saturating_duration_since(std::time::Instant::now());
        while st.closed {
            st = self
                .turn
                .wait_timeout(st, left(end))
                .unwrap_or_else(|p| p.into_inner())
                .0;
            if left(end).is_zero() {
                break;
            }
        }
        st.closed = true;
        while st.running > 0 && !left(end).is_zero() {
            st = self
                .turn
                .wait_timeout(st, left(end))
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
        Gate {
            flights: self,
            waited_out: st.running == 0,
        }
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        let mut st = self.0.lock();
        st.running -= 1;
        drop(st);
        self.0.turn.notify_all();
    }
}

impl Drop for Gate<'_> {
    fn drop(&mut self) {
        self.flights.lock().closed = false;
        self.flights.turn.notify_all();
    }
}

impl Shared {
    /// Hands a command to the hub; false if there is no hub or its queue is full.
    fn link_cmd(&self, cmd: LinkCmd) -> bool {
        let links = self.links.lock().unwrap_or_else(|p| p.into_inner());
        links.as_ref().is_some_and(|l| l.try_send(cmd).is_ok())
    }

    /// Ends the timed pause of generation `gen_`, if nothing changed the pause
    /// since (see [`Shared::pause_gen`]).
    /// Tells a device's running link and the status about its switches just
    /// saved. Call with [`Shared::trust_edit`] held (`touched`).
    fn apply_trust(
        &self,
        touched: &mut HashSet<EndpointId>,
        id: EndpointId,
        t: config::DeviceTrust,
    ) {
        touched.insert(id);
        self.link_cmd(LinkCmd::Policy {
            peer: id,
            policy: LinkPolicy {
                auto: t.auto,
                passwords: t.passwords,
            },
        });
        self.status.send_modify(|s| {
            for d in s.devices.iter_mut().filter(|d| d.id == id) {
                d.owner = t.owner;
                d.auto = t.auto;
                d.passwords_allowed = t.passwords;
            }
        });
    }

    fn end_timed_pause(&self, gen_: u64) {
        let mut current = self.pause_gen.lock().unwrap_or_else(|p| p.into_inner());
        if *current != gen_ || self.status.borrow().pause_ends.is_none() {
            return;
        }
        *current = current.wrapping_add(1);
        self.ctl.send_modify(|c| c.set_paused(false));
        self.status.send_modify(|s| {
            s.paused = false;
            s.pause_ends = None;
        });
    }
}

struct Inner {
    shared: Arc<Shared>,
    cmd: mpsc::UnboundedSender<Cmd>,
    stop: watch::Sender<bool>,
    done: watch::Receiver<Option<Result<(), String>>>,
    thread: Mutex<Option<std::thread::JoinHandle<()>>>,
}

/// Drives a running engine. Cheap to clone; when the last clone is dropped the
/// engine stops (like [`EngineHandle::shutdown`], without waiting).
#[derive(Clone)]
pub struct EngineHandle {
    inner: Arc<Inner>,
}

/// Starts the engine with the system clipboard. Fails at once (with "already
/// running") if another omnihand holds this device's lock.
pub fn start(
    dir: PathBuf,
    opts: Options,
) -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)> {
    start_inner(dir, opts, SystemClipboard::open_with)
}

/// Like [`start`], with any clipboard (`open` runs on the engine thread).
pub fn start_with<C, F>(
    dir: PathBuf,
    opts: Options,
    open: F,
) -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)>
where
    C: EngineClipboard + 'static,
    F: FnOnce() -> anyhow::Result<C> + Send + 'static,
{
    start_inner(dir, opts, move |_ignore| open())
}

/// [`start_with`], where `open` also gets the ignore list the engine keeps
/// up to date.
fn start_inner<C, F>(
    dir: PathBuf,
    opts: Options,
    open: F,
) -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)>
where
    C: EngineClipboard + 'static,
    F: FnOnce(IgnoreList) -> anyhow::Result<C> + Send + 'static,
{
    let lock = config::lock(&dir)?;
    // Pairings a crashed run left unconfirmed: never trusted, dropped now
    // (only the engine holding the lock has pairings in flight).
    if let Err(e) = pair::FileStore::drop_stale(&dir) {
        eprintln!("{e:#}");
    }
    // Pairing only (`clipd pair`) never touches the clipboard, so a damaged
    // settings file must not stop it.
    let settings = if opts.sync || opts.passwords.is_none() {
        config::Settings::load(&dir)?
    } else {
        config::Settings::default()
    };
    let passwords = !opts.passwords_off
        && match opts.passwords {
            Some(on) => on,
            None => settings.passwords,
        };
    let ignore: IgnoreList = Arc::new(std::sync::RwLock::new(settings.ignore_apps.clone()));
    // Pause and passwords hold from the first moment, before the engine runs.
    let mut control = Control {
        passwords,
        ..Control::default()
    };
    // A timed pause that is still running holds from the first moment too.
    let timed = opts
        .pause_until
        .filter(|ends| !opts.paused && *ends > std::time::Instant::now());
    control.set_paused(opts.paused || timed.is_some());
    let (ctl, _) = watch::channel(control);
    let (status, status_rx) = watch::channel(Status {
        passwords,
        ignore_apps: settings.ignore_apps,
        paused: opts.paused || timed.is_some(),
        pause_ends: timed,
        ..Status::default()
    });
    let (paired_rev, _) = watch::channel(0);
    let (live, _) = watch::channel(Live::new());
    let (outbox_rev, _) = watch::channel(0);
    let store = Arc::new(pair::FileStore::new(&dir));
    let shared = Arc::new(Shared {
        dir,
        opts,
        ctl,
        status,
        live,
        store,
        paired_rev,
        ignore: ignore.clone(),
        ignore_edit: Mutex::new(()),
        pause_gen: Mutex::new(0),
        links: Mutex::new(None),
        trust_edit: Mutex::new(HashSet::new()),
        mesh_edit: Mutex::new(()),
        flights: Arc::new(Flights::default()),
        introduced: Mutex::new(HashMap::new()),
        introducing: Mutex::new(HashMap::new()),
        outbox_rev,
    });
    let (cmd, cmd_rx) = mpsc::unbounded_channel();
    if let Some(ends) = timed {
        // The timer of generation 0 (nothing has changed the pause yet).
        let _ = cmd.send(Cmd::PauseFor(0, ends));
    }
    let (stop, stop_rx) = watch::channel(false);
    let (done_tx, done) = watch::channel(None);
    let engine_shared = shared.clone();
    let thread = std::thread::Builder::new()
        .name("omnihand-engine".into())
        .spawn(move || {
            let result = match tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
            {
                Ok(rt) => {
                    let r = rt.block_on(run(&engine_shared, move || open(ignore), cmd_rx, stop_rx));
                    rt.shutdown_timeout(Duration::from_secs(1));
                    r
                }
                Err(e) => Err(anyhow!("cannot start the engine: {e}")),
            };
            let phase = match &result {
                Ok(()) => Phase::Stopped,
                Err(e) => Phase::Failed(format!("{e:#}")),
            };
            engine_shared.status.send_modify(|s| {
                s.phase = phase;
                clear_connected(s);
            });
            // Free the device for the next start before saying "done".
            drop(lock);
            let _ = done_tx.send(Some(result.map_err(|e| format!("{e:#}"))));
        })?;
    let handle = EngineHandle {
        inner: Arc::new(Inner {
            shared,
            cmd,
            stop,
            done,
            thread: Mutex::new(Some(thread)),
        }),
    };
    Ok((handle, status_rx))
}

impl EngineHandle {
    fn shared(&self) -> &Shared {
        &self.inner.shared
    }

    fn send(&self, cmd: Cmd) -> anyhow::Result<()> {
        self.inner
            .cmd
            .send(cmd)
            .map_err(|_| anyhow!("omnihand has stopped"))
    }

    /// The latest status.
    pub fn status(&self) -> Status {
        self.shared().status.borrow().clone()
    }

    /// A fresh receiver for status changes.
    pub fn subscribe(&self) -> watch::Receiver<Status> {
        self.shared().status.subscribe()
    }

    /// Pause on: nothing is sent or applied, in either direction; copies made
    /// meanwhile are not sent after resuming.
    pub fn pause(&self, on: bool) {
        let shared = self.shared();
        let mut gen_ = shared.pause_gen.lock().unwrap_or_else(|p| p.into_inner());
        // By hand: ends any timed pause's claim on the pause.
        *gen_ = gen_.wrapping_add(1);
        shared.ctl.send_modify(|c| c.set_paused(on));
        shared.status.send_modify(|s| {
            s.paused = on;
            s.pause_ends = None;
        });
    }

    /// Pauses for `d` ("Pause 60 s", see [`SHORT_PAUSE`]), then resumes by
    /// itself. Does nothing while a pause set by hand is on. Called again
    /// during a timed pause, it starts the time over. If the user pauses or
    /// resumes by hand meanwhile, the timer no longer does anything.
    pub fn pause_for(&self, d: Duration) {
        let shared = self.shared();
        let mut gen_ = shared.pause_gen.lock().unwrap_or_else(|p| p.into_inner());
        {
            let s = shared.status.borrow();
            if s.paused && s.pause_ends.is_none() {
                return; // paused by hand: stays so
            }
        }
        *gen_ = gen_.wrapping_add(1);
        shared.ctl.send_modify(|c| c.set_paused(true));
        let ends = std::time::Instant::now() + d;
        shared.status.send_modify(|s| {
            s.paused = true;
            s.pause_ends = Some(ends);
        });
        if self.send(Cmd::PauseFor(*gen_, ends)).is_err() {
            // No engine to run the timer: do not leave the app paused forever.
            *gen_ = gen_.wrapping_add(1);
            shared.ctl.send_modify(|c| c.set_paused(false));
            shared.status.send_modify(|s| {
                s.paused = false;
                s.pause_ends = None;
            });
        }
    }

    /// Sends the held-back copy that looks like a password, as normal text
    /// (the user said "not a password"). The text held at that moment is sent,
    /// never a newer clipboard; nothing is sent once it has expired.
    pub fn send_held(&self) {
        self.shared().ctl.send_modify(|c| c.request_send_held());
    }

    /// "Also sync passwords". The peer learns it at once; off clears a received
    /// password right away. Saved for the next start (app mode, see
    /// [`Options::passwords`]).
    ///
    /// Fails closed: off always takes effect at once, also when the setting
    /// cannot be saved (the `Err` then says so; the next start may read "on").
    /// On takes effect only once it is saved.
    pub fn set_passwords(&self, on: bool) -> anyhow::Result<()> {
        let apply = || {
            self.shared().ctl.send_modify(|c| c.passwords = on);
            self.shared().status.send_modify(|s| s.passwords = on);
        };
        if !on {
            // Fail closed: off (and the wipe it brings) before anything else.
            apply();
        }
        if self.shared().opts.passwords.is_none() {
            config::Settings::update(&self.shared().dir, |s| s.passwords = on).map_err(|e| {
                e.context(if on {
                    "passwords stay off: the setting could not be saved"
                } else {
                    "passwords are off now, but the setting could not be saved \
                         (the next start may turn them on again)"
                })
            })?;
        }
        if on {
            apply();
        }
        Ok(())
    }

    /// Replaces the ignore list ("Never sync copies from..."): copies made in
    /// these apps (exe names / bundle ids) are never sent. Ids are cleaned
    /// (trimmed, de-duplicated without regard to case; empty ones and ones with
    /// a line break dropped). Saved first, then applied: if saving fails the
    /// running list is unchanged. Keeps the "Also sync passwords" setting.
    pub fn set_ignore_apps(&self, apps: Vec<String>) -> anyhow::Result<()> {
        let apps = config::clean_app_ids(apps);
        self.edit_ignore(|list| *list = apps)
    }

    /// Adds one app to the ignore list ("Exclude this app"). Saved first, then
    /// applied. Does nothing if it is in the list already.
    pub fn exclude_app(&self, id: &str) -> anyhow::Result<()> {
        let id = id.to_owned();
        self.edit_ignore(|list| {
            list.push(id);
            *list = config::clean_app_ids(&*list);
        })
    }

    /// Changes the saved ignore list, then the running one and the status.
    fn edit_ignore(&self, change: impl FnOnce(&mut Vec<String>)) -> anyhow::Result<()> {
        let shared = self.shared();
        let _edit = shared.ignore_edit.lock().unwrap_or_else(|p| p.into_inner());
        let list = config::Settings::update(&shared.dir, |s| {
            change(&mut s.ignore_apps);
            s.ignore_apps = config::clean_app_ids(&s.ignore_apps);
            s.ignore_apps.clone()
        })
        .map_err(|e| e.context("the ignore list could not be saved"))?;
        *shared.ignore.write().unwrap_or_else(|p| p.into_inner()) = list.clone();
        shared.status.send_modify(|s| s.ignore_apps = list);
        Ok(())
    }

    /// Removes a paired device: it can no longer connect, and a session with
    /// it ends within a few seconds. It is marked forgotten (an introduction
    /// from another device cannot bring it back; a new pairing can), and
    /// nothing waits for it, or about it, any more. `false` if it was not
    /// paired.
    pub fn forget(&self, id: EndpointId) -> anyhow::Result<bool> {
        let shared = self.shared();
        let r = {
            let _edit = shared.mesh_edit.lock().unwrap_or_else(|p| p.into_inner());
            mesh::forget_here(&shared.dir, id)
        };
        // Removed, or failed part-way: the session manager looks again.
        if !matches!(r, Ok((_, false))) {
            shared.paired_rev.send_modify(|r| *r += 1);
        }
        Ok(r?.1)
    }

    /// "Also connect <new> with your other devices": `new` (a paired device
    /// marked "my device") is introduced to every other "my device", and they
    /// to it. Devices offline now get it when they next connect. Returns how
    /// many devices it is introduced to. Fails if `new` is not "my device".
    pub fn introduce(&self, new: EndpointId) -> anyhow::Result<usize> {
        let shared = self.shared();
        let n = {
            let _edit = shared.mesh_edit.lock().unwrap_or_else(|p| p.into_inner());
            mesh::introduce(&shared.dir, new)?
        };
        if n > 0 {
            shared
                .introducing
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(new, std::time::Instant::now());
            shared.outbox_rev.send_modify(|r| *r += 1);
        }
        Ok(n)
    }

    /// "Also remove <id> from your other devices": forgets `id` here (like
    /// [`EngineHandle::forget`]: a session with it ends and a password from it
    /// is wiped), marks it forgotten so an older introduction cannot bring it
    /// back, drops every message waiting to or about it, and tells every
    /// other "my device" to forget it too (offline ones when they next
    /// connect). Returns how many devices are told.
    ///
    /// Blocks until mesh deliveries already in flight have ended (at most the
    /// mesh timeout plus a little), so an introduction of `id` read before
    /// this call can never land after it. Call it from the app's thread, not
    /// from inside the engine.
    pub fn forget_everywhere(&self, id: EndpointId) -> anyhow::Result<usize> {
        let shared = self.shared();
        let gate = shared
            .flights
            .close(core_net::pairchan::PAIR_TIMEOUT + Duration::from_secs(5));
        if !gate.waited_out {
            eprintln!("a delivery to another device is still running - forgetting anyway");
        }
        let r = {
            let _edit = shared.mesh_edit.lock().unwrap_or_else(|p| p.into_inner());
            mesh::forget_everywhere(&shared.dir, id)
        };
        drop(gate);
        // Whatever part of it was done: the session manager looks again.
        shared.paired_rev.send_modify(|r| *r += 1);
        let n = r?;
        if n > 0 {
            shared.outbox_rev.send_modify(|r| *r += 1);
        }
        Ok(n)
    }

    /// Saves a device's switches ("Receives my copies automatically", "Also
    /// receives my passwords", whose device it is) and applies them to its
    /// running link at once. The status shows them right away. An unasked
    /// device always gets both switches off, whatever `t` says. If the running
    /// link could not be told (a full queue) the session manager does so
    /// within a second.
    pub fn set_trust(&self, id: EndpointId, t: config::DeviceTrust) -> anyhow::Result<()> {
        let shared = self.shared();
        if !config::Paired::load(&shared.dir)?.trusts(&id) {
            bail!("that device is not paired");
        }
        let mut touched = shared.trust_edit.lock().unwrap_or_else(|p| p.into_inner());
        let t = private_if_unasked(t);
        config::Trust::update(&shared.dir, |trust| {
            trust.set(id, t);
            ((), true)
        })
        .map_err(|e| e.context("the device's settings could not be saved"))?;
        shared.apply_trust(&mut touched, id, t);
        Ok(())
    }

    /// Changes one or both switches of a device (`Some`: the new value) on
    /// top of what is SAVED for it now, never on top of a status the caller
    /// read earlier (the owner or the other switch may have changed since).
    /// Turning passwords on for a device that is not "my device" saves
    /// nothing and returns [`TrustUpdate::NeedsConfirm`] unless `confirmed`:
    /// the app asks the user, then calls again. An unasked device keeps both
    /// switches off. Fails if the saved switches cannot be read.
    pub fn update_trust(
        &self,
        id: EndpointId,
        auto: Option<bool>,
        passwords: Option<bool>,
        confirmed: bool,
    ) -> anyhow::Result<TrustUpdate> {
        let shared = self.shared();
        if !config::Paired::load(&shared.dir)?.trusts(&id) {
            bail!("that device is not paired");
        }
        let mut touched = shared.trust_edit.lock().unwrap_or_else(|p| p.into_inner());
        let r = config::Trust::update(&shared.dir, |trust| {
            let cur = trust.get(&id);
            let t = private_if_unasked(config::DeviceTrust {
                owner: cur.owner,
                auto: auto.unwrap_or(cur.auto),
                passwords: passwords.unwrap_or(cur.passwords),
            });
            if t.passwords && !cur.passwords && t.owner != config::Owner::Mine && !confirmed {
                return (TrustUpdate::NeedsConfirm, false);
            }
            trust.set(id, t);
            (TrustUpdate::Saved(t), true)
        })
        .map_err(|e| e.context("the device's settings could not be saved"))?;
        if let TrustUpdate::Saved(t) = r {
            shared.apply_trust(&mut touched, id, t);
        }
        Ok(r)
    }

    /// The answer to "is this your device or someone else's?": `mine` turns
    /// the device's automatic copies on (and, as for any own device, passwords
    /// when "Also sync passwords" is on), otherwise it stays private: both
    /// switches off.
    pub fn answer_owner(&self, id: EndpointId, mine: bool) -> anyhow::Result<()> {
        self.set_trust(
            id,
            if mine {
                config::DeviceTrust::mine()
            } else {
                config::DeviceTrust::others()
            },
        )
    }

    /// "Send clipboard to": sends the current clipboard text to this device
    /// once, whatever its "receives automatically" switch says. Fails, with a
    /// reason for the user, whenever nothing was sent; `Ok` means it is on its
    /// way, not that it arrived. Nobody is asked first: a marked password still goes
    /// only as a password and only where passwords are allowed (this device's
    /// setting, the device's switch and its own answer); a copy from an
    /// ignored app is never sent; a copy that only looks like a password goes
    /// as normal text (the user chose the device).
    pub async fn send_to(&self, id: EndpointId) -> anyhow::Result<()> {
        let shared = self.shared();
        if !shared.live.borrow().contains_key(&id) {
            bail!("that device is not connected right now");
        }
        let (reply, answer) = oneshot::channel();
        if !shared.link_cmd(LinkCmd::SendTo { peer: id, reply }) {
            bail!("omnihand is busy or has stopped - try again");
        }
        answer
            .await
            .map_err(|_| anyhow!("omnihand has stopped - try again"))??;
        Ok(())
    }

    /// Shows a new code: returns it at once; [`HostPairing::result`] tells how
    /// it ended. Replaces a pairing already in progress.
    pub async fn pair_host(&self) -> anyhow::Result<HostPairing> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Host(tx))?;
        rx.await.map_err(|_| anyhow!("omnihand has stopped"))?
    }

    /// Types `pin` (shown on the other device). Replaces a pairing already in
    /// progress.
    pub async fn pair_join(&self, target: JoinTarget, pin: &str) -> anyhow::Result<Paired> {
        if !is_pin(pin) {
            bail!("the pairing code is 6 digits, e.g. 482913");
        }
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Join(target, pin.to_owned(), tx))?;
        rx.await
            .map_err(|_| anyhow!("pairing was cancelled or omnihand stopped"))?
    }

    /// Stops a pairing in progress (the shown code becomes invalid).
    pub fn cancel_pairing(&self) {
        let _ = self.send(Cmd::CancelPairing);
    }

    /// This device's full address (key plus current direct addresses).
    pub async fn endpoint_addr(&self) -> anyhow::Result<EndpointAddr> {
        let (tx, rx) = oneshot::channel();
        self.send(Cmd::Addr(tx))?;
        rx.await.map_err(|_| anyhow!("omnihand has stopped"))
    }

    /// Remembers where a device can be reached, for when the network lookup
    /// cannot find it (no relay, e.g. tests).
    pub fn add_addr(&self, addr: EndpointAddr) {
        let _ = self.send(Cmd::AddAddr(addr));
    }

    /// Waits until the engine has stopped, and says how.
    pub async fn stopped(&self) -> Result<(), String> {
        let mut done = self.inner.done.clone();
        loop {
            if let Some(r) = done.borrow_and_update().clone() {
                return r;
            }
            if done.changed().await.is_err() {
                return Ok(());
            }
        }
    }

    /// Stops the engine and waits for it (async form of [`Self::shutdown`]).
    pub async fn stop(&self) -> Result<(), String> {
        let _ = self.inner.stop.send(true);
        let r = self.stopped().await;
        self.join_thread();
        r
    }

    /// Stops the engine: a received password still on the clipboard is cleared
    /// first, then connections are closed so the other side notices at once.
    /// Blocks until done or `limit` has passed (`Err` then). Safe to call more
    /// than once.
    pub fn shutdown(&self, limit: Duration) -> anyhow::Result<()> {
        let _ = self.inner.stop.send(true);
        let end = std::time::Instant::now() + limit;
        while self.inner.done.borrow().is_none() {
            if std::time::Instant::now() >= end {
                bail!("omnihand did not stop within {limit:?}");
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.join_thread();
        Ok(())
    }

    fn join_thread(&self) {
        let thread = self
            .inner
            .thread
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(t) = thread {
            let _ = t.join();
        }
    }
}

impl Drop for Inner {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
    }
}

/// Resolves once `stop` turns true (or its sender is gone).
async fn stop_requested(stop: &mut watch::Receiver<bool>) {
    while !*stop.borrow_and_update() {
        if stop.changed().await.is_err() {
            return;
        }
    }
}

/// The engine itself, on its own thread.
async fn run<C: EngineClipboard, F: FnOnce() -> anyhow::Result<C>>(
    shared: &Arc<Shared>,
    open: F,
    cmds: mpsc::UnboundedReceiver<Cmd>,
    mut stop: watch::Receiver<bool>,
) -> anyhow::Result<()> {
    let dir = &shared.dir;
    let opts = &shared.opts;
    let key = config::device_key(dir)?;
    let node = tokio::select! {
        n = Node::bind_with(Some(key), opts.relay) => Arc::new(n?),
        _ = stop_requested(&mut stop) => return Ok(()),
    };
    // One clipboard handle for the whole run: on Linux/X11, dropping it can erase
    // a clip we just received.
    let mut clip = if opts.sync { Some(open()?) } else { None };
    shared.status.send_modify(|s| s.phase = Phase::Offline);

    // Announce this device on the local network and watch for the others. Not
    // fatal: on a network without multicast nobody is "nearby", sync still works.
    let nearby = if opts.discovery {
        match node.nearby(true) {
            Ok(n) => Some(n),
            Err(e) => {
                eprintln!("{e:#} - devices nearby will not be shown");
                None
            }
        }
    } else {
        None
    };
    let seen = nearby
        .as_ref()
        .map(|n| n.watch())
        .unwrap_or_else(|| watch::channel(BTreeSet::new()).1);

    let (clip_in_tx, clip_in) = mpsc::channel(CLIP_QUEUE);
    let host_inbox: HostInbox = Arc::new(Mutex::new(None));
    let acceptor = tokio::spawn(accept_loop(
        node.clone(),
        opts.sync.then_some(clip_in_tx),
        host_inbox.clone(),
        shared.clone(),
    ));
    let mut pairing = Pairing::default();

    let sync = async {
        let Some(clip) = clip.as_mut() else {
            return std::future::pending().await;
        };
        // One hub for the whole run: it owns the clipboard loop and serves
        // every session; sessions come and go as its links.
        let (links, links_rx) = mpsc::channel(LINK_CMDS);
        *shared.links.lock().unwrap_or_else(|p| p.into_inner()) = Some(links.clone());
        let (hub_tx, hub_events) = mpsc::unbounded_channel();
        let hub_opts = SyncOptions {
            poll: opts.poll,
            ..SyncOptions::default()
        };
        let hub = run_hub(
            &mut *clip,
            hub_opts,
            shared.ctl.subscribe(),
            links_rx,
            Some(hub_tx),
        );
        tokio::select! {
            // Ends only once `serve` let go of the links (it has returned).
            r = hub => r,
            r = serve(&node, shared, links, hub_events, clip_in) => r,
        }
    };
    let result = tokio::select! {
        r = sync => r,
        _ = track_devices(dir, seen, &shared.status, shared.live.subscribe()), if opts.sync => Ok(()),
        _ = commands(&node, shared, cmds, &host_inbox, &mut pairing) => Ok(()),
        _ = watch_online(&node, shared, opts.relay) => Ok(()),
        // Stop (Ctrl+C, Quit, logout, sleep): close connections properly so the
        // other side notices at once.
        _ = stop_requested(&mut stop) => Ok(()),
    };
    // Stopping must not leave a received password behind: first thing.
    if let Some(clip) = clip.as_mut() {
        clip.wipe_secret();
    }
    shared.live.send_replace(Live::new());
    shared.status.send_modify(clear_connected);
    let _ = tokio::time::timeout(Duration::from_secs(1), pairing.cancel()).await;
    acceptor.abort();
    drop(nearby);
    let _ = tokio::time::timeout(Duration::from_secs(3), node.close()).await;
    result
}

/// Marks the engine online once the relay network answers.
async fn watch_online(node: &Node, shared: &Shared, relay: bool) {
    if relay {
        eprintln!("connecting to the network...");
        if node.online().await.is_err() {
            eprintln!(
                "the relay network is not reachable - only devices on this network can connect"
            );
            node.wait_online().await;
        }
        shared.status.send_modify(|s| s.phase = Phase::Online);
    }
    std::future::pending().await
}

/// Where incoming pairing attempts go while a code is shown.
type HostInbox = Arc<Mutex<Option<mpsc::Sender<Accepted>>>>;

/// Handshakes running at once in the accept loop.
const MAX_HANDSHAKES: usize = 16;

/// Clip connections waiting for the session manager. Several paired devices
/// may connect at the same moment (all of them at start); only beyond this is
/// one turned away ("busy": it tries again).
const CLIP_QUEUE: usize = 64;

/// Commands waiting for the sync hub.
const LINK_CMDS: usize = 64;

/// Takes every incoming connection, completes the handshakes side by side
/// (bounded) and hands each to whoever answers its protocol: sync, or the
/// pairing in progress. Runs for the whole life of the engine, so pairing works
/// during a live sync session too.
async fn accept_loop(
    node: Arc<Node>,
    clips: Option<mpsc::Sender<Accepted>>,
    host: HostInbox,
    shared: Arc<Shared>,
) {
    let slots = Arc::new(tokio::sync::Semaphore::new(MAX_HANDSHAKES));
    let me = node.endpoint_id();
    while let Some(pending) = node.accept().await {
        // Too many handshakes at once: dropping it refuses the connection.
        let Ok(slot) = slots.clone().try_acquire_owned() else {
            continue;
        };
        let (clips, host, shared) = (clips.clone(), host.clone(), shared.clone());
        tokio::spawn(async move {
            let _slot = slot;
            let Ok(conn) = pending.accept().await else {
                return;
            };
            if conn.alpn() == CLIP_ALPN {
                match clips {
                    Some(clips) => {
                        if let Err(e) = clips.try_send(conn) {
                            e.into_inner().turn_away("busy");
                        }
                    }
                    None => conn.turn_away("not syncing"),
                }
            } else if conn.alpn() == PAIR_ALPN {
                let inbox = host.lock().unwrap_or_else(|p| p.into_inner()).clone();
                match inbox {
                    Some(inbox) => {
                        if let Err(e) = inbox.try_send(conn) {
                            e.into_inner().turn_away("busy");
                        }
                    }
                    None => conn.turn_away("no pairing code is shown"),
                }
            } else if conn.alpn() == MESH_ALPN {
                receive_mesh(conn, &shared, me).await;
            } else {
                conn.turn_away("not supported");
            }
        });
    }
}

/// Takes a batch of mesh messages from one of my devices (anyone else is
/// refused before anything is read), applies it, and only then confirms it.
async fn receive_mesh(conn: Accepted, shared: &Shared, me: EndpointId) {
    let dir = &shared.dir;
    let r = conn
        .mesh_msgs_then(
            |id| mesh::my_device(dir, id),
            |from, msgs| {
                let applied = {
                    let _edit = shared.mesh_edit.lock().unwrap_or_else(|p| p.into_inner());
                    mesh::receive(dir, me, from, &msgs)
                };
                // Changed something, or failed half-way (it may have): the
                // session manager looks again. A batch that changed nothing
                // does not disturb it.
                if !matches!(&applied, Ok(a) if a.is_empty()) {
                    shared.paired_rev.send_modify(|r| *r += 1);
                }
                let applied = applied?;
                let by = printable(&config::Paired::load(dir).unwrap_or_default().name(&from));
                for a in &applied {
                    match a {
                        mesh::Applied::Added { id, name } => {
                            shared
                                .introduced
                                .lock()
                                .unwrap_or_else(|p| p.into_inner())
                                .insert(*id, std::time::Instant::now());
                            let notice = format!("{} added (introduced by {by})", printable(name));
                            eprintln!("{notice}");
                            shared.status.send_modify(|s| s.notice = Some(notice));
                        }
                        mesh::Applied::Forgot { id, name } => {
                            eprintln!("{by} removed {id} from this device's paired devices");
                            // Shown like an introduction: something another
                            // device changed here (only if it was paired here).
                            if let Some(name) = name {
                                let notice = format!("{} removed (by {by})", printable(name));
                                shared.status.send_modify(|s| s.notice = Some(notice));
                            }
                        }
                    }
                }
                Ok(())
            },
        )
        .await;
    if let Err(e) = r {
        eprintln!("{}", printable(&format!("{e:#}")));
    }
}

/// The pairing in progress (at most one).
#[derive(Default)]
struct Pairing {
    task: Option<tokio::task::JoinHandle<()>>,
}

impl Pairing {
    /// Stops the pairing in progress and waits until it has ended, so its own
    /// rollback is done before a new pairing starts. (Host attempts it ran
    /// may still end a moment later: the shared [`pair::FileStore`] keeps
    /// their late rollback from touching a newer pairing.)
    async fn cancel(&mut self) {
        if let Some(t) = self.task.take() {
            t.abort();
            let _ = t.await;
        }
    }
}

/// Answers the handle's commands until every handle is gone.
async fn commands(
    node: &Arc<Node>,
    shared: &Arc<Shared>,
    mut cmds: mpsc::UnboundedReceiver<Cmd>,
    host_inbox: &HostInbox,
    pairing: &mut Pairing,
) {
    let opts = &shared.opts;
    while let Some(cmd) = cmds.recv().await {
        match cmd {
            Cmd::Addr(reply) => {
                let _ = reply.send(node.addr());
            }
            Cmd::AddAddr(addr) => node.add_addr(addr),
            Cmd::PauseFor(gen_, ends) => {
                let shared = shared.clone();
                tokio::spawn(async move {
                    tokio::time::sleep_until(tokio::time::Instant::from_std(ends)).await;
                    shared.end_timed_pause(gen_);
                });
            }
            Cmd::CancelPairing => {
                pairing.cancel().await;
                *host_inbox.lock().unwrap_or_else(|p| p.into_inner()) = None;
                shared
                    .status
                    .send_if_modified(|s| set_pairing(s, PairingState::Idle));
            }
            Cmd::Host(reply) => {
                pairing.cancel().await;
                let pin = match new_pin() {
                    Ok(p) => p,
                    Err(e) => {
                        let _ = reply.send(Err(e));
                        continue;
                    }
                };
                let (inbox_tx, inbox) = mpsc::channel(MAX_HANDSHAKES);
                *host_inbox.lock().unwrap_or_else(|p| p.into_inner()) = Some(inbox_tx.clone());
                let (result_tx, result) = oneshot::channel();
                let _ = reply.send(Ok(HostPairing {
                    pin: pin.clone(),
                    code: node.endpoint_id(),
                    result,
                }));
                shared
                    .status
                    .send_modify(|s| s.pairing = PairingState::Waiting);
                let beacon = opts
                    .beacon
                    .map(|port| tokio::spawn(pair::announce(node.endpoint_id(), port)));
                let task = pair::host(
                    node.clone(),
                    shared.store.clone(),
                    opts.name.clone(),
                    pin,
                    inbox,
                    opts.host_window,
                );
                let (shared, host_inbox) = (shared.clone(), host_inbox.clone());
                pairing.task = Some(tokio::spawn(async move {
                    // Stops the announcements and the inbox however this ends
                    // (also when cancelled).
                    let _cleanup = HostCleanup {
                        beacon,
                        inbox: host_inbox,
                        mine: inbox_tx,
                    };
                    let r = task.await;
                    finish_pairing(&shared, &r);
                    let _ = result_tx.send(r);
                }));
            }
            Cmd::Join(target, pin, reply) => {
                pairing.cancel().await;
                *host_inbox.lock().unwrap_or_else(|p| p.into_inner()) = None;
                shared
                    .status
                    .send_modify(|s| s.pairing = PairingState::Joining);
                let (node, shared) = (node.clone(), shared.clone());
                pairing.task = Some(tokio::spawn(async move {
                    let r = pair::join(
                        &node,
                        &shared.store,
                        &shared.opts.name,
                        target,
                        &pin,
                        shared.opts.beacon,
                    )
                    .await;
                    finish_pairing(&shared, &r);
                    let _ = reply.send(r);
                }));
            }
        }
    }
}

/// Sync has stopped: nobody is connected any more.
fn clear_connected(s: &mut Status) {
    // A held copy lives in the hub, so it goes with it.
    s.held_suspect = None;
    s.connected = None;
    s.connected_id = None;
    s.peer_passwords = None;
    s.connected_count = 0;
    for d in &mut s.devices {
        if d.connected {
            d.connected = false;
            d.peer_passwords = None;
            d.state = DeviceState::NotNearby;
        }
    }
}

fn set_pairing(s: &mut Status, p: PairingState) -> bool {
    let changed = s.pairing != p;
    s.pairing = p;
    changed
}

fn finish_pairing(shared: &Shared, r: &anyhow::Result<Paired>) {
    let state = match r {
        Ok(peer) => {
            shared.paired_rev.send_modify(|n| *n += 1);
            PairingState::Paired(peer.name.clone())
        }
        Err(e) => PairingState::Failed(format!("{e:#}")),
    };
    shared.status.send_modify(|s| s.pairing = state);
}

struct HostCleanup {
    beacon: Option<tokio::task::JoinHandle<()>>,
    inbox: HostInbox,
    mine: mpsc::Sender<Accepted>,
}

impl Drop for HostCleanup {
    fn drop(&mut self) {
        if let Some(b) = self.beacon.take() {
            b.abort();
        }
        let mut slot = self.inbox.lock().unwrap_or_else(|p| p.into_inner());
        // Only our own inbox: a newer pairing may have replaced it already.
        if slot.as_ref().is_some_and(|s| s.same_channel(&self.mine)) {
            *slot = None;
        }
    }
}

/// The devices syncing with us right now, and what each said about passwords
/// (`None`: not yet).
pub type Live = BTreeMap<EndpointId, Option<bool>>;

/// Builds the device list: paired devices first (in pairing order), then
/// unpaired ones seen nearby. A device in `live` is connected; its entry is
/// its password answer.
pub fn device_states(
    paired: &config::Paired,
    trust: &config::Trust,
    live: &Live,
    nearby: &BTreeSet<EndpointId>,
) -> Vec<DeviceStatus> {
    let mut out: Vec<DeviceStatus> = paired
        .devices
        .iter()
        .map(|d| {
            let session = live.get(&d.id);
            let t = trust.get(&d.id);
            DeviceStatus {
                id: d.id,
                name: d.name.clone(),
                state: if session.is_some() {
                    DeviceState::Connected
                } else if nearby.contains(&d.id) {
                    DeviceState::Nearby
                } else {
                    DeviceState::NotNearby
                },
                peer_passwords: session.copied().flatten(),
                connected: session.is_some(),
                owner: t.owner,
                auto: t.auto,
                passwords_allowed: t.passwords,
            }
        })
        .collect();
    out.extend(
        nearby
            .iter()
            .filter(|id| !paired.contains(id))
            .map(|id| DeviceStatus {
                id: *id,
                name: short_id(id),
                state: DeviceState::NearbyUnpaired,
                peer_passwords: None,
                connected: false,
                owner: config::Owner::Unasked,
                auto: false,
                passwords_allowed: false,
            }),
    );
    out
}

/// Puts a new device list in the status, with the parts derived from it:
/// [`Status::connected_count`], and the single-device fields
/// ([`Status::connected`], [`Status::connected_id`], [`Status::peer_passwords`])
/// set only when exactly one device is connected. True if anything changed.
fn show_devices(s: &mut Status, devices: Vec<DeviceStatus>) -> bool {
    let connected: Vec<&DeviceStatus> = devices.iter().filter(|d| d.connected).collect();
    let count = connected.len();
    let (name, id, passwords) = match connected.as_slice() {
        [one] => (Some(printable(&one.name)), Some(one.id), one.peer_passwords),
        _ => (None, None, None),
    };
    let changed = devices != s.devices
        || count != s.connected_count
        || name != s.connected
        || id != s.connected_id
        || passwords != s.peer_passwords;
    s.devices = devices;
    s.connected_count = count;
    s.connected = name;
    s.connected_id = id;
    s.peer_passwords = passwords;
    changed
}

/// "device 1a2b3c" for a device we have no name for.
pub fn short_id(id: &EndpointId) -> String {
    format!("device {}", &id.to_string()[..6])
}

/// Keeps `status.devices` (and what is derived from it, see [`show_devices`])
/// up to date: on a nearby change, a connect/disconnect, or every few seconds
/// (paired list or trust switches changed on disk).
async fn track_devices(
    dir: &Path,
    mut nearby: watch::Receiver<BTreeSet<EndpointId>>,
    status: &watch::Sender<Status>,
    mut live: watch::Receiver<Live>,
) {
    let mut own = status.subscribe();
    // False once discovery stopped (or never started): refresh on the timer only.
    let mut discovery = nearby.has_changed().is_ok();
    loop {
        if let Ok(paired) = config::Paired::load(dir) {
            // Display only. Unreadable: every device shows as unasked, as
            // its link treats it (never as "my device" with both switches on).
            let trust = config::Trust::load(dir).unwrap_or_else(|_| {
                let mut t = config::Trust::default();
                for d in &paired.devices {
                    t.set(d.id, config::DeviceTrust::unasked());
                }
                t
            });
            let seen = nearby.borrow_and_update().clone();
            let now = live.borrow_and_update().clone();
            status
                .send_if_modified(|s| show_devices(s, device_states(&paired, &trust, &now, &seen)));
        }
        own.borrow_and_update();
        tokio::select! {
            r = nearby.changed(), if discovery => discovery = r.is_ok(),
            _ = live.changed() => {}
            _ = own.changed() => {}
            _ = tokio::time::sleep(Duration::from_secs(3)) => {}
        }
    }
}

/// Pause before dialling the paired devices again.
const REDIAL: Duration = Duration::from_secs(5);

/// How long a paired device that refused us as unknown ("pair again") is not
/// dialled. A new pairing or a forget ends the wait at once.
pub const REFUSED_BACKOFF: Duration = Duration::from_secs(60);

/// Paired devices that refused us as unknown: how often in a row, and until
/// when they are not dialled.
///
/// The first refusal is retried soon and not reported: right after a pairing
/// the other side may still hold us as provisional for a moment (its
/// confirmation is on the way). From the second on it really forgot us: the
/// app says "pair again" and the device is left alone for [`REFUSED_BACKOFF`].
#[derive(Default)]
struct Refused(std::collections::HashMap<EndpointId, (tokio::time::Instant, u32)>);

impl Refused {
    /// Notes a refusal; true if it is to be reported ("pair again").
    fn note(&mut self, id: EndpointId, now: tokio::time::Instant) -> bool {
        let e = self.0.entry(id).or_insert((now, 0));
        e.1 += 1;
        let report = e.1 > 1;
        e.0 = now + if report { REFUSED_BACKOFF } else { REDIAL };
        report
    }

    /// Notes a refusal from a device we were introduced to lately: tried again
    /// after [`REDIAL`], never reported (always `false`), not counted.
    fn note_graced(&mut self, id: EndpointId, now: tokio::time::Instant) -> bool {
        let e = self.0.entry(id).or_insert((now, 0));
        e.0 = now + REDIAL;
        false
    }

    /// True if `id` may be dialled (its wait, if any, ran out).
    fn may_dial(&self, id: &EndpointId, now: tokio::time::Instant) -> bool {
        self.0.get(id).is_none_or(|(until, _)| *until <= now)
    }

    /// A real session with `id`: its refusals are over.
    fn answered(&mut self, id: &EndpointId) {
        self.0.remove(id);
    }

    fn clear(&mut self) {
        self.0.clear();
    }
}

/// How often the session manager re-reads the paired list: ends the sessions
/// of devices no longer trusted (forgotten, or a pairing of them in flight)
/// and dials the devices that are due.
const ROUND: Duration = Duration::from_secs(1);

/// Pause before dialling a device again after its session ended.
const AFTER_SESSION: Duration = Duration::from_secs(1);

/// How often the sessions are looked at: whether the peer answered yet, and
/// its password setting (cheap atomic reads).
const PEER_LOOK: Duration = Duration::from_millis(50);

/// One session with a paired device; its link lives in the hub.
struct Session {
    /// Its paired name (printable).
    name: String,
    /// To learn whether it answered, what it says about passwords, and
    /// whether it refused us.
    link: ClipLink,
    /// The policy the hub was last given for this link.
    policy: LinkPolicy,
    /// It answered: shown as connected.
    answered: bool,
}

/// A connection being opened, outside the manager loop.
enum Opening {
    /// A dial of a paired device.
    Dialed(EndpointId, anyhow::Result<(ClipTx, ClipRx)>),
    /// An incoming connection, after its greeting.
    Accepted(anyhow::Result<(ClipTx, ClipRx)>),
}

/// The session manager: one session per paired device, each a link of the
/// hub. Of two devices the one with the smaller key dials (every due device in
/// parallel), the other waits. A new connection from a device replaces that
/// device's own session only (it restarted and its old connection is dead).
/// "Connected" means the device really answered: a v0.2.0 device busy with
/// another one lets the connection in, then turns it away without answering;
/// it is tried again later and never shown connected.
async fn serve(
    node: &Arc<Node>,
    shared: &Shared,
    links: mpsc::Sender<LinkCmd>,
    mut hub: mpsc::UnboundedReceiver<HubEvent>,
    mut incoming: mpsc::Receiver<Accepted>,
) -> anyhow::Result<()> {
    let mut m = Manager {
        shared,
        links,
        me: node.endpoint_id(),
        sessions: HashMap::new(),
        dialing: HashSet::new(),
        dial_tasks: HashMap::new(),
        not_before: HashMap::new(),
        refused: Refused::default(),
        // Read again on the first round; unreadable now: nobody yet.
        paired: config::Paired::load(&shared.dir).unwrap_or_default(),
        node: node.clone(),
        delivering: HashSet::new(),
        mesh_tasks: HashMap::new(),
        mesh_due: HashMap::new(),
    };
    let mut outbox_rev = shared.outbox_rev.subscribe();
    // Mesh deliveries running, one per device at most: (device, it took them).
    let mut mesh_jobs: JoinSet<(EndpointId, Delivery)> = JoinSet::new();
    let mut paired_rev = shared.paired_rev.subscribe();
    let mut seen_rev = *paired_rev.borrow_and_update();
    let mut opening: JoinSet<Opening> = JoinSet::new();
    let mut round = tokio::time::interval(ROUND);
    round.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut look = tokio::time::interval(PEER_LOOK);
    look.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            _ = round.tick() => {
                let rev = *paired_rev.borrow_and_update();
                if rev != seen_rev {
                    // Paired again or forgotten: a refusal from before no longer holds.
                    seen_rev = rev;
                    m.refused.clear();
                    shared.status.send_if_modified(|s| s.refused_by.take().is_some());
                }
                m.round(node, &mut opening).await;
                m.deliver_due(&mut mesh_jobs);
            }
            // Messages were queued: try the connected devices at once.
            _ = outbox_rev.changed() => {
                m.mesh_due.clear();
                m.deliver_due(&mut mesh_jobs);
            }
            Some(done) = mesh_jobs.join_next_with_id(), if !mesh_jobs.is_empty() => {
                let (task, how) = match done {
                    Ok((task, (_, how))) => (task, how),
                    Err(e) => (e.id(), Delivery::Failed),
                };
                if let Some(id) = m.mesh_tasks.remove(&task) {
                    m.delivering.remove(&id);
                    match how {
                        // More may wait (a full batch, or queued meanwhile):
                        // the next round looks.
                        Delivery::Took => {
                            m.mesh_due.remove(&id);
                        }
                        // Introduced from here lately: it may still be asking
                        // its user about us. Tried again soon.
                        Delivery::Refused if m.introducing(&id) => {
                            m.mesh_due.insert(id, tokio::time::Instant::now() + REDIAL);
                        }
                        Delivery::Refused | Delivery::Failed => {}
                    }
                }
            }
            // Paired list changed (a new device to dial): a round at once.
            _ = paired_rev.changed() => round.reset_immediately(),
            _ = look.tick() => {
                // A device that just answered gets what waits for it at once
                // (otherwise the round looks, once a second).
                let up = m.look();
                if !up.is_empty() {
                    for id in up {
                        m.mesh_due.remove(&id);
                    }
                    m.deliver_due(&mut mesh_jobs);
                }
            }
            conn = incoming.recv() => {
                let Some(conn) = conn else { return Ok(()) };
                // The greeting may take a while: not in this loop.
                let dir = shared.dir.clone();
                opening.spawn(async move {
                    Opening::Accepted(match config::Paired::load(&dir) {
                        Ok(fresh) => conn.clip_channel_from(|id| fresh.trusts(id)).await,
                        Err(e) => Err(e),
                    })
                });
            }
            Some(done) = opening.join_next_with_id(), if !opening.is_empty() => {
                let done = match done {
                    Ok((task, done)) => {
                        m.dial_tasks.remove(&task);
                        done
                    }
                    // A task that panicked: its device must not stay "being
                    // dialled" for ever.
                    Err(e) => {
                        if let Some(id) = m.dial_tasks.remove(&e.id()) {
                            m.dialing.remove(&id);
                            m.not_before.insert(id, tokio::time::Instant::now() + REDIAL);
                        }
                        continue;
                    }
                };
                match done {
                    Opening::Dialed(id, r) => {
                        m.dialing.remove(&id);
                        match r {
                            Ok((tx, rx)) => m.start(tx, rx).await,
                            // Refused while the dial was being set up: counted
                            // like a refusal during a session.
                            Err(e) if core_net::is_refusal(&e) => {
                                let peer = printable(&m.paired.name(&id));
                                let graced = m.graced(&id);
                                note_refusal(&mut m.refused, &shared.status, &peer, id, graced);
                            }
                            Err(_) => {
                                m.not_before.insert(id, tokio::time::Instant::now() + REDIAL);
                            }
                        }
                    }
                    Opening::Accepted(Ok((tx, rx))) => m.start(tx, rx).await,
                    Opening::Accepted(Err(e)) => eprintln!("{}", printable(&format!("{e:#}"))),
                }
            }
            event = hub.recv() => match event {
                // The hub only stops once this has returned.
                None => bail!("the sync hub stopped"),
                Some(HubEvent::LinkEnded { peer, error }) => {
                    // The event names no link: it may be about one replaced
                    // already. Ending the current one too keeps the hub and
                    // this list in step (at worst the device reconnects).
                    let _ = m.links.send(LinkCmd::Down { peer }).await;
                    if let Some(s) = m.sessions.remove(&peer) {
                        m.ended(peer, s, error);
                    }
                }
                Some(HubEvent::Local(event)) => report_event(&shared.status, event, None),
                Some(HubEvent::Sync(peer, event)) => {
                    let name = m.name(&peer);
                    report_event(&shared.status, event, Some((peer, name)));
                }
            },
        }
    }
}

/// The state of [`serve`].
struct Manager<'a> {
    shared: &'a Shared,
    links: mpsc::Sender<LinkCmd>,
    me: EndpointId,
    sessions: HashMap<EndpointId, Session>,
    /// Devices being dialled right now.
    dialing: HashSet<EndpointId>,
    /// The dial tasks running, and whom each dials.
    dial_tasks: HashMap<tokio::task::Id, EndpointId>,
    /// Not dialled before this moment (a failed dial, a session that ended).
    not_before: HashMap<EndpointId, tokio::time::Instant>,
    refused: Refused,
    /// The paired list as last read.
    paired: config::Paired,
    node: Arc<Node>,
    /// Devices a mesh delivery runs for right now.
    delivering: HashSet<EndpointId>,
    /// The mesh delivery tasks running, and for whom.
    mesh_tasks: HashMap<tokio::task::Id, EndpointId>,
    /// No mesh delivery to this device before this moment (it failed, or
    /// had nothing it could send).
    mesh_due: HashMap<EndpointId, tokio::time::Instant>,
}

impl Manager<'_> {
    /// A device's printable name.
    fn name(&self, id: &EndpointId) -> String {
        match self.sessions.get(id) {
            Some(s) => s.name.clone(),
            None => printable(&self.paired.name(id)),
        }
    }

    /// Re-reads the paired list, ends the sessions of devices no longer
    /// trusted, and dials every device that is due.
    async fn round(&mut self, node: &Arc<Node>, opening: &mut JoinSet<Opening>) {
        // Re-read every time: a device removed with  clipd forget  (or newly
        // paired, or a pending line of a pairing in flight) counts at once.
        // Unreadable for a moment (e.g. a virus scanner has it open): not
        // proof that a device was forgotten, so the last list stays.
        match config::Paired::load(&self.shared.dir) {
            Ok(p) => self.paired = p,
            Err(e) => eprintln!("{e:#} - trying again in a moment"),
        }
        self.refresh_policies();
        let gone: Vec<EndpointId> = self
            .sessions
            .keys()
            .filter(|id| !self.paired.trusts(id))
            .copied()
            .collect();
        for id in gone {
            let _ = self.links.send(LinkCmd::Down { peer: id }).await;
            if let Some(s) = self.sessions.remove(&id) {
                eprintln!(
                    "{} is no longer trusted (forgotten, or a pairing of it is in flight) - stopped syncing with it",
                    s.name
                );
                self.forget_live(&id);
                self.not_before
                    .insert(id, tokio::time::Instant::now() + AFTER_SESSION);
            }
        }
        let now = tokio::time::Instant::now();
        // Of two paired devices, the one with the smaller key dials and the
        // other waits, so they never open two connections to each other. A
        // device that refused us lately is left alone for a while.
        let due: Vec<EndpointId> = self
            .paired
            .devices
            .iter()
            .map(|d| d.id)
            .filter(|id| self.me.as_bytes() < id.as_bytes())
            .filter(|id| self.paired.trusts(id))
            .filter(|id| !self.sessions.contains_key(id) && !self.dialing.contains(id))
            .filter(|id| self.refused.may_dial(id, now))
            .filter(|id| self.not_before.get(id).is_none_or(|t| *t <= now))
            .collect();
        for id in due {
            self.dialing.insert(id);
            let node = node.clone();
            let task =
                opening.spawn(async move { Opening::Dialed(id, node.connect_clip(id).await) });
            self.dial_tasks.insert(task.id(), id);
        }
    }

    /// Gives the hub the saved switches of every running link whose policy
    /// differs (the switch was set while the hub's queue was full, or the file
    /// was edited by hand), and of every link whose switches were set through
    /// the handle since the last look (what the handle sent may not be what
    /// the hub has now). Unreadable: nothing changes.
    fn refresh_policies(&mut self) {
        let mut touched = self
            .shared
            .trust_edit
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let Ok(trust) = config::Trust::load(&self.shared.dir) else {
            return;
        };
        for (peer, s) in self.sessions.iter_mut() {
            let t = trust.get(peer);
            let policy = LinkPolicy {
                auto: t.auto,
                passwords: t.passwords,
            };
            if (policy != s.policy || touched.contains(peer))
                && self
                    .links
                    .try_send(LinkCmd::Policy {
                        peer: *peer,
                        policy,
                    })
                    .is_ok()
            {
                s.policy = policy;
                touched.remove(peer);
            }
        }
        // No session: a link started later reads the file itself, and the
        // comparison above catches one that read it before the change.
        let sessions = &self.sessions;
        touched.retain(|id| sessions.contains_key(id));
    }

    /// A connection is ready: it becomes the device's session (replacing an
    /// older one of the same device), if the device is still trusted.
    async fn start(&mut self, tx: ClipTx, rx: ClipRx) {
        let peer = tx.peer_id();
        // Check again right before syncing: the device may have been forgotten
        // while we were dialling it. Unreadable: not trusted now (it tries
        // again).
        let trusted = match config::Paired::load(&self.shared.dir) {
            Ok(now) => now.trusts(&peer).then_some(now),
            Err(e) => {
                eprintln!("{e:#} - not syncing with {peer} for now");
                None
            }
        };
        let Some(now) = trusted else {
            tx.close();
            return;
        };
        let name = printable(&now.name(&peer));
        // The list this session was accepted on: if the next round cannot read
        // it, the older one may not have this device yet and would end it.
        self.paired = now;
        // Its switches as they are now (fail closed if they cannot be read).
        let trust = match config::Trust::load(&self.shared.dir) {
            Ok(t) => t.get(&peer),
            Err(e) => {
                eprintln!("{e:#} - sending nothing to {name} automatically");
                config::DeviceTrust::unasked()
            }
        };
        let policy = LinkPolicy {
            auto: trust.auto,
            passwords: trust.passwords,
        };
        let link = tx.link();
        let up = LinkCmd::Up {
            peer,
            tx,
            rx,
            policy,
        };
        if self.links.send(up).await.is_err() {
            return; // the hub stopped: so does sync, right after this
        }
        let session = Session {
            name: name.clone(),
            link,
            policy,
            answered: false,
        };
        if self.sessions.insert(peer, session).is_some() {
            // It restarted (app, sleep, network change): its old connection is
            // dead, but QUIC would only notice after its idle timeout. Its id
            // is proven by its key, so no other device can take this over.
            eprintln!("{name} connected again - replacing the old connection");
            // Connected again once the new connection answers.
            self.forget_live(&peer);
        }
    }

    /// A session's link ended by itself.
    fn ended(&mut self, peer: EndpointId, s: Session, error: Option<String>) {
        self.forget_live(&peer);
        if s.link.was_refused() {
            let graced = self.graced(&peer);
            note_refusal(
                &mut self.refused,
                &self.shared.status,
                &s.name,
                peer,
                graced,
            );
            return;
        }
        let answered = s.link.answered();
        if answered {
            // A real session: a refusal from before is over.
            self.refused.answered(&peer);
            self.shared.status.send_if_modified(|st| {
                let was = st.refused_by.as_deref() == Some(s.name.as_str());
                if was {
                    st.refused_by = None;
                }
                was
            });
        }
        match error {
            None => eprintln!("stopped syncing with {}", s.name),
            Some(e) => eprintln!("lost {}: {}", s.name, printable(&e)),
        }
        // A device that never answered (e.g. a v0.2.0 one busy with another
        // device) waits longer before the next try.
        let wait = if answered { AFTER_SESSION } else { REDIAL };
        self.not_before
            .insert(peer, tokio::time::Instant::now() + wait);
    }

    /// Looks at every session: a device that answered shows as connected,
    /// with its password setting kept live. Returns the devices that answered
    /// just now.
    fn look(&mut self) -> Vec<EndpointId> {
        let mut now_up = Vec::new();
        for (id, s) in self.sessions.iter_mut() {
            if !s.answered && s.link.answered() {
                s.answered = true;
                now_up.push(*id);
                eprintln!("syncing with {} - copy something on either device", s.name);
            }
        }
        let sessions = &self.sessions;
        // Only real changes: the tray redraws on every status change.
        self.shared.live.send_if_modified(|live| {
            let mut changed = false;
            for (id, s) in sessions.iter().filter(|(_, s)| s.answered) {
                let now = s.link.peer_passwords();
                if live.get(id) != Some(&now) {
                    live.insert(*id, now);
                    changed = true;
                }
            }
            changed
        });
        now_up
    }

    /// Starts a mesh delivery to every connected device that has messages
    /// waiting, is due, and has no delivery running. Each runs as a task of
    /// its own: a device that does not answer costs up to the mesh timeout,
    /// never this loop.
    fn deliver_due(&mut self, jobs: &mut JoinSet<(EndpointId, Delivery)>) {
        let now = tokio::time::Instant::now();
        let due: Vec<EndpointId> = self
            .sessions
            .iter()
            .filter(|(id, s)| {
                s.answered
                    && !self.delivering.contains(*id)
                    && self.mesh_due.get(*id).is_none_or(|t| *t <= now)
            })
            .map(|(id, _)| *id)
            .collect();
        if due.is_empty() {
            return;
        }
        let Ok(outbox) = mesh::Outbox::load(&self.shared.dir) else {
            return; // unreadable for a moment: next round
        };
        for id in due {
            if !outbox.entries().iter().any(|(to, _)| *to == id) {
                // Nothing for it: not looked at again until something is
                // queued (which clears this) or it comes up again.
                self.mesh_due.insert(id, now + MESH_RETRY);
                continue;
            }
            // A forget everywhere is running: the next round tries again.
            let Some(ticket) = self.shared.flights.board() else {
                continue;
            };
            self.mesh_due.insert(id, now + MESH_RETRY);
            self.delivering.insert(id);
            let (node, dir) = (self.node.clone(), self.shared.dir.clone());
            let task = jobs.spawn(async move {
                let how = deliver_mesh(&node, &dir, id).await;
                drop(ticket);
                (id, how)
            });
            self.mesh_tasks.insert(task.id(), id);
        }
    }

    /// We were introduced to `id` lately: it may not know us yet.
    fn graced(&self, id: &EndpointId) -> bool {
        self.shared
            .introduced
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .is_some_and(|t| t.elapsed() < INTRODUCED_GRACE)
    }

    /// `id` was introduced from here lately: it may still be asking its user
    /// whether this is "my device" (and refuse our news until then).
    fn introducing(&self, id: &EndpointId) -> bool {
        self.shared
            .introducing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(id)
            .is_some_and(|t| t.elapsed() < INTRODUCED_GRACE)
    }

    /// `id` is no longer shown as connected.
    fn forget_live(&self, id: &EndpointId) {
        self.shared
            .live
            .send_if_modified(|live| live.remove(id).is_some());
    }
}

/// How long a connected device that did not take its mesh messages (an older
/// version without the mesh channel, or it refused) waits before the next try.
/// A device introduced from here lately that refused is tried again after
/// [`REDIAL`] instead (see [`Shared::introducing`]).
const MESH_RETRY: Duration = Duration::from_secs(60);

/// How a mesh delivery ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Delivery {
    /// The device took the batch (removed from the outbox).
    Took,
    /// The device refused us (we are not "my device" there, or not yet).
    Refused,
    /// Nothing to send, or it did not work (kept for a later try).
    Failed,
}

/// Sends `peer` its next batch of mesh messages. Only [`Delivery::Took`]
/// removes them from the outbox; anything else keeps them for a later try.
async fn deliver_mesh(node: &Node, dir: &Path, peer: EndpointId) -> Delivery {
    let batch = match mesh::next_batch(dir, &peer) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("{e:#} - mesh messages wait");
            return Delivery::Failed;
        }
    };
    if batch.is_empty() {
        return Delivery::Failed;
    }
    if let Err(e) = node.send_mesh(peer, &batch).await {
        eprintln!(
            "{peer} did not take the news about your devices (tries again later): {}",
            printable(&format!("{e:#}"))
        );
        return if core_net::is_refusal(&e) {
            Delivery::Refused
        } else {
            Delivery::Failed
        };
    }
    match mesh::Outbox::update(dir, |o| {
        let changed = o.remove_sent(&peer, &batch);
        ((), changed)
    }) {
        Ok(()) => Delivery::Took,
        Err(e) => {
            // Sent again later: harmless, the peer applies a batch twice the same.
            eprintln!("{e:#}");
            Delivery::Failed
        }
    }
}

/// Counts one hub event into the status; `peer`: the device it is about
/// (key, printable name).
fn report_event(
    status: &watch::Sender<Status>,
    event: SyncEvent,
    peer: Option<(EndpointId, String)>,
) {
    match event {
        SyncEvent::PasswordHeldBack => status.send_modify(|s| {
            s.passwords_held_back = s.passwords_held_back.wrapping_add(1);
            s.held_back_id = peer.as_ref().map(|(id, _)| *id);
            s.held_back_by = peer.map(|(_, name)| name);
        }),
        SyncEvent::SuspectHeld { app } => status.send_modify(|s| {
            s.suspects_held = s.suspects_held.wrapping_add(1);
            s.held_suspect = Some(HeldSuspect { app });
        }),
        SyncEvent::HeldCleared => status.send_modify(|s| s.held_suspect = None),
        SyncEvent::CopyIgnored { app } => status.send_modify(|s| {
            s.ignored_copies = s.ignored_copies.wrapping_add(1);
            s.last_copy_ignored = true;
            s.last_copy_app = app;
        }),
        SyncEvent::LocalCopy { app } => status.send_modify(|s| {
            s.last_copy_ignored = false;
            s.last_copy_app = app;
        }),
    }
}

/// It forgot us: say so (also in the status, for the app), and do not dial it
/// again and again (see [`Refused`]).
/// `graced`: we were introduced to it lately, so it may simply not know us
/// yet: tried again soon, never reported.
fn note_refusal(
    refused: &mut Refused,
    status: &watch::Sender<Status>,
    peer: &str,
    id: EndpointId,
    graced: bool,
) {
    let now = tokio::time::Instant::now();
    if graced {
        refused.note_graced(id, now);
        return;
    }
    if refused.note(id, now) {
        eprintln!("{peer} does not know this device any more - pair again");
        status.send_modify(|s| s.refused_by = Some(peer.to_owned()));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    #[test]
    fn states_cover_connected_nearby_not_nearby_and_unpaired() {
        let mut paired = config::Paired::default();
        paired.add(id(1), "Mac");
        paired.add(id(2), "iPhone");
        paired.add(id(3), "Laptop");
        let nearby: BTreeSet<_> = [id(1), id(3), id(9)].into();
        let live: Live = [(id(1), Some(false))].into();
        let list = device_states(&paired, &config::Trust::default(), &live, &nearby);
        let states: Vec<_> = list.iter().map(|d| (d.name.as_str(), d.state)).collect();
        assert_eq!(states[0], ("Mac", DeviceState::Connected));
        assert_eq!(states[1], ("iPhone", DeviceState::NotNearby));
        assert_eq!(states[2], ("Laptop", DeviceState::Nearby));
        assert_eq!(list[3].state, DeviceState::NearbyUnpaired);
        // The peer's password setting belongs to the connected device only.
        assert_eq!(list[0].peer_passwords, Some(false));
        assert!(list[1..].iter().all(|d| d.peer_passwords.is_none()));
        assert!(list[0].connected && list[1..].iter().all(|d| !d.connected));
        // No trust line: an old pairing, my device.
        assert_eq!(list[1].owner, config::Owner::Mine);
        assert!(list[1].auto && list[1].passwords_allowed);
        assert_eq!(list[3].owner, config::Owner::Unasked);
        assert_eq!(list[3].id, id(9));
        assert!(list[3].name.starts_with("device "));
        assert_eq!(list.len(), 4);
    }
    /// Race fix: a device we were introduced to lately may not know us yet;
    /// its refusals are retried soon and never reported.
    #[test]
    fn a_fresh_introduction_refusing_is_retried_soon_and_not_reported() {
        let t0 = tokio::time::Instant::now();
        let mut r = Refused::default();
        for i in 0..5u32 {
            let t = t0 + REDIAL * i;
            assert!(!r.note_graced(id(1), t), "never reported");
            assert!(!r.may_dial(&id(1), t + REDIAL - Duration::from_millis(1)));
            assert!(r.may_dial(&id(1), t + REDIAL), "no long wait");
        }
        // Outside the grace: counted as usual (the first one free).
        assert!(!r.note(id(2), t0));
        assert!(r.note(id(2), t0 + REDIAL));
    }

    /// Fix I-2: a forget everywhere waits for deliveries in flight, and none
    /// starts while it runs.
    #[test]
    fn a_forget_waits_for_mesh_deliveries_in_flight() {
        let f = Arc::new(Flights::default());
        let ticket = f.board().expect("no forget running");
        let f2 = f.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let waiter = std::thread::spawn(move || {
            let gate = f2.close(Duration::from_secs(10));
            tx.send(gate.waited_out).unwrap();
            // While the gate is held, no new delivery boards.
            assert!(f2.board().is_none());
            drop(gate);
        });
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "the forget must wait for the delivery"
        );
        drop(ticket);
        assert!(
            rx.recv_timeout(Duration::from_secs(5)).unwrap(),
            "done in time"
        );
        waiter.join().unwrap();
        assert!(f.board().is_some(), "open again");
        // A delivery that never ends does not hold a forget for ever.
        let stuck = f.board().unwrap();
        let gate = f.close(Duration::from_millis(100));
        assert!(!gate.waited_out);
        drop(gate);
        drop(stuck);
    }

    /// A device that refused us is retried soon once, then left alone for a
    /// while (and reported).
    #[test]
    fn a_refusing_device_is_left_alone_for_a_while() {
        let t0 = tokio::time::Instant::now();
        let mut r = Refused::default();
        assert!(r.may_dial(&id(1), t0));
        // First refusal: maybe still provisional there; retried after REDIAL.
        assert!(!r.note(id(1), t0), "the first refusal is not reported");
        assert!(!r.may_dial(&id(1), t0 + Duration::from_secs(1)));
        assert!(r.may_dial(&id(2), t0), "only the device that refused");
        let t1 = t0 + REDIAL;
        assert!(r.may_dial(&id(1), t1), "the wait ran out");
        // Second: reported, and a long wait.
        assert!(r.note(id(1), t1));
        assert!(!r.may_dial(&id(1), t1 + REFUSED_BACKOFF - Duration::from_millis(1)));
        assert!(r.may_dial(&id(1), t1 + REFUSED_BACKOFF));
        assert!(r.note(id(1), t1), "still refusing: still reported");
        // A real session ends it; so does a new pairing or forget.
        r.answered(&id(1));
        assert!(r.may_dial(&id(1), t1) && !r.note(id(1), t1));
        r.clear();
        assert!(r.may_dial(&id(1), t0));
    }
}
