//! The engine driven through its handle, as the tray app does: two (or three)
//! engines in one process, direct connections only (no relay, no discovery, no
//! UDP announcements), each with its own config folder and an in-memory
//! clipboard.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use core_app::config;
use core_app::engine::{self, EngineClipboard, EngineHandle, Options, Status};
use core_app::pair::{JoinTarget, MAX_FAILED, MAX_PARALLEL};
use core_clip::{Clipboard, MemClipboard};
use iroh::EndpointId;
use tokio::sync::watch;

/// In-memory clipboard that remembers a received password, like the system one.
#[derive(Clone, Default)]
struct TestClip {
    mem: MemClipboard,
    secret: Arc<Mutex<Option<String>>>,
    /// The app the current copy "was made in".
    app: Arc<Mutex<Option<String>>>,
    /// Every text the engine wrote (received from a peer), in order.
    writes: Arc<Mutex<Vec<String>>>,
}

impl Clipboard for TestClip {
    fn get_text(&mut self) -> anyhow::Result<Option<String>> {
        self.mem.get_text()
    }
    fn set_text(&mut self, text: &str) -> anyhow::Result<()> {
        self.writes.lock().unwrap().push(text.to_owned());
        self.mem.set_sensitive(false);
        self.mem.set_text(text)
    }
    fn is_sensitive(&mut self) -> bool {
        self.mem.is_sensitive()
    }
    fn ignored(&mut self) -> bool {
        self.mem.ignored()
    }
    fn suspect(&mut self, text: &str) -> bool {
        self.mem.suspect(text)
    }
    fn source_app(&self) -> Option<String> {
        self.app.lock().unwrap().clone()
    }
    fn set_secret(&mut self, text: &str) -> anyhow::Result<()> {
        self.writes.lock().unwrap().push(text.to_owned());
        self.mem.set_secret(text)?;
        *self.secret.lock().unwrap() = Some(text.to_owned());
        Ok(())
    }
    fn clear(&mut self) -> anyhow::Result<()> {
        *self.secret.lock().unwrap() = None;
        self.mem.clear()
    }
}

impl EngineClipboard for TestClip {
    fn wipe_secret(&mut self) {
        let Some(s) = self.secret.lock().unwrap().take() else {
            return;
        };
        if self.mem.get_text().ok().flatten().as_deref() == Some(s.as_str()) {
            let _ = self.mem.clear();
        }
    }
}

impl TestClip {
    fn text(&self) -> Option<String> {
        self.mem.clone().get_text().unwrap()
    }
    fn copy(&self, text: &str) {
        self.mem.set_sensitive(false);
        self.mem.clone().set_text(text).unwrap();
    }
    fn copy_password(&self, text: &str) {
        self.mem.clone().set_text(text).unwrap();
        self.mem.set_sensitive(true);
    }
    /// How often the engine wrote `text` here.
    fn writes_of(&self, text: &str) -> usize {
        self.writes
            .lock()
            .unwrap()
            .iter()
            .filter(|t| *t == text)
            .count()
    }
    /// Everything the engine wrote here.
    fn all_writes(&self) -> usize {
        self.writes.lock().unwrap().len()
    }
}

struct Dev {
    name: String,
    dir: PathBuf,
    handle: EngineHandle,
    status: watch::Receiver<Status>,
    clip: TestClip,
    id: EndpointId,
}

fn fresh_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("omnihand-eng-{name}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn options(name: &str) -> Options {
    Options {
        name: name.to_owned(),
        passwords: None,
        sync: true,
        relay: false,
        discovery: false,
        beacon: None,
        host_window: Duration::from_secs(60),
        poll: Duration::from_millis(50),
        paused: false,
        pause_until: None,
        passwords_off: false,
    }
}

fn start_dev(dir: PathBuf, opts: Options, clip: TestClip) -> anyhow::Result<Dev> {
    let id = config::device_key(&dir)?.public();
    let c = clip.clone();
    let name = opts.name.clone();
    let (handle, status) = engine::start_with(dir.clone(), opts, move || Ok(c))?;
    Ok(Dev {
        name,
        dir,
        handle,
        status,
        clip,
        id,
    })
}

fn dev(name: &str) -> anyhow::Result<Dev> {
    start_dev(fresh_dir(name), options(name), TestClip::default())
}

/// Waits (up to `secs`) until `ok` holds for the status.
async fn wait_status(dev: &mut Dev, secs: u64, ok: impl Fn(&Status) -> bool) -> bool {
    tokio::time::timeout(Duration::from_secs(secs), async {
        loop {
            if ok(&dev.status.borrow_and_update()) {
                return;
            }
            if dev.status.changed().await.is_err() {
                std::future::pending::<()>().await;
            }
        }
    })
    .await
    .is_ok()
}

async fn wait_clip(clip: &TestClip, want: &str) -> bool {
    for _ in 0..80 {
        if clip.text().as_deref() == Some(want) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    false
}

/// `host` shows a code, `joiner` types it; afterwards both know each other's
/// address either way, so it does not matter whose key is smaller (who dials).
async fn pair(host: &Dev, joiner: &Dev) -> anyhow::Result<()> {
    let code = host.handle.pair_host().await?;
    let host_addr = host.handle.endpoint_addr().await?;
    let joined = joiner
        .handle
        .pair_join(JoinTarget::Addr(host_addr), &code.pin)
        .await?;
    assert_eq!(joined.id, host.id);
    let hosted = tokio::time::timeout(Duration::from_secs(20), code.result).await???;
    assert_eq!(hosted.id, joiner.id);
    host.handle.add_addr(joiner.handle.endpoint_addr().await?);
    Ok(())
}

/// Pairs, then both users answer "my device".
async fn pair_mine(host: &Dev, joiner: &Dev) -> anyhow::Result<()> {
    pair(host, joiner).await?;
    host.handle.answer_owner(joiner.id, true)?;
    joiner.handle.answer_owner(host.id, true)?;
    Ok(())
}

/// `s` shows `id` as connected (syncing right now).
fn shows(s: &Status, id: EndpointId) -> bool {
    s.devices.iter().any(|d| d.id == id && d.connected)
}

async fn connected(a: &mut Dev, b: &mut Dev) -> bool {
    let (ida, idb) = (a.id, b.id);
    wait_status(a, 30, |s| shows(s, idb)).await && wait_status(b, 30, |s| shows(s, ida)).await
}

/// Pairs `a` and `b` by writing both paired lists and trust lines directly (no
/// pairing run), after telling each where the other is.
async fn write_pairing(a: &Dev, b: &Dev) -> anyhow::Result<()> {
    a.handle.add_addr(b.handle.endpoint_addr().await?);
    b.handle.add_addr(a.handle.endpoint_addr().await?);
    for (me, other) in [(a, b), (b, a)] {
        config::Trust::update(&me.dir, |t| {
            t.set(other.id, config::DeviceTrust::mine());
            ((), true)
        })?;
        config::Paired::update(&me.dir, |l| {
            l.add(other.id, &other.name);
            ((), true)
        })?;
    }
    Ok(())
}

/// Every device pairs with every other.
async fn write_mesh(devs: &[Dev]) -> anyhow::Result<()> {
    for i in 0..devs.len() {
        for j in i + 1..devs.len() {
            write_pairing(&devs[i], &devs[j]).await?;
        }
    }
    Ok(())
}

fn stop(devs: &[&Dev]) {
    for d in devs {
        d.handle.shutdown(Duration::from_secs(10)).unwrap();
        let _ = std::fs::remove_dir_all(&d.dir);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pair_through_the_engine_then_sync_both_ways() -> anyhow::Result<()> {
    let mut a = dev("pair-a")?;
    let mut b = dev("pair-b")?;
    pair_mine(&a, &b).await?;
    // Both stored the other (each only after the other confirmed).
    assert!(config::Paired::load(&a.dir)?.contains(&b.id));
    assert!(config::Paired::load(&b.dir)?.contains(&a.id));
    assert_eq!(config::Paired::load(&a.dir)?.name(&b.id), "pair-b");
    assert!(connected(&mut a, &mut b).await, "sync must start by itself");
    a.clip.copy("from-a");
    assert!(wait_clip(&b.clip, "from-a").await);
    b.clip.copy("from-b");
    assert!(wait_clip(&a.clip, "from-b").await);
    stop(&[&a, &b]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pause_passwords_and_forget_through_the_handle() -> anyhow::Result<()> {
    let mut a = dev("ctl-a")?;
    let mut b = dev("ctl-b")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);

    // Pause on A: nothing goes out, nothing comes in.
    a.handle.pause(true);
    assert!(a.handle.status().paused);
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.clip.copy("while-paused");
    b.clip.copy("from-b");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(a.clip.text().as_deref(), Some("while-paused"));
    assert_eq!(b.clip.text().as_deref(), Some("from-b"));
    // Resume: the copy made while paused stays here; new ones flow.
    a.handle.pause(false);
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert_eq!(b.clip.text().as_deref(), Some("from-b"));
    a.clip.copy("after");
    assert!(wait_clip(&b.clip, "after").await);

    // Passwords on, on both: saved for the next start, and a password moves.
    a.handle.set_passwords(true)?;
    b.handle.set_passwords(true)?;
    assert!(config::Settings::load(&a.dir)?.passwords);
    assert!(config::Settings::load(&b.dir)?.passwords);
    assert!(a.handle.status().passwords);
    let mut arrived = false;
    for i in 0..20 {
        let pw = format!("hunter2-{i}");
        a.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if b.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = true;
            break;
        }
    }
    assert!(arrived, "with passwords on, on both, a password moves");
    // Off on B wipes the received one at once.
    b.handle.set_passwords(false)?;
    assert!(!config::Settings::load(&b.dir)?.passwords);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.clip.text(), None);

    // Forget B on A: the session ends and B is gone from A's list.
    assert!(a.handle.forget(b.id)?);
    assert!(!config::Paired::load(&a.dir)?.contains(&b.id));
    let bid = b.id;
    assert!(
        wait_status(&mut a, 10, |s| s.connected.is_none()
            && s.devices.iter().all(|d| d.id != bid))
        .await,
        "forgetting ends the session and drops the device from the list"
    );
    assert!(!a.handle.forget(b.id)?, "already forgotten");
    stop(&[&a, &b]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn shutdown_mid_session_wipes_a_received_password() -> anyhow::Result<()> {
    let mut a = dev("wipe-a")?;
    let mut b = dev("wipe-b")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    a.handle.set_passwords(true)?;
    b.handle.set_passwords(true)?;
    let mut arrived = None;
    for i in 0..20 {
        let pw = format!("s3cret-{i}");
        a.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if b.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = Some(pw);
            break;
        }
    }
    assert!(arrived.is_some(), "password must arrive on B first");
    // The session is still live (30 s timer not run out): stopping cancels it
    // and the engine itself must clear the password.
    b.handle.shutdown(Duration::from_secs(10))?;
    assert_eq!(
        b.clip.text(),
        None,
        "shutdown must wipe the received password"
    );
    assert_eq!(b.handle.status().phase, engine::Phase::Stopped);

    // The device is free again: the same folder starts at once (wake from sleep).
    let b2 = start_dev(b.dir.clone(), options("wipe-b"), TestClip::default())?;
    assert!(
        b2.handle.status().passwords,
        "saved setting is read on start"
    );
    stop(&[&a, &b2]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn second_engine_on_the_same_device_is_refused() -> anyhow::Result<()> {
    let a = dev("twice")?;
    let err = start_dev(a.dir.clone(), options("twice"), TestClip::default())
        .err()
        .expect("second engine must not start");
    assert!(format!("{err:#}").contains("already running"), "{err:#}");
    stop(&[&a]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn cli_password_flag_is_not_saved() -> anyhow::Result<()> {
    let dir = fresh_dir("cli-pw");
    let mut opts = options("cli-pw");
    opts.passwords = Some(true);
    let a = start_dev(dir, opts, TestClip::default())?;
    assert!(a.handle.status().passwords);
    a.handle.set_passwords(false)?;
    a.handle.set_passwords(true)?;
    assert!(
        !a.dir.join("settings.txt").exists(),
        "the CLI's fixed setting must not touch the app's saved one"
    );
    stop(&[&a]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn pairing_works_while_a_session_runs() -> anyhow::Result<()> {
    let mut a = dev("live-a")?;
    let mut b = dev("live-b")?;
    let c = dev("live-c")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    // C pairs with A while A syncs with B.
    pair_mine(&a, &c).await?;
    assert!(config::Paired::load(&a.dir)?.contains(&c.id));
    assert!(config::Paired::load(&c.dir)?.contains(&a.id));
    // The A-B session was not disturbed.
    assert!(shows(&a.handle.status(), b.id));
    b.clip.copy("still-syncing");
    assert!(wait_clip(&a.clip, "still-syncing").await);
    stop(&[&a, &b, &c]);
    Ok(())
}

/// Opens a pairing connection and stalls before guessing.
async fn stalled_attempt(
    to: iroh::EndpointAddr,
) -> anyhow::Result<(iroh::Endpoint, iroh::endpoint::Connection)> {
    let ep = iroh::Endpoint::builder(iroh::endpoint::presets::N0)
        .relay_mode(iroh::RelayMode::Disabled)
        .bind()
        .await?;
    let conn = ep.connect(to, core_net::PAIR_ALPN).await?;
    let (mut send, _recv) = conn.open_bi().await?;
    // Half a frame: the stream exists, the host waits for the rest forever.
    send.write_all(&[0]).await?;
    std::mem::forget(send);
    Ok((ep, conn))
}

#[tokio::test(flavor = "multi_thread")]
async fn stalled_attempts_do_not_block_a_real_one() -> anyhow::Result<()> {
    let a = dev("stall-a")?;
    let b = dev("stall-b")?;
    let code = a.handle.pair_host().await?;
    let addr = a.handle.endpoint_addr().await?;
    // More stalled attempts than there are slots.
    let mut stalls = Vec::new();
    for _ in 0..MAX_PARALLEL + 2 {
        stalls.push(stalled_attempt(addr.clone()).await?);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    // The real one gets through well before the stalls time out (10 s).
    let started = std::time::Instant::now();
    let joined = b
        .handle
        .pair_join(JoinTarget::Addr(addr), &code.pin)
        .await?;
    assert_eq!(joined.id, a.id);
    assert!(
        started.elapsed() < Duration::from_secs(8),
        "took {:?}",
        started.elapsed()
    );
    let hosted = tokio::time::timeout(Duration::from_secs(20), code.result).await???;
    assert_eq!(hosted.id, b.id);
    for (ep, _conn) in stalls {
        ep.close().await;
    }
    stop(&[&a, &b]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn every_wrong_code_counts_and_stalls_do_not() -> anyhow::Result<()> {
    let a = dev("wrong-a")?;
    let b = dev("wrong-b")?;
    let code = a.handle.pair_host().await?;
    let addr = a.handle.endpoint_addr().await?;
    let wrong = if code.pin == "000000" {
        "000001"
    } else {
        "000000"
    };
    // Stalled attempts before and between the guesses cost nothing.
    let mut stalls = vec![stalled_attempt(addr.clone()).await?];
    for i in 0..MAX_FAILED - 1 {
        let r = b
            .handle
            .pair_join(JoinTarget::Addr(addr.clone()), wrong)
            .await;
        assert!(r.is_err(), "wrong code {i} must fail");
        stalls.push(stalled_attempt(addr.clone()).await?);
    }
    // Still open after MAX_FAILED - 1 wrong guesses and some stalls...
    assert_eq!(a.handle.status().pairing, engine::PairingState::Waiting);
    // ...and the last allowed wrong guess ends it.
    let r = b
        .handle
        .pair_join(JoinTarget::Addr(addr.clone()), wrong)
        .await;
    assert!(r.is_err());
    let hosted = tokio::time::timeout(Duration::from_secs(20), code.result).await??;
    let err = format!("{:#}", hosted.expect_err("too many wrong codes"));
    assert!(err.contains("too many failed attempts"), "{err}");
    // The right code is refused now.
    let r = b.handle.pair_join(JoinTarget::Addr(addr), &code.pin).await;
    assert!(r.is_err(), "no pairing after the window closed");
    assert!(!config::Paired::load(&a.dir)?.contains(&b.id));
    assert!(!config::Paired::load(&b.dir)?.contains(&a.id));
    for (ep, _conn) in stalls {
        ep.close().await;
    }
    stop(&[&a, &b]);
    Ok(())
}

/// 2g: a device paired while another one syncs connects too (it used to be
/// told "busy" until the first one left).
#[tokio::test(flavor = "multi_thread")]
async fn a_third_device_connects_too() -> anyhow::Result<()> {
    // Roles by key, so that C is the one that dials A (smaller key dials).
    let mut dirs: Vec<(EndpointId, PathBuf)> = ["busy-1", "busy-2", "busy-3"]
        .iter()
        .map(|n| {
            let d = fresh_dir(n);
            (config::device_key(&d).unwrap().public(), d)
        })
        .collect();
    dirs.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
    let start =
        |i: usize, name: &str| start_dev(dirs[i].1.clone(), options(name), TestClip::default());
    let mut c = start(0, "busy-c")?;
    let mut b = start(1, "busy-b")?;
    let mut a = start(2, "busy-a")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    pair_mine(&a, &c).await?;
    assert!(
        connected(&mut a, &mut c).await,
        "C connects while A syncs with B"
    );
    assert!(wait_status(&mut a, 10, |s| s.connected_count == 2).await);
    let s = a.handle.status();
    assert!(shows(&s, b.id) && shows(&s, c.id));
    // Two connected: the single-device fields say nobody in particular.
    assert_eq!(s.connected_id, None);
    assert_eq!(s.connected, None);
    // C has only A: its single-device fields name it.
    let aid = a.id;
    assert!(
        wait_status(&mut c, 10, |s| s.connected_count == 1
            && s.connected_id == Some(aid)
            && s.connected.as_deref() == Some("busy-a"))
        .await
    );
    c.clip.copy("from-c");
    assert!(wait_clip(&a.clip, "from-c").await);
    a.clip.copy("from-a");
    assert!(wait_clip(&b.clip, "from-a").await);
    assert!(wait_clip(&c.clip, "from-a").await);
    stop(&[&a, &b, &c]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn peer_password_setting_shows_live_on_both_sides() -> anyhow::Result<()> {
    let mut a = dev("peerpw-a")?;
    let mut b = dev("peerpw-b")?;
    // Nobody connected: unknown.
    assert_eq!(a.handle.status().peer_passwords, None);
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let (aid, bid) = (a.id, b.id);

    // Both off: each sees the other as "off", also on its device line.
    assert!(
        wait_status(&mut a, 10, |s| s.peer_passwords == Some(false)
            && s.devices
                .iter()
                .any(|d| d.id == bid && d.peer_passwords == Some(false)))
        .await
    );
    assert!(wait_status(&mut b, 10, |s| s.peer_passwords == Some(false)).await);

    // On on B: A learns it live; B still sees A as off.
    b.handle.set_passwords(true)?;
    assert!(
        wait_status(&mut a, 10, |s| s.peer_passwords == Some(true)
            && s.devices
                .iter()
                .any(|d| d.id == bid && d.peer_passwords == Some(true)))
        .await,
        "a toggle on B must reach A's status"
    );
    assert_eq!(b.handle.status().peer_passwords, Some(false));

    // On on A too: B learns it.
    a.handle.set_passwords(true)?;
    assert!(
        wait_status(&mut b, 10, |s| s.peer_passwords == Some(true)
            && s.devices
                .iter()
                .any(|d| d.id == aid && d.peer_passwords == Some(true)))
        .await,
        "a toggle on A must reach B's status"
    );

    // Off on B again: A sees it, and a password copied on A is held back
    // (counted for the tray's notification) and never reaches B.
    b.handle.set_passwords(false)?;
    assert!(wait_status(&mut a, 10, |s| s.peer_passwords == Some(false)).await);
    b.clip.copy("b-before");
    assert!(wait_clip(&a.clip, "b-before").await);
    assert_eq!(a.handle.status().passwords_held_back, 0);
    a.clip.copy_password("held-back-pw");
    assert!(
        wait_status(&mut a, 10, |s| s.passwords_held_back == 1
            && s.held_back_by.as_deref() == Some("peerpw-b"))
        .await,
        "a held-back password must be reported"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(b.clip.text().as_deref(), Some("b-before"));
    assert_eq!(a.handle.status().passwords_held_back, 1, "counted once");
    // B's side holds nothing back (its setting is off: plain skip).
    assert_eq!(b.handle.status().passwords_held_back, 0);

    // B goes away: unknown again on A.
    b.handle.shutdown(Duration::from_secs(10))?;
    assert!(
        wait_status(&mut a, 15, |s| s.connected.is_none()
            && s.peer_passwords.is_none()
            && s.devices.iter().all(|d| d.peer_passwords.is_none()))
        .await,
        "no session: the peer's setting is unknown"
    );
    stop(&[&a, &b]);
    Ok(())
}

/// A joiner's store that says when the host has stored it (the host sends
/// "saved" first), waits for the test, then fails (the joiner's disk is full).
struct GateStore {
    saved: Mutex<std::sync::mpsc::Sender<()>>,
    go: Mutex<std::sync::mpsc::Receiver<()>>,
}

impl core_net::PairStore for GateStore {
    fn save(&self, _peer: &core_net::Paired) -> anyhow::Result<core_net::Receipt> {
        let _ = self.saved.lock().unwrap().send(());
        let _ = self
            .go
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(20));
        anyhow::bail!("disk full")
    }
    fn undo(&self, _peer: &core_net::Paired, _: core_net::Receipt) {}
}

/// Astra, 2d.3 review: the host stores the joiner before the joiner confirmed.
/// In that window the joiner must not be able to sync (and get clips from an
/// attempt that is then taken back).
#[tokio::test(flavor = "multi_thread")]
async fn a_pairing_not_confirmed_yet_cannot_sync() -> anyhow::Result<()> {
    let a = dev("prov-a")?;
    a.clip.copy("on-a");
    let code = a.handle.pair_host().await?;
    let addr = a.handle.endpoint_addr().await?;
    let j = Arc::new(core_net::Node::bind(false).await?);
    let jid = j.endpoint_id();
    let (saved_tx, saved_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let store = Arc::new(GateStore {
        saved: Mutex::new(saved_tx),
        go: Mutex::new(go_rx),
    });
    let (jn, st, to, pin) = (j.clone(), store.clone(), addr.clone(), code.pin.clone());
    let joiner = tokio::spawn(async move { jn.pair_join(to, &pin, "joiner", &*st).await });
    tokio::task::spawn_blocking(move || saved_rx.recv_timeout(Duration::from_secs(20))).await??;
    // A has stored J as pending (and told it "saved"); J has not confirmed yet.
    let list = config::Paired::load(&a.dir)?;
    assert!(list.is_pending(&jid) && !list.trusts(&jid));
    // The refusal can arrive while the dial is still greeting (then
    // connect_clip says so), or once the channel is up.
    match j.connect_clip(addr).await {
        Err(e) => assert!(core_net::is_refusal(&e), "refused, not {e:#}"),
        Ok((tx, mut rx)) => {
            let got = tokio::time::timeout(Duration::from_secs(10), rx.recv()).await;
            assert!(
                !matches!(got, Ok(Ok(Some(_)))),
                "an unconfirmed pairing must not receive clips: {got:?}"
            );
            assert!(
                tx.link().was_refused(),
                "an unconfirmed pairing must be refused for sync"
            );
        }
    }
    let _ = go_tx.send(());
    assert!(joiner.await?.is_err(), "J could not store: no pairing");
    // A takes its entry back.
    let mut gone = false;
    for _ in 0..100 {
        let list = config::Paired::load(&a.dir)?;
        if !list.contains(&jid) && !list.is_pending(&jid) {
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "the host must take back what J never confirmed");
    a.handle.cancel_pairing();
    j.close().await;
    stop(&[&a]);
    Ok(())
}

/// Makes the settings file impossible to write (a folder in its place).
fn break_settings(dir: &std::path::Path) {
    let path = dir.join("settings.txt");
    let _ = std::fs::remove_file(&path);
    std::fs::create_dir_all(path.join("blocked")).unwrap();
}

/// Astra/Fable, 2d.3 review: turning passwords off must take effect (and wipe
/// a received one) even when the setting cannot be saved; turning them on
/// must not take effect unsaved.
#[tokio::test(flavor = "multi_thread")]
async fn passwords_off_when_save_fails() -> anyhow::Result<()> {
    let mut a = dev("pwfail-a")?;
    let mut b = dev("pwfail-b")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    a.handle.set_passwords(true)?;
    b.handle.set_passwords(true)?;
    let mut arrived = false;
    for i in 0..20 {
        let pw = format!("pw-{i}");
        a.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if b.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = true;
            break;
        }
    }
    assert!(arrived, "password must arrive on B first");
    break_settings(&b.dir);
    let err = b
        .handle
        .set_passwords(false)
        .expect_err("the save fails and must say so");
    assert!(format!("{err:#}").contains("could not be saved"), "{err:#}");
    assert!(
        format!("{err:#}").contains("saved (the next start"),
        "no stray spaces in the text: {err:#}"
    );
    assert!(!b.handle.status().passwords, "off must apply anyway");
    assert!(
        wait_status(&mut a, 10, |s| s.peer_passwords == Some(false)).await,
        "the peer must learn it is off"
    );
    let mut wiped = false;
    for _ in 0..30 {
        if b.clip.text().is_none() {
            wiped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(wiped, "off must wipe the received password at once");
    // On cannot be saved: it stays off.
    assert!(b.handle.set_passwords(true).is_err());
    assert!(!b.handle.status().passwords, "on must not apply unsaved");
    stop(&[&a, &b]);
    Ok(())
}

/// Fable/Sol, 2d.3 review: a restart (sleep and wake, the retry timer) must
/// not bring back passwords the user turned off when that could not be saved,
/// and must not run unpaused for a moment: both hold from the first status,
/// before the engine thread runs.
#[tokio::test(flavor = "multi_thread")]
async fn restart_keeps_live_pause_and_passwords_off() -> anyhow::Result<()> {
    let dir = fresh_dir("restart-live");
    config::Settings {
        passwords: true,
        ..Default::default()
    }
    .save(&dir)?;
    let first = start_dev(dir.clone(), options("restart-live"), TestClip::default())?;
    assert!(first.handle.status().passwords, "on from the file");
    break_settings(&dir);
    assert!(first.handle.set_passwords(false).is_err());
    first.handle.stop().await.map_err(anyhow::Error::msg)?;
    // The file still says on.
    std::fs::remove_dir_all(dir.join("settings.txt"))?;
    config::Settings {
        passwords: true,
        ..Default::default()
    }
    .save(&dir)?;
    let opts = Options {
        paused: true,
        passwords_off: true,
        ..options("restart-live")
    };
    let again = start_dev(dir.clone(), opts, TestClip::default())?;
    let s = again.status.borrow().clone();
    assert!(!s.passwords, "the live choice wins over the stale file");
    assert!(s.paused, "paused from the first moment");
    // Turning them on again still saves.
    again.handle.set_passwords(true)?;
    assert!(config::Settings::load(&dir)?.passwords);
    stop(&[&again]);
    Ok(())
}

/// Fable, 2d.3 review: a device forgotten by its peer must hear "pair again"
/// (the refusal used to be lost) and must not redial it in a tight loop.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_forgotten_by_its_peer_is_told_to_pair_again() -> anyhow::Result<()> {
    // Roles by key: B (smaller key) is the one that dials A.
    let mut dirs: Vec<(EndpointId, PathBuf)> = ["refuse-1", "refuse-2"]
        .iter()
        .map(|n| {
            let d = fresh_dir(n);
            (config::device_key(&d).unwrap().public(), d)
        })
        .collect();
    dirs.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
    let mut b = start_dev(dirs[0].1.clone(), options("refuse-b"), TestClip::default())?;
    let mut a = start_dev(dirs[1].1.clone(), options("refuse-a"), TestClip::default())?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    assert_eq!(b.handle.status().refused_by, None);
    assert!(a.handle.forget(b.id)?);
    assert!(
        wait_status(&mut b, 20, |s| s.refused_by.as_deref() == Some("refuse-a")
            && s.connected.is_none())
        .await,
        "B must learn that A forgot it"
    );
    // Pairing again clears it, and sync comes back.
    pair_mine(&a, &b).await?;
    assert!(
        wait_status(&mut b, 10, |s| s.refused_by.is_none()).await,
        "a new pairing ends the refusal"
    );
    assert!(connected(&mut a, &mut b).await);
    stop(&[&a, &b]);
    Ok(())
}

/// Astra, review of 1b1eaf8: a live session must end as soon as its peer is
/// no longer trusted, which includes a pairing of it in flight (a pending
/// line, e.g. one a failed rollback left behind), not only a forget.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ends_when_its_peer_gets_a_pending_line() -> anyhow::Result<()> {
    let mut a = dev("pend-a")?;
    let mut b = dev("pend-b")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let bid = b.id;
    config::Paired::update(&a.dir, |l| {
        l.set_pending(bid, "pend-b again", 1);
        ((), true)
    })?;
    assert!(
        wait_status(&mut a, 10, |s| s.connected.is_none()).await,
        "A must stop syncing with a device it no longer trusts"
    );
    b.clip.copy("after-pending");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_ne!(a.clip.text().as_deref(), Some("after-pending"));
    stop(&[&a, &b]);
    Ok(())
}

/// Two paired + connected devices; returns (dialler, listener).
async fn pair_connected_dialler_first(tag: &str, window: u64) -> anyhow::Result<(Dev, Dev)> {
    let mk = |n: String| {
        start_dev(
            fresh_dir(&n),
            Options {
                host_window: Duration::from_secs(window),
                ..options(&n)
            },
            TestClip::default(),
        )
    };
    let mut a = mk(format!("{tag}-a"))?;
    let mut b = mk(format!("{tag}-b"))?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    Ok(if a.id.as_bytes() < b.id.as_bytes() {
        (a, b)
    } else {
        (b, a)
    })
}

/// The dialler `d` shows a code; a joiner with the listener's identity gets
/// as far as d's save (real pending line through the engine's own store),
/// d's session ends, then the joiner fails and d takes the line back.
async fn pending_line_cut_then_taken_back(
    d: &mut Dev,
    l: &Dev,
) -> anyhow::Result<core_app::engine::HostPairing> {
    let lid = l.id;
    let code = d.handle.pair_host().await?;
    let addr = d.handle.endpoint_addr().await?;
    let j = Arc::new(core_net::Node::bind_with(Some(config::device_key(&l.dir)?), false).await?);
    assert_eq!(j.endpoint_id(), lid);
    let (saved_tx, saved_rx) = std::sync::mpsc::channel();
    let (go_tx, go_rx) = std::sync::mpsc::channel();
    let store = Arc::new(GateStore {
        saved: Mutex::new(saved_tx),
        go: Mutex::new(go_rx),
    });
    let (jn, st, pin) = (j.clone(), store.clone(), code.pin.clone());
    let joiner = tokio::spawn(async move { jn.pair_join(addr, &pin, "again", &*st).await });
    tokio::task::spawn_blocking(move || saved_rx.recv_timeout(Duration::from_secs(20))).await??;
    assert!(config::Paired::load(&d.dir)?.is_pending(&lid));
    assert!(
        wait_status(d, 10, |s| s.connected.is_none()).await,
        "the pending line must end the session"
    );
    // Let the dialler reach its idle wait with the line still there.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let _ = go_tx.send(());
    assert!(joiner.await?.is_err());
    let mut gone = false;
    for _ in 0..100 {
        let list = config::Paired::load(&d.dir)?;
        if !list.is_pending(&lid) {
            assert!(list.trusts(&lid), "the earlier entry is back");
            gone = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert!(gone, "line taken back");
    j.close().await;
    Ok(code)
}

/// A re-pair of the connected device that fails after its save ends the
/// session (pending line) and takes the line back: the dialler dials again
/// at once, without waiting for the shown code to run out.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ended_by_a_failed_repair_comes_back() -> anyhow::Result<()> {
    let (mut d, mut l) = pair_connected_dialler_first("redial1", 120).await?;
    let lid = l.id;
    let code = pending_line_cut_then_taken_back(&mut d, &l).await?;
    assert!(
        wait_status(&mut d, 10, |s| s.connected_id == Some(lid)).await,
        "the dialler must reconnect once the pending line is gone"
    );
    assert!(connected(&mut d, &mut l).await);
    drop(code);
    stop(&[&d, &l]);
    Ok(())
}

/// The same, when the user then cancels the shown code.
#[tokio::test(flavor = "multi_thread")]
async fn a_session_ended_by_a_repair_comes_back_after_cancel() -> anyhow::Result<()> {
    let (mut d, mut l) = pair_connected_dialler_first("redial2", 120).await?;
    let lid = l.id;
    let code = pending_line_cut_then_taken_back(&mut d, &l).await?;
    d.handle.cancel_pairing();
    assert!(
        wait_status(&mut d, 10, |s| s.connected_id == Some(lid)).await,
        "the dialler must reconnect after the cancel"
    );
    assert!(connected(&mut d, &mut l).await);
    drop(code);
    stop(&[&d, &l]);
    Ok(())
}

/// 2f: "Exclude this app" is saved, shown in the status, and survives a change
/// of "Also sync passwords" (both live in settings.txt).
#[tokio::test(flavor = "multi_thread")]
async fn exclude_app_is_saved_and_shown() -> anyhow::Result<()> {
    let a = dev("exclude-a")?;
    assert!(a.handle.status().ignore_apps.is_empty());
    a.handle.exclude_app("code.exe")?;
    assert_eq!(a.handle.status().ignore_apps, vec!["code.exe".to_owned()]);
    assert_eq!(
        config::Settings::load(&a.dir)?.ignore_apps,
        vec!["code.exe".to_owned()]
    );
    // Twice (any case) is still once.
    a.handle.exclude_app("CODE.exe")?;
    assert_eq!(a.handle.status().ignore_apps.len(), 1);
    a.handle.set_passwords(true)?;
    let saved = config::Settings::load(&a.dir)?;
    assert!(saved.passwords, "passwords saved");
    assert_eq!(saved.ignore_apps, vec!["code.exe".to_owned()], "list kept");
    assert_eq!(a.handle.status().ignore_apps, vec!["code.exe".to_owned()]);
    // Replacing the list keeps passwords; ids are cleaned.
    a.handle.set_ignore_apps(vec![
        " notepad++.exe ".into(),
        "".into(),
        "Notepad++.exe".into(),
    ])?;
    let saved = config::Settings::load(&a.dir)?;
    assert!(saved.passwords);
    assert_eq!(saved.ignore_apps, vec!["notepad++.exe".to_owned()]);
    assert_eq!(a.handle.status().ignore_apps, saved.ignore_apps);
    // A save that fails changes nothing.
    break_settings(&a.dir);
    assert!(a.handle.exclude_app("other.exe").is_err());
    assert_eq!(
        a.handle.status().ignore_apps,
        vec!["notepad++.exe".to_owned()]
    );
    stop(&[&a]);
    Ok(())
}

/// The list in the settings file is what a new engine starts with.
#[tokio::test(flavor = "multi_thread")]
async fn the_ignore_list_is_loaded_at_start() -> anyhow::Result<()> {
    let dir = fresh_dir("ignore-start");
    config::Settings {
        passwords: false,
        ignore_apps: vec!["code.exe".into()],
    }
    .save(&dir)?;
    let a = start_dev(dir, options("ignore-start"), TestClip::default())?;
    assert_eq!(a.handle.status().ignore_apps, vec!["code.exe".to_owned()]);
    stop(&[&a]);
    Ok(())
}

/// 2f Task 5: "Pause 60 s" with a short time. (The engine runs on its own
/// thread and runtime, so tokio's paused test clock cannot drive its timer.)
#[tokio::test(flavor = "multi_thread")]
async fn timed_pause_ends_by_itself() -> anyhow::Result<()> {
    let mut a = dev("tpause-a")?;
    a.handle.pause_for(Duration::from_millis(400));
    let s = a.handle.status();
    assert!(s.paused && s.pause_ends.is_some(), "paused, with an end");
    assert!(
        wait_status(&mut a, 5, |s| !s.paused && s.pause_ends.is_none()).await,
        "resumes by itself"
    );
    // Pause really was on in the loop: a second timed pause works the same.
    a.handle.pause_for(Duration::from_millis(200));
    assert!(wait_status(&mut a, 5, |s| !s.paused).await);
    stop(&[&a]);
    Ok(())
}

/// The pause ends at the moment the status advertises, even when the engine is
/// slow to start (here: its clipboard opens late), not a full time after that.
#[tokio::test(flavor = "multi_thread")]
async fn timed_pause_ends_at_the_published_deadline() -> anyhow::Result<()> {
    let dir = fresh_dir("tpause-late");
    let clip = TestClip::default();
    let c = clip.clone();
    let (release, gate) = std::sync::mpsc::channel::<()>();
    let (handle, _status) = engine::start_with(dir.clone(), options("tpause-late"), move || {
        let _ = gate.recv(); // the engine is stuck here until released
        Ok(c)
    })?;
    handle.pause_for(Duration::from_millis(1000));
    assert!(handle.status().paused && handle.status().pause_ends.is_some());
    // The deadline passes while the engine is still starting.
    tokio::time::sleep(Duration::from_millis(1300)).await;
    assert!(handle.status().paused, "nothing can end it yet");
    release.send(()).unwrap();
    // Once the engine runs it must end the pause at once, not start another
    // full second (the old behaviour).
    let mut ended = false;
    for _ in 0..25 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        if !handle.status().paused {
            ended = true;
            break;
        }
    }
    assert!(ended, "ended at its deadline, not a full time later");
    handle.shutdown(Duration::from_secs(10))?;
    let _ = std::fs::remove_dir_all(&dir);
    Ok(())
}

/// A timed pause handed to a new engine (the app restarts it after sleep)
/// holds from the first moment, ends at the given deadline, and is not started
/// at all once that is past or when the pause is on by hand.
#[tokio::test(flavor = "multi_thread")]
async fn timed_pause_carries_over_to_a_new_engine() -> anyhow::Result<()> {
    let ends = std::time::Instant::now() + Duration::from_millis(900);
    let opts = Options {
        pause_until: Some(ends),
        ..options("tpause-carry")
    };
    let mut a = start_dev(fresh_dir("tpause-carry"), opts, TestClip::default())?;
    let s = a.status.borrow().clone();
    assert!(s.paused, "paused from the first moment");
    assert_eq!(s.pause_ends, Some(ends));
    assert!(
        wait_status(&mut a, 5, |s| !s.paused && s.pause_ends.is_none()).await,
        "ends by itself at the deadline"
    );
    stop(&[&a]);
    // A deadline in the past is no pause.
    let past = Options {
        pause_until: Some(std::time::Instant::now() - Duration::from_millis(1)),
        ..options("tpause-past")
    };
    let b = start_dev(fresh_dir("tpause-past"), past, TestClip::default())?;
    assert!(!b.status.borrow().paused);
    stop(&[&b]);
    // A pause by hand has no end: the timer is ignored.
    let manual = Options {
        paused: true,
        pause_until: Some(std::time::Instant::now() + Duration::from_millis(300)),
        ..options("tpause-manual-carry")
    };
    let c = start_dev(
        fresh_dir("tpause-manual-carry"),
        manual,
        TestClip::default(),
    )?;
    tokio::time::sleep(Duration::from_millis(700)).await;
    let s = c.status.borrow().clone();
    assert!(s.paused && s.pause_ends.is_none(), "stays paused by hand");
    stop(&[&c]);
    Ok(())
}

/// Review focus 4: the timer never ends a pause the user set by hand, and never
/// leaves the app paused forever.
#[tokio::test(flavor = "multi_thread")]
async fn timed_pause_never_ends_a_manual_pause() -> anyhow::Result<()> {
    let a = dev("tpause-manual")?;
    // Manual pause first: the timed one does nothing.
    a.handle.pause(true);
    a.handle.pause_for(Duration::from_millis(300));
    assert!(a.handle.status().pause_ends.is_none(), "stays manual");
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(a.handle.status().paused, "still paused");
    // Timed pause, then the user pauses by hand: it becomes a manual pause.
    a.handle.pause(false);
    a.handle.pause_for(Duration::from_millis(300));
    a.handle.pause(true);
    assert!(a.handle.status().pause_ends.is_none());
    tokio::time::sleep(Duration::from_millis(800)).await;
    assert!(a.handle.status().paused, "the timer did not end it");
    stop(&[&a]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn manual_resume_during_timed_pause_stays_resumed() -> anyhow::Result<()> {
    let a = dev("tpause-resume")?;
    a.handle.pause_for(Duration::from_millis(600));
    a.handle.pause(false);
    assert!(!a.handle.status().paused);
    tokio::time::sleep(Duration::from_millis(200)).await;
    a.handle.pause(true); // by hand, while the old timer still runs
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert!(a.handle.status().paused, "the old timer must not resume it");
    // And turning it off by hand is final, too.
    a.handle.pause(false);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!a.handle.status().paused);
    stop(&[&a]);
    Ok(())
}

#[tokio::test(flavor = "multi_thread")]
async fn timed_pause_again_starts_the_time_over() -> anyhow::Result<()> {
    let mut a = dev("tpause-again")?;
    a.handle.pause_for(Duration::from_millis(700));
    tokio::time::sleep(Duration::from_millis(450)).await;
    a.handle.pause_for(Duration::from_millis(700));
    // The first timer ran out at 700 ms: it must not have ended the pause.
    tokio::time::sleep(Duration::from_millis(450)).await;
    assert!(a.handle.status().paused, "the new time runs, not the old");
    assert!(wait_status(&mut a, 5, |s| !s.paused).await);
    stop(&[&a]);
    Ok(())
}

/// A held suspect copy shows in the status by app only, "send held" sends it as
/// normal text and clears it, and the text never appears in the status.
#[tokio::test(flavor = "multi_thread")]
async fn held_suspect_and_last_app_show_in_status() -> anyhow::Result<()> {
    const SECRET: &str = "k7#Qp!2xLm9vR";
    let mut a = dev("held-a")?;
    let mut b = dev("held-b")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    *a.clip.app.lock().unwrap() = Some("msedge.exe".to_owned());
    a.clip.mem.set_suspect(true);
    a.clip.copy(SECRET);
    assert!(
        wait_status(&mut a, 10, |s| s
            .held_suspect
            .as_ref()
            .is_some_and(|h| h.app.as_deref() == Some("msedge.exe")))
        .await,
        "held, naming the app"
    );
    let s = a.handle.status();
    assert_eq!(s.last_copy_app.as_deref(), Some("msedge.exe"));
    assert_eq!(s.suspects_held, 1);
    assert!(
        !format!("{s:?}").contains(SECRET),
        "the held text is never in the status"
    );
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_ne!(b.clip.text().as_deref(), Some(SECRET), "not sent");
    // "Not a password, send it".
    a.handle.send_held();
    assert!(wait_clip(&b.clip, SECRET).await, "sent as normal text");
    assert!(
        wait_status(&mut a, 10, |s| s.held_suspect.is_none()).await,
        "cleared once sent"
    );
    // Copying it again holds it again and counts again.
    a.clip.copy("something else");
    tokio::time::sleep(Duration::from_millis(300)).await;
    a.clip.copy(SECRET);
    assert!(wait_status(&mut a, 10, |s| s.suspects_held >= 3).await);
    // An ignored app is counted and named, never sent.
    a.clip.mem.set_suspect(false);
    a.clip.mem.set_ignored(true);
    *a.clip.app.lock().unwrap() = Some("code.exe".to_owned());
    a.clip.copy("ignored copy");
    assert!(
        wait_status(&mut a, 10, |s| s.ignored_copies == 1
            && s.last_copy_app.as_deref() == Some("code.exe"))
        .await
    );
    assert!(a.status.borrow().last_copy_ignored, "shown as skipped");
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_ne!(b.clip.text().as_deref(), Some("ignored copy"));
    // A newer copy made in an app that is not excluded clears the note.
    a.clip.mem.set_ignored(false);
    *a.clip.app.lock().unwrap() = Some("notepad.exe".to_owned());
    a.clip.copy("a normal copy");
    assert!(wait_clip(&b.clip, "a normal copy").await);
    assert!(
        wait_status(&mut a, 10, |s| !s.last_copy_ignored).await,
        "a newer copy clears the skipped note"
    );
    stop(&[&a, &b]);
    Ok(())
}

/// A device restarted while its session ran (app quit hard, sleep, network
/// change): its old connection looks alive to the other side until QUIC's idle
/// timeout. Its new connection must replace the old session at once instead of
/// being turned away as "busy with another device" for about 30 s.
#[tokio::test(flavor = "multi_thread")]
async fn a_restarted_device_is_taken_back_at_once() -> anyhow::Result<()> {
    // Roles by key, so that B is the one that dials A (smaller key dials).
    let mut dirs: Vec<(EndpointId, PathBuf)> = ["comeback-1", "comeback-2"]
        .iter()
        .map(|n| {
            let d = fresh_dir(n);
            (config::device_key(&d).unwrap().public(), d)
        })
        .collect();
    dirs.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
    let mut b = start_dev(
        dirs[0].1.clone(),
        options("comeback-b"),
        TestClip::default(),
    )?;
    let mut a = start_dev(
        dirs[1].1.clone(),
        options("comeback-a"),
        TestClip::default(),
    )?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);

    // The "restarted" B: same key and paired list, new engine and connection.
    // The old engine keeps running, so to A its connection still looks alive.
    let again = fresh_dir("comeback-b2");
    for entry in std::fs::read_dir(&b.dir)? {
        let path = entry?.path();
        let lock = path.extension().is_some_and(|e| e == "lock");
        if path.is_file() && !lock {
            std::fs::copy(&path, again.join(path.file_name().unwrap()))?;
        }
    }
    let mut b2 = start_dev(again, options("comeback-b"), TestClip::default())?;
    assert_eq!(b2.id, b.id);
    // Tests run without discovery: tell the new engine where A is, as pairing
    // did for the old one.
    b2.handle.add_addr(a.handle.endpoint_addr().await?);
    let aid = a.id;
    assert!(
        wait_status(&mut b2, 10, |s| s.connected_id == Some(aid)).await,
        "A takes the restarted device back within seconds, not after the idle timeout"
    );
    // The old engine is gone in real life; here it is stopped now, so the two
    // copies of B do not keep replacing each other.
    b.handle.shutdown(Duration::from_secs(10))?;
    assert!(wait_status(&mut b2, 30, |s| s.connected_id == Some(aid)).await);
    b2.clip.copy("after the restart");
    assert!(wait_clip(&a.clip, "after the restart").await);
    stop(&[&a, &b, &b2]);
    Ok(())
}

/// The take-over is only for the session's own device: another paired device
/// that connects during a session gets a session of its own, and the running
/// session is not interrupted by it.
#[tokio::test(flavor = "multi_thread")]
async fn a_third_device_joins_without_disturbing_the_first() -> anyhow::Result<()> {
    // Roles by key, so that C dials A (smaller key dials) while A syncs with B.
    let mut dirs: Vec<(EndpointId, PathBuf)> = ["other-1", "other-2", "other-3"]
        .iter()
        .map(|n| {
            let d = fresh_dir(n);
            (config::device_key(&d).unwrap().public(), d)
        })
        .collect();
    dirs.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
    let start =
        |i: usize, name: &str| start_dev(dirs[i].1.clone(), options(name), TestClip::default());
    let mut c = start(0, "other-c")?;
    let mut b = start(1, "other-b")?;
    let mut a = start(2, "other-a")?;
    pair_mine(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let bid = b.id;
    // Records any moment A did not show B connected.
    let left_b = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let mut rx = a.handle.subscribe();
        let left_b = left_b.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                if !shows(&rx.borrow_and_update(), bid) {
                    left_b.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        })
    };
    pair_mine(&a, &c).await?;
    assert!(
        connected(&mut a, &mut c).await,
        "C gets a session of its own"
    );
    // Some time with both sessions running.
    tokio::time::sleep(Duration::from_secs(3)).await;
    watcher.abort();
    assert!(
        !left_b.load(std::sync::atomic::Ordering::SeqCst),
        "A's session with B was interrupted"
    );
    assert_eq!(a.handle.status().connected_count, 2);
    // The session with B still works.
    b.clip.copy("still with B");
    assert!(wait_clip(&a.clip, "still with B").await);
    stop(&[&a, &b, &c]);
    Ok(())
}

/// 2g: three devices, each copies once; every copy reaches the two others
/// exactly once (a received copy is never passed on).
#[tokio::test(flavor = "multi_thread")]
async fn three_devices_sync_all_ways() -> anyhow::Result<()> {
    let mut devs = vec![dev("three-a")?, dev("three-b")?, dev("three-c")?];
    write_mesh(&devs).await?;
    for d in devs.iter_mut() {
        assert!(
            wait_status(d, 30, |s| s.connected_count == 2).await,
            "{} sees both others",
            d.name
        );
    }
    for i in 0..3 {
        let text = format!("from-{}", devs[i].name);
        devs[i].clip.copy(&text);
        for (j, d) in devs.iter().enumerate() {
            if j != i {
                assert!(wait_clip(&d.clip, &text).await, "{text} reaches {}", d.name);
            }
        }
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    for i in 0..3 {
        let text = format!("from-{}", devs[i].name);
        for (j, d) in devs.iter().enumerate() {
            let want = usize::from(j != i);
            assert_eq!(d.clip.writes_of(&text), want, "{text} on {}", d.name);
        }
    }
    for d in devs.iter_mut() {
        assert!(wait_status(d, 5, |s| s.connected_count == 2).await);
    }
    stop(&devs.iter().collect::<Vec<_>>());
    Ok(())
}

/// 2g: one device going away (and coming back) does not stop the others.
#[tokio::test(flavor = "multi_thread")]
async fn a_device_going_offline_does_not_stop_the_others() -> anyhow::Result<()> {
    let mut devs = vec![
        dev("offline-a")?,
        dev("offline-b")?,
        dev("offline-c")?,
        dev("offline-d")?,
    ];
    write_mesh(&devs).await?;
    for d in devs.iter_mut() {
        assert!(wait_status(d, 30, |s| s.connected_count == 3).await);
    }
    let d = devs.pop().unwrap();
    d.handle.shutdown(Duration::from_secs(10))?;
    let did = d.id;
    for x in devs.iter_mut() {
        assert!(
            wait_status(x, 15, |s| s.connected_count == 2 && !shows(s, did)).await,
            "{} notices D is gone",
            x.name
        );
    }
    devs[0].clip.copy("without-d");
    assert!(wait_clip(&devs[1].clip, "without-d").await);
    assert!(wait_clip(&devs[2].clip, "without-d").await);
    // D comes back from its folder (new address: tell everyone again).
    let mut d2 = start_dev(d.dir.clone(), options("offline-d"), TestClip::default())?;
    for x in &devs {
        x.handle.add_addr(d2.handle.endpoint_addr().await?);
        d2.handle.add_addr(x.handle.endpoint_addr().await?);
    }
    assert!(wait_status(&mut d2, 30, |s| s.connected_count == 3).await);
    for x in devs.iter_mut() {
        assert!(wait_status(x, 30, |s| s.connected_count == 3).await);
    }
    devs[0].clip.copy("with-d-again");
    assert!(wait_clip(&d2.clip, "with-d-again").await);
    let mut all: Vec<&Dev> = devs.iter().collect();
    all.push(&d2);
    stop(&all);
    Ok(())
}

/// Review focus 2: two devices copy at the same moment. Each ends with one of
/// the two texts, and nothing echoes back and forth.
#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_copies_settle_without_echo() -> anyhow::Result<()> {
    let mut devs = vec![dev("simul-a")?, dev("simul-b")?, dev("simul-c")?];
    write_mesh(&devs).await?;
    for d in devs.iter_mut() {
        assert!(wait_status(d, 30, |s| s.connected_count == 2).await);
    }
    devs[0].clip.copy("same-poll-a");
    devs[1].clip.copy("same-poll-b");
    tokio::time::sleep(Duration::from_secs(3)).await;
    for d in &devs {
        let now = d.clip.text();
        assert!(
            matches!(now.as_deref(), Some("same-poll-a" | "same-poll-b")),
            "{} holds {now:?}",
            d.name
        );
    }
    let total: usize = devs.iter().map(|d| d.clip.all_writes()).sum();
    assert!(total <= 4, "{total} deliveries: something echoed");
    stop(&devs.iter().collect::<Vec<_>>());
    Ok(())
}

/// 2g: ten devices, all paired with each other, all connect, and one copy
/// reaches the nine others.
#[tokio::test(flavor = "multi_thread")]
async fn ten_devices_all_connect_and_one_copy_reaches_all() -> anyhow::Result<()> {
    let started = std::time::Instant::now();
    let mut devs = Vec::new();
    for i in 0..10 {
        devs.push(dev(&format!("ten-{i}"))?);
    }
    write_mesh(&devs).await?;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
    for d in devs.iter_mut() {
        let left = deadline.saturating_duration_since(tokio::time::Instant::now());
        assert!(
            wait_status(d, left.as_secs().max(1), |s| s.connected_count == 9).await,
            "{} sees all nine others within 30 s (has {})",
            d.name,
            d.status.borrow().connected_count
        );
    }
    let all_connected = started.elapsed();
    let sent = std::time::Instant::now();
    devs[0].clip.copy("to-all-nine");
    for d in &devs[1..] {
        let mut got = false;
        while sent.elapsed() < Duration::from_secs(5) {
            if d.clip.text().as_deref() == Some("to-all-nine") {
                got = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(got, "{} got the copy within 5 s", d.name);
    }
    eprintln!(
        "ten devices: all connected after {all_connected:?}, copy reached all in {:?}",
        sent.elapsed()
    );
    stop(&devs.iter().collect::<Vec<_>>());
    Ok(())
}

/// 3 (mixed versions): a v0.2.0 device busy with another one lets the
/// connection in, then turns it away with "busy". It is never shown connected,
/// is tried again later, and the others keep syncing.
#[tokio::test(flavor = "multi_thread")]
async fn an_old_device_that_says_busy_is_not_shown_connected() -> anyhow::Result<()> {
    // Roles by key: A has the smaller key, so A dials the old device C.
    let mut dirs: Vec<(EndpointId, PathBuf)> = ["old-1", "old-2"]
        .iter()
        .map(|n| {
            let d = fresh_dir(n);
            (config::device_key(&d).unwrap().public(), d)
        })
        .collect();
    dirs.sort_by(|x, y| x.0.as_bytes().cmp(y.0.as_bytes()));
    let mut a = start_dev(dirs[0].1.clone(), options("old-a"), TestClip::default())?;
    let mut b = dev("old-b")?;
    // The old device: accepts the clip protocol, then says "busy".
    let c =
        Arc::new(core_net::Node::bind_with(Some(config::device_key(&dirs[1].1)?), false).await?);
    let cid = c.endpoint_id();
    assert!(a.id.as_bytes() < cid.as_bytes());
    let tries = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let old = {
        let (c, tries) = (c.clone(), tries.clone());
        tokio::spawn(async move {
            while let Some(pending) = c.accept().await {
                if let Ok(conn) = pending.accept().await {
                    if conn.alpn() == core_net::CLIP_ALPN {
                        tries.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    conn.turn_away("busy");
                }
            }
        })
    };
    // Records any moment A showed C connected.
    let showed_c = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let watcher = {
        let mut rx = a.handle.subscribe();
        let showed_c = showed_c.clone();
        tokio::spawn(async move {
            while rx.changed().await.is_ok() {
                let s = rx.borrow_and_update();
                if shows(&s, cid) || s.connected_id == Some(cid) {
                    showed_c.store(true, std::sync::atomic::Ordering::SeqCst);
                }
            }
        })
    };
    write_pairing(&a, &b).await?;
    a.handle.add_addr(c.addr());
    config::Trust::update(&a.dir, |t| {
        t.set(cid, config::DeviceTrust::mine());
        ((), true)
    })?;
    config::Paired::update(&a.dir, |l| {
        l.add(cid, "old-c");
        ((), true)
    })?;
    assert!(connected(&mut a, &mut b).await);
    // Long enough for the first try and a retry after the back-off.
    tokio::time::sleep(Duration::from_secs(10)).await;
    assert!(
        tries.load(std::sync::atomic::Ordering::SeqCst) >= 2,
        "A dials the old device and tries again"
    );
    assert!(
        !showed_c.load(std::sync::atomic::Ordering::SeqCst),
        "never shown connected"
    );
    let s = a.handle.status();
    assert_eq!(s.connected_count, 1);
    assert_eq!(s.connected_id, Some(b.id));
    b.clip.copy("b-still-syncs");
    assert!(wait_clip(&a.clip, "b-still-syncs").await);
    a.clip.copy("a-still-syncs");
    assert!(wait_clip(&b.clip, "a-still-syncs").await);
    watcher.abort();
    old.abort();
    c.close().await;
    stop(&[&a, &b]);
    Ok(())
}

/// 5.1: forgetting one device ends only its session; the others keep
/// syncing. A password received from it is cleared at once, not after 30 s.
#[tokio::test(flavor = "multi_thread")]
async fn forgetting_one_device_ends_only_its_session_and_wipes_its_password() -> anyhow::Result<()>
{
    let mut devs = vec![dev("forget1-a")?, dev("forget1-b")?, dev("forget1-c")?];
    write_mesh(&devs).await?;
    for d in devs.iter_mut() {
        assert!(wait_status(d, 30, |s| s.connected_count == 2).await);
        d.handle.set_passwords(true)?;
    }
    let mut c = devs.pop().unwrap();
    let b = devs.pop().unwrap();
    let mut a = devs.pop().unwrap();
    let (bid, cid) = (b.id, c.id);
    // Both sides of A-B must know passwords are on before one moves.
    let mut arrived = false;
    for i in 0..20 {
        let pw = format!("Test-Pass-123!{i}");
        b.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if a.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = true;
            break;
        }
    }
    assert!(arrived, "B's password reaches A first");
    let forgot = std::time::Instant::now();
    assert!(a.handle.forget(bid)?);
    let mut wiped = false;
    while forgot.elapsed() < Duration::from_millis(2500) {
        if a.clip.text().is_none() {
            wiped = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        wiped,
        "A clears B's password with B's session, not after 30 s"
    );
    assert!(
        wait_status(&mut a, 10, |s| s.connected_count == 1 && shows(s, cid)).await,
        "only B's session ended"
    );
    c.clip.copy("c-still-syncs");
    assert!(wait_clip(&a.clip, "c-still-syncs").await);
    a.clip.copy("a-still-syncs");
    assert!(wait_clip(&c.clip, "a-still-syncs").await);
    let aid = a.id;
    assert!(wait_status(&mut c, 5, |s| shows(s, aid)).await);
    stop(&[&a, &b, &c]);
    Ok(())
}

/// The paired list is read every second: a moment when it cannot be read
/// (e.g. a virus scanner has it open) must not stop sync or end sessions.
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_paired_list_does_not_stop_sync() -> anyhow::Result<()> {
    let mut a = dev("unread-a")?;
    let mut b = dev("unread-b")?;
    write_pairing(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let saved = make_list_unreadable(&a.dir)?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    let s = a.handle.status();
    assert!(
        !matches!(s.phase, engine::Phase::Failed(_)),
        "sync stopped: {:?}",
        s.phase
    );
    assert!(shows(&s, b.id), "the session was ended");
    replace_list(&a.dir, &saved)?;
    b.clip.copy("after-unreadable");
    assert!(wait_clip(&a.clip, "after-unreadable").await);
    stop(&[&a, &b]);
    Ok(())
}

/// The same right after connecting: A takes B's connection before its own next
/// look at the list, so the last list it read does not have B yet.
#[tokio::test(flavor = "multi_thread")]
async fn a_list_unreadable_right_after_connecting_does_not_stop_sync() -> anyhow::Result<()> {
    let (x, y) = (fresh_dir("unread-new-x"), fresh_dir("unread-new-y"));
    let key = |d: &PathBuf| config::device_key(d).map(|k| k.public());
    // The smaller key dials: that is B, so A is the one that waits.
    let (a_dir, b_dir) = if key(&x)?.as_bytes() > key(&y)?.as_bytes() {
        (x, y)
    } else {
        (y, x)
    };
    let mut b = start_dev(b_dir, options("unread-new-b"), TestClip::default())?;
    // Both look once a second from their start: A looks half a second after B.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let mut a = start_dev(a_dir, options("unread-new-a"), TestClip::default())?;
    write_pairing(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let saved = make_list_unreadable(&a.dir)?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    b.clip.copy("while-unreadable");
    assert!(
        wait_clip(&a.clip, "while-unreadable").await,
        "the session was ended"
    );
    replace_list(&a.dir, &saved)?;
    stop(&[&a, &b]);
    Ok(())
}

/// Replaces the paired list in one step, as the app saves it. (Were it missing
/// for a moment, that would mean "nobody is paired" and rightly end sessions.)
fn replace_list(dir: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let tmp = dir.join("swap.tmp");
    std::fs::write(&tmp, bytes)?;
    std::fs::rename(&tmp, dir.join("paired-devices.txt"))
}

/// Makes the paired list fail to read (it is not text). Returns what it held.
fn make_list_unreadable(dir: &std::path::Path) -> anyhow::Result<Vec<u8>> {
    let saved = std::fs::read(dir.join("paired-devices.txt"))?;
    replace_list(dir, &[0xff, 0xfe])?;
    assert!(config::Paired::load(dir).is_err(), "must be unreadable");
    Ok(saved)
}

/// Three connected devices; A treats C as someone else's device.
async fn three_with_c_foreign(tag: &str) -> anyhow::Result<(Dev, Dev, Dev)> {
    let mut devs = vec![
        dev(&format!("{tag}-a"))?,
        dev(&format!("{tag}-b"))?,
        dev(&format!("{tag}-c"))?,
    ];
    write_mesh(&devs).await?;
    for d in devs.iter_mut() {
        assert!(wait_status(d, 30, |s| s.connected_count == 2).await);
    }
    let c = devs.pop().unwrap();
    let b = devs.pop().unwrap();
    let a = devs.pop().unwrap();
    a.handle.set_trust(c.id, config::DeviceTrust::others())?;
    Ok((a, b, c))
}

/// 2g: a device marked as someone else's gets nothing without being asked.
#[tokio::test(flavor = "multi_thread")]
async fn someone_elses_device_gets_nothing_automatically() -> anyhow::Result<()> {
    let (mut a, b, c) = three_with_c_foreign("trust-none").await?;
    let cid = c.id;
    let shown = a
        .handle
        .status()
        .devices
        .iter()
        .find(|d| d.id == cid)
        .map(|d| (d.owner, d.auto, d.passwords_allowed));
    assert_eq!(shown, Some((config::Owner::Others, false, false)));
    a.clip.copy("for-my-devices");
    assert!(wait_clip(&b.clip, "for-my-devices").await);
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(c.clip.writes_of("for-my-devices"), 0);
    assert!(
        wait_status(&mut a, 5, |s| shows(s, cid)).await,
        "still connected"
    );
    stop(&[&a, &b, &c]);
    Ok(())
}

/// 2g: "Send clipboard to" reaches only the chosen device.
#[tokio::test(flavor = "multi_thread")]
async fn send_to_reaches_only_the_chosen_device() -> anyhow::Result<()> {
    let (a, b, c) = three_with_c_foreign("trust-send").await?;
    a.handle.set_trust(b.id, config::DeviceTrust::others())?;
    a.clip.copy("sent-on-purpose");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(b.clip.writes_of("sent-on-purpose"), 0);
    a.handle.send_to(c.id).await?;
    assert!(wait_clip(&c.clip, "sent-on-purpose").await);
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert_eq!(b.clip.writes_of("sent-on-purpose"), 0, "B was not chosen");
    assert_eq!(c.clip.writes_of("sent-on-purpose"), 1);
    // Not connected (a device that is not paired at all): an error.
    let stranger = config::device_key(&fresh_dir("trust-stranger"))?.public();
    assert!(a.handle.send_to(stranger).await.is_err());
    stop(&[&a, &b, &c]);
    Ok(())
}

/// 2g: a switch takes effect at once, on the running link.
#[tokio::test(flavor = "multi_thread")]
async fn turning_auto_on_for_a_friend_takes_effect_live() -> anyhow::Result<()> {
    let (a, b, c) = three_with_c_foreign("trust-live").await?;
    for d in [&a, &b, &c] {
        d.handle.set_passwords(true)?;
    }
    let friend = config::DeviceTrust {
        owner: config::Owner::Others,
        auto: true,
        passwords: false,
    };
    a.handle.set_trust(c.id, friend)?;
    let shown = a
        .handle
        .status()
        .devices
        .iter()
        .find(|d| d.id == c.id)
        .map(|d| d.auto);
    assert_eq!(shown, Some(true), "the status does not wait");
    a.clip.copy("hello-friend");
    assert!(wait_clip(&c.clip, "hello-friend").await);
    // A marked password: B (mine) gets it once both sides know passwords are
    // on; C (passwords off for it) never does.
    let mut arrived = false;
    for i in 0..20 {
        let pw = format!("Test-Pass-123!{i}");
        a.clip.copy_password(&pw);
        tokio::time::sleep(Duration::from_millis(250)).await;
        if b.clip.text().as_deref() == Some(pw.as_str()) {
            arrived = true;
            break;
        }
    }
    assert!(arrived, "B gets the password");
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        c.clip.all_writes() == 1,
        "C only ever got the normal copy: {:?}",
        c.clip.all_writes()
    );
    stop(&[&a, &b, &c]);
    Ok(())
}

/// 2g: the switches are saved and read again after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn trust_survives_a_restart() -> anyhow::Result<()> {
    let dir = fresh_dir("trust-restart");
    let first = start_dev(dir.clone(), options("trust-restart"), TestClip::default())?;
    let other = config::device_key(&fresh_dir("trust-restart-peer"))?.public();
    config::Paired::update(&dir, |l| {
        l.add(other, "peer");
        ((), true)
    })?;
    let t = config::DeviceTrust {
        owner: config::Owner::Others,
        auto: true,
        passwords: false,
    };
    first.handle.set_trust(other, t)?;
    first.handle.stop().await.map_err(anyhow::Error::msg)?;
    assert_eq!(config::Trust::load(&dir)?.get(&other), t);
    let mut again = start_dev(dir.clone(), options("trust-restart"), TestClip::default())?;
    assert!(
        wait_status(&mut again, 10, |s| s.devices.iter().any(|d| d.id == other
            && d.owner == config::Owner::Others
            && d.auto))
        .await
    );
    stop(&[&again]);
    Ok(())
}

/// 2g: switching a connected device toward private holds from the moment
/// `set_trust` returns: no later automatic copy reaches it (the manager's
/// periodic refresh must never put the old switches back).
#[tokio::test(flavor = "multi_thread")]
async fn switching_to_private_leaves_no_window() -> anyhow::Result<()> {
    let mut devs = vec![dev("priv-a")?, dev("priv-b")?];
    write_pairing(&devs[0], &devs[1]).await?;
    for d in devs.iter_mut() {
        assert!(wait_status(d, 30, |s| s.connected_count == 1).await);
    }
    let b = devs.pop().unwrap();
    let a = devs.pop().unwrap();
    for round in 0..12 {
        a.handle.set_trust(b.id, config::DeviceTrust::mine())?;
        a.clip.copy(&format!("open-{round}"));
        assert!(wait_clip(&b.clip, &format!("open-{round}")).await);
        a.handle.set_trust(b.id, config::DeviceTrust::others())?;
        for i in 0..4 {
            a.clip.copy(&format!("closed-{round}-{i}"));
            tokio::time::sleep(Duration::from_millis(60)).await;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
        assert_eq!(
            b.clip.writes_of(&format!("closed-{round}-0")),
            0,
            "round {round}"
        );
        assert!((0..4).all(|i| b.clip.writes_of(&format!("closed-{round}-{i}")) == 0));
    }
    // An unknown id is refused and not written.
    let stranger = config::device_key(&fresh_dir("priv-stranger"))?.public();
    assert!(
        a.handle
            .set_trust(stranger, config::DeviceTrust::mine())
            .is_err()
    );
    let saved = std::fs::read_to_string(a.dir.join("trust")).unwrap_or_default();
    assert!(!saved.contains(&stranger.to_string()), "nothing written");
    stop(&[&a, &b]);
    Ok(())
}

fn shown_trust(d: &Dev, id: EndpointId) -> Option<(config::Owner, bool, bool)> {
    d.handle
        .status()
        .devices
        .iter()
        .find(|x| x.id == id)
        .map(|x| (x.owner, x.auto, x.passwords_allowed))
}

/// 2g: a fresh pairing is private on both sides until the user answers.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_pairing_is_unasked_on_both_sides() -> anyhow::Result<()> {
    let mut a = dev("unasked-a")?;
    let mut b = dev("unasked-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    for (me, other) in [(&a, &b), (&b, &a)] {
        let t = config::Trust::load(&me.dir)?.get(&other.id);
        assert_eq!(t, config::DeviceTrust::unasked());
        assert_eq!(
            shown_trust(me, other.id),
            Some((config::Owner::Unasked, false, false))
        );
    }
    a.clip.copy("before-the-answer");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(b.clip.writes_of("before-the-answer"), 0);
    a.handle.answer_owner(b.id, true)?;
    a.clip.copy("after-the-answer");
    assert!(wait_clip(&b.clip, "after-the-answer").await);
    assert_eq!(
        shown_trust(&a, b.id).map(|t| t.0),
        Some(config::Owner::Mine)
    );
    // "Someone else's" keeps both switches off.
    a.handle.answer_owner(b.id, false)?;
    assert_eq!(
        shown_trust(&a, b.id),
        Some((config::Owner::Others, false, false))
    );
    stop(&[&a, &b]);
    Ok(())
}

/// 2g (review focus 4): an unanswered device is still private after a restart.
#[tokio::test(flavor = "multi_thread")]
async fn an_unasked_device_stays_private_after_restart() -> anyhow::Result<()> {
    let mut a = dev("unasked-r-a")?;
    let mut b = dev("unasked-r-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let (adir, bid) = (a.dir.clone(), b.id);
    a.handle.stop().await.map_err(anyhow::Error::msg)?;
    assert_eq!(
        config::Trust::load(&adir)?.get(&bid),
        config::DeviceTrust::unasked()
    );
    let mut a2 = start_dev(adir, options("unasked-r-a"), a.clip.clone())?;
    a2.handle.add_addr(b.handle.endpoint_addr().await?);
    b.handle.add_addr(a2.handle.endpoint_addr().await?);
    assert!(wait_status(&mut a2, 30, |s| shows(s, bid)).await);
    assert_eq!(
        shown_trust(&a2, bid),
        Some((config::Owner::Unasked, false, false))
    );
    a2.clip.copy("still-private");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(b.clip.writes_of("still-private"), 0);
    stop(&[&a2, &b]);
    Ok(())
}

/// 2g: pairing a known device again leaves its answer and switches alone, and
/// a forgotten device that pairs again starts over as unasked.
#[tokio::test(flavor = "multi_thread")]
async fn repairing_a_known_device_keeps_its_switches() -> anyhow::Result<()> {
    let a = dev("repair-a")?;
    let b = dev("repair-b")?;
    pair(&a, &b).await?;
    let friend = config::DeviceTrust {
        owner: config::Owner::Others,
        auto: true,
        passwords: false,
    };
    a.handle.set_trust(b.id, friend)?;
    pair(&a, &b).await?;
    assert_eq!(config::Trust::load(&a.dir)?.get(&b.id), friend);
    assert_eq!(
        config::Trust::load(&b.dir)?.get(&a.id),
        config::DeviceTrust::unasked(),
        "B never answered"
    );
    // Forgotten, then paired again: a new pairing, asked again.
    assert!(a.handle.forget(b.id)?);
    config::Trust::update(&a.dir, |t| {
        t.mark_forgotten(b.id);
        ((), true)
    })?;
    pair(&a, &b).await?;
    let t = config::Trust::load(&a.dir)?;
    assert_eq!(t.get(&b.id), config::DeviceTrust::unasked());
    assert!(!t.is_forgotten(&b.id));
    stop(&[&a, &b]);
    Ok(())
}

// ---- 2g Task 7: pair once, introductions and spread forgets ----

/// Tells `a` and `b` where the other is (discovery is off in tests, and an
/// introduction carries no address).
async fn know_each_other(a: &Dev, b: &Dev) -> anyhow::Result<()> {
    a.handle.add_addr(b.handle.endpoint_addr().await?);
    b.handle.add_addr(a.handle.endpoint_addr().await?);
    Ok(())
}

/// The device's mesh outbox as text ("" if there is none).
fn outbox(d: &Dev) -> String {
    std::fs::read_to_string(d.dir.join("mesh-outbox")).unwrap_or_default()
}

/// Waits (up to `secs`) until `ok` holds, checking every 100 ms.
async fn eventually(secs: u64, ok: impl Fn() -> bool) -> bool {
    let end = std::time::Instant::now() + Duration::from_secs(secs);
    while std::time::Instant::now() < end {
        if ok() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    ok()
}

fn paired_with(d: &Dev, id: EndpointId) -> bool {
    config::Paired::load(&d.dir).unwrap().contains(&id)
}

fn forgot(d: &Dev, id: EndpointId) -> bool {
    config::Trust::load(&d.dir).unwrap().is_forgotten(&id)
}

/// 2g 5.6: a new device paired with one of my devices is introduced to the
/// others, and syncs with all of them directly.
#[tokio::test(flavor = "multi_thread")]
async fn pairing_once_joins_the_whole_group() -> anyhow::Result<()> {
    let mut a = dev("intro-a")?;
    let mut b = dev("intro-b")?;
    let mut c = dev("intro-c")?;
    let mut n = dev("intro-n")?;
    write_pairing(&a, &b).await?;
    write_pairing(&a, &c).await?;
    assert!(wait_status(&mut a, 30, |s| s.connected_count == 2).await);
    know_each_other(&n, &b).await?;
    know_each_other(&n, &c).await?;
    pair_mine(&a, &n).await?;
    assert_eq!(a.handle.introduce(n.id)?, 2, "introduced to B and C");
    let (aid, bid, cid, nid) = (a.id, b.id, c.id, n.id);
    assert!(
        wait_status(&mut n, 15, |s| shows(s, aid)
            && shows(s, bid)
            && shows(s, cid))
        .await,
        "N syncs with A, B and C"
    );
    assert!(wait_status(&mut b, 15, |s| shows(s, nid)).await);
    assert!(wait_status(&mut c, 15, |s| shows(s, nid)).await);
    for x in [&b, &c] {
        assert_eq!(
            config::Trust::load(&x.dir)?.get(&nid),
            config::DeviceTrust::mine(),
            "an introduced device is my device with both switches on"
        );
        assert_eq!(
            x.handle.status().notice.as_deref(),
            Some("intro-n added (introduced by intro-a)")
        );
    }
    assert_eq!(
        config::Trust::load(&n.dir)?.get(&bid),
        config::DeviceTrust::mine()
    );
    assert!(
        outbox(&a).trim().is_empty(),
        "all delivered: {}",
        outbox(&a)
    );
    n.clip.copy("from-n");
    for x in [&a, &b, &c] {
        assert!(
            wait_clip(&x.clip, "from-n").await,
            "{} gets N's copy",
            x.name
        );
    }
    stop(&[&a, &b, &c, &n]);
    Ok(())
}

/// 2g 5.6: an introduction from a device marked "someone else's" is refused.
#[tokio::test(flavor = "multi_thread")]
async fn a_friend_cannot_introduce() -> anyhow::Result<()> {
    let mut b = dev("friend-b")?;
    let mut c = dev("friend-c")?;
    let x = dev("friend-x")?;
    write_pairing(&b, &c).await?;
    b.handle.set_trust(c.id, config::DeviceTrust::others())?;
    write_pairing(&c, &x).await?;
    know_each_other(&b, &x).await?;
    assert!(connected(&mut b, &mut c).await);
    // On C, B and X are both "my device": C introduces X to B and B to X.
    assert_eq!(c.handle.introduce(x.id)?, 1);
    // Positive control: C's delivery runs (X, who trusts C, takes it).
    let bid = b.id;
    assert!(
        eventually(15, || paired_with(&x, bid)).await,
        "X accepts C's introduction"
    );
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(
        !paired_with(&b, x.id),
        "B refuses its friend's introduction"
    );
    assert_eq!(b.handle.status().notice, None);
    assert!(
        outbox(&c).contains(&bid.to_string()),
        "refused, so still queued for B: {}",
        outbox(&c)
    );
    stop(&[&b, &c, &x]);
    Ok(())
}

/// Long enough for two dials of the session manager, REDIAL (5 s) apart.
const REDIAL_TWICE: Duration = Duration::from_secs(12);

/// Two device keys (as hex for `device.key`), the first one's public key
/// smaller: that device dials the other.
fn ordered_keys() -> (String, String) {
    let hex = |b: &[u8; 32]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
    for seed in 1u8.. {
        let (x, y) = ([seed; 32], [seed.wrapping_add(100); 32]);
        let (px, py) = (
            iroh::SecretKey::from_bytes(&x).public(),
            iroh::SecretKey::from_bytes(&y).public(),
        );
        if px.as_bytes() < py.as_bytes() {
            return (hex(&x), hex(&y));
        }
        if py.as_bytes() < px.as_bytes() {
            return (hex(&y), hex(&x));
        }
    }
    unreachable!()
}

/// [`dev`] with a given device key.
fn dev_with_key(name: &str, key_hex: &str) -> anyhow::Result<Dev> {
    let dir = fresh_dir(name);
    std::fs::write(dir.join("device.key"), key_hex)?;
    start_dev(dir, options(name), TestClip::default())
}

/// 2g 5.6: a device that is offline gets the introduction when it is back.
#[tokio::test(flavor = "multi_thread")]
async fn an_offline_device_is_introduced_when_it_comes_back() -> anyhow::Result<()> {
    // Worst case on purpose: N's key is the smaller one, so N dials C (and C
    // never dials N), and N finds C well before A can tell C about N.
    let (nkey, ckey) = ordered_keys();
    let mut a = dev("intro-off-a")?;
    let b = dev("intro-off-b")?;
    let c = dev_with_key("intro-off-c", &ckey)?;
    let mut n = dev_with_key("intro-off-n", &nkey)?;
    write_pairing(&a, &b).await?;
    write_pairing(&a, &c).await?;
    assert!(wait_status(&mut a, 30, |s| s.connected_count == 2).await);
    let (cdir, cid, bid, nid) = (c.dir.clone(), c.id, b.id, n.id);
    c.handle.stop().await.map_err(anyhow::Error::msg)?;
    know_each_other(&n, &b).await?;
    pair_mine(&a, &n).await?;
    assert_eq!(a.handle.introduce(n.id)?, 2);
    assert!(wait_status(&mut n, 15, |s| shows(s, bid)).await);
    assert!(
        outbox(&a).contains(&cid.to_string()),
        "kept for C: {}",
        outbox(&a)
    );
    let mut c2 = start_dev(cdir, options("intro-off-c"), TestClip::default())?;
    // N finds C before A told C about N: C turns N away until then (two
    // refusals at least, REDIAL apart), which must not make N wait
    // REFUSED_BACKOFF or say "pair again" (it was introduced to C lately).
    know_each_other(&n, &c2).await?;
    tokio::time::sleep(REDIAL_TWICE).await;
    know_each_other(&a, &c2).await?;
    assert!(
        wait_status(&mut c2, 30, |s| shows(s, nid)).await,
        "C meets N once it is back"
    );
    assert!(wait_status(&mut n, 15, |s| shows(s, cid)).await);
    assert_eq!(
        config::Trust::load(&c2.dir)?.get(&nid),
        config::DeviceTrust::mine()
    );
    assert_eq!(
        n.handle.status().refused_by,
        None,
        "never told to pair again"
    );
    assert!(outbox(&a).trim().is_empty(), "{}", outbox(&a));
    stop(&[&a, &b, &c2, &n]);
    Ok(())
}

/// 2g 5.6: forgetting a device on one of my devices shuts it out on all of
/// them: they drop it and end their sessions with it.
#[tokio::test(flavor = "multi_thread")]
async fn forgetting_spreads() -> anyhow::Result<()> {
    let mut devs = vec![
        dev("fspread-a")?,
        dev("fspread-b")?,
        dev("fspread-c")?,
        dev("fspread-n")?,
    ];
    write_mesh(&devs).await?;
    for d in devs.iter_mut() {
        assert!(wait_status(d, 30, |s| s.connected_count == 3).await);
    }
    let n = devs.pop().unwrap();
    let mut c = devs.pop().unwrap();
    let mut b = devs.pop().unwrap();
    let mut a = devs.pop().unwrap();
    let nid = n.id;
    assert_eq!(a.handle.forget_everywhere(nid)?, 2);
    assert!(!paired_with(&a, nid) && forgot(&a, nid));
    for x in [&mut a, &mut b, &mut c] {
        assert!(
            wait_status(x, 15, |s| s.connected_count == 2 && !shows(s, nid)).await,
            "{} ends its session with N",
            x.name
        );
    }
    for x in [&b, &c] {
        assert!(!paired_with(x, nid), "{} dropped N", x.name);
        assert!(forgot(x, nid), "{} marked N forgotten", x.name);
        assert_eq!(
            x.handle.status().notice.as_deref(),
            Some("fspread-n removed (by fspread-a)"),
            "{} says so",
            x.name
        );
    }
    // N still has them paired, but cannot get back in.
    n.clip.copy("from-the-stolen-one");
    tokio::time::sleep(Duration::from_secs(3)).await;
    for x in [&a, &b, &c] {
        assert!(!shows(&x.handle.status(), nid), "{} let N back", x.name);
        assert_eq!(x.clip.writes_of("from-the-stolen-one"), 0);
    }
    stop(&[&a, &b, &c, &n]);
    Ok(())
}

/// 2g 5.6 (review focus 3): a forget drops the introductions of that device
/// still waiting for an offline peer; the peer gets the forget instead.
#[tokio::test(flavor = "multi_thread")]
async fn a_forget_cancels_pending_introductions() -> anyhow::Result<()> {
    let mut a = dev("fcancel-a")?;
    let b = dev("fcancel-b")?;
    let n = dev("fcancel-n")?;
    write_pairing(&a, &b).await?;
    assert!(wait_status(&mut a, 30, |s| s.connected_count == 1).await);
    let (bdir, bid, nid) = (b.dir.clone(), b.id, n.id);
    b.handle.stop().await.map_err(anyhow::Error::msg)?;
    pair_mine(&a, &n).await?;
    assert_eq!(a.handle.introduce(nid)?, 1);
    assert!(
        outbox(&a).contains(&format!("{bid} i {nid}")),
        "{}",
        outbox(&a)
    );
    assert_eq!(a.handle.forget_everywhere(nid)?, 1);
    let queued = outbox(&a);
    assert!(!queued.contains(" i "), "no introduction left: {queued}");
    assert!(
        !queued.contains(&format!("{nid} ")),
        "nothing for N: {queued}"
    );
    assert!(queued.contains(&format!("{bid} f {nid}")), "{queued}");
    let b2 = start_dev(bdir, options("fcancel-b"), TestClip::default())?;
    know_each_other(&a, &b2).await?;
    know_each_other(&n, &b2).await?;
    assert!(
        eventually(30, || outbox(&a).trim().is_empty()).await,
        "the forget is delivered: {}",
        outbox(&a)
    );
    assert!(!paired_with(&b2, nid), "B never meets N");
    assert!(forgot(&b2, nid));
    stop(&[&a, &b2, &n]);
    Ok(())
}

/// 2g 5.6: a forget beats an introduction; only a new pairing of the two
/// devices themselves brings the forgotten device back.
#[tokio::test(flavor = "multi_thread")]
async fn a_forgotten_device_is_not_reintroduced() -> anyhow::Result<()> {
    let mut a = dev("reintro-a")?;
    let mut b = dev("reintro-b")?;
    let mut n = dev("reintro-n")?;
    write_pairing(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let (bid, nid) = (b.id, n.id);
    // B forgot N on purpose earlier.
    config::Trust::update(&b.dir, |t| {
        t.mark_forgotten(nid);
        ((), true)
    })?;
    know_each_other(&n, &b).await?;
    pair_mine(&a, &n).await?;
    assert_eq!(a.handle.introduce(nid)?, 1);
    assert!(
        eventually(15, || !outbox(&a).contains(&bid.to_string())).await,
        "B took the message: {}",
        outbox(&a)
    );
    assert!(!paired_with(&b, nid), "the old forget wins");
    assert!(forgot(&b, nid));
    assert_eq!(b.handle.status().notice, None);
    // A direct new pairing works and clears the mark.
    pair_mine(&b, &n).await?;
    assert!(paired_with(&b, nid) && !forgot(&b, nid));
    assert!(connected(&mut b, &mut n).await);
    stop(&[&a, &b, &n]);
    Ok(())
}

/// Ruling (a): a plain forget marks the device forgotten too, so an older
/// introduction cannot bring it back.
#[tokio::test(flavor = "multi_thread")]
async fn a_plain_forget_marks_the_device_forgotten() -> anyhow::Result<()> {
    let a = dev("plainforget-a")?;
    let b = dev("plainforget-b")?;
    write_pairing(&a, &b).await?;
    assert!(a.handle.forget(b.id)?);
    assert!(!paired_with(&a, b.id) && forgot(&a, b.id));
    assert!(!a.handle.forget(b.id)?, "not paired any more");
    assert!(forgot(&a, b.id));
    stop(&[&a, &b]);
    Ok(())
}

// ---- final review fixes ----

/// Final review I-2: turning passwords on for a device that is not "my device"
/// is refused until the user confirmed it; the merge reads the saved file.
#[tokio::test(flavor = "multi_thread")]
async fn passwords_for_someone_elses_device_need_a_confirmation() -> anyhow::Result<()> {
    let a = dev("confirm-a")?;
    let b = dev("confirm-b")?;
    write_pairing(&a, &b).await?;
    a.handle.set_trust(b.id, config::DeviceTrust::others())?;
    let got = a.handle.update_trust(b.id, None, Some(true), false)?;
    assert_eq!(got, engine::TrustUpdate::NeedsConfirm);
    assert_eq!(
        config::Trust::load(&a.dir)?.get(&b.id),
        config::DeviceTrust::others(),
        "nothing saved without the confirmation"
    );
    // Changed behind the app's back (another window): the merge keeps it.
    config::Trust::update(&a.dir, |t| {
        t.set(
            b.id,
            config::DeviceTrust {
                owner: config::Owner::Others,
                auto: true,
                passwords: false,
            },
        );
        ((), true)
    })?;
    let got = a.handle.update_trust(b.id, None, Some(true), true)?;
    let want = config::DeviceTrust {
        owner: config::Owner::Others,
        auto: true,
        passwords: true,
    };
    assert_eq!(got, engine::TrustUpdate::Saved(want));
    assert_eq!(config::Trust::load(&a.dir)?.get(&b.id), want);
    // My device: no question.
    a.handle.set_trust(b.id, config::DeviceTrust::others())?;
    a.handle.answer_owner(b.id, true)?;
    a.handle.update_trust(b.id, None, Some(false), false)?;
    let got = a.handle.update_trust(b.id, None, Some(true), false)?;
    assert_eq!(got, engine::TrustUpdate::Saved(config::DeviceTrust::mine()));
    stop(&[&a, &b]);
    Ok(())
}

/// Final review I-2: an unasked device never gets switches on, through either
/// call, and the hub follows the saved file even when it changed behind the
/// handle.
#[tokio::test(flavor = "multi_thread")]
async fn an_unasked_device_stays_off_at_the_hub() -> anyhow::Result<()> {
    let mut a = dev("unasked-hub-a")?;
    let mut b = dev("unasked-hub-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    let on = config::DeviceTrust {
        owner: config::Owner::Unasked,
        auto: true,
        passwords: true,
    };
    a.handle.set_trust(b.id, on)?;
    assert_eq!(
        a.handle.update_trust(b.id, Some(true), None, true)?,
        engine::TrustUpdate::Saved(config::DeviceTrust::unasked())
    );
    assert_eq!(
        shown_trust(&a, b.id),
        Some((config::Owner::Unasked, false, false))
    );
    tokio::time::sleep(Duration::from_secs(2)).await;
    a.clip.copy("to-an-unasked-device");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(b.clip.writes_of("to-an-unasked-device"), 0);
    stop(&[&a, &b]);
    Ok(())
}

/// Final review I-2: the hub follows the saved switches, also when the file
/// changed right after a call through the handle.
#[tokio::test(flavor = "multi_thread")]
async fn the_hub_follows_the_saved_switches_not_the_last_call() -> anyhow::Result<()> {
    let mut a = dev("follow-file-a")?;
    let mut b = dev("follow-file-b")?;
    pair(&a, &b).await?;
    assert!(connected(&mut a, &mut b).await);
    // A friend with auto on, then the file is set back behind the handle:
    // the hub must follow the file, not what the handle sent last.
    a.handle.answer_owner(b.id, false)?;
    tokio::time::sleep(Duration::from_secs(2)).await;
    let friend = config::DeviceTrust {
        owner: config::Owner::Others,
        auto: true,
        passwords: false,
    };
    a.handle.set_trust(b.id, friend)?;
    config::Trust::update(&a.dir, |t| {
        t.set(b.id, config::DeviceTrust::others());
        ((), true)
    })?;
    tokio::time::sleep(Duration::from_secs(3)).await;
    a.clip.copy("after-the-file-changed");
    tokio::time::sleep(Duration::from_secs(2)).await;
    assert_eq!(b.clip.writes_of("after-the-file-changed"), 0);
    stop(&[&a, &b]);
    Ok(())
}

/// Final review I-2: an unreadable trust file shows every device as unasked
/// (never as "my device" with both switches on).
#[tokio::test(flavor = "multi_thread")]
async fn an_unreadable_trust_file_shows_devices_as_unasked() -> anyhow::Result<()> {
    let mut a = dev("trust-broken-a")?;
    let mut b = dev("trust-broken-b")?;
    write_pairing(&a, &b).await?;
    a.handle.set_trust(b.id, config::DeviceTrust::others())?;
    assert!(connected(&mut a, &mut b).await);
    let path = a.dir.join("trust");
    std::fs::remove_file(&path)?;
    std::fs::create_dir_all(path.join("blocked"))?;
    let bid = b.id;
    assert!(
        wait_status(&mut a, 15, |s| s.devices.iter().any(|d| d.id == bid
            && d.owner == config::Owner::Unasked
            && !d.auto
            && !d.passwords_allowed))
        .await,
        "shown as unasked: {:?}",
        shown_trust(&a, bid)
    );
    // Nothing can be saved on top of an unreadable file.
    assert!(a.handle.update_trust(bid, Some(true), None, true).is_err());
    stop(&[&a, &b]);
    Ok(())
}

/// Final review I-4: "Connect with your other devices" clicked while the new
/// device still asks "Is <A> your device?": it refuses the introductions
/// until answered; they are tried again soon, not a minute later.
#[tokio::test(flavor = "multi_thread")]
async fn an_introduction_before_the_new_device_answered_arrives_soon() -> anyhow::Result<()> {
    let mut a = dev("intro-early-a")?;
    let b = dev("intro-early-b")?;
    let mut n = dev("intro-early-n")?;
    write_pairing(&a, &b).await?;
    assert!(wait_status(&mut a, 30, |s| s.connected_count == 1).await);
    know_each_other(&n, &b).await?;
    pair(&a, &n).await?;
    assert!(connected(&mut a, &mut n).await);
    a.handle.answer_owner(n.id, true)?;
    assert_eq!(a.handle.introduce(n.id)?, 1);
    // N's user answers a few seconds later; meanwhile N refuses A's news.
    tokio::time::sleep(Duration::from_secs(3)).await;
    assert!(!paired_with(&n, b.id), "N has not answered yet");
    n.handle.answer_owner(a.id, true)?;
    let bid = b.id;
    assert!(
        wait_status(&mut n, 25, |s| shows(s, bid)).await,
        "N joins the whole group well under a minute: {}",
        outbox(&a)
    );
    assert!(
        eventually(10, || outbox(&a).trim().is_empty()).await,
        "{}",
        outbox(&a)
    );
    stop(&[&a, &b, &n]);
    Ok(())
}
