//! Sync settings and events, and the one-peer sync entry points (each runs a
//! [`crate::hub`] with a single link).

use std::time::Duration;

use core_net::{ClipRx, ClipTx};
use tokio::sync::{mpsc, watch};

use crate::Clipboard;
use crate::hub::{HubEvent, LinkCmd, LinkPolicy, run_hub};

/// How often the local clipboard is checked.
pub const DEFAULT_POLL: Duration = Duration::from_millis(300);

/// How long a password received from a peer stays on the clipboard.
pub const SECRET_TTL: Duration = Duration::from_secs(30);

/// How long the latest suspect copy waits in memory for "send as normal text".
pub const HELD_TTL: Duration = Duration::from_secs(120);

/// How [`run_sync_with`] behaves.
#[derive(Clone, Copy, Debug)]
pub struct SyncOptions {
    /// How often the local clipboard is checked.
    pub poll: Duration,
    /// Send copied passwords, and accept passwords from the peer. Off by default:
    /// a password only moves when BOTH devices turned this on.
    pub passwords: bool,
    /// How long a received password stays on the clipboard before it is cleared.
    pub secret_ttl: Duration,
    /// How long a held suspect copy waits for the user (see [`HELD_TTL`]).
    pub held_ttl: Duration,
}

impl Default for SyncOptions {
    fn default() -> Self {
        Self {
            poll: DEFAULT_POLL,
            passwords: false,
            secret_ttl: SECRET_TTL,
            held_ttl: HELD_TTL,
        }
    }
}

/// Settings that can change while a session runs (tray app: Pause, the
/// "Also sync passwords" checkbox).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Control {
    /// Nothing is sent or applied while paused; copies made meanwhile are not
    /// sent after resuming.
    pub paused: bool,
    /// See [`SyncOptions::passwords`].
    pub passwords: bool,
    /// Counts every switch to paused. A watch only keeps the latest value, so a
    /// pause and resume that both happen while the loop is busy (e.g. a slow
    /// send) would otherwise go unseen, and a copy made meanwhile would go out.
    pub pauses: u64,
    /// Counts every request to send the held suspect copy as normal text (a
    /// watch only keeps the latest value, so a counter makes each one visible).
    pub send_held: u64,
}

impl Control {
    /// Pauses or resumes, counting the pause (see [`Control::pauses`]).
    pub fn set_paused(&mut self, on: bool) {
        if on && !self.paused {
            self.pauses = self.pauses.wrapping_add(1);
        }
        self.paused = on;
    }

    /// Asks the loop to send the held suspect copy as normal text.
    pub fn request_send_held(&mut self) {
        self.send_held = self.send_held.wrapping_add(1);
    }
}

/// Something the user may want to hear about (the tray shows a notification;
/// the CLI prints its own message either way).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SyncEvent {
    /// A copied password was held back: passwords are on here, but the other
    /// device said it does not accept them.
    PasswordHeldBack,
    /// A copy that looks like a password (no marker) was held back, in memory
    /// only, so the user can send it as normal text. `app` is the app id.
    SuspectHeld { app: Option<String> },
    /// The held suspect copy is gone (sent, or its time ran out).
    HeldCleared,
    /// A copy made in an ignored app was skipped.
    CopyIgnored { app: Option<String> },
    /// A new local copy was handled (sent or held back), any verdict except
    /// ignored. Names the app only, never the text.
    LocalCopy { app: Option<String> },
}

/// [`run_sync_with`] with passwords off.
pub async fn run_sync<C: Clipboard>(
    clip: C,
    tx: ClipTx,
    rx: ClipRx,
    poll: Duration,
) -> anyhow::Result<()> {
    let opts = SyncOptions {
        poll,
        ..SyncOptions::default()
    };
    run_sync_with(clip, tx, rx, opts).await
}

/// Runs until the peer closes the channel (`Ok`) or the connection breaks (`Err`).
///
/// Whatever is on the clipboard when sync starts is NOT sent — only new copies are.
/// A received password still on the clipboard when this returns is cleared.
pub async fn run_sync_with<C: Clipboard>(
    clip: C,
    tx: ClipTx,
    rx: ClipRx,
    opts: SyncOptions,
) -> anyhow::Result<()> {
    let (_keep, ctl) = watch::channel(Control {
        passwords: opts.passwords,
        ..Control::default()
    });
    run_sync_live(clip, tx, rx, opts, ctl).await
}

/// Like [`run_sync_with`], but pause and the password setting follow `ctl` live
/// (`opts.passwords` is ignored). A password setting change is announced to the
/// peer at once; switching it off clears a received password right away.
pub async fn run_sync_live<C: Clipboard>(
    clip: C,
    tx: ClipTx,
    rx: ClipRx,
    opts: SyncOptions,
    ctl: watch::Receiver<Control>,
) -> anyhow::Result<()> {
    run_sync_events(clip, tx, rx, opts, ctl, None).await
}

/// Like [`run_sync_live`], and also reports [`SyncEvent`]s on `events`.
///
/// A hub (see [`run_hub`]) with exactly this one link, sending everything
/// automatically; returns when the link ends.
pub async fn run_sync_events<C: Clipboard>(
    clip: C,
    tx: ClipTx,
    rx: ClipRx,
    opts: SyncOptions,
    ctl: watch::Receiver<Control>,
    events: Option<mpsc::UnboundedSender<SyncEvent>>,
) -> anyhow::Result<()> {
    let peer = tx.peer_id();
    let (cmds, links) = mpsc::channel(1);
    cmds.try_send(LinkCmd::Up {
        peer,
        tx,
        rx,
        policy: LinkPolicy {
            auto: true,
            passwords: true,
        },
    })
    .map_err(|_| anyhow::anyhow!("could not start syncing"))?;
    let (hub_events, mut from_hub) = mpsc::unbounded_channel();
    // Runs in place (not spawned): the clipboard may be borrowed, and dropping
    // this future drops the hub, whose links then close their connections.
    let hub = run_hub(clip, opts, ctl, links, Some(hub_events));
    let driver = async move {
        let mut cmds = Some(cmds);
        let mut ended = None;
        // Ends once the hub has returned (its event sender is gone), so every
        // event it reported is passed on.
        while let Some(event) = from_hub.recv().await {
            match event {
                HubEvent::Local(e) | HubEvent::Sync(_, e) => {
                    if let Some(events) = &events {
                        let _ = events.send(e);
                    }
                }
                HubEvent::LinkEnded { error, .. } => {
                    ended = Some(error);
                    cmds = None; // the only link is gone: stop the hub
                }
            }
        }
        drop(cmds);
        ended.flatten()
    };
    let (result, error) = tokio::join!(hub, driver);
    result?;
    match error {
        Some(e) => Err(anyhow::anyhow!(e)),
        None => Ok(()),
    }
}
