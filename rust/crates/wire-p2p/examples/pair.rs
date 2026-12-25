//! One side of a connection, for debugging paths: `pair offer <folder>` and `pair answer <folder>` exchange
//! their descriptions through files. RUST_LOG=str0m=debug,is=debug shows what ICE does.
use std::path::{Path, PathBuf};
use std::time::Duration;

use wire_core::{Error, Result};
use wire_p2p::link;
use wire_p2p::network::IceServers;

async fn read(path: PathBuf) -> String {
    loop {
        if let Ok(text) = std::fs::read_to_string(&path) {
            return text;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn write(path: PathBuf, text: &str) -> Result<()> {
    let temporary = path.with_extension("part");
    std::fs::write(&temporary, text)?;
    Ok(std::fs::rename(temporary, path)?)
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt().with_env_filter(tracing_subscriber::EnvFilter::from_default_env()).init();
    let words: Vec<String> = std::env::args().collect();
    let (Some(side), Some(folder)) = (words.get(1), words.get(2).map(Path::new)) else {
        return Err(Error::Invalid("use: pair offer|answer <folder>"));
    };
    let servers = IceServers::from_environment(None);
    let connecting = if side == "offer" {
        let (pending, offer) = link::offer(&servers).await?;
        write(folder.join("offer"), &offer)?;
        pending.accept(&read(folder.join("answer")).await)?
    } else {
        let (connecting, answer) = link::answer(&read(folder.join("offer")).await, &servers).await?;
        write(folder.join("answer"), &answer)?;
        connecting
    };
    let mut link = connecting.open(Duration::from_secs(20)).await?;
    link.sender.send(side.clone().into_bytes()).await.map_err(|_| Error::Closed)?;
    let greeting = link.receiver.recv().await.ok_or(Error::Closed)?;
    println!("{side}: connected to {:?}, relayed: {}", String::from_utf8_lossy(&greeting), link.relayed);
    tokio::time::sleep(Duration::from_millis(500)).await;
    Ok(())
}
