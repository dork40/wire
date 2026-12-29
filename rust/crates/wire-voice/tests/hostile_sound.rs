//! Sound packets from somebody with bad intentions. PROPTEST_CASES for a longer run.
use proptest::prelude::*;
use wire_voice::engine::{Effects, start};
use wire_voice::packet::Packet;

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]
    #[test]
    fn any_packets_can_be_played(packets in prop::collection::vec(
        (any::<u16>(), prop_oneof![0..200_u32, any::<u32>()], any::<u8>(), prop::collection::vec(any::<u8>(), 0..60), 0..3_u8), 1..200,
    )) {
        let (engine, _microphone, mut speaker) = start(Effects::default(), |_, _| {}).unwrap();
        engine.add("eve", true, 1.0).unwrap();
        for (number, time, flags, opus, kind) in packets {
            let data = match kind {
                0 => opus,
                1 => vec![number as u8; 1920],
                _ => Packet { number, time, flags, opus }.write(),
            };
            engine.received("eve", &data);
            speaker.play();
        }
        prop_assert_eq!(engine.reports().len(), 1);
    }
}
