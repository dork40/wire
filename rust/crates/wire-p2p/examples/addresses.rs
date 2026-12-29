//! Prints the addresses a connection would offer, with the STUN and TURN settings of the environment.
use wire_p2p::link;
use wire_p2p::network::IceServers;

#[tokio::main]
async fn main() -> wire_core::Result<()> {
    let start = std::time::Instant::now();
    let (_pending, sdp) = link::offer(&IceServers::from_environment(None)).await?;
    sdp.lines().filter(|line| line.starts_with("a=candidate")).for_each(|line| println!("{line}"));
    println!("after {} ms", start.elapsed().as_millis());
    Ok(())
}
