//! Anything at all in place of what the network should bring: errors are fine, panics are not.
//! PROPTEST_CASES=200000 for a longer run.
use proptest::prelude::*;
use serde_json::{Value, json};
use wire_core::crypto::{Kdf, unb64};
use wire_core::directory::ServerPacket;
use wire_core::frame::{Decoder, encode_json};
use wire_core::session::Hello;
use wire_core::share::ShareSignal;
use wire_core::voice::VoiceSignal;
use wire_core::{printable, update};

fn json_value() -> impl Strategy<Value = Value> {
    let leaf = prop_oneof![
        Just(Value::Null),
        any::<bool>().prop_map(Value::from),
        any::<i64>().prop_map(Value::from),
        any::<u64>().prop_map(Value::from),
        any::<f64>().prop_map(Value::from),
        ".{0,30}".prop_map(Value::from),
        Just(json!("a".repeat(32))),
    ];
    leaf.prop_recursive(3, 40, 6, |inner| {
        let name = prop_oneof![
            prop::sample::select(vec![
                "type",
                "kind",
                "id",
                "offer",
                "answer",
                "sdp",
                "resolution",
                "fps",
                "bitrate",
                "users",
                "groups",
                "name",
                "from",
                "members",
                "n",
                "r",
                "p",
                "version",
                "commit",
                "signature",
                "public",
                "peers",
                "caps"
            ])
            .prop_map(str::to_owned),
            ".{0,8}",
        ];
        prop_oneof![
            prop::collection::vec(inner.clone(), 0..6).prop_map(Value::from),
            prop::collection::vec((name, inner), 0..8).prop_map(|fields| fields.into_iter().collect()),
        ]
    })
}

proptest! {
    #[test]
    fn frames(pieces in prop::collection::vec(prop::collection::vec(any::<u8>(), 0..80), 0..10)) {
        let mut decoder = Decoder::default();
        for piece in pieces {
            decoder.push(&piece);
            loop {
                match decoder.next() {
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => return Ok(()),
                }
            }
        }
    }

    #[test]
    fn frames_do_not_depend_on_how_they_are_cut(values in prop::collection::vec(json_value(), 1..5), cut in 1..50_usize) {
        let wire: Vec<u8> = values.iter().flat_map(|value| encode_json(value).unwrap()).collect();
        let read = |size: usize| {
            let (mut decoder, mut frames) = (Decoder::default(), Vec::new());
            for piece in wire.chunks(size) {
                decoder.push(piece);
                while let Some(frame) = decoder.next().unwrap() {
                    frames.push(frame);
                }
            }
            assert!(decoder.is_empty());
            frames
        };
        prop_assert_eq!(read(cut), read(wire.len()));
    }

    #[test]
    fn signals(value in json_value(), kind in "(webrtc_(offer|answer|stop|decline)|request|accept|end|ping|pong|stats|peers)") {
        let mut value = value;
        for changed in [false, true] {
            if changed && value.is_object() {
                value["kind"] = kind.clone().into();
                value["id"] = "a".repeat(32).into();
            }
            if let Some(signal) = ShareSignal::read(&value) {
                prop_assert_eq!(ShareSignal::read(&signal.to_control()), Some(signal));
            }
            let _ = VoiceSignal::read(&value);
            let _ = serde_json::from_value::<ServerPacket>(value.clone());
            let _ = serde_json::from_value::<Hello>(value.clone());
            let _ = update::newest(&value);
            if let Ok(kdf) = Kdf::from_json(&value) {
                // More would let a server use up our memory.
                prop_assert!(kdf.to_json()["n"].as_u64().unwrap() <= 1 << 17);
            }
        }
    }

    #[test]
    fn text(text in "\\PC{0,60}|.{0,60}|[\\x00-\\x9f]{0,60}") {
        let _ = unb64(&text);
        let shown = printable(&text);
        prop_assert!(!shown.chars().any(|c| c.is_control() && c != '\n' && c != '\t'), "{shown:?}");
    }
}
