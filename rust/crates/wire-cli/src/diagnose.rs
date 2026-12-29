//! `/diagnose` and the search for a newer version.
use std::path::Path;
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
    say!("client: wire {}; {}", env!("CARGO_PKG_VERSION"), system());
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

/// Installed by pacman or the like, which then also brings the updates. /usr/local belongs to the user.
fn from_a_package(program: &Path) -> bool {
    cfg!(unix) && program.starts_with("/usr") && !program.starts_with("/usr/local")
}

fn this_program() -> Result<std::path::PathBuf> {
    Ok(std::env::current_exe()?.canonicalize()?)
}

/// `quiet` says something only when there is a newer version.
pub fn check_for_update(quiet: bool) {
    let current = env!("CARGO_PKG_VERSION");
    match newest_version() {
        Ok(newest) if update::is_newer(&newest, current) => {
            let packaged = this_program().is_ok_and(|program| from_a_package(&program));
            let how = if packaged { "It comes with your system's updates." } else { "Type /update to install it." };
            say!("update available: {current} -> {newest}. {how}");
        }
        Ok(_) if !quiet => say!("Wire is up to date ({current})"),
        Err(error) if !quiet => say!("update check unavailable: {error}"),
        _ => {}
    }
}

fn get(address: &str, limit: u64, longest: Duration) -> Result<Vec<u8>> {
    let problem = |error: ureq::Error| Error::Media(error.to_string());
    let provider = Arc::new(rustls::crypto::aws_lc_rs::default_provider());
    let tls = ureq::tls::TlsConfig::builder().unversioned_rustls_crypto_provider(provider).build();
    let agent = ureq::Agent::config_builder().https_only(true).timeout_global(Some(longest)).tls_config(tls).build();
    let request = ureq::Agent::new_with_config(agent)
        .get(address)
        .header("User-Agent", "Wire-Updater")
        .header("Accept", "application/vnd.github.raw+json, */*")
        .header("Cache-Control", "no-cache");
    request.call().map_err(problem)?.body_mut().with_config().limit(limit).read_to_vec().map_err(problem)
}

fn newest_version() -> Result<String> {
    update::newest(&serde_json::from_slice(&get(update::MANIFEST, 64 << 10, Duration::from_secs(10))?)?)
}

const PROGRAM: &str = if cfg!(windows) { "wire-windows-x86_64.exe" } else { "wire-linux-x86_64" };

/// `/update`. The newest version, if there is one, takes the place of this program and starts the next time.
pub fn install_update() -> Result<()> {
    let program = this_program()?;
    if from_a_package(&program) {
        say!("This Wire was installed as a package, so your system updates it. On Arch: sudo pacman -Syu");
        return Ok(());
    }
    let current = env!("CARGO_PKG_VERSION");
    let newest = newest_version()?;
    if !update::is_newer(&newest, current) {
        say!("Wire is up to date ({current})");
        return Ok(());
    }
    if !cfg!(target_arch = "x86_64") {
        return Err(Error::Invalid("there is no program to download for this computer; build it yourself"));
    }
    say!("getting Wire {newest}...");
    let text = |name: &str| -> Result<String> {
        let data = get(&update::address(&newest, name), 64 << 10, Duration::from_secs(30))?;
        String::from_utf8(data).map_err(|_| Error::Invalid("the update cannot be read"))
    };
    let files = update::Files::signed(&text("SHA256SUMS")?, &text("SHA256SUMS.sig")?, &newest)?;
    let data = get(&update::address(&newest, PROGRAM), 256 << 20, Duration::from_secs(900))?;
    files.check(PROGRAM, &data)?;
    replace(&program, &data, &format!("wire {newest}"))?;
    say!("Wire {newest} is installed. Close Wire and start it again to use it.");
    Ok(())
}

/// The old program stays until the new one has shown that it starts here.
fn replace(program: &Path, data: &[u8], says: &str) -> Result<()> {
    let folder = program.parent().ok_or(Error::Invalid("this program has no folder"))?;
    let name = format!("wire.new-{}{}", std::process::id(), std::env::consts::EXE_SUFFIX);
    let new = folder.join(name);
    let tried = (|| {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o755);
        std::io::Write::write_all(&mut options.open(&new)?, data)?;
        let output = std::process::Command::new(&new).arg("--version").output()?;
        if !output.status.success() || String::from_utf8_lossy(&output.stdout).trim() != says {
            return Err(Error::Invalid("the new version does not start on this system; the old one stays"));
        }
        if cfg!(windows) {
            // A running program cannot be replaced there, but it can be renamed. The installer clears it away later.
            let old = folder.join(format!("wire.old-{}.exe", std::process::id()));
            std::fs::rename(program, &old)?;
            if let Err(error) = std::fs::rename(&new, program) {
                std::fs::rename(&old, program)?;
                return Err(error.into());
            }
        } else {
            std::fs::rename(&new, program)?;
        }
        Ok(())
    })();
    if tried.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    tried
}

/// In the background, so that nobody waits for GitHub. WIRE_NO_UPDATE_CHECK turns it off.
pub fn look_for_update() {
    if std::env::var_os("WIRE_NO_UPDATE_CHECK").is_none() {
        std::thread::spawn(|| check_for_update(true));
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn files_of_a_package_manager_are_not_touched() {
        assert!(from_a_package(Path::new("/usr/bin/wire")));
        for own in ["/home/kai/.local/bin/wire", "/usr/local/bin/wire", "/opt/wire"] {
            assert!(!from_a_package(Path::new(own)), "{own}");
        }
    }

    #[test]
    fn a_program_is_only_replaced_by_one_that_starts() {
        let folder = tempfile::tempdir().unwrap();
        let program = folder.path().join("wire");
        std::fs::write(&program, "old").unwrap();
        let script = |says: &str| format!("#!/bin/sh\necho '{says}'\n").into_bytes();
        for bad in [script("wire 2.0.1"), b"nonsense".to_vec(), b"#!/bin/sh\nexit 1\n".to_vec()] {
            assert!(replace(&program, &bad, "wire 2.0.2").is_err());
            assert_eq!(std::fs::read(&program).unwrap(), b"old");
        }
        replace(&program, &script("wire 2.0.2"), "wire 2.0.2").unwrap();
        assert_eq!(std::fs::read(&program).unwrap(), script("wire 2.0.2"));
        assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 1, "nothing is left");
    }
}
