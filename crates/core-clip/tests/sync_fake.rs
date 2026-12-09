use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use core_clip::sync::{
    Control, HELD_TTL, SyncEvent, SyncOptions, run_sync, run_sync_events, run_sync_live,
    run_sync_with,
};
use core_clip::{Clipboard, MemClipboard};
use core_net::Node;

/// MemClipboard that counts how often a peer wrote to it.
#[derive(Clone, Default)]
struct Counting {
    mem: MemClipboard,
    sets: Arc<AtomicUsize>,
}

impl Clipboard for Counting {
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        self.mem.get_text()
    }
    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.sets.fetch_add(1, Ordering::SeqCst);
        self.mem.set_text(text)
    }
}

async fn wait_for(clip: &mut MemClipboard, want: &str) -> bool {
    for _ in 0..40 {
        if clip.get_text().unwrap().as_deref() == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

#[tokio::test]
async fn copy_on_a_appears_on_b_and_not_back() -> anyhow::Result<()> {
    let poll = Duration::from_millis(50);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();

    let clip_a = Counting::default();
    let clip_b = Counting::default();
    // Something already on A before sync starts must not be sent.
    clip_a.mem.clone().set_text("old")?;

    let b_clip = clip_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync(b_clip, tx, rx, poll).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync(clip_a.clone(), tx, rx, poll));

    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        clip_b.mem.clone().get_text()?,
        None,
        "existing clip must not be sent"
    );

    clip_a.mem.clone().set_text("x")?;
    assert!(
        wait_for(&mut clip_b.mem.clone(), "x").await,
        "copy on A must reach B"
    );

    // Give an echo time to come back, then check A was never written by B.
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        clip_a.sets.load(Ordering::SeqCst),
        0,
        "B must not echo A's clip back"
    );

    clip_b.mem.clone().set_text("y")?;
    assert!(
        wait_for(&mut clip_a.mem.clone(), "y").await,
        "copy on B must reach A"
    );
    assert_eq!(
        clip_b.sets.load(Ordering::SeqCst),
        1,
        "B was written exactly once (x)"
    );

    a_task.abort();
    b_task.abort();
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn sensitive_clip_is_never_sent() -> anyhow::Result<()> {
    let poll = Duration::from_millis(50);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let clip_a = MemClipboard::default();
    let counting_b = Counting::default();
    let clip_b = counting_b.mem.clone();

    let b_clip = counting_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync(b_clip, tx, rx, poll).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync(clip_a.clone(), tx, rx, poll));
    tokio::time::sleep(Duration::from_millis(300)).await;

    // A password manager copies a secret: flagged sensitive.
    clip_a.set_sensitive(true);
    clip_a.clone().set_text("hunter2")?;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "a sensitive clip must never be sent"
    );

    // A normal copy afterwards still goes through.
    // Flag off first: "hunter2" is already marked seen, so it still is not sent.
    clip_a.set_sensitive(false);
    clip_a.clone().set_text("x")?;
    assert!(
        wait_for(&mut clip_b.clone(), "x").await,
        "normal copies still sync"
    );
    // B must have been written exactly once (with "x"): the secret never arrived,
    // not even late.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(counting_b.sets.load(Ordering::SeqCst), 1);
    assert_eq!(clip_b.clone().get_text()?.as_deref(), Some("x"));

    a_task.abort();
    b_task.abort();
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn marker_added_after_text_still_blocks() -> anyhow::Result<()> {
    // Some password managers write the text first and the marker a moment later.
    let poll = Duration::from_millis(50);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let clip_a = MemClipboard::default();
    let counting_b = Counting::default();

    let b_clip = counting_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync(b_clip, tx, rx, poll).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync(clip_a.clone(), tx, rx, poll));
    tokio::time::sleep(Duration::from_millis(300)).await;

    clip_a.clone().set_text("late-marked-secret")?;
    tokio::time::sleep(Duration::from_millis(10)).await;
    clip_a.set_sensitive(true);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        counting_b.sets.load(Ordering::SeqCst),
        0,
        "a clip whose marker arrives shortly after the text must not be sent"
    );

    a_task.abort();
    b_task.abort();
    node_a.close().await;
    Ok(())
}

/// Starts A (dialling) and B (accepting) with the given password settings.
async fn pair_up(
    clip_a: MemClipboard,
    clip_b: MemClipboard,
    a_passwords: bool,
    b_passwords: bool,
    secret_ttl: Duration,
) -> anyhow::Result<(Vec<tokio::task::JoinHandle<anyhow::Result<()>>>, Node)> {
    let opts = |passwords| SyncOptions {
        poll: Duration::from_millis(50),
        passwords,
        secret_ttl,
        ..SyncOptions::default()
    };
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let b_opts = opts(b_passwords);
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync_with(clip_b, tx, rx, b_opts).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync_with(clip_a, tx, rx, opts(a_passwords)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok((vec![a_task, b_task], node_a))
}

#[tokio::test]
async fn password_moves_when_both_opt_in_and_is_cleared() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a) = pair_up(
        clip_a.clone(),
        clip_b.clone(),
        true,
        true,
        Duration::from_millis(800),
    )
    .await?;

    clip_a.set_sensitive(true);
    clip_a.clone().set_text("hunter2")?;
    assert!(
        wait_for(&mut clip_b.clone(), "hunter2").await,
        "a password must reach B when both opted in"
    );
    assert!(
        clip_b.clone().is_sensitive(),
        "B must write it marked as a password"
    );
    // Cleared on B after the time limit; A keeps its own copy.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "B must clear it after the TTL"
    );
    assert_eq!(clip_a.clone().get_text()?.as_deref(), Some("hunter2"));

    // A newer copy on B is never cleared by the timer.
    clip_a.clone().set_text("pw2")?;
    assert!(wait_for(&mut clip_b.clone(), "pw2").await);
    clip_b.clone().set_text("mine")?;
    clip_b.set_sensitive(false);
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!(clip_b.clone().get_text()?.as_deref(), Some("mine"));

    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn the_same_password_copied_again_is_sent_again() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a) = pair_up(
        clip_a.clone(),
        clip_b.clone(),
        true,
        true,
        Duration::from_millis(500),
    )
    .await?;

    clip_a.set_sensitive(true);
    clip_a.clone().set_text("hunter2")?;
    assert!(wait_for(&mut clip_b.clone(), "hunter2").await);
    // Cleared on B; A still holds it, and it is not resent on its own.
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(clip_b.clone().get_text()?, None);
    // The same password lands on A again, this time WITHOUT the marker (an app
    // rewrote it, or on macOS another app was in front): it goes out again,
    // and still as a password.
    clip_a.set_sensitive(false);
    clip_a.clone().set_text("hunter2")?;
    assert!(
        wait_for(&mut clip_b.clone(), "hunter2").await,
        "copying the same text again must send it again"
    );
    assert!(
        clip_b.clone().is_sensitive(),
        "a text sent as a password must never be resent as plain text"
    );

    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

/// A clipboard whose change token moves while it is read, a few times (Windows
/// delayed rendering does this).
#[derive(Clone, Default)]
struct Rendering {
    mem: MemClipboard,
    moves_left: Arc<AtomicUsize>,
}

impl Clipboard for Rendering {
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        let text = self.mem.get_text()?;
        if self.moves_left.load(Ordering::SeqCst) > 0 {
            self.moves_left.fetch_sub(1, Ordering::SeqCst);
            if let Some(t) = &text {
                self.mem.set_text(t)?; // same text, token moves
            }
        }
        Ok(text)
    }
    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.mem.set_text(text)
    }
    fn change_token(&mut self) -> Option<u64> {
        self.mem.change_token()
    }
}

#[tokio::test]
async fn a_clip_whose_token_moves_while_read_at_start_is_not_sent() -> anyhow::Result<()> {
    let poll = Duration::from_millis(50);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let clip_a = Rendering::default();
    clip_a.mem.clone().set_text("already-here")?;
    clip_a.moves_left.store(2, Ordering::SeqCst);
    let clip_b = MemClipboard::default();

    let b_clip = clip_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync(b_clip, tx, rx, poll).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync(clip_a.clone(), tx, rx, poll));

    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "what was on the clipboard at start must not be sent"
    );
    // An app rewrites the same text (the token moves): still not sent.
    clip_a.mem.clone().set_text("already-here")?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(clip_b.clone().get_text()?, None, "a rewrite is not a copy");
    // A real copy afterwards still goes out.
    clip_a.mem.clone().set_text("new")?;
    assert!(wait_for(&mut clip_b.clone(), "new").await);

    a_task.abort();
    b_task.abort();
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn receiver_without_opt_in_never_gets_passwords() -> anyhow::Result<()> {
    // B said "no passwords", so A refuses to send it (the receiver's own check
    // is a second line of defence that this test does not reach).
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a) = pair_up(
        clip_a.clone(),
        clip_b.clone(),
        true,
        false,
        Duration::from_secs(30),
    )
    .await?;

    clip_a.set_sensitive(true);
    clip_a.clone().set_text("hunter2")?;
    tokio::time::sleep(Duration::from_millis(1000)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "B did not opt in: the password must not be applied"
    );
    // Normal copies still flow.
    clip_a.set_sensitive(false);
    clip_a.clone().set_text("x")?;
    assert!(wait_for(&mut clip_b.clone(), "x").await);

    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn a_held_back_password_goes_out_when_copied_again_after_the_peer_agrees()
-> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let on = Control {
        passwords: true,
        ..Control::default()
    };
    let (tasks, node_a, _a_ctl, b_ctl) =
        pair_live(clip_a.clone(), clip_b.clone(), on, Control::default()).await?;

    clip_a.set_sensitive(true);
    clip_a.clone().set_text("held-pw")?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(clip_b.clone().get_text()?, None, "B has passwords off");
    // B turns passwords on; the user copies the same password again on A.
    b_ctl.send_modify(|c| c.passwords = true);
    tokio::time::sleep(Duration::from_millis(300)).await;
    clip_a.clone().set_text("held-pw")?;
    assert!(
        wait_for(&mut clip_b.clone(), "held-pw").await,
        "copying it again must try again once B accepts passwords"
    );
    assert!(clip_b.clone().is_sensitive());

    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

type Ctl = tokio::sync::watch::Sender<Control>;

/// Like `pair_up`, but both sides follow a live control channel.
async fn pair_live(
    clip_a: MemClipboard,
    clip_b: MemClipboard,
    a: Control,
    b: Control,
) -> anyhow::Result<(
    Vec<tokio::task::JoinHandle<anyhow::Result<()>>>,
    Node,
    Ctl,
    Ctl,
)> {
    let opts = SyncOptions {
        poll: Duration::from_millis(50),
        passwords: false,
        secret_ttl: Duration::from_secs(30),
        ..SyncOptions::default()
    };
    let (a_ctl, a_rx) = tokio::sync::watch::channel(a);
    let (b_ctl, b_rx) = tokio::sync::watch::channel(b);
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync_live(clip_b, tx, rx, opts, b_rx).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync_live(clip_a, tx, rx, opts, a_rx));
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok((vec![a_task, b_task], node_a, a_ctl, b_ctl))
}

#[tokio::test]
async fn pause_sends_and_applies_nothing() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let paused = Control {
        paused: true,
        ..Control::default()
    };
    let (tasks, node_a, a_ctl, b_ctl) =
        pair_live(clip_a.clone(), clip_b.clone(), paused, Control::default()).await?;

    // A is paused: its copy does not go out.
    clip_a.clone().set_text("while-paused")?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(clip_b.clone().get_text()?, None);

    // A is paused: B's copy is not applied on A.
    clip_b.clone().set_text("from-b")?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(clip_a.clone().get_text()?.as_deref(), Some("while-paused"));

    // Resume: the copy made while paused is NOT sent afterwards...
    a_ctl.send(Control::default())?;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(clip_b.clone().get_text()?.as_deref(), Some("from-b"));
    // ...but new copies flow again.
    clip_a.clone().set_text("after")?;
    assert!(wait_for(&mut clip_b.clone(), "after").await);

    drop(b_ctl);
    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

/// A pause and resume the loop never saw separately (both happened before it
/// looked) still keep the copy made in between at home.
#[tokio::test]
async fn pause_and_resume_between_two_looks_still_counts() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, a_ctl, b_ctl) = pair_live(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
    )
    .await?;
    // No await in between: on this single-threaded test runtime the sync loop
    // cannot run, so it only ever sees the final value (resumed, one pause more).
    a_ctl.send_modify(|c| c.set_paused(true));
    clip_a.clone().set_text("copied-while-paused")?;
    a_ctl.send_modify(|c| c.set_paused(false));
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "the copy made while paused must stay here"
    );
    clip_a.clone().set_text("after")?;
    assert!(wait_for(&mut clip_b.clone(), "after").await);
    drop(b_ctl);
    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

/// Same as above with a password and the loop stalled long enough for its poll
/// timer to be due too: the poll must not win over the unseen pause and send
/// the password copied while paused (Fable, 2d.3 review).
#[tokio::test]
async fn password_copied_during_unseen_pause_stays_here() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let on = Control {
        passwords: true,
        ..Control::default()
    };
    let (tasks, node_a, a_ctl, b_ctl) = pair_live(clip_a.clone(), clip_b.clone(), on, on).await?;
    // Passwords do flow between the two.
    clip_a.set_sensitive(true);
    clip_a.clone().set_text("warm-up")?;
    assert!(wait_for(&mut clip_b.clone(), "warm-up").await);
    let mut leaked = 0;
    for round in 0..10 {
        let pw = format!("secret-{round}");
        a_ctl.send_modify(|c| c.set_paused(true));
        clip_a.clone().set_text(&pw)?;
        // The loop cannot run (single-threaded runtime), as if stuck in a send;
        // meanwhile its 50 ms poll timer becomes due as well.
        std::thread::sleep(Duration::from_millis(120));
        a_ctl.send_modify(|c| c.set_paused(false));
        tokio::time::sleep(Duration::from_millis(300)).await;
        if clip_b.clone().get_text()?.as_deref() == Some(pw.as_str()) {
            leaked += 1;
        }
    }
    assert_eq!(leaked, 0, "passwords copied while paused went out");
    drop(b_ctl);
    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

#[tokio::test]
async fn toggling_passwords_on_reaches_the_peer() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let on = Control {
        passwords: true,
        ..Control::default()
    };
    // B starts with passwords off, then switches them on live.
    let (tasks, node_a, a_ctl, b_ctl) =
        pair_live(clip_a.clone(), clip_b.clone(), on, Control::default()).await?;
    b_ctl.send(on)?;

    // B's "yes" reaches A at some point; a password copied before that is
    // (correctly) not sent, so copy fresh ones until one arrives.
    clip_a.set_sensitive(true);
    let mut arrived = None;
    for i in 0..20 {
        let pw = format!("hunter2-{i}");
        clip_a.clone().set_text(&pw)?;
        tokio::time::sleep(Duration::from_millis(250)).await;
        if clip_b.clone().get_text()?.as_deref() == Some(pw.as_str()) {
            arrived = Some(pw);
            break;
        }
    }
    assert!(
        arrived.is_some(),
        "after B switched passwords on, A must send them"
    );

    // Switching off on B clears the received password at once.
    b_ctl.send(Control::default())?;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(clip_b.clone().get_text()?, None);

    drop(a_ctl);
    for t in tasks {
        t.abort();
    }
    node_a.close().await;
    Ok(())
}

/// A password held back because the peer said "no passwords" is reported (the
/// tray notifies); a password skipped because passwords are off here is not.
#[tokio::test]
async fn held_back_password_is_reported_only_when_the_peer_refuses() -> anyhow::Result<()> {
    for a_on in [true, false] {
        let clip_a = MemClipboard::default();
        let clip_b = MemClipboard::default();
        let opts = SyncOptions {
            poll: Duration::from_millis(50),
            passwords: false,
            secret_ttl: Duration::from_secs(30),
            ..SyncOptions::default()
        };
        let a_ctl = Control {
            passwords: a_on,
            ..Control::default()
        };
        let (_a_keep, a_rx) = tokio::sync::watch::channel(a_ctl);
        let (_b_keep, b_rx) = tokio::sync::watch::channel(Control::default());
        let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
        let node_b = Node::bind(false).await?;
        let node_a = Node::bind(false).await?;
        let addr = node_b.addr();
        let cb = clip_b.clone();
        let b_task = tokio::spawn(async move {
            let pending = node_b.accept().await.expect("endpoint is open");
            let (tx, rx) = pending.clip_channel().await?;
            run_sync_live(cb, tx, rx, opts, b_rx).await
        });
        let (tx, rx) = node_a.connect_clip(addr).await?;
        let a_task = tokio::spawn(run_sync_events(
            clip_a.clone(),
            tx,
            rx,
            opts,
            a_rx,
            Some(events_tx),
        ));
        tokio::time::sleep(Duration::from_millis(300)).await;

        clip_a.set_sensitive(true);
        clip_a.clone().set_text("hunter2")?;
        let got = next_notice(&mut events, Duration::from_millis(1500)).await;
        if a_on {
            assert_eq!(got, Some(SyncEvent::PasswordHeldBack));
            // Once per copy, not on every tick.
            tokio::time::sleep(Duration::from_millis(500)).await;
            assert_eq!(drain_notices(&mut events), 0, "reported once");
        } else {
            assert_eq!(got, None, "off here: a plain skip, nothing to report");
        }
        assert_eq!(clip_b.clone().get_text()?, None);
        a_task.abort();
        b_task.abort();
        node_a.close().await;
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// 2f: suspect copies, ignored apps, the held copy

type Events = tokio::sync::mpsc::UnboundedReceiver<SyncEvent>;

/// The next event that is not a plain `LocalCopy`, if one comes within `wait`.
async fn next_notice(events: &mut Events, wait: Duration) -> Option<SyncEvent> {
    let deadline = tokio::time::Instant::now() + wait;
    loop {
        match tokio::time::timeout_at(deadline, events.recv()).await {
            Ok(Some(SyncEvent::LocalCopy { .. })) => continue,
            Ok(Some(event)) => return Some(event),
            _ => return None,
        }
    }
}

/// Everything reported so far (without waiting).
fn drain_events(events: &mut Events) -> Vec<SyncEvent> {
    let mut all = Vec::new();
    while let Ok(event) = events.try_recv() {
        all.push(event);
    }
    all
}

/// Number of events so far that are not a plain `LocalCopy`.
fn drain_notices(events: &mut Events) -> usize {
    drain_events(events)
        .iter()
        .filter(|e| !matches!(e, SyncEvent::LocalCopy { .. }))
        .count()
}

/// Device A reports events and follows a live control; B just follows its own.
async fn pair_events<A, B>(
    clip_a: A,
    clip_b: B,
    a: Control,
    b: Control,
    held_ttl: Duration,
) -> anyhow::Result<(
    Vec<tokio::task::JoinHandle<anyhow::Result<()>>>,
    Node,
    Ctl,
    Ctl,
    Events,
)>
where
    A: Clipboard + Send + 'static,
    B: Clipboard + Send + 'static,
{
    let opts = SyncOptions {
        poll: Duration::from_millis(50),
        held_ttl,
        ..SyncOptions::default()
    };
    let (a_ctl, a_rx) = tokio::sync::watch::channel(a);
    let (b_ctl, b_rx) = tokio::sync::watch::channel(b);
    let (events_tx, events) = tokio::sync::mpsc::unbounded_channel();
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync_live(clip_b, tx, rx, opts, b_rx).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let a_task = tokio::spawn(run_sync_events(clip_a, tx, rx, opts, a_rx, Some(events_tx)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    Ok((vec![a_task, b_task], node_a, a_ctl, b_ctl, events))
}

async fn finish(tasks: Vec<tokio::task::JoinHandle<anyhow::Result<()>>>, node_a: Node) {
    for t in tasks {
        t.abort();
    }
    node_a.close().await;
}

const FAKE_PW: &str = "k7#Qp!2xLm9vR";

#[tokio::test]
async fn suspect_copy_is_held_and_not_sent() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, _a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(clip_b.clone().get_text()?, None, "a suspect copy is held");
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn send_held_sends_it_as_normal_text() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    a_ctl.send_modify(|c| c.request_send_held());
    assert!(
        wait_for(&mut clip_b.clone(), FAKE_PW).await,
        "the held copy goes out on request"
    );
    assert!(
        !clip_b.clone().is_sensitive(),
        "sent as normal text, not as a password"
    );
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::HeldCleared)
    );
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn held_copy_later_handled_as_a_password_is_never_sent_as_normal_text() -> anyhow::Result<()>
{
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    // The same text copied again, now marked as a password.
    clip_a.set_suspect(false);
    clip_a.set_sensitive(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::HeldCleared),
        "the held copy is dropped"
    );
    a_ctl.send_modify(|c| c.request_send_held());
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "nothing sent as normal text"
    );
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn send_held_after_expiry_sends_nothing() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        Duration::from_millis(200),
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    a_ctl.send_modify(|c| c.request_send_held());
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(clip_b.clone().get_text()?, None, "expired: nothing is sent");
    let rest = drain_events(&mut events);
    assert_eq!(
        rest.iter()
            .filter(|e| **e == SyncEvent::HeldCleared)
            .count(),
        1,
        "the expiry is reported once: {rest:?}"
    );
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn send_held_sends_the_held_text_not_the_newer_copy() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = Counting::default();
    let (tasks, node_a, a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    // The user copies something normal afterwards: it is sent as usual.
    clip_a.set_suspect(false);
    clip_a.clone().set_text("hello")?;
    assert!(wait_for(&mut clip_b.mem.clone(), "hello").await);

    a_ctl.send_modify(|c| c.request_send_held());
    assert!(
        wait_for(&mut clip_b.mem.clone(), FAKE_PW).await,
        "the button sends the held text, not what is on the clipboard now"
    );
    // Nothing is sent twice, and the newer copy is not sent again.
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(clip_b.mem.clone().get_text()?.as_deref(), Some(FAKE_PW));
    assert_eq!(
        clip_b.sets.load(Ordering::SeqCst),
        2,
        "hello, then the held"
    );
    // The clipboard on A still holds "hello".
    assert_eq!(clip_a.clone().get_text()?.as_deref(), Some("hello"));
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn recopying_a_held_suspect_holds_it_again() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, _a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    // Copied again: a new copy, held (and reported) again.
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None }),
        "the second copy is held again"
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(clip_b.clone().get_text()?, None, "still nothing sent");
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn suspect_with_passwords_on_both_sides_goes_as_password() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let on = Control {
        passwords: true,
        ..Control::default()
    };
    let (tasks, node_a, _a_ctl, _b_ctl, mut events) =
        pair_events(clip_a.clone(), clip_b.clone(), on, on, HELD_TTL).await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert!(wait_for(&mut clip_b.clone(), FAKE_PW).await);
    assert!(
        clip_b.clone().is_sensitive(),
        "sent marked as a password (2e consent rule)"
    );
    assert_eq!(drain_notices(&mut events), 0, "nothing was held back");
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn suspect_is_held_when_the_peer_refuses_passwords() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let on = Control {
        passwords: true,
        ..Control::default()
    };
    let (tasks, node_a, _a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        on,
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(clip_b.clone().get_text()?, None);
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn ignored_copy_is_never_sent_even_if_marked() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    // Passwords are on on both sides: a marked copy would normally go out.
    let on = Control {
        passwords: true,
        ..Control::default()
    };
    let (tasks, node_a, _a_ctl, _b_ctl, mut events) =
        pair_events(clip_a.clone(), clip_b.clone(), on, on, HELD_TTL).await?;

    clip_a.set_ignored(true);
    clip_a.set_sensitive(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::CopyIgnored { app: None })
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "an ignored copy stays here"
    );
    let rest = drain_events(&mut events);
    assert!(
        !rest.contains(&SyncEvent::PasswordHeldBack),
        "ignored beats sensitive: {rest:?}"
    );
    assert!(
        !rest
            .iter()
            .any(|e| matches!(e, SyncEvent::CopyIgnored { .. })),
        "reported once per copy: {rest:?}"
    );
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn local_copy_event_names_the_app() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, _a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.clone().set_text("hello")?;
    assert!(wait_for(&mut clip_b.clone(), "hello").await);
    assert_eq!(
        tokio::time::timeout(Duration::from_millis(1500), events.recv())
            .await
            .ok()
            .flatten(),
        Some(SyncEvent::LocalCopy { app: None })
    );
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(drain_events(&mut events).is_empty(), "once per copy");
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn text_copied_in_an_ignored_app_syncs_when_copied_again_elsewhere() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, _a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_ignored(true);
    clip_a.clone().set_text("hello")?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::CopyIgnored { app: None })
    );
    // Copied again in the same ignored app: reported again, still not sent.
    clip_a.clone().set_text("hello")?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::CopyIgnored { app: None }),
        "every ignored copy is reported"
    );
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "nothing from an ignored app"
    );
    // The same text copied in a permitted app is a new copy and goes out.
    clip_a.set_ignored(false);
    clip_a.clone().set_text("hello")?;
    assert!(
        wait_for(&mut clip_b.clone(), "hello").await,
        "a permitted copy of the same text is not suppressed"
    );
    finish(tasks, node_a).await;
    Ok(())
}

#[tokio::test]
async fn held_suspect_stays_held_when_rewritten_without_the_suspect_signal() -> anyhow::Result<()> {
    let clip_a = MemClipboard::default();
    let clip_b = MemClipboard::default();
    let (tasks, node_a, a_ctl, _b_ctl, mut events) = pair_events(
        clip_a.clone(),
        clip_b.clone(),
        Control::default(),
        Control::default(),
        HELD_TTL,
    )
    .await?;

    clip_a.set_suspect(true);
    clip_a.clone().set_text(FAKE_PW)?;
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(1500)).await,
        Some(SyncEvent::SuspectHeld { app: None })
    );
    // A clipboard manager rewrites the same text outside a browser: the token
    // moves and the suspect signal is gone. It must stay held.
    clip_a.set_suspect(false);
    clip_a.clone().set_text(FAKE_PW)?;
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        clip_b.clone().get_text()?,
        None,
        "a held suspect is not sent as normal text by a rewrite"
    );
    // The button still sends it.
    a_ctl.send_modify(|c| c.request_send_held());
    assert!(wait_for(&mut clip_b.clone(), FAKE_PW).await);
    finish(tasks, node_a).await;
    Ok(())
}

/// A clipboard that turns "ignored" after its text was read twice (the app in
/// front changes during the short confirm pause of a flush).
#[derive(Clone, Default)]
struct BecomesIgnored {
    mem: MemClipboard,
    reads: Arc<AtomicUsize>,
}

impl Clipboard for BecomesIgnored {
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        let text = self.mem.get_text()?;
        if text.as_deref() == Some("mine") && self.reads.fetch_add(1, Ordering::SeqCst) + 1 >= 2 {
            self.mem.set_ignored(true);
        }
        Ok(text)
    }
    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.mem.set_text(text)
    }
    fn change_token(&mut self) -> Option<u64> {
        self.mem.change_token()
    }
    fn ignored(&mut self) -> bool {
        self.mem.ignored()
    }
}

#[tokio::test]
async fn flush_sees_a_copy_that_became_ignored_during_the_pause() -> anyhow::Result<()> {
    let clip_a = BecomesIgnored::default();
    let clip_b = MemClipboard::default();
    // A polls so slowly that only the flush (a peer clip arriving) looks.
    let slow = SyncOptions {
        poll: Duration::from_secs(30),
        ..SyncOptions::default()
    };
    let fast = SyncOptions {
        poll: Duration::from_millis(50),
        ..SyncOptions::default()
    };
    let (a_ctl, a_rx) = tokio::sync::watch::channel(Control::default());
    let (_b_ctl, b_rx) = tokio::sync::watch::channel(Control::default());
    let (events_tx, mut events) = tokio::sync::mpsc::unbounded_channel();
    let node_b = Node::bind(false).await?;
    let node_a = Node::bind(false).await?;
    let addr = node_b.addr();
    let clip_b_task = clip_b.clone();
    let b_task = tokio::spawn(async move {
        let pending = node_b.accept().await.expect("endpoint is open");
        let (tx, rx) = pending.clip_channel().await?;
        run_sync_live(clip_b_task, tx, rx, fast, b_rx).await
    });
    let (tx, rx) = node_a.connect_clip(addr).await?;
    let clip_a_task = clip_a.clone();
    let a_task = tokio::spawn(run_sync_events(
        clip_a_task,
        tx,
        rx,
        slow,
        a_rx,
        Some(events_tx),
    ));
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(a_ctl);

    clip_a.mem.clone().set_text("mine")?;
    clip_b.clone().set_text("peer")?; // arrives at A: flush looks at "mine"
    assert_eq!(
        next_notice(&mut events, Duration::from_millis(3000)).await,
        Some(SyncEvent::CopyIgnored { app: None }),
        "the copy that became ignored is reported, not dropped silently"
    );
    finish(vec![a_task, b_task], node_a).await;
    Ok(())
}
