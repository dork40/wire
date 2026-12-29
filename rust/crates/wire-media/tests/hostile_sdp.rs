//! Offers and answers from somebody with bad intentions: a real one with changes. PROPTEST_CASES for a longer run.
use proptest::prelude::*;
use wire_media::transport;
use wire_p2p::network::IceServers;

proptest! {
    #![proptest_config(ProptestConfig { cases: 200, max_shrink_iters: 200, ..ProptestConfig::default() })]
    #[test]
    fn a_changed_description_is_an_error_at_most(
        changes in prop::collection::vec((any::<prop::sample::Index>(), 0..6_u8, ".{0,12}", any::<u32>()), 1..6),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let servers = IceServers::default();
            let (_, offer) = transport::offer(&servers, 1_000_000, true).await.unwrap();
            let (_, answer) = transport::answer(&offer, &servers).await.unwrap();
            for (real, is_offer) in [(offer, true), (answer, false)] {
                let mut lines: Vec<String> = real.lines().map(str::to_owned).collect();
                for (at, what, text, number) in &changes {
                    let at = at.index(lines.len());
                    match what {
                        0 => drop(lines.remove(at)),
                        1 => lines.insert(at, lines[at].clone()),
                        2 => lines[at] = text.clone(),
                        3 => lines[at] = lines[at].replace(|c: char| c.is_ascii_digit(), &number.to_string()),
                        4 => {
                            let half = lines[at].len() / 2;
                            lines[at] = lines[at].chars().take(half).collect();
                        }
                        _ => lines[at].push_str(text),
                    }
                    if lines.is_empty() {
                        break;
                    }
                }
                let changed = lines.join("\r\n") + "\r\n";
                if is_offer {
                    let _ = transport::answer(&changed, &servers).await;
                } else {
                    let (pending, _) = transport::offer(&servers, 1_000_000, true).await.unwrap();
                    let _ = pending.accept(&changed);
                }
            }
        });
    }
}
