mod strict;

use super::*;
use crate::confirm::confirm_details_preview_new;
use bbqr::continuous_join::{ContinuousJoinResult, ContinuousJoiner};
use bitcoin::{Amount, ScriptBuf, TxOut, WPubkeyHash, hashes::Hash as _};
use data_encoding::BASE32_NOPAD;
use std::{collections::HashSet, fmt::Write as _};

fn numbered(n: u32) -> BbqrAnimation {
    BbqrAnimation::from_parts((0..n).map(|i| i.to_string()).collect()).unwrap()
}

#[test]
fn passes_are_permutations_with_stable_random_access() {
    assert_eq!(BbqrAnimation::from_parts(vec![]).unwrap_err(), SplitError::Empty);
    assert_eq!(second_pass(13), [2, 3, 0, 1, 6, 7, 4, 5, 10, 11, 12, 9, 8]);

    for n in 1..=100 {
        let plan = numbered(n);
        assert_eq!(plan.sequence_count(), n);
        let mut second = Vec::new();

        for i in 0..n {
            assert_eq!(plan.frame(i), i.to_string());
            let part = plan.frame(n + i).parse::<u32>().unwrap();
            second.push(part);

            match n {
                1..=12 => assert_eq!(part, i),
                _ if n.is_multiple_of(2) => assert_eq!(part, i ^ 1),
                _ => assert!(matches!(part.abs_diff(i), 2 | 4)),
            }
        }

        let mut sorted = second.clone();
        sorted.sort_unstable();
        assert_eq!(sorted, (0..n).collect::<Vec<_>>());

        for tick in [u32::MAX, n - 1, n, 2 * n - 1, 2 * n, u32::MAX - 1, 0, n] {
            let slot = tick % n;
            let part = if tick % (2 * n) < n { slot } else { second[slot as usize] };
            assert_eq!(plan.pass_position(tick), slot);
            assert_eq!(plan.frame(tick), part.to_string());
        }
    }
}

#[test]
fn clean_scan_overhead_from_every_start() {
    for (sizes, extra) in [(&[10, 11, 12][..], 0), (&[13, 23, 99], 4), (&[14, 40, 48, 100], 1)] {
        for &n in sizes {
            let plan = numbered(n);
            let mut longest = 0;

            for start in 0..2 * n {
                let mut seen = HashSet::new();
                let last = (0..2 * n)
                    .find(|offset| {
                        seen.insert(plan.frame(start + offset));
                        seen.len() == n as usize
                    })
                    .unwrap();

                longest = longest.max(last + 1);
            }

            assert_eq!(longest, n + extra, "{n} parts");
        }
    }
}

#[test]
fn every_start_and_periodic_miss_survives_a_burst_by_four_passes() {
    let mut cases = 0;

    for n in 13..=100usize {
        let plan = numbered(n as u32);
        let frames: Vec<usize> =
            (0..6 * n).map(|i| plan.frame(i as u32).parse().unwrap()).collect();

        // a burst of floor(n/4) can remove at most one occurrence of any part
        let mut last = vec![None; n];
        for (tick, &part) in frames.iter().enumerate() {
            if let Some(previous) = last[part].replace(tick) {
                assert!(tick - previous >= n / 4);
            }
        }

        // slide a 4n window over the whole cycle. Two surviving occurrences
        // suffice for every placement of that burst, including at either edge
        for period in 2..=36 {
            for phase in 0..period {
                let mut counts = vec![0u8; n];
                let seen = |tick| tick % period != phase;

                for tick in 0..4 * n {
                    counts[frames[tick]] += u8::from(seen(tick));
                }

                assert!(counts.iter().all(|&count| count >= 2));
                cases += 1;

                for start in 1..2 * n {
                    let out = start - 1;
                    let incoming = out + 4 * n;
                    let part = frames[out];
                    assert_eq!(part, frames[incoming]);
                    counts[part] -= u8::from(seen(out));
                    counts[part] += u8::from(seen(incoming));
                    assert!(counts[part] >= 2, "{n} {period} {phase} {start}");
                    cases += 1;
                }
            }
        }
    }

    assert_eq!(cases, 6_612_760);
}

#[test]
fn small_transfers_keep_the_fixed_order_even_when_a_part_always_drops() {
    for n in 2..=12 {
        let plan = numbered(n);
        let received: Vec<_> = (0..4 * n).filter(|i| i % n != 0).map(|i| plan.frame(i)).collect();
        assert_eq!(received.len(), 4 * (n - 1) as usize);
        assert!(!received.iter().any(|frame| frame == "0"));
    }
}

fn assert_join(
    plan: &BbqrAnimation,
    ticks: impl Iterator<Item = u32>,
    kind: FileType,
    bytes: &[u8],
) {
    let mut joiner = ContinuousJoiner::new();

    for tick in ticks {
        if let ContinuousJoinResult::Complete(joined) = joiner.add_part(plan.frame(tick)).unwrap() {
            assert_eq!(joined.file_type, kind);
            assert_eq!(joined.data, bytes);
            return;
        }
    }

    panic!("incomplete BBQr transfer");
}

fn base36(value: usize) -> String {
    let digit = |i| char::from_digit(i, 36).unwrap().to_ascii_uppercase();
    format!("{}{}", digit((value / 36) as u32), digit((value % 36) as u32))
}

fn check_wire(parts: &[String], ty: char, bytes: &[u8]) {
    let encoding = parts[0].as_bytes()[2] as char;
    let width = parts[0].len() - 8;
    let mut raw = Vec::new();

    for (i, part) in parts.iter().enumerate() {
        let (header, body) = part.split_at(8);
        assert_eq!(header, format!("B${encoding}{ty}{}{}", base36(parts.len()), base36(i)));
        assert!(!body.is_empty() && body.len() <= width);

        if i + 1 < parts.len() {
            assert_eq!(body.len(), width);
            assert_eq!(width % 8, 0);
        }

        raw.extend(BASE32_NOPAD.decode(body.as_bytes()).unwrap());
    }

    match encoding {
        'Z' => {
            strict::check(&raw, bytes);
        }
        '2' => assert_eq!(raw, bytes),
        _ => panic!("unexpected encoding {encoding}"),
    }
}

#[test]
fn exports_match_the_codec_and_recover_exact_bytes() {
    let mut details = confirm_details_preview_new();
    let mut labels = String::new();

    for i in 0..1000u32 {
        let hash = WPubkeyHash::hash(&i.to_le_bytes());
        details.psbt.0.unsigned_tx.output.push(TxOut {
            value: Amount::from_sat(1000),
            script_pubkey: ScriptBuf::new_p2wpkh(&hash),
        });

        details.psbt.0.outputs.push(Default::default());
        if i < 250 {
            writeln!(
                labels,
                r#"{{"type":"tx","ref":"{}","label":"café ☕ {i}"}}"#,
                bitcoin::Txid::hash(&i.to_le_bytes())
            )
            .unwrap();
        }
    }

    let psbt = details.psbt.0.serialize();
    let descriptor = "sh(wpkh([817e7be0/49h/0h/0h]xpub6CCKAvUTNursEnaJ8k1d27LfqEUzeAx2N9wFqYE3W1xh7nqgJEBEbLSSmohwDxzsSvcsYqiQqFzRvta65Njbe5o84bF5YXHFqfSH2Dkhonm/<0;1>/*))#8llmt36x";
    let mut density = QrDensity::default();

    while density.can_decrease() {
        density = density.decrease();
    }

    let mut oversized = 0;
    let mut alternating = 0;

    loop {
        let options = SplitOptions {
            encoding: Encoding::Zlib,
            min_split_number: 1,
            max_split_number: 100,
            min_version: Version::V01,
            max_version: Version::try_from(density.bbqr_max_version()).unwrap(),
        };

        for (bytes, kind, ty, result) in [
            (psbt.as_slice(), FileType::Psbt, 'P', BbqrAnimation::from_psbt(&psbt, &density)),
            (
                labels.as_bytes(),
                FileType::UnicodeText,
                'U',
                BbqrAnimation::from_text(&labels, &density),
            ),
            (
                descriptor.as_bytes(),
                FileType::UnicodeText,
                'U',
                BbqrAnimation::from_text(descriptor, &density),
            ),
            (b"x".as_slice(), FileType::UnicodeText, 'U', BbqrAnimation::from_text("x", &density)),
        ] {
            let reference = match Split::try_from_data(bytes, kind, options.clone()) {
                Err(SplitError::CannotFit) => {
                    assert_eq!(result.unwrap_err(), SplitError::CannotFit);
                    oversized += 1;
                    continue;
                }

                other => other.unwrap(),
            };

            let plan = result.unwrap();
            let n = plan.sequence_count();
            let frames: Vec<_> = (0..n).map(|i| plan.frame(i)).collect();
            assert_eq!(frames, reference.parts);
            check_wire(&frames, ty, bytes);
            assert_join(&plan, (0..n).rev().flat_map(|i| [i, i]), kind, bytes);
            assert_join(&plan, n - 1..3 * n, kind, bytes);

            if n > 12 {
                alternating += 1;
                for phase in 0..2 {
                    assert_join(&plan, (n + 3..5 * n + 3).filter(|i| i % 2 != phase), kind, bytes);
                }
            }
        }

        if !density.can_increase() {
            break;
        }

        density = density.increase();
    }

    assert!(oversized > 0 && alternating > 0);
}
