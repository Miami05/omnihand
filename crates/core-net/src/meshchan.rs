//! Mesh channel: a device tells another paired device about changes in the
//! user's own set of devices ("meet this new device", "drop that one").
//!
//! It has its own protocol name on purpose: v0.2.0 devices fail a whole clip
//! session on a frame kind they do not know, so these messages must never
//! travel on [`crate::CLIP_ALPN`]. A device without this protocol simply
//! cannot be reached on it, which the sender sees as an error.
//!
//! One connection carries one batch: the sender writes one frame per message
//! and finishes its stream; the receiver answers `ok` and the sender closes.
//! Frames: `i<id> <name>` (introduce) and `f<id>` (forget).

use std::str::FromStr;

use anyhow::{Context, anyhow, bail};
use iroh::EndpointId;
use iroh::endpoint::VarInt;
use tokio::time::timeout;

use crate::clipchan::{RefusedByPeer, closed_as_refused};
use crate::frame;
use crate::node::{Accepted, CLOSE_ERROR, CLOSE_OK, CLOSE_REFUSED, Node};
use crate::pairchan::{PAIR_TIMEOUT, clean_name};

/// Application protocol identifier for the mesh channel.
pub const MESH_ALPN: &[u8] = b"omnihand/mesh/1";

/// Most messages accepted on one connection.
const MAX_MESSAGES: usize = 64;

const KIND_INTRODUCE: char = 'i';
const KIND_FORGET: char = 'f';
const OK: &str = "ok";

/// One message about the user's set of devices.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MeshMsg {
    /// "I paired with this device": the name it gave itself.
    Introduce { id: EndpointId, name: String },
    /// "I forgot this device."
    Forget { id: EndpointId },
}

impl MeshMsg {
    fn encode(&self) -> String {
        match self {
            MeshMsg::Introduce { id, name } => format!("{KIND_INTRODUCE}{id} {name}"),
            MeshMsg::Forget { id } => format!("{KIND_FORGET}{id}"),
        }
    }

    fn parse(frame: &str) -> anyhow::Result<MeshMsg> {
        let mut chars = frame.chars();
        let kind = chars.next();
        let rest = chars.as_str();
        match kind {
            Some(KIND_INTRODUCE) => {
                let (id, name) = rest.split_once(' ').unwrap_or((rest, ""));
                Ok(MeshMsg::Introduce {
                    id: parse_id(id)?,
                    name: clean_name(name),
                })
            }
            Some(KIND_FORGET) => Ok(MeshMsg::Forget {
                id: parse_id(rest)?,
            }),
            _ => bail!("peer sent a mesh message of unknown kind"),
        }
    }
}

fn parse_id(text: &str) -> anyhow::Result<EndpointId> {
    EndpointId::from_str(text).map_err(|_| anyhow!("peer sent a bad device key"))
}

impl Node {
    /// Sends `msgs` to the paired device `to` on one connection and waits for
    /// its `ok` (bounded by [`PAIR_TIMEOUT`]). A device that does not know us
    /// any more fails with [`crate::is_refusal`]; one without the mesh channel
    /// (an older version) fails with a plain error.
    pub async fn send_mesh(&self, to: EndpointId, msgs: &[MeshMsg]) -> anyhow::Result<()> {
        if msgs.len() > MAX_MESSAGES {
            bail!("too many mesh messages in one batch (max {MAX_MESSAGES})");
        }
        timeout(PAIR_TIMEOUT, async {
            let conn = self
                .ep
                .connect(to, MESH_ALPN)
                .await
                .context("could not reach the other device")?;
            let exchange = async {
                let (mut send, mut recv) = conn.open_bi().await.context("could not open stream")?;
                for msg in msgs {
                    send.write_all(&frame::encode(&msg.encode())?)
                        .await
                        .context("connection lost while sending")?;
                }
                send.finish().context("could not finish stream")?;
                match frame::read_frame(&mut recv).await? {
                    Some(a) if a == OK => anyhow::Ok(()),
                    _ => bail!("the other device did not confirm"),
                }
            };
            let result = exchange.await;
            let result = match result {
                Err(_) if closed_as_refused(&conn) => Err(anyhow::Error::new(RefusedByPeer)),
                other => other,
            };
            conn.close(VarInt::from_u32(CLOSE_OK), b"done");
            result
        })
        .await
        .map_err(|_| anyhow!("sending to the other device timed out after {PAIR_TIMEOUT:?}"))?
    }
}

impl Accepted {
    /// Reads the batch of mesh messages on this connection (bounded by
    /// [`PAIR_TIMEOUT`]) and answers `ok`. Only from a device for which
    /// `allowed` returns true: others are closed as not paired, like a clip
    /// connection. At most 64 messages; names are cleaned.
    pub async fn mesh_msgs(
        self,
        allowed: impl Fn(&EndpointId) -> bool,
    ) -> anyhow::Result<(EndpointId, Vec<MeshMsg>)> {
        let mut got = Vec::new();
        let peer = self
            .mesh_msgs_then(allowed, |_, msgs| {
                got = msgs;
                Ok(())
            })
            .await?;
        Ok((peer, got))
    }

    /// Like [`Accepted::mesh_msgs`], but hands the batch to `apply` first and
    /// answers `ok` only once it succeeded: a sender that saw `ok` knows the
    /// messages took effect (and were saved, if `apply` saves them). If
    /// `apply` fails, the sender sees an error and keeps them for later.
    pub async fn mesh_msgs_then(
        self,
        allowed: impl Fn(&EndpointId) -> bool,
        apply: impl FnOnce(EndpointId, Vec<MeshMsg>) -> anyhow::Result<()>,
    ) -> anyhow::Result<EndpointId> {
        let conn = self.conn;
        timeout(PAIR_TIMEOUT, async {
            if conn.alpn() != MESH_ALPN {
                conn.close(VarInt::from_u32(CLOSE_ERROR), b"not the mesh channel");
                bail!("peer did not ask for the mesh channel");
            }
            let peer = conn.remote_id();
            if !allowed(&peer) {
                conn.close(VarInt::from_u32(CLOSE_REFUSED), b"not paired");
                bail!("refused a device that is not paired: {peer}");
            }
            let (mut send, mut recv) = conn.accept_bi().await.context("peer opened no stream")?;
            let mut msgs = Vec::new();
            while let Some(frame) = frame::read_frame(&mut recv).await? {
                if msgs.len() == MAX_MESSAGES {
                    bail!("peer sent too many mesh messages");
                }
                msgs.push(MeshMsg::parse(&frame)?);
            }
            if let Err(e) = apply(peer, msgs) {
                conn.close(VarInt::from_u32(CLOSE_ERROR), b"could not apply");
                return Err(e);
            }
            send.write_all(&frame::encode(OK)?)
                .await
                .context("could not confirm")?;
            let _ = send.finish();
            // The sender closes once it read `ok`; wait so our close does not cut it off.
            let _ = timeout(std::time::Duration::from_secs(5), conn.closed()).await;
            anyhow::Ok(peer)
        })
        .await
        .map_err(|_| anyhow!("mesh exchange timed out after {PAIR_TIMEOUT:?}"))?
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use iroh::{EndpointId, SecretKey};

    use super::*;
    use crate::Node;
    use crate::clipchan::is_refusal;

    const LIMIT: Duration = Duration::from_secs(20);

    fn id(n: u8) -> EndpointId {
        SecretKey::from_bytes(&[n; 32]).public()
    }

    async fn pair_of_nodes() -> (Node, Node) {
        let a = Node::bind(false).await.unwrap();
        let b = Node::bind(false).await.unwrap();
        a.add_addr(b.addr());
        b.add_addr(a.addr());
        (a, b)
    }

    #[tokio::test]
    async fn mesh_messages_round_trip() {
        let (a, b) = pair_of_nodes().await;
        let msgs = vec![
            MeshMsg::Introduce {
                id: id(5),
                name: "Tablet".into(),
            },
            MeshMsg::Forget { id: id(6) },
        ];
        let a_id = a.endpoint_id();
        let b_id = b.endpoint_id();
        let sent = msgs.clone();
        let sender = tokio::spawn(async move { a.send_mesh(b_id, &sent).await });
        let pending = tokio::time::timeout(LIMIT, b.accept())
            .await
            .unwrap()
            .unwrap();
        let accepted = pending.accept().await.unwrap();
        assert_eq!(accepted.alpn(), MESH_ALPN);
        let (from, got) = accepted.mesh_msgs(|_| true).await.unwrap();
        assert_eq!(from, a_id);
        assert_eq!(got, msgs);
        sender.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn mesh_from_an_unknown_device_is_refused() {
        let (a, b) = pair_of_nodes().await;
        let b_id = b.endpoint_id();
        let sender =
            tokio::spawn(async move { a.send_mesh(b_id, &[MeshMsg::Forget { id: id(6) }]).await });
        let pending = tokio::time::timeout(LIMIT, b.accept())
            .await
            .unwrap()
            .unwrap();
        let accepted = pending.accept().await.unwrap();
        assert!(accepted.mesh_msgs(|_| false).await.is_err());
        let err = sender.await.unwrap().unwrap_err();
        assert!(is_refusal(&err), "refused, not {err:#}");
    }

    #[tokio::test]
    async fn a_peer_without_mesh_fails_cleanly() {
        // A device from before the mesh channel does not offer its ALPN.
        let a = Node::bind(false).await.unwrap();
        let b = Node::bind_with_alpns(None, false, vec![crate::node::ALPN.to_vec()])
            .await
            .unwrap();
        a.add_addr(b.addr());
        let b_id = b.endpoint_id();
        // Like a real peer, B runs an accept loop (it never sees the mesh
        // connection: the handshake fails on the protocol mismatch).
        let accept_loop = tokio::spawn(async move { while b.accept().await.is_some() {} });
        let started = std::time::Instant::now();
        let r = tokio::time::timeout(
            Duration::from_secs(5),
            a.send_mesh(b_id, &[MeshMsg::Forget { id: id(6) }]),
        )
        .await
        .expect("a protocol mismatch must fail fast");
        assert!(r.is_err());
        eprintln!("mismatch failed after {:?}", started.elapsed());
        accept_loop.abort();
    }

    #[tokio::test]
    async fn a_batch_that_cannot_be_applied_is_not_confirmed() {
        let (a, b) = pair_of_nodes().await;
        let b_id = b.endpoint_id();
        let sender =
            tokio::spawn(async move { a.send_mesh(b_id, &[MeshMsg::Forget { id: id(6) }]).await });
        let pending = tokio::time::timeout(LIMIT, b.accept())
            .await
            .unwrap()
            .unwrap();
        let accepted = pending.accept().await.unwrap();
        let r = accepted
            .mesh_msgs_then(|_| true, |_, _| Err(anyhow!("disk full")))
            .await;
        assert!(r.is_err());
        let err = sender.await.unwrap().unwrap_err();
        assert!(!is_refusal(&err), "an error, not a refusal: {err:#}");
    }

    #[tokio::test]
    async fn too_many_messages_are_rejected_locally() {
        let a = Node::bind(false).await.unwrap();
        let msgs = vec![MeshMsg::Forget { id: id(6) }; MAX_MESSAGES + 1];
        let err = a.send_mesh(id(7), &msgs).await.unwrap_err();
        assert!(err.to_string().contains("too many"), "{err:#}");
    }
}
