//! The transport without any video: made-up H.264 pictures between two connections on this computer.
use std::time::Duration;

use tokio::time::timeout;
use wire_media::transport::{self, Incoming, Outgoing, Request};
use wire_media::video::Encoded;
use wire_p2p::network::IceServers;

const LIMIT: Duration = Duration::from_secs(20);

/// Parameter sets and a slice, or only a slice. The transport looks no further than the first byte of each unit.
fn picture(number: u32, keyframe: bool, size: usize) -> Encoded {
    let unit = |kind: u8, body: &[u8]| [&[0, 0, 0, 1, kind][..], body].concat();
    let mut body = vec![0xaa; size];
    body[..4].copy_from_slice(&(number | 0x0101_0101).to_be_bytes());
    let data = if keyframe {
        [unit(0x67, &[0x64, 0, 0x2a, 0xac]), unit(0x68, &[0xee, 0x3c, 0x80]), unit(0x65, &body)].concat()
    } else {
        unit(0x41, &body)
    };
    Encoded { data, keyframe, taken: i64::from(number) * 16_667 }
}

async fn pair() -> (Outgoing, Incoming) {
    let servers = IceServers::default();
    let (pending, offer) = transport::offer(&servers, 20_000_000, false).await.unwrap();
    let (incoming, answer) = transport::answer(&offer, &servers).await.unwrap();
    let mut outgoing = pending.accept(&answer).unwrap();
    assert_eq!(timeout(LIMIT, outgoing.requests.recv()).await.unwrap(), Some(Request::Connected));
    (outgoing, incoming)
}

#[tokio::test]
async fn pictures_arrive_whole_and_in_order_and_the_end_is_noticed() {
    let (outgoing, mut incoming) = pair().await;
    let sender = tokio::spawn(async move {
        for number in 0..120 {
            outgoing.pictures.send(picture(number, number == 0, 40_000)).await.unwrap();
            tokio::time::sleep(Duration::from_millis(16)).await;
        }
    });
    let mut last = None;
    let mut count = 0;
    while let Some(received) = timeout(LIMIT, incoming.pictures.recv()).await.expect("the end was not noticed") {
        assert!(received.data.len() >= 40_000);
        assert!(last.is_none_or(|last| received.taken > last));
        assert_eq!(received.keyframe, count == 0);
        last = Some(received.taken);
        count += 1;
    }
    sender.await.unwrap();
    assert!(count >= 118, "only {count} pictures arrived");
}

#[tokio::test]
async fn a_viewer_without_a_keyframe_asks_for_one() {
    let (mut outgoing, mut incoming) = pair().await;
    while outgoing.requests.try_recv().is_ok() {}
    outgoing.pictures.send(picture(1, false, 1000)).await.unwrap();
    loop {
        match timeout(LIMIT, outgoing.requests.recv()).await.expect("no keyframe was asked for") {
            Some(Request::Keyframe) => break,
            Some(_) => {}
            None => panic!("the connection ended"),
        }
    }
    outgoing.pictures.send(picture(2, true, 1000)).await.unwrap();
    outgoing.pictures.send(picture(3, false, 1000)).await.unwrap();
    assert!(timeout(LIMIT, incoming.pictures.recv()).await.unwrap().unwrap().keyframe, "the first one is a keyframe");
}

#[tokio::test]
async fn closing_the_viewer_ends_the_share() {
    let (mut outgoing, incoming) = pair().await;
    drop(incoming);
    let ended = async { while outgoing.requests.recv().await.is_some() {} };
    timeout(Duration::from_secs(5), ended).await.expect("the sharing side did not notice");
}
