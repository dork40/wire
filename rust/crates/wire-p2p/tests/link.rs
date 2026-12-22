use std::time::Duration;

use wire_core::Error;
use wire_p2p::link::{self, Link};
use wire_p2p::network::IceServers;

const LIMIT: Duration = Duration::from_secs(20);

async fn pair() -> (Link, Link) {
    let (pending, offer) = link::offer(&IceServers::default()).await.unwrap();
    let (answering, answer) = link::answer(&offer, &IceServers::default()).await.unwrap();
    let offering = pending.accept(&answer).unwrap();
    let (a, b) = tokio::join!(offering.open(LIMIT), answering.open(LIMIT));
    (a.unwrap(), b.unwrap())
}

#[tokio::test]
async fn a_large_stream_arrives_complete_and_the_end_is_noticed() {
    let (a, mut b) = pair().await;
    let data: Vec<u8> = (0..5_000_000u32).map(|i| (i % 251) as u8).collect();
    let expected = data.clone();
    tokio::spawn(async move {
        for piece in data.chunks(100_000) {
            a.sender.send(piece.to_vec()).await.unwrap();
        }
        // `a` is dropped here: everything already queued must still arrive.
    });
    let mut got = Vec::new();
    let end = tokio::time::timeout(LIMIT, async {
        while let Some(piece) = b.receiver.recv().await {
            got.extend(piece);
        }
    });
    end.await.expect("the closed connection was not noticed");
    assert_eq!(got.len(), expected.len());
    assert!(got == expected);
}

#[tokio::test]
async fn both_directions_work_at_once() {
    let (mut a, mut b) = pair().await;
    a.sender.send(b"from a".to_vec()).await.unwrap();
    b.sender.send(b"from b".to_vec()).await.unwrap();
    assert_eq!(a.receiver.recv().await.unwrap(), b"from b");
    assert_eq!(b.receiver.recv().await.unwrap(), b"from a");
}

#[tokio::test]
async fn sound_gets_a_channel_of_its_own_next_to_a_large_transfer() {
    let (mut a, mut b) = pair().await;
    assert!(!a.voice.ready() && !b.voice.ready(), "not before both know that the other one can");
    a.voice.open();
    b.voice.open();
    let ready = async {
        while !(a.voice.ready() && b.voice.ready()) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    tokio::time::timeout(LIMIT, ready).await.expect("the channel did not open");
    let sender = a.sender.clone();
    let transfer = tokio::spawn(async move {
        for _ in 0..200 {
            sender.send(vec![7; 100_000]).await.unwrap();
        }
    });
    let mut bytes = 0;
    let mut heard = 0;
    for n in 0..100_u8 {
        a.voice.sender.send(vec![n; 200]).await.unwrap();
        b.voice.sender.send(vec![n; 200]).await.unwrap();
        let end = tokio::time::sleep(Duration::from_millis(20));
        tokio::pin!(end);
        loop {
            tokio::select! {
                () = &mut end => break,
                Some(sound) = b.voice.receiver.recv() => heard += usize::from(sound.len() == 200),
                Some(_) = a.voice.receiver.recv() => heard += 1,
                Some(data) = b.receiver.recv() => bytes += data.len(),
            }
        }
    }
    println!("{heard} of 200 sounds next to {bytes} bytes");
    assert!(heard > 180 && bytes > 5_000_000, "{heard} sounds, {bytes} bytes");
    transfer.abort();
}

#[tokio::test]
async fn an_unanswered_connection_times_out() {
    let (_pending, offer) = link::offer(&IceServers::default()).await.unwrap();
    let (answering, _) = link::answer(&offer, &IceServers::default()).await.unwrap();
    assert!(matches!(answering.open(Duration::from_millis(300)).await, Err(Error::Timeout)));
}

#[tokio::test]
async fn nonsense_is_refused() {
    assert!(link::answer("v=0\r\nnonsense", &IceServers::default()).await.is_err());
    let (pending, _) = link::offer(&IceServers::default()).await.unwrap();
    assert!(pending.accept("nonsense").is_err());
}
