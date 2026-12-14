//! Pair once (2g design 5.6): a new device paired with one of the user's own
//! devices is introduced to the user's other own devices, and forgetting a
//! device spreads the same way, so a lost or stolen device is shut out
//! everywhere in one step.
//!
//! Only "my device" peers ever send or receive these messages. A device
//! accepts them only from a peer it marks "my device", applies them, and never
//! passes them on (one step only).
//!
//! Messages wait in `<dir>/mesh-outbox` until their peer has taken them: one
//! line per message, `<to> i <id> <name>` (introduce) or `<to> f <id>`
//! (forget). Written privately, under the config files lock (never nested
//! with another file's update).

use std::fs;
use std::path::Path;

use anyhow::{Context, bail};
use core_net::MeshMsg;
use iroh::EndpointId;

use crate::config::{self, DeviceTrust, Owner};

const FILE: &str = "mesh-outbox";

/// Most messages sent on one connection (the mesh channel's own limit).
pub const MAX_BATCH: usize = 64;

/// Messages waiting for their peer, in the order they were queued.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct Outbox {
    entries: Vec<(EndpointId, MeshMsg)>,
}

impl Outbox {
    pub fn load(dir: &Path) -> anyhow::Result<Self> {
        let path = dir.join(FILE);
        match fs::read_to_string(&path) {
            Ok(text) => Ok(Self::parse(&text)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e).with_context(|| format!("cannot read {}", path.display())),
        }
    }

    /// Lines that do not parse are skipped.
    fn parse(text: &str) -> Self {
        let mut o = Self::default();
        for line in text.lines() {
            let mut words = line.splitn(4, ' ');
            let (Some(to), Some(kind), Some(about)) = (words.next(), words.next(), words.next())
            else {
                continue;
            };
            let (Ok(to), Ok(about)) = (to.parse::<EndpointId>(), about.parse::<EndpointId>())
            else {
                continue;
            };
            let msg = match kind {
                "i" => MeshMsg::Introduce {
                    id: about,
                    name: clean(words.next().unwrap_or("")),
                },
                "f" => MeshMsg::Forget { id: about },
                _ => continue,
            };
            o.entries.push((to, msg));
        }
        o
    }

    fn render(&self) -> String {
        let mut out = String::new();
        for (to, msg) in &self.entries {
            match msg {
                MeshMsg::Introduce { id, name } => {
                    out.push_str(&format!("{to} i {id} {}\n", clean(name)))
                }
                MeshMsg::Forget { id } => out.push_str(&format!("{to} f {id}\n")),
            }
        }
        out
    }

    /// Loads, changes and saves as one step under the config files lock. Not
    /// saved if `change` returns `false`.
    pub(crate) fn update<T>(
        dir: &Path,
        change: impl FnOnce(&mut Self) -> (T, bool),
    ) -> anyhow::Result<T> {
        let _guard = config::files_lock(dir)?;
        let mut o = Self::load(dir)?;
        let (out, save) = change(&mut o);
        if save {
            config::write_private(&dir.join(FILE), &o.render())?;
        }
        Ok(out)
    }

    /// Every queued message and whom it is for.
    pub fn entries(&self) -> &[(EndpointId, MeshMsg)] {
        &self.entries
    }

    /// Queues `msg` for `to`, unless the same message waits for it already.
    pub fn push(&mut self, to: EndpointId, msg: MeshMsg) {
        let msg = match msg {
            MeshMsg::Introduce { id, name } => MeshMsg::Introduce {
                id,
                name: clean(&name),
            },
            other => other,
        };
        if !self.entries.iter().any(|(t, m)| *t == to && *m == msg) {
            self.entries.push((to, msg));
        }
    }

    /// The next batch for `to`: its oldest messages, at most [`MAX_BATCH`].
    pub fn batch_for(&self, to: &EndpointId) -> Vec<MeshMsg> {
        self.entries
            .iter()
            .filter(|(t, _)| t == to)
            .map(|(_, m)| m.clone())
            .take(MAX_BATCH)
            .collect()
    }

    /// `to` took these: removes exactly them. True if anything changed.
    pub fn remove_sent(&mut self, to: &EndpointId, sent: &[MeshMsg]) -> bool {
        let before = self.entries.len();
        self.entries.retain(|(t, m)| !(t == to && sent.contains(m)));
        self.entries.len() != before
    }

    /// Drops every message to `id` or about `id`. True if anything changed.
    pub fn drop_device(&mut self, id: &EndpointId) -> bool {
        let before = self.entries.len();
        self.entries.retain(|(to, m)| to != id && about(m) != id);
        self.entries.len() != before
    }
}

/// The device a message is about.
fn about(msg: &MeshMsg) -> &EndpointId {
    match msg {
        MeshMsg::Introduce { id, .. } | MeshMsg::Forget { id } => id,
    }
}

/// A name as it may stand on one line of the outbox (and of the paired list).
fn clean(name: &str) -> String {
    let name: String = name.chars().filter(|c| !c.is_control()).collect();
    let name = name.trim();
    if name.is_empty() {
        "device".to_owned()
    } else {
        name.to_owned()
    }
}

/// A paired, confirmed device marked "my device" and not forgotten: the only
/// kind that may send or receive introductions and forgets.
fn is_my_device(paired: &config::Paired, trust: &config::Trust, id: &EndpointId) -> bool {
    paired.trusts(id) && trust.get(id).owner == Owner::Mine && !trust.is_forgotten(id)
}

/// Whether `id` is "my device" as the files say now. Unreadable: no.
pub(crate) fn my_device(dir: &Path, id: &EndpointId) -> bool {
    match (config::Paired::load(dir), config::Trust::load(dir)) {
        (Ok(paired), Ok(trust)) => is_my_device(&paired, &trust, id),
        _ => false,
    }
}

/// What a received message changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Applied {
    /// A device was added as "my device" (its name).
    Added { id: EndpointId, name: String },
    /// A device was marked forgotten; `name`: its paired name if it was
    /// paired here (and is now dropped).
    Forgot {
        id: EndpointId,
        name: Option<String>,
    },
}

/// Applies a batch from `from` on this device (`me`). Refused (error, nothing
/// changed) unless `from` is "my device" here. Messages about this device or
/// about the sender itself are ignored; an introduction of a device that is
/// paired already, being paired, or forgotten on purpose changes nothing.
/// Nothing is queued on: introductions go one step only.
///
/// Call with the engine's mesh lock held (no other introduce or forget at the
/// same time). Applying a batch twice is harmless, so a sender that did not
/// see our `ok` can simply send it again.
pub(crate) fn receive(
    dir: &Path,
    me: EndpointId,
    from: EndpointId,
    msgs: &[MeshMsg],
) -> anyhow::Result<Vec<Applied>> {
    if !my_device(dir, &from) {
        bail!("refused mesh messages from {from}: not my device");
    }
    let mut applied = Vec::new();
    for msg in msgs {
        let id = *about(msg);
        if id == me || id == from {
            continue;
        }
        match msg {
            MeshMsg::Introduce { name, .. } => {
                if config::Trust::load(dir)?.is_forgotten(&id) {
                    continue; // a forget beats an introduction
                }
                // The paired line first: until the trust line below is
                // written, a device without one reads as "my device" (what it
                // is about to be), and one with an old line keeps that line's
                // (more private) switches. Never trusted more than "mine".
                let added = config::Paired::update(dir, |l| {
                    if l.contains(&id) || l.is_pending(&id) {
                        (false, false)
                    } else {
                        l.add(id, name);
                        (true, true)
                    }
                })?;
                if !added {
                    continue;
                }
                let wrote = config::Trust::update(dir, |t| {
                    if t.is_forgotten(&id) {
                        (false, false)
                    } else {
                        t.set(id, DeviceTrust::mine());
                        (true, true)
                    }
                });
                match wrote {
                    Ok(true) => applied.push(Applied::Added {
                        id,
                        name: name.clone(),
                    }),
                    // Forgotten meanwhile (another process), or the switches
                    // could not be saved: take the device back.
                    other => {
                        config::Paired::update(dir, |l| ((), l.remove(&id.to_string()) > 0))?;
                        other?;
                    }
                }
            }
            MeshMsg::Forget { .. } => {
                let (before, removed) = forget_here(dir, id)?;
                applied.push(Applied::Forgot {
                    id,
                    name: removed.then(|| before.name(&id)),
                });
            }
        }
    }
    Ok(applied)
}

/// Forgets `id` on this device and returns the paired list from before. The
/// paired line goes first: that alone shuts it out (sessions and mesh
/// messages need it), so a crash before the mark is written never leaves it
/// trusted. Then it is marked forgotten (an older introduction of it is
/// ignored from now on) and its queued messages go.
///
/// Also `false` in the second value if `id` was not paired (it is marked all
/// the same).
pub(crate) fn forget_here(dir: &Path, id: EndpointId) -> anyhow::Result<(config::Paired, bool)> {
    let (before, gone) = forget_matching(dir, &id.to_string(), Some(id))?;
    Ok((before, !gone.is_empty()))
}

/// `clipd forget <code or name>`: forgets every paired device with that code
/// or name (case-insensitive), like [`forget_here`], marking each one
/// forgotten. Returns how many.
pub fn forget_by_name(dir: &Path, who: &str) -> anyhow::Result<usize> {
    Ok(forget_matching(dir, who, None)?.1.len())
}

/// Removes the devices matching `who` (and a pairing of them in flight),
/// then marks them and `also` forgotten and drops their queued messages.
/// Returns the paired list from before and the devices removed.
fn forget_matching(
    dir: &Path,
    who: &str,
    also: Option<EndpointId>,
) -> anyhow::Result<(config::Paired, Vec<EndpointId>)> {
    let (before, gone) = config::Paired::update(dir, |l| {
        let before = config::Paired {
            devices: l.devices.clone(),
            pending: l.pending.clone(),
        };
        l.remove(who);
        let mut gone: Vec<EndpointId> = Vec::new();
        let ids = before.devices.iter().map(|d| d.id);
        for id in ids.chain(before.pending.iter().map(|p| p.id)) {
            if !l.contains(&id) && !l.is_pending(&id) && !gone.contains(&id) {
                gone.push(id);
            }
        }
        let changed = !gone.is_empty();
        ((before, gone), changed)
    })?;
    let mut marked = gone.clone();
    if let Some(id) = also
        && !marked.contains(&id)
    {
        marked.push(id);
    }
    if marked.is_empty() {
        return Ok((before, gone));
    }
    config::Trust::update(dir, |t| {
        for id in &marked {
            t.remove(id);
            t.mark_forgotten(*id);
        }
        ((), true)
    })?;
    Outbox::update(dir, |o| {
        let mut changed = false;
        for id in &marked {
            changed |= o.drop_device(id);
        }
        ((), changed)
    })?;
    Ok((before, gone))
}

/// Queues the introductions of `new` (which must be "my device"): `new` to
/// every other "my device", and each of them to `new`. Returns how many
/// devices `new` is introduced to.
pub(crate) fn introduce(dir: &Path, new: EndpointId) -> anyhow::Result<usize> {
    let paired = config::Paired::load(dir)?;
    let trust = config::Trust::load(dir)?;
    if !is_my_device(&paired, &trust, &new) {
        bail!("only a paired device marked as my device can be introduced");
    }
    let new_name = paired.name(&new);
    let peers: Vec<config::Device> = paired
        .devices
        .iter()
        .filter(|d| d.id != new && is_my_device(&paired, &trust, &d.id))
        .cloned()
        .collect();
    if !peers.is_empty() {
        Outbox::update(dir, |o| {
            // `new` passed "my device" again, so it was paired again on
            // purpose: a forget of it still waiting for an offline device
            // must not get there first and make that device ignore this.
            o.entries.retain(|(_, m)| *m != MeshMsg::Forget { id: new });
            for p in &peers {
                o.push(
                    p.id,
                    MeshMsg::Introduce {
                        id: new,
                        name: new_name.clone(),
                    },
                );
                o.push(
                    new,
                    MeshMsg::Introduce {
                        id: p.id,
                        name: p.name.clone(),
                    },
                );
            }
            ((), true)
        })?;
    }
    Ok(peers.len())
}

/// Forgets `id` here (it can no longer connect; a session with it ends), marks
/// it forgotten, drops every queued message to or about it, and queues a
/// forget of it for every other "my device". Returns how many.
pub(crate) fn forget_everywhere(dir: &Path, id: EndpointId) -> anyhow::Result<usize> {
    // Who to tell is decided from the list as it was, before the forget.
    let (paired, _) = forget_here(dir, id)?;
    // Known gap (accepted): a crash right here forgets `id` on this device
    // but tells no other device; the user would have to forget it again.
    let trust = config::Trust::load(dir)?;
    let peers: Vec<EndpointId> = paired
        .devices
        .iter()
        .map(|d| d.id)
        .filter(|p| *p != id && is_my_device(&paired, &trust, p))
        .collect();
    if !peers.is_empty() {
        Outbox::update(dir, |o| {
            for p in &peers {
                o.push(*p, MeshMsg::Forget { id });
            }
            ((), true)
        })?;
    }
    Ok(peers.len())
}

/// The next batch to send to `peer`, after dropping what may no longer go:
/// everything for a peer that is not paired any more, and introductions of a
/// device that is no longer "my device". Empty (kept for later) while `peer`
/// itself is not "my device".
pub(crate) fn next_batch(dir: &Path, peer: &EndpointId) -> anyhow::Result<Vec<MeshMsg>> {
    let paired = config::Paired::load(dir)?;
    let trust = config::Trust::load(dir)?;
    let gone = !paired.contains(peer) && !paired.is_pending(peer);
    Outbox::update(dir, |o| {
        let before = o.entries.len();
        o.entries.retain(|(to, m)| {
            let stale_intro = matches!(m, MeshMsg::Introduce { id, .. }
                if !is_my_device(&paired, &trust, id));
            !(gone && to == peer) && !stale_intro
        });
        let changed = o.entries.len() != before;
        let batch = if is_my_device(&paired, &trust, peer) {
            o.batch_for(peer)
        } else {
            Vec::new()
        };
        (batch, changed)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(n: u8) -> EndpointId {
        iroh::SecretKey::from_bytes(&[n; 32]).public()
    }

    fn scratch(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("omnihand-mesh-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn intro(n: u8, name: &str) -> MeshMsg {
        MeshMsg::Introduce {
            id: id(n),
            name: name.into(),
        }
    }

    fn forget(n: u8) -> MeshMsg {
        MeshMsg::Forget { id: id(n) }
    }

    /// Pairs `n` with the device in `dir`, with these switches.
    fn pair(dir: &Path, n: u8, name: &str, t: DeviceTrust) {
        config::Paired::update(dir, |l| {
            l.add(id(n), name);
            ((), true)
        })
        .unwrap();
        config::Trust::update(dir, |tr| {
            tr.set(id(n), t);
            ((), true)
        })
        .unwrap();
    }

    fn paired(dir: &Path, n: u8) -> bool {
        config::Paired::load(dir).unwrap().contains(&id(n))
    }

    fn trust(dir: &Path, n: u8) -> DeviceTrust {
        config::Trust::load(dir).unwrap().get(&id(n))
    }

    fn forgotten(dir: &Path, n: u8) -> bool {
        config::Trust::load(dir).unwrap().is_forgotten(&id(n))
    }

    #[test]
    fn outbox_round_trips_and_skips_broken_lines() {
        let dir = scratch("roundtrip");
        assert_eq!(Outbox::load(&dir).unwrap(), Outbox::default());
        Outbox::update(&dir, |o| {
            o.push(id(1), intro(2, "Work laptop"));
            o.push(id(1), forget(3));
            o.push(id(1), forget(3)); // the same again: once
            o.push(id(2), intro(1, "Phone\nevil line"));
            ((), true)
        })
        .unwrap();
        let text = fs::read_to_string(dir.join(FILE)).unwrap();
        assert_eq!(text.lines().count(), 3, "{text}");
        assert!(text.contains(&format!("{} i {} Work laptop", id(1), id(2))));
        assert!(text.contains(&format!("{} f {}", id(1), id(3))));
        let o = Outbox::load(&dir).unwrap();
        assert_eq!(o.entries().len(), 3);
        assert_eq!(o.entries()[2], (id(2), intro(1, "Phoneevil line")));
        // Garbage is skipped, never fatal.
        fs::write(
            dir.join(FILE),
            format!(
                "junk\n{} x {}\n{} f nokey\n{} f {}\n",
                id(1),
                id(2),
                id(1),
                id(4),
                id(5)
            ),
        )
        .unwrap();
        assert_eq!(Outbox::load(&dir).unwrap().entries(), &[(id(4), forget(5))]);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn batches_are_capped_and_only_sent_ones_go() {
        let mut o = Outbox::default();
        for n in 0..70u8 {
            o.push(id(1), forget(n + 10));
        }
        o.push(id(2), forget(9));
        let batch = o.batch_for(&id(1));
        assert_eq!(batch.len(), MAX_BATCH);
        assert_eq!(batch[0], forget(10), "oldest first");
        // Queued while the batch was on its way: stays.
        o.push(id(1), intro(3, "New"));
        assert!(o.remove_sent(&id(1), &batch));
        let rest = o.batch_for(&id(1));
        assert_eq!(rest.len(), 7);
        assert_eq!(rest.last(), Some(&intro(3, "New")));
        assert_eq!(o.batch_for(&id(2)), vec![forget(9)]);
        assert!(!o.remove_sent(&id(2), &[forget(8)]));
    }

    #[test]
    fn dropping_a_device_drops_messages_to_and_about_it() {
        let mut o = Outbox::default();
        o.push(id(1), intro(2, "N"));
        o.push(id(2), intro(1, "B"));
        o.push(id(3), forget(2));
        o.push(id(3), intro(1, "B"));
        assert!(o.drop_device(&id(2)));
        assert_eq!(o.entries(), &[(id(3), intro(1, "B"))]);
        assert!(!o.drop_device(&id(2)));
    }

    #[test]
    fn only_my_devices_may_send() {
        let dir = scratch("sender");
        pair(&dir, 1, "Mine", DeviceTrust::mine());
        pair(&dir, 2, "Friend", DeviceTrust::others());
        pair(&dir, 3, "Unasked", DeviceTrust::unasked());
        assert!(my_device(&dir, &id(1)));
        assert!(!my_device(&dir, &id(2)));
        assert!(!my_device(&dir, &id(3)));
        assert!(
            !my_device(&dir, &id(4)),
            "not paired (no trust line reads as mine)"
        );
        // Being paired again (a pending line): not trusted now.
        config::Paired::update(&dir, |l| ((), l.set_pending(id(1), "Mine", 7) == 7)).unwrap();
        assert!(!my_device(&dir, &id(1)));
        // Unreadable: no.
        let dir2 = scratch("sender-broken");
        fs::create_dir_all(dir2.join("trust")).unwrap();
        pair_paired_only(&dir2, 1);
        assert!(!my_device(&dir2, &id(1)));
        for n in [2, 3] {
            let err = receive(&dir, id(9), id(n), &[intro(5, "X")]).unwrap_err();
            assert!(err.to_string().contains("not my device"), "{err:#}");
        }
        assert!(!paired(&dir, 5));
        let _ = fs::remove_dir_all(&dir);
        let _ = fs::remove_dir_all(&dir2);
    }

    fn pair_paired_only(dir: &Path, n: u8) {
        config::Paired::update(dir, |l| {
            l.add(id(n), "Old");
            ((), true)
        })
        .unwrap();
    }

    #[test]
    fn an_introduction_adds_my_device_once() {
        let dir = scratch("intro");
        let me = id(9);
        pair(&dir, 1, "M", DeviceTrust::mine());
        pair(&dir, 2, "Friend", DeviceTrust::others());
        config::Trust::update(&dir, |t| {
            t.mark_forgotten(id(4));
            ((), true)
        })
        .unwrap();
        let got = receive(
            &dir,
            me,
            id(1),
            &[
                intro(3, "Tablet"),
                intro(3, "Tablet again"),
                intro(2, "Friend renamed"), // paired already
                intro(4, "Stolen"),         // forgotten on purpose
                intro(9, "Me"),             // this device
                intro(1, "M itself"),       // the sender
            ],
        )
        .unwrap();
        assert_eq!(
            got,
            vec![Applied::Added {
                id: id(3),
                name: "Tablet".into()
            }]
        );
        assert!(paired(&dir, 3));
        assert_eq!(config::Paired::load(&dir).unwrap().name(&id(3)), "Tablet");
        assert_eq!(trust(&dir, 3), DeviceTrust::mine());
        assert_eq!(trust(&dir, 2), DeviceTrust::others(), "unchanged");
        assert_eq!(config::Paired::load(&dir).unwrap().name(&id(2)), "Friend");
        assert!(!paired(&dir, 4) && forgotten(&dir, 4));
        assert!(!paired(&dir, 9));
        assert!(
            Outbox::load(&dir).unwrap().entries().is_empty(),
            "never passed on"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_old_switches_line_is_replaced_by_mine() {
        // A device forgotten with `clipd forget` keeps its old switches line;
        // introduced again, it becomes my device with both switches on.
        let dir = scratch("intro-stale");
        pair(&dir, 1, "M", DeviceTrust::mine());
        config::Trust::update(&dir, |t| {
            t.set(id(3), DeviceTrust::others());
            ((), true)
        })
        .unwrap();
        receive(&dir, id(9), id(1), &[intro(3, "Tablet")]).unwrap();
        assert_eq!(trust(&dir, 3), DeviceTrust::mine());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_received_forget_drops_and_marks_the_device() {
        let dir = scratch("forget-in");
        pair(&dir, 1, "M", DeviceTrust::mine());
        pair(&dir, 2, "M2", DeviceTrust::mine());
        pair(&dir, 3, "Stolen", DeviceTrust::mine());
        Outbox::update(&dir, |o| {
            o.push(id(3), intro(2, "M2"));
            o.push(id(2), intro(3, "Stolen"));
            ((), true)
        })
        .unwrap();
        let got = receive(&dir, id(9), id(1), &[forget(3), forget(9), forget(1)]).unwrap();
        assert_eq!(
            got,
            vec![Applied::Forgot {
                id: id(3),
                name: Some("Stolen".into())
            }]
        );
        assert!(!paired(&dir, 3) && forgotten(&dir, 3));
        assert!(paired(&dir, 1) && paired(&dir, 2), "not the sender, not me");
        let text = fs::read_to_string(dir.join("trust")).unwrap();
        assert!(!text.contains(&format!("{} owner=", id(3))), "{text}");
        assert!(Outbox::load(&dir).unwrap().entries().is_empty());
        // Again (the sender did not see our ok): harmless.
        receive(&dir, id(9), id(1), &[forget(3)]).unwrap();
        assert!(!paired(&dir, 3) && forgotten(&dir, 3));
        // A forget beats a later introduction.
        assert!(
            receive(&dir, id(9), id(1), &[intro(3, "Stolen")])
                .unwrap()
                .is_empty()
        );
        assert!(!paired(&dir, 3));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn introduce_queues_both_ways_for_my_devices_only() {
        let dir = scratch("introduce");
        pair(&dir, 1, "B", DeviceTrust::mine());
        pair(&dir, 2, "C", DeviceTrust::mine());
        pair(&dir, 3, "Friend", DeviceTrust::others());
        pair(&dir, 4, "Unasked", DeviceTrust::unasked());
        pair(&dir, 5, "New", DeviceTrust::mine());
        assert_eq!(introduce(&dir, id(5)).unwrap(), 2);
        let o = Outbox::load(&dir).unwrap();
        assert_eq!(
            o.entries(),
            &[
                (id(1), intro(5, "New")),
                (id(5), intro(1, "B")),
                (id(2), intro(5, "New")),
                (id(5), intro(2, "C")),
            ]
        );
        // Only my device can be introduced.
        for n in [3, 4, 7] {
            assert!(introduce(&dir, id(n)).is_err(), "{n}");
        }
        assert_eq!(Outbox::load(&dir).unwrap(), o, "nothing queued");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn forget_everywhere_forgets_here_and_queues_for_my_devices() {
        let dir = scratch("forget-out");
        pair(&dir, 1, "B", DeviceTrust::mine());
        pair(&dir, 2, "C", DeviceTrust::mine());
        pair(&dir, 3, "Friend", DeviceTrust::others());
        pair(&dir, 5, "Stolen", DeviceTrust::mine());
        introduce(&dir, id(5)).unwrap();
        assert_eq!(forget_everywhere(&dir, id(5)).unwrap(), 2);
        assert!(!paired(&dir, 5) && forgotten(&dir, 5));
        assert_eq!(
            Outbox::load(&dir).unwrap().entries(),
            &[(id(1), forget(5)), (id(2), forget(5))],
            "introductions of it and to it dropped, friends not told"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Fix I-1: forgotten everywhere while B was offline, then paired again
    /// on purpose and introduced: the stale forget must not reach B first.
    #[test]
    fn a_new_introduction_cancels_a_queued_forget_of_the_same_device() {
        let dir = scratch("reintroduce");
        pair(&dir, 1, "B", DeviceTrust::mine());
        pair(&dir, 5, "N", DeviceTrust::mine());
        assert_eq!(forget_everywhere(&dir, id(5)).unwrap(), 1);
        assert_eq!(Outbox::load(&dir).unwrap().entries(), &[(id(1), forget(5))]);
        // A deliberate new pairing (it passes "my device" again).
        config::Trust::update(&dir, |t| {
            t.clear_forgotten(&id(5));
            ((), true)
        })
        .unwrap();
        pair(&dir, 5, "N", DeviceTrust::mine());
        assert_eq!(introduce(&dir, id(5)).unwrap(), 1);
        assert_eq!(
            Outbox::load(&dir).unwrap().entries(),
            &[(id(1), intro(5, "N")), (id(5), intro(1, "B"))],
            "no forget of it left"
        );
        let _ = fs::remove_dir_all(&dir);
    }

    /// Ruling (a): `clipd forget <name>` marks every device it removed.
    #[test]
    fn forget_by_name_marks_every_removed_device() {
        let dir = scratch("by-name");
        pair(&dir, 1, "Phone", DeviceTrust::mine());
        pair(&dir, 2, "phone", DeviceTrust::others());
        pair(&dir, 3, "Laptop", DeviceTrust::mine());
        Outbox::update(&dir, |o| {
            o.push(id(3), intro(1, "Phone"));
            ((), true)
        })
        .unwrap();
        assert_eq!(forget_by_name(&dir, "PHONE").unwrap(), 2);
        for n in [1, 2] {
            assert!(!paired(&dir, n) && forgotten(&dir, n), "{n}");
        }
        assert!(paired(&dir, 3) && !forgotten(&dir, 3));
        assert!(Outbox::load(&dir).unwrap().entries().is_empty());
        assert_eq!(forget_by_name(&dir, "nobody").unwrap(), 0);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn the_next_batch_drops_what_may_no_longer_go() {
        let dir = scratch("batch");
        pair(&dir, 1, "B", DeviceTrust::mine());
        pair(&dir, 2, "C", DeviceTrust::mine());
        pair(&dir, 5, "New", DeviceTrust::mine());
        introduce(&dir, id(5)).unwrap();
        assert_eq!(next_batch(&dir, &id(1)).unwrap(), vec![intro(5, "New")]);
        // New is someone else's now: its introductions are dropped.
        config::Trust::update(&dir, |t| {
            t.set(id(5), DeviceTrust::others());
            ((), true)
        })
        .unwrap();
        assert!(next_batch(&dir, &id(1)).unwrap().is_empty());
        assert!(
            next_batch(&dir, &id(5)).unwrap().is_empty(),
            "kept, not sent"
        );
        assert_eq!(Outbox::load(&dir).unwrap().entries().len(), 2);
        // C is no longer paired (plain forget): its messages go.
        config::Paired::update(&dir, |l| ((), l.remove(&id(2).to_string()) > 0)).unwrap();
        assert!(next_batch(&dir, &id(2)).unwrap().is_empty());
        let o = Outbox::load(&dir).unwrap();
        assert!(o.entries().iter().all(|(to, _)| *to == id(5)), "{o:?}");
        let _ = fs::remove_dir_all(&dir);
    }
}
