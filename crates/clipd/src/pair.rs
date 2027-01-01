//! `clipd pair`: shows a 6-digit code and waits; `clipd pair <code>` joins.
//!
//! Both run the shared engine in pairing-only mode (no clipboard), so the CLI
//! and the tray app pair through the same code path (`core_app::pair`).

use std::io::{IsTerminal, Write};
use std::time::Duration;

use anyhow::{anyhow, bail};
use core_app::engine::{self, EngineHandle, Options, Phase, Status};
use core_app::pair::JoinTarget;
use core_app::{config, printable};
use core_crypto::pairing::is_pin;
use core_net::Paired;
use iroh::EndpointId;
use tokio::sync::watch;

fn start() -> anyhow::Result<(EngineHandle, watch::Receiver<Status>)> {
    let dir = config::dir()?;
    // Same lock as sync: two running copies would fight over the device key.
    engine::start(dir, Options::pairing_only())
}

/// Waits (bounded) until the relay network answers, as `clipd pair` did before
/// the engine: the connection code only works across networks once online.
async fn online(status: &mut watch::Receiver<Status>) -> anyhow::Result<()> {
    let wait = async {
        loop {
            match &status.borrow_and_update().phase {
                Phase::Online => return Ok(()),
                Phase::Failed(e) => return Err(anyhow!("{e}")),
                Phase::Stopped => return Err(anyhow!("omnihand stopped")),
                _ => {}
            }
            if status.changed().await.is_err() {
                return Err(anyhow!("omnihand stopped"));
            }
        }
    };
    match tokio::time::timeout(Duration::from_secs(30), wait).await {
        Ok(r) => r,
        Err(_) => {
            eprintln!(
                "the relay network is not reachable - only a device on this network can pair"
            );
            Ok(())
        }
    }
}

/// Whose device the new one is, as given on the command line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Owner {
    /// `--mine`
    Mine,
    /// `--others`
    Others,
    /// No flag: ask.
    Ask,
}

/// Reads one `m`/`o` answer; `None` on end of input.
fn read_answer(name: &str) -> anyhow::Result<Option<bool>> {
    let stdin = std::io::stdin();
    loop {
        let mut out = std::io::stdout().lock();
        write!(out, "Is {name} your device or someone else's? [m/o] ")?;
        out.flush()?;
        drop(out);
        let mut line = String::new();
        if stdin.read_line(&mut line)? == 0 {
            return Ok(None);
        }
        match line.trim().to_ascii_lowercase().as_str() {
            "m" | "mine" => return Ok(Some(true)),
            "o" | "others" => return Ok(Some(false)),
            _ => {}
        }
    }
}

/// Saves the answer to "whose device is it?" for a device just paired. Without
/// a flag and without a terminal the device stays unasked (private) and can be
/// answered later in the app.
fn answer(handle: &EngineHandle, peer: &Paired, owner: Owner) -> anyhow::Result<()> {
    let name = printable(&peer.name);
    let mine = match owner {
        Owner::Mine => true,
        Owner::Others => false,
        Owner::Ask if std::io::stdin().is_terminal() => match read_answer(&name)? {
            Some(m) => m,
            None => return unanswered(&name),
        },
        Owner::Ask => return unanswered(&name),
    };
    handle.answer_owner(peer.id, mine)?;
    let what = if mine {
        "your device"
    } else {
        "someone else's device - it gets nothing automatically"
    };
    writeln!(std::io::stdout(), "{name} is saved as {what}")?;
    Ok(())
}

fn unanswered(name: &str) -> anyhow::Result<()> {
    writeln!(
        std::io::stdout(),
        "{name} stays private (nothing is copied to it automatically) until you say whose device it is - \
         pair again with  --mine  or  --others , or answer in the app"
    )?;
    Ok(())
}

fn paired(peer: &Paired) -> anyhow::Result<()> {
    writeln!(
        std::io::stdout(),
        "paired with {} - now run  clipd sync  on both devices",
        printable(&peer.name)
    )?;
    Ok(())
}

/// Ends the engine and returns `result`, or the engine's own error.
async fn finish<T>(handle: EngineHandle, result: anyhow::Result<T>) -> anyhow::Result<T> {
    let stopped = handle.stop().await;
    let value = result?;
    stopped.map_err(|e| anyhow!("{e}"))?;
    Ok(value)
}

/// Shows a code and waits for another device to type it.
pub async fn host(owner: Owner) -> anyhow::Result<()> {
    let (handle, mut status) = start()?;
    let result = async {
        online(&mut status).await?;
        let pairing = handle.pair_host().await?;
        let pin = &pairing.pin;
        let mut out = std::io::stdout().lock();
        writeln!(out, "pairing code: {} {}", &pin[..3], &pin[3..])?;
        writeln!(out, "on the other device run:  clipd pair {pin}")?;
        writeln!(
            out,
            "(not on the same network? run:  clipd pair {} {pin})",
            pairing.code
        )?;
        drop(out);
        eprintln!("waiting up to 5 minutes...");
        let peer = pairing
            .result
            .await
            .map_err(|_| anyhow!("omnihand stopped"))?
            .map_err(|e| {
                if format!("{e:#}").contains("too many failed attempts") {
                    anyhow!("too many failed attempts - run  clipd pair  again for a new code")
                } else {
                    e
                }
            })?;
        paired(&peer)?;
        answer(&handle, &peer, owner)
    }
    .await;
    finish(handle, result).await
}

/// Types a code shown on another device. `code` = its connection code if given,
/// else the device is searched for on the local network.
pub async fn join(code: Option<EndpointId>, pin: &str, owner: Owner) -> anyhow::Result<()> {
    if !is_pin(pin) {
        bail!("the pairing code is 6 digits, e.g.  clipd pair 482913");
    }
    let (handle, mut status) = start()?;
    let result = async {
        let target = match code {
            Some(id) => {
                online(&mut status).await?;
                JoinTarget::Device(id)
            }
            None => JoinTarget::Search,
        };
        let peer = handle.pair_join(target, pin).await.map_err(|e| {
            let msg = format!("{e:#}");
            if msg.contains("no waiting device found") {
                anyhow!(
                    "no waiting device found on this network - make sure  clipd pair  runs on the \
                     other device, or use  clipd pair <connection-code> {pin}"
                )
            } else if msg.contains("cannot listen on the local network") {
                anyhow!("{msg} - use  clipd pair <connection-code> {pin}")
            } else {
                e
            }
        })?;
        paired(&peer)?;
        answer(&handle, &peer, owner)
    }
    .await;
    finish(handle, result).await
}
