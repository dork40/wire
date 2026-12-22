//! `/diagnose` and the search for a newer version.
use std::sync::Arc;
use std::time::Duration;

use wire_core::store::DataDir;
use wire_core::{Error, Result, update};
use wire_media::{codec, desktop};
use wire_p2p::client::Client;
use wire_p2p::network::kinds_of_addresses;
use wire_voice::device;

use crate::share;

/// What works on this computer, without anything secret.
pub async fn diagnose(client: Option<&Client>, network: bool) -> Result<()> {
    let (engine, sound, displays, cameras) = tokio::task::spawn_blocking(|| {
        (desktop::engine(), device::list(), share::sources().1, desktop::cameras().len())
    })
    .await
    .map_err(|_| Error::Invalid("internal error"))?;
    say!("WIRE DIAGNOSTICS");
    say!("client: wire-rs {}; {}", env!("CARGO_PKG_VERSION"), system());
    let servers = match client {
        Some(client) => client.ice_servers().await?,
        None => None,
    };
    say!("directory: {}", if servers.is_some() { "connected and authenticated" } else { "not connected" });
    let engine = match engine {
        Ok(name) => name,
        Err(problem) if codec::present() => format!("processor, OpenH264 ({problem})"),
        Err(problem) => format!("processor, OpenH264 not fetched yet ({problem})"),
    };
    say!("media: H.264; encoder: {engine}; displays: {displays}; cameras: {cameras}");
    let sound = match sound {
        Ok(list) => format!("{} microphone(s), {} speaker device(s)", list.microphones.len(), list.speakers.len()),
        Err(problem) => format!("unavailable ({problem})"),
    };
    let turn = servers.as_ref().is_some_and(|servers| servers.turn.is_some());
    say!("audio: {sound}; TURN relay: {}", if turn { "configured" } else { "not configured (direct/STUN only)" });
    say!("data: {}", DataDir::default_path()?.display());
    if network {
        let servers = servers.ok_or(Error::Invalid("sign in first"))?;
        say!("testing ICE/STUN/TURN; this can take several seconds...");
        let kinds = kinds_of_addresses(&servers).await?;
        let reachable = kinds.contains(&"relay");
        let state = match (turn, reachable) {
            (_, true) => "reachable",
            (true, false) => "configured but unreachable",
            _ => "not configured",
        };
        say!("network candidates: {}; TURN: {state}", kinds.join(", "));
        if turn && !reachable {
            say!(
                "TURN fix: forward UDP and TCP 3478 plus UDP 49160-49200 to the TURN server, then run /diagnose network again."
            );
        } else if reachable {
            say!("TURN relay candidate verified; restrictive-network calls and shares can use the encrypted relay.");
        }
    }
    Ok(())
}

fn system() -> String {
    let release = std::fs::read_to_string("/etc/os-release").unwrap_or_default();
    let name = release.lines().find_map(|line| line.strip_prefix("PRETTY_NAME="));
    let kernel = std::fs::read_to_string("/proc/sys/kernel/osrelease").unwrap_or_default();
    let name = name.unwrap_or(std::env::consts::OS).trim_matches('"').to_owned();
    if kernel.is_empty() { name } else { format!("{name}, kernel {}", kernel.trim()) }
}

/// `quiet` says something only when there is a newer version.
pub fn check_for_update(quiet: bool) {
    let current = env!("CARGO_PKG_VERSION");
    match newest_version() {
        Ok(newest) if update::is_newer(&newest, current) => {
            say!("update available: {current} -> {newest}. Re-run the Wire install command.");
        }
        Ok(_) if !quiet => say!("Wire is up to date ({current})"),
        Err(error) if !quiet => say!("update check unavailable: {error}"),
        _ => {}
    }
}

fn newest_version() -> Result<String> {
    let problem = |error: ureq::Error| Error::Media(error.to_string());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider).build();
    let agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(10))).tls_config(tls).build();
    let request = ureq::Agent::new_with_config(agent)
        .get(update::MANIFEST)
        .header("User-Agent", "Wire-Updater")
        .header("Accept", "application/vnd.github.raw+json")
        .header("Cache-Control", "no-cache");
    let mut answer = request.call().map_err(problem)?;
    let text = answer.body_mut().with_config().limit(64 << 10).read_to_string().map_err(problem)?;
    update::newest(&serde_json::from_str(&text)?)
}

/// In the background, so that nobody waits for GitHub. WIRE_NO_UPDATE_CHECK turns it off.
pub fn look_for_update() {
    if std::env::var_os("WIRE_NO_UPDATE_CHECK").is_none() {
        std::thread::spawn(|| check_for_update(true));
    }
}
