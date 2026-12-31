//! The sync hub: one clipboard loop per engine, serving any number of peer links.
//!
//! The hub owns the clipboard, the loop guard, the received-password timer and
//! the held suspect copy. Each link gets a reader task (`ClipRx::recv` is not
//! cancel-safe) and a writer task with a small queue, so a slow or dead peer
//! never holds up the clipboard loop or the other links. Clips received from a
//! peer are applied here and never forwarded to other peers.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use core_net::{Clip, ClipLink, ClipRx, ClipTx, MAX_CLIP};
use iroh::EndpointId;
use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use crate::sync::{Control, SyncEvent, SyncOptions};
use crate::{Clipboard, LoopGuard};

/// Frames waiting for one link's writer. When it is full, a new frame for that
/// peer is dropped (and logged): the hub never waits for a peer.
pub const LINK_QUEUE: usize = 8;

/// What this device sends to one peer on its own (the trust switches).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LinkPolicy {
    /// Receives local copies automatically.
    pub auto: bool,
    /// May receive passwords (only if the passwords setting is on here and the
    /// peer accepts them too).
    pub passwords: bool,
}

/// Tells the hub about its links.
pub enum LinkCmd {
    /// A new link to `peer` (replaces an older link to the same peer).
    Up {
        peer: EndpointId,
        tx: ClipTx,
        rx: ClipRx,
        policy: LinkPolicy,
    },
    /// The trust switches of `peer` changed.
    Policy {
        peer: EndpointId,
        policy: LinkPolicy,
    },
    /// End the link to `peer` (no [`HubEvent::LinkEnded`] follows).
    Down { peer: EndpointId },
    /// Send the current clipboard text to `peer` once, on purpose. `reply`
    /// always hears how it went, so a send never fails silently.
    SendTo {
        peer: EndpointId,
        reply: oneshot::Sender<Result<(), NotSent>>,
    },
}

/// Why [`LinkCmd::SendTo`] sent nothing. Never holds the clipboard text. The
/// texts are shown to the user as they are.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum NotSent {
    NotConnected,
    /// The clipboard is empty, or holds something else (e.g. an image).
    NoText,
    Unreadable,
    /// The clipboard changed while it was read.
    Changed,
    /// The copy comes from an app on the "never sync" list.
    IgnoredApp,
    TooLarge,
    /// A password, and passwords are not allowed for this device (here or there).
    Password,
    /// The device's queue is full.
    Busy,
}

impl std::fmt::Display for NotSent {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            NotSent::NotConnected => "that device is not connected right now",
            NotSent::NoText => "the clipboard holds no text - copy some text first",
            NotSent::Unreadable => "the clipboard could not be read - try again",
            NotSent::Changed => "the clipboard changed while it was read - try again",
            NotSent::IgnoredApp => {
                "this copy comes from an app on the \"Never sync copies from...\" list"
            }
            NotSent::TooLarge => "the copied text is larger than 1 MiB",
            NotSent::Password => {
                "this copy is a password, and passwords are not allowed for that device"
            }
            NotSent::Busy => "that device is not keeping up - try again in a moment",
        })
    }
}

impl std::error::Error for NotSent {}

/// What the hub reports.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HubEvent {
    /// About the local clipboard, not one peer (`SuspectHeld`, `HeldCleared`,
    /// `CopyIgnored`, `LocalCopy`).
    Local(SyncEvent),
    /// About one peer (`PasswordHeldBack`).
    Sync(EndpointId, SyncEvent),
    /// The link to `peer` ended by itself (the peer closed it, or it broke).
    LinkEnded {
        peer: EndpointId,
        error: Option<String>,
    },
}

/// Runs the clipboard loop for every link given on `links`. Returns when `links`
/// closes; a received password still on the clipboard is cleared then.
///
/// Whatever is on the clipboard when the hub starts is NOT sent — only new
/// copies are. Each local copy goes to every link whose [`LinkPolicy::auto`] is
/// on, once; passwords only where this device's setting, the link's switch and
/// the peer's own answer all allow it. A link that ends by itself is reported
/// as [`HubEvent::LinkEnded`]; the others carry on.
pub async fn run_hub<C: Clipboard>(
    mut clip: C,
    opts: SyncOptions,
    mut ctl: watch::Receiver<Control>,
    mut links: mpsc::Receiver<LinkCmd>,
    events: Option<mpsc::UnboundedSender<HubEvent>>,
) -> anyhow::Result<()> {
    let mut now_ctl = *ctl.borrow_and_update();
    let mut ctl_open = true;
    // Readers (clips, ends) and writers (ends) report here.
    let (from_tx, mut from_links) = mpsc::channel(16);

    let mut guard = LoopGuard::default();
    // What is on the clipboard now is marked as seen, never sent. If it cannot be
    // read cleanly yet, nothing is sent until it can (same as after a resume).
    let seeded = reseed(&mut clip, &mut guard);
    let mut pending: Option<(String, Option<u64>)> = None;
    let mut secret: Option<Secret> = None;
    // The latest suspect copy, in memory only, for "send as normal text".
    let mut held: Option<Held> = None;
    let mut tick = tokio::time::interval(opts.poll);
    // After sleep/wake, do not fire a burst of missed ticks.
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // The outbox reads the settings live, so a change made meanwhile (e.g.
    // during the flush pause) is honoured at the moment of sending.
    let mut out = Outbox {
        links: HashMap::new(),
        live: ctl.clone(),
        seen_pauses: now_ctl.pauses,
        events,
        held_ttl: opts.held_ttl,
        announce: watch::channel(now_ctl.passwords).0,
        waiting: None,
        from_links: from_tx,
        next_gen: 0,
    };
    // After a resume, sending waits until the clipboard could be read once, so a
    // copy made while paused is never taken for a new one.
    let mut resync = !seeded;

    loop {
        let wipe_at = secret.as_ref().map(|s| s.until);
        let held_until = held.as_ref().map(|h| h.until);
        tokio::select! {
            // A settings change is handled before anything else that is ready
            // at the same time: a poll must never act on a pause it has not seen.
            // (The settings change rarely, so this cannot starve the others.)
            biased;
            changed = ctl.changed(), if ctl_open => {
                if changed.is_err() {
                    ctl_open = false; // nobody can change the settings any more
                    continue;
                }
                let new = *ctl.borrow_and_update();
                if new.passwords != now_ctl.passwords {
                    // Clear locally first, then tell every peer.
                    if !new.passwords {
                        secret = wipe(&mut clip, &mut guard, secret.take());
                    }
                    out.announce.send_replace(new.passwords);
                }
                // Paused (and maybe resumed already) since the last look.
                let paused_meanwhile = new.pauses != now_ctl.pauses;
                if new.paused || paused_meanwhile {
                    pending = None;
                    out.waiting = None;
                }
                if (now_ctl.paused || paused_meanwhile) && !new.paused {
                    // Resuming: what was copied while paused stays here.
                    resync = !reseed(&mut clip, &mut guard);
                }
                let send_held_asked = new.send_held != now_ctl.send_held;
                now_ctl = new;
                out.seen_pauses = new.pauses;
                if send_held_asked {
                    send_held_copy(&mut held, &mut out);
                }
            }
            // The held suspect copy runs out: dropped, never sent after this.
            _ = wait_until(held_until) => {
                held = None;
                out.local(SyncEvent::HeldCleared);
            }
            // Before clips, so peers that keep sending cannot hold off the
            // clearing of a received password.
            _ = wait_until(wipe_at) => {
                secret = wipe(&mut clip, &mut guard, secret.take());
            }
            cmd = links.recv() => match cmd {
                None => break, // the engine is done with us
                Some(LinkCmd::Up { peer, tx, rx, policy }) => out.up(peer, tx, rx, policy),
                Some(LinkCmd::Policy { peer, policy }) => {
                    // The writer reads it too: a frame already queued obeys it.
                    if let Some(link) = out.links.get(&peer) {
                        link.policy.send_replace(policy);
                    }
                }
                Some(LinkCmd::Down { peer }) => {
                    out.links.remove(&peer); // its writer closes the connection
                    // A password received from that device must not stay
                    // here once its session was ended on purpose (it was
                    // forgotten, or is no longer trusted). One from another
                    // device is left alone.
                    if secret.as_ref().is_some_and(|s| s.from == peer) {
                        secret = wipe(&mut clip, &mut guard, secret.take());
                    }
                }
                Some(LinkCmd::SendTo { peer, reply }) => {
                    let sent = send_to(&mut clip, peer, &guard, &out);
                    if let Err(why) = sent {
                        eprintln!("nothing sent to {peer}: {why}");
                    }
                    let _ = reply.send(sent); // the asker may be gone
                }
            },
            msg = from_links.recv() => match msg {
                // The hub keeps a sender itself, so this never ends.
                None => continue,
                Some(FromLink::Ended(peer, generation, error)) => out.ended(peer, generation, error),
                // From a link that was replaced or ended meanwhile.
                Some(FromLink::Clip(peer, generation, _))
                    if !out.links.get(&peer).is_some_and(|l| l.generation == generation) => {}
                Some(FromLink::Clip(..)) if now_ctl.paused => {
                    eprintln!("paused - ignored a clip from the other device");
                }
                Some(FromLink::Clip(from, _, got)) => {
                    if got.sensitive && !out.passwords() {
                        eprintln!(
                            "did not take a password from the other device - start sync with  \
                             --with-passwords  on both devices to allow it"
                        );
                        continue;
                    }
                    // Just resumed and the clipboard could not be read yet: what is
                    // there may have been copied while paused, so it is not flushed.
                    if resync {
                        resync = !reseed(&mut clip, &mut guard);
                    }
                    // A local copy made since the last poll must go out first,
                    // or the incoming clip would overwrite it unseen.
                    if !resync {
                        send_local_change(&mut clip, &mut guard, &mut pending, &mut held, &mut out, true)
                            .await;
                    }
                    // The settings may have changed during the flush.
                    if out.paused() || (got.sensitive && !out.passwords()) {
                        continue;
                    }
                    // Whatever waited for a peer's answer is no longer on the clipboard.
                    out.waiting = None;
                    apply_clip(&mut clip, &mut guard, &mut secret, from, got, opts.secret_ttl);
                }
            },
            _ = tick.tick() => {
                if now_ctl.paused {
                    continue;
                }
                if resync {
                    resync = !reseed(&mut clip, &mut guard);
                    continue;
                }
                send_local_change(&mut clip, &mut guard, &mut pending, &mut held, &mut out, false).await;
            }
        }
    }
    // Sync is over: a received password must not outlive it on the clipboard.
    // The clipboard may be busy for a moment: try a few times.
    for _ in 0..5 {
        secret = wipe(&mut clip, &mut guard, secret.take());
        if secret.is_none() {
            break;
        }
        tokio::time::sleep(WIPE_RETRY / 5).await;
    }
    // Every writer closes its connection; wait (briefly) until they did.
    let writers: Vec<_> = out.links.drain().map(|(_, l)| l.close()).collect();
    for w in writers {
        let _ = tokio::time::timeout(Duration::from_secs(1), w).await;
    }
    Ok(())
}

/// Writes a clip received from a peer to the clipboard and records what landed
/// in the loop guard; `secret` becomes the received password to clear later.
fn apply_clip<C: Clipboard>(
    clip: &mut C,
    guard: &mut LoopGuard,
    secret: &mut Option<Secret>,
    from: EndpointId,
    got: Clip,
    secret_ttl: Duration,
) {
    let written = if got.sensitive {
        clip.set_secret(&got.text)
    } else {
        clip.set_text(&got.text)
    };
    if let Err(e) = written {
        eprintln!("could not write clipboard: {e:#}");
        // A half-written password (text on the clipboard, markers missing) must
        // not stay there or be sent back as text. Record whatever of it landed
        // (Windows may have cut it at a NUL) as seen, so it is never sent on,
        // and clear it at once through the retrying wipe.
        if got.sensitive {
            let landed = match clip.get_text() {
                Ok(Some(t)) if !t.is_empty() && got.text.starts_with(&t) => t,
                _ => got.text.clone(),
            };
            guard.applied_remote(&landed);
            guard.set_token(clip.change_token());
            *secret = Some(Secret {
                from,
                until: Instant::now(),
                hash: blake3::hash(landed.as_bytes()),
            });
        }
        return;
    }
    // Remember what the clipboard really holds now: the OS may have normalised
    // it (line endings, NUL), and that must not echo back.
    let readback = clip.get_text().ok().flatten();
    let now = readback.as_deref().unwrap_or(&got.text);
    guard.applied_remote(now);
    let token = clip.change_token();
    guard.set_token(token);
    *secret = got.sensitive.then(|| Secret {
        from,
        until: Instant::now() + secret_ttl,
        hash: blake3::hash(now.as_bytes()),
    });
}

/// A received password still on the clipboard, and when to clear it.
struct Secret {
    /// The device it came from.
    from: EndpointId,
    until: Instant,
    hash: blake3::Hash,
}

/// The latest suspect copy, held back in memory only. Its text is never logged,
/// reported, or written anywhere.
struct Held {
    text: String,
    until: Instant,
    /// The links it was held back for ("send as normal text" goes only to them).
    for_peers: HashSet<EndpointId>,
}

/// A password or look-alike copy that waits for some peer to say whether it
/// accepts passwords. The peers already served are never served again, and a
/// newer copy replaces it (this one is then never sent).
struct Waiting {
    /// How it was first handled. A marked password stays one even if its
    /// marker disappears while it waits, so it is never held for plain text.
    kind: Kind,
    /// Hash of the text and the change token it was read with.
    key: (blake3::Hash, Option<u64>),
    /// The automatic links when the copy was first handled.
    targets: Vec<EndpointId>,
    /// Peers it was sent to or held back from already.
    served: HashSet<EndpointId>,
    /// Peers a look-alike is held back for.
    held_for: HashSet<EndpointId>,
    /// [`SyncEvent::LocalCopy`] was reported.
    reported: bool,
    /// Sent as a password to at least one peer.
    sent_any: bool,
}

/// One frame for a link's writer.
struct Frame {
    text: Arc<str>,
    sensitive: bool,
    /// Sent because the link receives copies automatically (dropped if that is
    /// switched off before it is written), not on the user's request.
    auto: bool,
}

/// What reader and writer tasks tell the hub. `u64` is the link's generation,
/// so a late message from a replaced link is not taken for the new one.
enum FromLink {
    Clip(EndpointId, u64, Clip),
    Ended(EndpointId, u64, Option<String>),
}

/// One live link. Dropping it stops its reader, and its writer closes the
/// connection.
struct Link {
    generation: u64,
    /// The link's switches; its writer reads them live too.
    policy: watch::Sender<LinkPolicy>,
    /// What the peer said about passwords (the writer owns the sender).
    info: ClipLink,
    queue: mpsc::Sender<Frame>,
    /// Dropped with the link: tells the writer to stop, even mid-write.
    _stop: oneshot::Sender<()>,
    writer: tokio::task::JoinHandle<()>,
    _reader: AbortOnDrop,
}

impl Link {
    fn policy(&self) -> LinkPolicy {
        *self.policy.borrow()
    }
    /// Ends the link; the returned task finishes once the connection is closed.
    fn close(self) -> tokio::task::JoinHandle<()> {
        self.writer
    }
}

/// Where local copies go (the links), and the live settings (pause, passwords).
struct Outbox {
    links: HashMap<EndpointId, Link>,
    live: watch::Receiver<Control>,
    /// [`Control::pauses`] as last handled by the loop.
    seen_pauses: u64,
    /// Where [`HubEvent`]s go, if anyone listens.
    events: Option<mpsc::UnboundedSender<HubEvent>>,
    /// How long a held suspect copy waits for the user.
    held_ttl: Duration,
    /// This device's password setting, announced by every writer.
    announce: watch::Sender<bool>,
    waiting: Option<Waiting>,
    from_links: mpsc::Sender<FromLink>,
    next_gen: u64,
}

impl Outbox {
    fn passwords(&self) -> bool {
        self.live.borrow().passwords
    }
    /// Paused right now (nothing is applied).
    fn paused(&self) -> bool {
        self.live.borrow().paused
    }
    /// Nothing may be sent: paused now, or paused since the loop last looked
    /// (it must reseed first, so a copy made while paused stays here).
    fn hold(&self) -> bool {
        let live = self.live.borrow();
        live.paused || live.pauses != self.seen_pauses
    }
    fn report(&self, event: HubEvent) {
        if let Some(events) = &self.events {
            let _ = events.send(event);
        }
    }
    fn local(&self, event: SyncEvent) {
        self.report(HubEvent::Local(event));
    }
    /// The links that receive local copies automatically.
    fn auto_peers(&self) -> Vec<EndpointId> {
        self.links
            .iter()
            .filter(|(_, l)| l.policy().auto)
            .map(|(p, _)| *p)
            .collect()
    }
    /// A link's reader or writer ended. Only the current link of `peer` counts:
    /// a late end from a link that was replaced meanwhile is ignored.
    fn ended(&mut self, peer: EndpointId, generation: u64, error: Option<String>) {
        if self
            .links
            .get(&peer)
            .is_some_and(|l| l.generation == generation)
        {
            self.links.remove(&peer);
            self.report(HubEvent::LinkEnded { peer, error });
        }
    }
    /// Hands one frame to `peer`'s writer without ever waiting for it. `auto`:
    /// sent because the link receives copies automatically. Says why if the
    /// frame was not taken (an automatic copy may ignore that).
    fn enqueue(
        &self,
        peer: &EndpointId,
        text: &Arc<str>,
        sensitive: bool,
        auto: bool,
    ) -> Result<(), NotSent> {
        let Some(link) = self.links.get(peer) else {
            return Err(NotSent::NotConnected);
        };
        let frame = Frame {
            text: text.clone(),
            sensitive,
            auto,
        };
        match link.queue.try_send(frame) {
            Ok(()) => Ok(()),
            Err(TrySendError::Full(_)) => {
                eprintln!("{peer} is not keeping up - dropped a clip for it");
                Err(NotSent::Busy)
            }
            // The link is ending; that is reported on its own.
            Err(TrySendError::Closed(_)) => Err(NotSent::NotConnected),
        }
    }
    /// Starts the reader and writer of a new link to `peer`; an older link to
    /// the same peer is ended (without a [`HubEvent::LinkEnded`]).
    fn up(&mut self, peer: EndpointId, tx: ClipTx, mut rx: ClipRx, policy: LinkPolicy) {
        self.next_gen += 1;
        let generation = self.next_gen;
        let info = tx.link();
        let (queue, frames) = mpsc::channel(LINK_QUEUE);
        let (stop, stopped) = oneshot::channel();
        let (policy, live_policy) = watch::channel(policy);
        let to_hub = self.from_links.clone();
        let writer = tokio::spawn(write_link(
            tx,
            frames,
            Live {
                announce: self.announce.subscribe(),
                ctl: self.live.clone(),
                policy: live_policy,
            },
            stopped,
            peer,
            generation,
            to_hub.clone(),
        ));
        // ClipRx::recv is not cancel-safe, so it gets its own task.
        let reader = AbortOnDrop(tokio::spawn(async move {
            loop {
                let (msg, done) = match rx.recv().await {
                    Ok(Some(clip)) => (FromLink::Clip(peer, generation, clip), false),
                    Ok(None) => (FromLink::Ended(peer, generation, None), true),
                    Err(e) => (
                        FromLink::Ended(peer, generation, Some(format!("{e:#}"))),
                        true,
                    ),
                };
                if to_hub.send(msg).await.is_err() || done {
                    break;
                }
            }
        }));
        self.links.insert(
            peer,
            Link {
                generation,
                policy,
                info,
                queue,
                _stop: stop,
                writer,
                _reader: reader,
            },
        );
    }
}

/// The settings a writer checks right before writing a frame, since a frame
/// may wait in the queue while they change.
struct Live {
    /// This device's password setting as the writer announces it.
    announce: watch::Receiver<bool>,
    /// This device's settings ("Also sync passwords").
    ctl: watch::Receiver<Control>,
    /// The link's own switches.
    policy: watch::Receiver<LinkPolicy>,
}

impl Live {
    /// May `frame` still be written now? A password only while this device's
    /// setting, the link's password switch and the peer all still allow it; an
    /// automatic copy only while the link still receives copies automatically.
    fn allows(&self, frame: &Frame, peer_accepts: bool) -> bool {
        let policy = *self.policy.borrow();
        if frame.auto && !policy.auto {
            return false;
        }
        !frame.sensitive || (self.ctl.borrow().passwords && policy.passwords && peer_accepts)
    }
}

/// One link's writer: announces this device's password setting (first, and on
/// every change), then sends queued frames that are still allowed (see
/// [`Live::allows`]). Closes the connection when it ends; reports an error to
/// the hub.
async fn write_link(
    mut tx: ClipTx,
    mut frames: mpsc::Receiver<Frame>,
    mut live: Live,
    stop: oneshot::Receiver<()>,
    peer: EndpointId,
    generation: u64,
    to_hub: mpsc::Sender<FromLink>,
) {
    let work = async {
        let now = *live.announce.borrow_and_update();
        tx.announce(now).await?;
        loop {
            tokio::select! {
                biased;
                changed = live.announce.changed() => {
                    if changed.is_err() {
                        return anyhow::Ok(()); // the hub is gone
                    }
                    let now = *live.announce.borrow_and_update();
                    tx.announce(now).await?;
                }
                frame = frames.recv() => {
                    let Some(frame) = frame else {
                        return Ok(()); // the link was ended
                    };
                    // The settings may have changed since the frame was
                    // queued: drop it, the link stays.
                    if !live.allows(&frame, tx.peer_accepts_passwords()) {
                        eprintln!("dropped a queued clip for {peer} - the settings changed meanwhile");
                        continue;
                    }
                    tx.send_clip(&frame.text, frame.sensitive).await?;
                }
            }
        }
    };
    let result = tokio::select! {
        biased;
        _ = stop => Ok(()),
        r = work => r,
    };
    tx.close();
    if let Err(e) = result {
        let _ = to_hub
            .send(FromLink::Ended(peer, generation, Some(format!("{e:#}"))))
            .await;
    }
}

/// Records what is on the clipboard now as already seen (after a pause).
/// False if the clipboard could not be read: try again later, send nothing.
/// The change token is read before and after the text and must match, so the
/// text is paired with the right token (on Windows, reading delayed-rendered
/// data may move it).
fn reseed<C: Clipboard>(clip: &mut C, guard: &mut LoopGuard) -> bool {
    let token = clip.change_token();
    match clip.get_text() {
        Ok(Some(current)) => {
            if clip.change_token() != token {
                return false; // changed while reading: try again later
            }
            // A clip received from a peer stays marked as received, and a
            // re-copy of the last text made while paused stays here.
            guard.seed(&current, token);
            true
        }
        Ok(None) => {
            guard.reset();
            true
        }
        Err(_) => false,
    }
}

/// Sleeps until `at`; forever if there is nothing to wait for.
async fn wait_until(at: Option<Instant>) {
    match at {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending().await,
    }
}

/// Pause before trying again to clear a password when the clipboard was busy.
const WIPE_RETRY: Duration = Duration::from_secs(1);

/// Clears the clipboard if it still holds the received password `secret` (a newer
/// copy made by the user is left alone). Returns the secret again, due a moment
/// later, if the clipboard could not be read or cleared right now.
fn wipe<C: Clipboard>(
    clip: &mut C,
    guard: &mut LoopGuard,
    secret: Option<Secret>,
) -> Option<Secret> {
    let secret = secret?;
    let retry = |s: Secret| {
        Some(Secret {
            from: s.from,
            until: Instant::now() + WIPE_RETRY,
            hash: s.hash,
        })
    };
    let token = clip.change_token();
    match clip.get_text() {
        Ok(Some(t)) if blake3::hash(t.as_bytes()) == secret.hash => {}
        Ok(_) => return None, // replaced or emptied: nothing to clear
        Err(_) => return retry(secret),
    }
    // Something copied between the check and now must not be erased.
    if clip.change_token() != token {
        return retry(secret);
    }
    match clip.clear() {
        Ok(()) => {
            guard.reset();
            eprintln!("cleared the received password from the clipboard");
            None
        }
        Err(e) => {
            eprintln!("could not clear the received password yet: {e:#}");
            retry(secret)
        }
    }
}

/// A spawned task that is stopped when its handle goes away.
struct AbortOnDrop(tokio::task::JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// What one look at the local clipboard found.
enum Seen {
    /// Nothing usable (empty, non-text, unreadable, or changed while reading).
    Nothing,
    /// Text copied in an app on the user's ignore list (beats `Sensitive`).
    Ignored(String),
    /// Text marked sensitive by a password manager, and its change token.
    Sensitive(String, Option<u64>),
    /// Text with no sensitive marker, and the change token it was read with.
    Clean(String, Option<u64>),
}

/// One consistent look at the clipboard. Markers are checked before AND after
/// reading the text and the change token must match on both sides, so a marker
/// can never be paired with a different clip's text.
fn observe<C: Clipboard>(clip: &mut C, guard: &mut LoopGuard) -> Seen {
    let token_before = clip.change_token();
    let ignored_before = clip.ignored();
    let sensitive_before = clip.is_sensitive();
    let text = match clip.get_text() {
        Ok(Some(text)) => text,
        // Empty or non-text: the same text copied later counts as new again.
        Ok(None) => {
            guard.reset();
            return Seen::Nothing;
        }
        // Unreadable right now (e.g. locked by another app): try again later.
        Err(_) => return Seen::Nothing,
    };
    let ignored_after = clip.ignored();
    let sensitive_after = clip.is_sensitive();
    if token_before != clip.change_token() {
        return Seen::Nothing; // changed while reading: look again later
    }
    // The same text copied again counts as a new copy.
    guard.sync_token(&text, token_before);
    // An ignored app comes first: nothing from it is ever sent, marked or not.
    if ignored_before || ignored_after {
        return Seen::Ignored(text);
    }
    // A text sent or held back as a password stays one, even if a rewrite of
    // the clipboard dropped its marker (or, on macOS, another app was in front).
    if sensitive_before || sensitive_after || guard.was_secret(&text) {
        Seen::Sensitive(text, token_before)
    } else {
        Seen::Clean(text, token_before)
    }
}

/// A new normal copy: sent once to every automatic link.
fn text_copy(text: &str, app: Option<String>, guard: &mut LoopGuard, out: &mut Outbox) {
    out.waiting = None;
    out.local(SyncEvent::LocalCopy { app });
    if text.len() > MAX_CLIP {
        guard.local_change(text);
        eprintln!("skipped a clip larger than 1 MiB");
        return;
    }
    guard.sent(text);
    let text: Arc<str> = Arc::from(text);
    for peer in out.auto_peers() {
        let _ = out.enqueue(&peer, &text, false, true);
    }
}

/// How a copy that may be a password came to be one.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// Marked sensitive (by the OS or a password app), or handled as a
    /// password before.
    Marked,
    /// No marker, but it looks like a password (2f).
    LookAlike,
}

/// A new copy that is a password (`Marked`) or looks like one (`LookAlike`),
/// handled per automatic link: sent as a password where this device's setting,
/// the link's switch and the peer all allow it. Otherwise a marked password is
/// held back for that peer (reported, if passwords are on here), and a
/// look-alike is held in memory for it, so the user may send it as normal text.
///
/// While a peer that might get it has not said yet whether it accepts
/// passwords, the copy is not recorded: the others are served now, and that
/// peer on a later tick (never twice; a newer copy replaces this one).
fn password_copy(
    kind: Kind,
    text: &str,
    token: Option<u64>,
    app: Option<String>,
    guard: &mut LoopGuard,
    held: &mut Option<Held>,
    out: &mut Outbox,
) {
    if !guard.is_new(text) || out.hold() {
        return;
    }
    let key = (blake3::hash(text.as_bytes()), token);
    let mut w = match out.waiting.take() {
        Some(w) if w.key == key => w,
        _ => Waiting {
            kind,
            key,
            targets: out.auto_peers(),
            served: HashSet::new(),
            held_for: HashSet::new(),
            reported: false,
            sent_any: false,
        },
    };
    // Once marked, always marked: a marked copy whose marker went missing
    // while it waited is never held for sending as plain text.
    if kind == Kind::Marked {
        w.kind = Kind::Marked;
    }
    let kind = w.kind;
    let passwords = out.passwords();
    let mut unknown = false;
    let mut send = Vec::new();
    let mut refuse = Vec::new();
    for peer in &w.targets {
        if w.served.contains(peer) {
            continue;
        }
        let Some(link) = out.links.get(peer).filter(|l| l.policy().auto) else {
            continue; // gone, or no longer automatic
        };
        let verdict = if passwords && link.policy().passwords {
            link.info.peer_passwords()
        } else {
            Some(false)
        };
        match verdict {
            Some(true) => send.push(*peer),
            Some(false) => refuse.push(*peer),
            None => unknown = true,
        }
    }
    if (!send.is_empty() || !refuse.is_empty() || !unknown) && !w.reported {
        w.reported = true;
        out.local(SyncEvent::LocalCopy { app: app.clone() });
    }
    let fits = text.len() <= MAX_CLIP;
    if !send.is_empty() && fits {
        eprintln!("sending a password (cleared on the other device after 30 s)");
        let shared: Arc<str> = Arc::from(text);
        for peer in &send {
            let _ = out.enqueue(peer, &shared, true, true);
        }
    }
    w.sent_any |= !send.is_empty();
    w.served.extend(send);
    for peer in refuse {
        w.served.insert(peer);
        match kind {
            Kind::Marked if passwords => {
                eprintln!(
                    "did not send a password to {peer} - it may not get passwords \
                     (its switch here, or its own  --with-passwords )"
                );
                out.report(HubEvent::Sync(peer, SyncEvent::PasswordHeldBack));
            }
            Kind::Marked => {}
            Kind::LookAlike => {
                w.held_for.insert(peer);
            }
        }
    }
    if unknown {
        out.waiting = Some(w); // look again on the next tick
        return;
    }
    if !fits {
        guard.local_change(text);
        eprintln!("skipped a clip larger than 1 MiB");
        return;
    }
    match kind {
        Kind::Marked => {
            if !passwords {
                eprintln!("skipped sensitive clip");
            }
            // Copying it again (e.g. once a peer turned passwords on) tries again.
            guard.handled_secret(text);
        }
        Kind::LookAlike if w.held_for.is_empty() => {
            if w.sent_any {
                guard.handled_secret(text);
            } else {
                guard.sent(text);
            }
        }
        Kind::LookAlike => {
            // Recorded as sent, so it is not looked at again; a re-copy (token
            // moved) counts as new and is held again. Not marked as a password:
            // the user may send it as normal text.
            guard.sent(text);
            *held = Some(Held {
                text: text.to_owned(),
                until: Instant::now() + out.held_ttl,
                for_peers: w.held_for,
            });
            eprintln!("held back a copy that looks like a password");
            out.local(SyncEvent::SuspectHeld { app });
        }
    }
}

/// A copy from an ignored app: recorded as seen so it is never sent later, and
/// reported once. Nothing else happens, and nothing is shown to the user.
fn ignored_copy(text: &str, app: Option<String>, guard: &mut LoopGuard, out: &mut Outbox) {
    if out.hold() {
        return; // paused: the loop reseeds on resume
    }
    out.waiting = None;
    if guard.is_new(text) {
        // Recorded like a sent copy: the same text copied again (token moved),
        // in this app or in a permitted one, counts as a new copy.
        guard.sent(text);
        out.local(SyncEvent::CopyIgnored { app });
    }
}

/// A new copy confirmed clean (no marker, not from an ignored app). If it still
/// looks like a password (see [`Clipboard::suspect`]) it is handled as a
/// look-alike (see [`password_copy`]); everything else is sent as normal text.
fn clean_copy<C: Clipboard>(
    clip: &mut C,
    text: &str,
    token: Option<u64>,
    guard: &mut LoopGuard,
    held: &mut Option<Held>,
    out: &mut Outbox,
) {
    if out.hold() {
        return; // paused meanwhile: not sent, and not marked seen either
    }
    let app = clip.source_app();
    // The text held right now stays a suspect even if a rewrite of the clipboard
    // (a clipboard manager) changed what the source app looks like; so does a
    // copy that already went out as a password to some peers.
    let held_now = held
        .as_ref()
        .is_some_and(|h| h.text == text && h.until > Instant::now());
    let key = (blake3::hash(text.as_bytes()), token);
    let waiting_now = out.waiting.as_ref().is_some_and(|w| w.key == key);
    // An oversized clip is skipped by `text_copy`, never held.
    if text.len() > MAX_CLIP || !(held_now || waiting_now || clip.suspect(text)) {
        text_copy(text, app, guard, out);
        return;
    }
    password_copy(Kind::LookAlike, text, token, app, guard, held, out);
}

/// The user asked to send the held suspect copy as normal text. Sends the HELD
/// text, never what is on the clipboard now, only while it has not run out, and
/// only to the links it was held for that are still up AND still receive copies
/// automatically (the button names no device, so a device whose switch went off
/// meanwhile, or whose link came back stricter, gets nothing). The frames are
/// automatic, so the writer checks the switch again at the moment of sending.
/// The loop guard is left alone: what is on the clipboard now keeps its state.
fn send_held_copy(held: &mut Option<Held>, out: &mut Outbox) {
    let Some(item) = held.take_if(|h| h.until > Instant::now()) else {
        // Nothing held, or it ran out: the timer reports that.
        return;
    };
    if out.hold() {
        *held = Some(item); // paused: kept, the user may ask again after resuming
        return;
    }
    out.local(SyncEvent::HeldCleared);
    let text: Arc<str> = Arc::from(item.text.as_str());
    for peer in &item.for_peers {
        if out.links.get(peer).is_some_and(|l| l.policy().auto) {
            let _ = out.enqueue(peer, &text, false, true);
        }
    }
}

/// The held suspect text was just handled as a password (a marker or a password
/// app said so): it may no longer be sent as normal text.
fn drop_held_if_same(held: &mut Option<Held>, text: &str, out: &Outbox) {
    if held.take_if(|h| h.text == text).is_some() {
        out.local(SyncEvent::HeldCleared);
    }
}

/// "Send clipboard to <peer>": sends the current clipboard text to `peer` once,
/// whatever its automatic switch and even while paused. A copy from an ignored
/// app stays here; a password goes only as a password and only where allowed;
/// a look-alike goes as normal text (the user chose the device). The loop guard
/// is only read, never changed. `Ok`: handed to the link's writer (not yet
/// received by the peer).
fn send_to<C: Clipboard>(
    clip: &mut C,
    peer: EndpointId,
    guard: &LoopGuard,
    out: &Outbox,
) -> Result<(), NotSent> {
    let link = out.links.get(&peer).ok_or(NotSent::NotConnected)?;
    let token = clip.change_token();
    let ignored_before = clip.ignored();
    let sensitive_before = clip.is_sensitive();
    let text = match clip.get_text() {
        Ok(Some(t)) if !t.is_empty() => t,
        Ok(_) => return Err(NotSent::NoText),
        Err(e) => {
            eprintln!("could not read the clipboard: {e:#}");
            return Err(NotSent::Unreadable);
        }
    };
    let ignored = ignored_before || clip.ignored();
    let sensitive = sensitive_before || clip.is_sensitive() || guard.was_secret(&text);
    if clip.change_token() != token {
        return Err(NotSent::Changed);
    }
    if ignored {
        out.local(SyncEvent::CopyIgnored {
            app: clip.source_app(),
        });
        return Err(NotSent::IgnoredApp);
    }
    if text.len() > MAX_CLIP {
        return Err(NotSent::TooLarge);
    }
    let text: Arc<str> = Arc::from(text);
    if !sensitive {
        out.enqueue(&peer, &text, false, false)
    } else if out.passwords() && link.policy().passwords && link.info.peer_passwords() == Some(true)
    {
        eprintln!("sending a password (cleared on the other device after 30 s)");
        out.enqueue(&peer, &text, true, false)
    } else {
        out.report(HubEvent::Sync(peer, SyncEvent::PasswordHeldBack));
        Err(NotSent::Password)
    }
}

/// Reads the local clipboard and hands a new copy on once it is confirmed clean.
///
/// Some apps write the text first and add the "sensitive" marker a moment later,
/// so a new clip is only sent after a second clean look: on the next tick, or —
/// when `flush` is set because a peer clip is about to overwrite it — after a
/// short pause.
async fn send_local_change<C: Clipboard>(
    clip: &mut C,
    guard: &mut LoopGuard,
    pending: &mut Option<(String, Option<u64>)>,
    held: &mut Option<Held>,
    out: &mut Outbox,
    flush: bool,
) {
    match observe(clip, guard) {
        Seen::Nothing => {}
        Seen::Ignored(text) => {
            *pending = None;
            ignored_copy(&text, clip.source_app(), guard, out);
        }
        Seen::Sensitive(text, token) => {
            *pending = None;
            drop_held_if_same(held, &text, out);
            password_copy(
                Kind::Marked,
                &text,
                token,
                clip.source_app(),
                guard,
                held,
                out,
            );
        }
        Seen::Clean(text, _) if !guard.is_new(&text) => {
            *pending = None;
            out.waiting = None;
        }
        // The same copy (text AND token) seen clean twice: send it. A newer copy
        // of the same text starts the check over (its marker may still come).
        Seen::Clean(text, token)
            if pending
                .as_ref()
                .is_some_and(|(t, k)| *t == text && *k == token) =>
        {
            *pending = None;
            clean_copy(clip, &text, token, guard, held, out);
        }
        Seen::Clean(text, token) if flush => {
            tokio::time::sleep(Duration::from_millis(30)).await;
            *pending = None;
            match observe(clip, guard) {
                Seen::Clean(again, again_token) if again == text && again_token == token => {
                    clean_copy(clip, &text, token, guard, held, out);
                }
                Seen::Sensitive(again, again_token) => {
                    drop_held_if_same(held, &again, out);
                    password_copy(
                        Kind::Marked,
                        &again,
                        again_token,
                        clip.source_app(),
                        guard,
                        held,
                        out,
                    );
                }
                // Became an ignored app's copy during the pause: recorded and
                // reported, so the peer clip does not overwrite it unseen.
                Seen::Ignored(again) => ignored_copy(&again, clip.source_app(), guard, out),
                _ => {}
            }
        }
        Seen::Clean(text, token) => {
            *pending = Some((text, token)); // confirm on the next tick
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use core_net::{Clip, Node};
    use tokio::task::JoinHandle;

    use super::*;
    use crate::MemClipboard;

    const POLL: Duration = Duration::from_millis(50);
    const PASSWORD: &str = "Test-Pass-123!";

    const ALL: LinkPolicy = LinkPolicy {
        auto: true,
        passwords: true,
    };

    /// The far end of one link: a bare clip channel, so every frame is seen.
    struct Far {
        id: EndpointId,
        tx: ClipTx,
        clips: mpsc::UnboundedReceiver<Clip>,
        clips_tx: mpsc::UnboundedSender<Clip>,
        /// Not read yet (a stuck peer).
        unread: Option<ClipRx>,
        reader: Option<JoinHandle<()>>,
        node: Node,
    }

    /// Reads every clip of `rx` into `to`; finishes when the connection ends.
    fn spawn_reader(mut rx: ClipRx, to: mpsc::UnboundedSender<Clip>) -> JoinHandle<()> {
        tokio::spawn(async move {
            while let Ok(Some(c)) = rx.recv().await {
                if to.send(c).is_err() {
                    break;
                }
            }
        })
    }

    impl Far {
        /// A stuck peer starts reading again.
        fn start_reading(&mut self) {
            let rx = self.unread.take().expect("not reading yet");
            self.reader = Some(spawn_reader(rx, self.clips_tx.clone()));
        }

        /// Everything that arrives until nothing more comes for `quiet`.
        async fn all(&mut self, quiet: Duration) -> Vec<Clip> {
            let mut got = Vec::new();
            while let Some(c) = self.next(quiet).await {
                got.push(c);
            }
            got
        }

        /// Next clip within `wait`, if any.
        async fn next(&mut self, wait: Duration) -> Option<Clip> {
            tokio::time::timeout(wait, self.clips.recv())
                .await
                .ok()
                .flatten()
        }

        /// Asserts nothing arrives within `wait`.
        async fn nothing(&mut self, wait: Duration, what: &str) {
            if let Some(c) = self.next(wait).await {
                panic!(
                    "{what}: got {:?}",
                    c.text.chars().take(40).collect::<String>()
                );
            }
        }
    }

    struct Rig {
        clip: MemClipboard,
        cmds: mpsc::Sender<LinkCmd>,
        ctl: watch::Sender<Control>,
        events: mpsc::UnboundedReceiver<HubEvent>,
        hub: JoinHandle<anyhow::Result<()>>,
        node: Node,
    }

    impl Rig {
        async fn new(passwords: bool) -> Rig {
            let clip = MemClipboard::default();
            let (cmds, links) = mpsc::channel(16);
            let (ctl, ctl_rx) = watch::channel(Control {
                passwords,
                ..Control::default()
            });
            let (ev_tx, events) = mpsc::unbounded_channel();
            let opts = SyncOptions {
                poll: POLL,
                ..SyncOptions::default()
            };
            let hub = tokio::spawn(run_hub(clip.clone(), opts, ctl_rx, links, Some(ev_tx)));
            let node = Node::bind(false).await.unwrap();
            Rig {
                clip,
                cmds,
                ctl,
                events,
                hub,
                node,
            }
        }

        /// Opens a clip channel from the hub's node to `far_node`: (hub side,
        /// far side).
        async fn connect(&self, far_node: &Node) -> ((ClipTx, ClipRx), (ClipTx, ClipRx)) {
            let (mine, theirs) = tokio::join!(self.node.connect_clip(far_node.addr()), async {
                far_node
                    .accept()
                    .await
                    .expect("endpoint is open")
                    .clip_channel()
                    .await
            });
            (mine.unwrap(), theirs.unwrap())
        }

        /// Connects a new far device, announces `accepts` from it (if any),
        /// and hands the hub's side to the hub with `policy`.
        async fn link(&self, policy: LinkPolicy, accepts: Option<bool>, read: bool) -> Far {
            let far_node = Node::bind(false).await.unwrap();
            let ((tx, rx), (mut far_tx, far_rx)) = self.connect(&far_node).await;
            if let Some(a) = accepts {
                far_tx.announce(a).await.unwrap();
            }
            let peer = tx.peer_id();
            assert_eq!(peer, far_node.endpoint_id());
            self.cmds
                .send(LinkCmd::Up {
                    peer,
                    tx,
                    rx,
                    policy,
                })
                .await
                .unwrap();
            let (clips_tx, clips) = mpsc::unbounded_channel();
            let (reader, unread) = if read {
                (Some(spawn_reader(far_rx, clips_tx.clone())), None)
            } else {
                (None, Some(far_rx))
            };
            Far {
                id: peer,
                tx: far_tx,
                clips,
                clips_tx,
                unread,
                reader,
                node: far_node,
            }
        }

        /// A second `Up` for the same far device over a new connection. Its
        /// clips from now on come from the new connection; returns the reader
        /// of the old one.
        async fn relink(&self, far: &mut Far, policy: LinkPolicy) -> JoinHandle<()> {
            let ((tx, rx), (far_tx, far_rx)) = self.connect(&far.node).await;
            self.cmds
                .send(LinkCmd::Up {
                    peer: far.id,
                    tx,
                    rx,
                    policy,
                })
                .await
                .unwrap();
            far.tx = far_tx;
            let (clips_tx, clips) = mpsc::unbounded_channel();
            far.clips = clips;
            far.clips_tx = clips_tx.clone();
            far.reader
                .replace(spawn_reader(far_rx, clips_tx))
                .expect("was reading")
        }

        /// "Send clipboard to" `peer`, and what the hub answered.
        async fn send_to(&self, peer: EndpointId) -> Result<(), NotSent> {
            let (reply, answer) = oneshot::channel();
            self.cmds
                .send(LinkCmd::SendTo { peer, reply })
                .await
                .unwrap();
            answer.await.expect("the hub always answers")
        }

        /// Gives the hub a moment to take in links and announcements.
        async fn settle(&self) {
            tokio::time::sleep(POLL * 6).await;
        }

        fn copy(&self, text: &str) {
            self.clip.clone().set_text(text).unwrap();
        }

        fn drain(&mut self) -> Vec<HubEvent> {
            let mut out = Vec::new();
            while let Ok(e) = self.events.try_recv() {
                out.push(e);
            }
            out
        }

        async fn wait_event(&mut self, want: &HubEvent, wait: Duration) -> bool {
            let until = tokio::time::Instant::now() + wait;
            loop {
                match tokio::time::timeout_at(until, self.events.recv()).await {
                    Ok(Some(e)) if &e == want => return true,
                    Ok(Some(_)) => {}
                    _ => return false,
                }
            }
        }

        async fn finish(self, fars: Vec<Far>) {
            drop(self.cmds);
            let r = tokio::time::timeout(Duration::from_secs(5), self.hub).await;
            assert!(matches!(r, Ok(Ok(Ok(())))), "hub ends cleanly");
            for f in fars {
                f.node.close().await;
            }
            self.node.close().await;
        }
    }

    fn text(t: &str) -> Clip {
        Clip {
            text: t.to_owned(),
            sensitive: false,
        }
    }

    fn password(t: &str) -> Clip {
        Clip {
            text: t.to_owned(),
            sensitive: true,
        }
    }

    const QUIET: Duration = Duration::from_millis(500);
    const SOON: Duration = Duration::from_secs(3);

    #[tokio::test]
    async fn a_copy_goes_to_every_auto_link_once() {
        let rig = Rig::new(false).await;
        let mut fars = Vec::new();
        for _ in 0..3 {
            fars.push(rig.link(ALL, None, true).await);
        }
        rig.settle().await;
        rig.copy("hello");
        for f in &mut fars {
            assert_eq!(f.next(SOON).await, Some(text("hello")));
        }
        for f in &mut fars {
            f.nothing(QUIET, "sent once only").await;
        }
        assert_eq!(
            rig.clip.clone().get_text().unwrap().as_deref(),
            Some("hello")
        );
        rig.finish(fars).await;
    }

    #[tokio::test]
    async fn a_received_copy_is_not_forwarded() {
        let rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        let mut b = rig.link(ALL, None, true).await;
        let mut c = rig.link(ALL, None, true).await;
        rig.settle().await;
        a.tx.send("from-a").await.unwrap();
        let mut got = false;
        for _ in 0..60 {
            if rig.clip.clone().get_text().unwrap().as_deref() == Some("from-a") {
                got = true;
                break;
            }
            tokio::time::sleep(POLL).await;
        }
        assert!(got, "the clip from A is applied");
        b.nothing(QUIET, "B must not get A's clip").await;
        c.nothing(Duration::from_millis(50), "C must not get A's clip")
            .await;
        a.nothing(Duration::from_millis(50), "no echo to A").await;
        rig.finish(vec![a, b, c]).await;
    }

    #[tokio::test]
    async fn auto_off_link_gets_nothing_but_send_to_reaches_it() {
        let rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        let mut b = rig
            .link(
                LinkPolicy {
                    auto: false,
                    passwords: false,
                },
                None,
                true,
            )
            .await;
        rig.settle().await;
        rig.copy("only-mine");
        assert_eq!(a.next(SOON).await, Some(text("only-mine")));
        b.nothing(QUIET, "auto off: nothing automatic").await;
        assert_eq!(rig.send_to(b.id).await, Ok(()));
        assert_eq!(b.next(SOON).await, Some(text("only-mine")));
        b.nothing(QUIET, "sent once").await;
        a.nothing(Duration::from_millis(50), "A got nothing more")
            .await;
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn passwords_go_only_where_allowed() {
        let mut rig = Rig::new(true).await;
        let mut a = rig.link(ALL, Some(true), true).await;
        let mut b = rig
            .link(
                LinkPolicy {
                    auto: true,
                    passwords: false,
                },
                Some(true),
                true,
            )
            .await;
        let mut c = rig.link(ALL, Some(false), true).await;
        rig.settle().await;
        rig.clip.set_sensitive(true);
        rig.copy(PASSWORD);
        assert_eq!(a.next(SOON).await, Some(password(PASSWORD)));
        b.nothing(QUIET, "B's switch is off").await;
        c.nothing(Duration::from_millis(50), "C does not accept")
            .await;
        let held: Vec<_> = rig
            .drain()
            .into_iter()
            .filter(|e| matches!(e, HubEvent::Sync(_, SyncEvent::PasswordHeldBack)))
            .collect();
        assert_eq!(held.len(), 2, "{held:?}");
        assert!(held.contains(&HubEvent::Sync(b.id, SyncEvent::PasswordHeldBack)));
        assert!(held.contains(&HubEvent::Sync(c.id, SyncEvent::PasswordHeldBack)));
        rig.finish(vec![a, b, c]).await;
    }

    #[tokio::test]
    async fn password_switch_on_but_peer_refuses_passwords() {
        let mut rig = Rig::new(true).await;
        let mut c = rig.link(ALL, Some(false), true).await;
        rig.settle().await;
        rig.clip.set_sensitive(true);
        rig.copy(PASSWORD);
        assert!(
            rig.wait_event(&HubEvent::Sync(c.id, SyncEvent::PasswordHeldBack), SOON)
                .await
        );
        c.nothing(QUIET, "C does not accept passwords").await;
        let more = rig
            .drain()
            .into_iter()
            .filter(|e| matches!(e, HubEvent::Sync(_, SyncEvent::PasswordHeldBack)))
            .count();
        assert_eq!(more, 0, "reported once");
        rig.finish(vec![c]).await;
    }

    #[tokio::test]
    async fn a_look_alike_is_held_only_for_the_rest() {
        let mut rig = Rig::new(true).await;
        let mut a = rig.link(ALL, Some(true), true).await;
        let mut b = rig.link(ALL, Some(false), true).await;
        rig.settle().await;
        rig.clip.set_suspect(true);
        rig.copy(PASSWORD);
        assert_eq!(a.next(SOON).await, Some(password(PASSWORD)));
        assert!(
            rig.wait_event(&HubEvent::Local(SyncEvent::SuspectHeld { app: None }), SOON)
                .await
        );
        b.nothing(QUIET, "held for B").await;
        rig.ctl.send_modify(|c| c.request_send_held());
        assert_eq!(b.next(SOON).await, Some(text(PASSWORD)));
        b.nothing(QUIET, "sent once").await;
        a.nothing(Duration::from_millis(50), "A already has it")
            .await;
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn a_held_copy_skips_a_device_whose_auto_turned_off_meanwhile() {
        let mut rig = Rig::new(true).await;
        let mut b = rig.link(ALL, Some(false), true).await;
        let mut c = rig.link(ALL, Some(false), true).await;
        rig.settle().await;
        rig.clip.set_suspect(true);
        rig.copy(PASSWORD);
        assert!(
            rig.wait_event(&HubEvent::Local(SyncEvent::SuspectHeld { app: None }), SOON)
                .await
        );
        // During the hold the user turns "receives automatically" off for B.
        rig.cmds
            .send(LinkCmd::Policy {
                peer: b.id,
                policy: LinkPolicy {
                    auto: false,
                    passwords: true,
                },
            })
            .await
            .unwrap();
        rig.settle().await;
        rig.ctl.send_modify(|c| c.request_send_held());
        assert_eq!(c.next(SOON).await, Some(text(PASSWORD)));
        b.nothing(QUIET, "B's auto is off now").await;
        rig.finish(vec![b, c]).await;
    }

    #[tokio::test]
    async fn send_to_works_while_paused_but_not_for_ignored_apps() {
        let mut rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        rig.settle().await;
        rig.ctl.send_modify(|c| c.set_paused(true));
        rig.settle().await;
        rig.copy("while-paused");
        a.nothing(QUIET, "paused: nothing automatic").await;
        assert_eq!(rig.send_to(a.id).await, Ok(()));
        assert_eq!(a.next(SOON).await, Some(text("while-paused")));
        rig.clip.set_ignored(true);
        rig.copy("from-an-ignored-app");
        assert_eq!(rig.send_to(a.id).await, Err(NotSent::IgnoredApp));
        assert!(
            rig.wait_event(&HubEvent::Local(SyncEvent::CopyIgnored { app: None }), SOON)
                .await
        );
        a.nothing(QUIET, "an ignored app's copy stays here").await;
        rig.finish(vec![a]).await;
    }

    #[tokio::test]
    async fn send_to_says_why_nothing_was_sent() {
        let rig = Rig::new(false).await;
        let stranger = iroh::SecretKey::generate().public();
        assert_eq!(rig.send_to(stranger).await, Err(NotSent::NotConnected));
        let off = LinkPolicy {
            auto: false,
            passwords: false,
        };
        let mut a = rig.link(off, None, true).await;
        rig.settle().await;
        assert_eq!(rig.send_to(a.id).await, Err(NotSent::NoText));
        rig.copy("");
        assert_eq!(rig.send_to(a.id).await, Err(NotSent::NoText));
        rig.copy(&"x".repeat(MAX_CLIP + 1));
        assert_eq!(rig.send_to(a.id).await, Err(NotSent::TooLarge));
        rig.clip.clone().set_secret("hunter2").unwrap();
        assert_eq!(rig.send_to(a.id).await, Err(NotSent::Password));
        a.nothing(QUIET, "nothing was sent").await;
        rig.clip.set_sensitive(false);
        rig.copy("works-again");
        assert_eq!(rig.send_to(a.id).await, Ok(()));
        assert_eq!(a.next(SOON).await, Some(text("works-again")));
        rig.finish(vec![a]).await;
    }

    #[tokio::test]
    async fn send_to_a_stuck_link_says_busy() {
        let rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        let b = rig.link(ALL, None, false).await;
        rig.settle().await;
        jam(&rig, &mut a).await;
        let mut last = Ok(());
        for _ in 0..=LINK_QUEUE {
            last = rig.send_to(b.id).await;
        }
        assert_eq!(last, Err(NotSent::Busy));
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn a_stuck_link_does_not_delay_the_others() {
        let rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        // B never reads: its stream window fills, its writer blocks.
        let b = rig.link(ALL, None, false).await;
        rig.settle().await;
        // Large clips, so B's flow-control window really fills up.
        let filler = "x".repeat(500_000);
        for i in 0..20 {
            let t = format!("{i:02}{filler}");
            rig.copy(&t);
            let got = a.next(POLL * 20).await;
            assert!(
                got.as_ref().is_some_and(|c| c.text == t),
                "copy {i} reached A in order within 20 polls"
            );
        }
        assert!(!rig.hub.is_finished(), "the hub keeps running");
        // B really was stuck: its window and queue filled, so frames were dropped.
        let mut b = b;
        b.start_reading();
        let got = b.all(QUIET).await.len();
        assert!(got < 20, "B was stuck, yet got all {got} copies");
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn an_unanswered_peer_gets_only_the_newest_password_once_it_answers() {
        let rig = Rig::new(true).await;
        let mut a = rig.link(ALL, Some(true), true).await;
        // B has not said yet whether it accepts passwords.
        let mut b = rig.link(ALL, None, true).await;
        rig.settle().await;
        rig.clip.set_sensitive(true);
        rig.copy("Test-Pass-old-1!");
        assert_eq!(a.next(SOON).await, Some(password("Test-Pass-old-1!")));
        b.nothing(QUIET, "B has not answered yet").await;
        // A newer copy replaces the one still waiting for B.
        rig.copy(PASSWORD);
        assert_eq!(a.next(SOON).await, Some(password(PASSWORD)));
        b.tx.announce(true).await.unwrap();
        assert_eq!(b.next(SOON).await, Some(password(PASSWORD)));
        b.nothing(QUIET, "the older copy never follows").await;
        a.nothing(Duration::from_millis(50), "A is never served twice")
            .await;
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn one_link_failing_ends_only_that_link() {
        let mut rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        let b = rig.link(ALL, None, true).await;
        rig.settle().await;
        let b_id = b.id;
        b.tx.close();
        b.node.close().await;
        let until = tokio::time::Instant::now() + Duration::from_secs(10);
        let mut ended = false;
        while let Ok(Some(e)) = tokio::time::timeout_at(until, rig.events.recv()).await {
            if let HubEvent::LinkEnded { peer, .. } = e {
                assert_eq!(peer, b_id, "only B's link ends");
                ended = true;
                break;
            }
        }
        assert!(ended, "B's link ended");
        rig.copy("after-b");
        assert_eq!(a.next(SOON).await, Some(text("after-b")));
        rig.finish(vec![a]).await;
    }

    /// Short labels for long texts, so a failing assert stays readable.
    fn short(texts: &[String]) -> Vec<String> {
        texts
            .iter()
            .map(|t| {
                format!(
                    "{}..({} bytes)",
                    t.chars().take(16).collect::<String>(),
                    t.len()
                )
            })
            .collect()
    }

    /// Fills B's stream window with large normal copies while B does not read,
    /// so the next frames for B wait in its queue. A (reading) paces it.
    async fn jam(rig: &Rig, a: &mut Far) -> Vec<String> {
        let filler = "j".repeat(900_000);
        let mut sent = Vec::new();
        for i in 0..6 {
            let t = format!("{i}{filler}");
            rig.copy(&t);
            // Pacing only (no timing claim): big frames can be slow under load.
            let got = a.next(SOON * 2).await;
            assert!(got.is_some_and(|c| c.text == t), "jam copy {i} reached A");
            sent.push(t);
        }
        sent
    }

    /// B is stuck with a password queued for it; `change` then takes its
    /// permission away; once B reads again, no password arrives.
    async fn queued_password_then(change: impl AsyncFnOnce(&Rig, EndpointId)) {
        let mut rig = Rig::new(true).await;
        // A refuses passwords, so a password copy is reported for A once it
        // has been queued for B.
        let mut a = rig.link(ALL, Some(false), true).await;
        let mut b = rig.link(ALL, Some(true), false).await;
        rig.settle().await;
        let jammed = jam(&rig, &mut a).await;
        rig.clip.set_sensitive(true);
        rig.copy(PASSWORD);
        assert!(
            rig.wait_event(&HubEvent::Sync(a.id, SyncEvent::PasswordHeldBack), SOON)
                .await
        );
        change(&rig, b.id).await;
        rig.settle().await;
        b.start_reading();
        let got = b.all(Duration::from_secs(1)).await;
        assert!(
            got.iter().all(|c| !c.sensitive),
            "a queued password must not go out after permission was taken away"
        );
        let texts: Vec<_> = got.iter().map(|c| c.text.clone()).collect();
        assert_eq!(
            short(&texts),
            short(&jammed),
            "the normal copies all arrived (none dropped)"
        );
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn a_queued_password_is_dropped_when_passwords_turn_off() {
        queued_password_then(async |rig: &Rig, _| {
            rig.ctl.send_modify(|c| c.passwords = false);
        })
        .await;
    }

    #[tokio::test]
    async fn a_queued_password_is_dropped_when_the_link_switch_turns_off() {
        queued_password_then(async |rig: &Rig, b| {
            let policy = LinkPolicy {
                auto: true,
                passwords: false,
            };
            rig.cmds
                .send(LinkCmd::Policy { peer: b, policy })
                .await
                .unwrap();
        })
        .await;
    }

    #[tokio::test]
    async fn a_queued_copy_is_dropped_when_auto_turns_off_but_send_to_still_goes() {
        let rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        let mut b = rig.link(ALL, None, false).await;
        rig.settle().await;
        let jammed = jam(&rig, &mut a).await;
        rig.copy("queued-automatically");
        assert_eq!(a.next(SOON).await, Some(text("queued-automatically")));
        let off = LinkPolicy {
            auto: false,
            passwords: true,
        };
        rig.cmds
            .send(LinkCmd::Policy {
                peer: b.id,
                policy: off,
            })
            .await
            .unwrap();
        rig.settle().await;
        rig.copy("sent-on-purpose");
        assert_eq!(a.next(SOON).await, Some(text("sent-on-purpose")));
        assert_eq!(rig.send_to(b.id).await, Ok(()));
        rig.settle().await;
        b.start_reading();
        let got: Vec<_> = b
            .all(Duration::from_secs(1))
            .await
            .into_iter()
            .map(|c| c.text)
            .collect();
        // Automatic frames still queued when auto went off are dropped (only
        // those already on the wire arrive); the deliberate one goes out once.
        assert!(
            !got.iter().any(|t| t == "queued-automatically"),
            "{:?}",
            short(&got)
        );
        assert!(
            got.len() <= jammed.len(),
            "queued automatic copies were dropped: {:?}",
            short(&got)
        );
        assert_eq!(
            got.iter().filter(|t| *t == "sent-on-purpose").count(),
            1,
            "{:?}",
            short(&got)
        );
        assert_eq!(got.last().map(String::as_str), Some("sent-on-purpose"));
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn a_policy_change_applies_to_the_next_copy() {
        let rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        rig.settle().await;
        let peer = a.id;
        let set = |auto| LinkCmd::Policy {
            peer,
            policy: LinkPolicy {
                auto,
                passwords: true,
            },
        };
        rig.cmds.send(set(false)).await.unwrap();
        rig.settle().await;
        rig.copy("while-off");
        a.nothing(QUIET, "auto off").await;
        rig.cmds.send(set(true)).await.unwrap();
        rig.settle().await;
        rig.copy("while-on");
        assert_eq!(a.next(SOON).await, Some(text("while-on")));
        rig.finish(vec![a]).await;
    }

    #[tokio::test]
    async fn down_ends_only_that_link_and_reports_nothing() {
        let mut rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        let mut b = rig.link(ALL, None, true).await;
        rig.settle().await;
        rig.cmds.send(LinkCmd::Down { peer: b.id }).await.unwrap();
        let reader = b.reader.take().unwrap();
        let closed = tokio::time::timeout(SOON, reader).await;
        assert!(closed.is_ok(), "B's connection was closed");
        rig.copy("after-down");
        assert_eq!(a.next(SOON).await, Some(text("after-down")));
        b.nothing(QUIET, "B is down").await;
        let ended = rig
            .drain()
            .into_iter()
            .filter(|e| matches!(e, HubEvent::LinkEnded { .. }))
            .count();
        assert_eq!(ended, 0, "Down is not reported back");
        rig.finish(vec![a, b]).await;
    }

    /// Ending a link on purpose clears a password received from that device
    /// at once (not after the timer); one from another device stays.
    #[tokio::test]
    async fn down_wipes_only_that_peers_password() {
        let rig = Rig::new(true).await;
        let mut a = rig.link(ALL, Some(true), true).await;
        let b = rig.link(ALL, Some(true), true).await;
        rig.settle().await;
        a.tx.send_clip(PASSWORD, true).await.unwrap();
        let on_clip = |want: Option<&str>| {
            let clip = rig.clip.clone();
            let want = want.map(str::to_owned);
            async move {
                for _ in 0..60 {
                    if clip.clone().get_text().unwrap() == want {
                        return true;
                    }
                    tokio::time::sleep(POLL).await;
                }
                false
            }
        };
        assert!(on_clip(Some(PASSWORD)).await, "A's password is applied");
        rig.cmds.send(LinkCmd::Down { peer: b.id }).await.unwrap();
        rig.settle().await;
        assert_eq!(
            rig.clip.clone().get_text().unwrap().as_deref(),
            Some(PASSWORD),
            "B never sent it: it stays"
        );
        rig.cmds.send(LinkCmd::Down { peer: a.id }).await.unwrap();
        assert!(on_clip(None).await, "A's password is cleared with its link");
        a.nothing(QUIET, "nothing sent back").await;
        rig.finish(vec![a, b]).await;
    }

    #[tokio::test]
    async fn a_second_up_replaces_the_link() {
        let mut rig = Rig::new(false).await;
        let mut a = rig.link(ALL, None, true).await;
        rig.settle().await;
        let old = rig.relink(&mut a, ALL).await;
        let closed = tokio::time::timeout(SOON, old).await;
        assert!(closed.is_ok(), "the old connection was closed");
        rig.settle().await;
        rig.copy("over-the-new-link");
        assert_eq!(a.next(SOON).await, Some(text("over-the-new-link")));
        a.nothing(QUIET, "sent once").await;
        let ended = rig
            .drain()
            .into_iter()
            .filter(|e| matches!(e, HubEvent::LinkEnded { .. }))
            .count();
        assert_eq!(ended, 0, "a replaced link is not reported as ended");
        rig.finish(vec![a]).await;
    }

    #[tokio::test]
    async fn a_late_end_from_a_replaced_link_is_ignored() {
        // Driven directly: the late end only happens when the old link's end
        // is already queued while the new link comes up.
        let rig = Rig::new(false).await;
        let far_node = Node::bind(false).await.unwrap();
        let (live_tx, live) = watch::channel(Control::default());
        let (events, mut seen) = mpsc::unbounded_channel();
        let (from_links, _from) = mpsc::channel(16);
        let mut out = Outbox {
            links: HashMap::new(),
            live,
            seen_pauses: 0,
            events: Some(events),
            held_ttl: crate::sync::HELD_TTL,
            announce: watch::channel(false).0,
            waiting: None,
            from_links,
            next_gen: 0,
        };
        let ((tx1, rx1), _far1) = rig.connect(&far_node).await;
        let peer = tx1.peer_id();
        out.up(peer, tx1, rx1, ALL);
        let old = out.links[&peer].generation;
        let ((tx2, rx2), _far2) = rig.connect(&far_node).await;
        out.up(peer, tx2, rx2, ALL);
        let new = out.links[&peer].generation;
        assert_ne!(old, new);
        out.ended(peer, old, Some("old link broke".into()));
        assert!(seen.try_recv().is_err(), "no LinkEnded for the old link");
        assert_eq!(out.links[&peer].generation, new, "the new link stays");
        out.ended(peer, new, None);
        assert_eq!(
            seen.try_recv().ok(),
            Some(HubEvent::LinkEnded { peer, error: None })
        );
        assert!(out.links.is_empty());
        drop(live_tx);
        far_node.close().await;
        rig.finish(vec![]).await;
    }

    #[tokio::test]
    async fn a_marked_copy_stays_a_password_while_it_waits() {
        let mut rig = Rig::new(true).await;
        // A refuses at once; B has not answered yet, so the copy waits for B.
        let mut a = rig.link(ALL, Some(false), true).await;
        let mut b = rig.link(ALL, None, true).await;
        rig.settle().await;
        rig.clip.set_sensitive(true);
        rig.copy(PASSWORD);
        assert!(
            rig.wait_event(&HubEvent::Sync(a.id, SyncEvent::PasswordHeldBack), SOON)
                .await
        );
        // The marker disappears while the copy waits for B.
        rig.clip.set_sensitive(false);
        rig.settle().await;
        b.tx.announce(false).await.unwrap();
        assert!(
            rig.wait_event(&HubEvent::Sync(b.id, SyncEvent::PasswordHeldBack), SOON)
                .await,
            "B is told it was held back as a password"
        );
        rig.ctl.send_modify(|c| c.request_send_held());
        b.nothing(QUIET, "never sent as plain text").await;
        a.nothing(Duration::from_millis(50), "never sent as plain text")
            .await;
        let suspect = rig
            .drain()
            .into_iter()
            .any(|e| matches!(e, HubEvent::Local(SyncEvent::SuspectHeld { .. })));
        assert!(!suspect, "a marked password is never held for plain text");
        rig.finish(vec![a, b]).await;
    }
}
