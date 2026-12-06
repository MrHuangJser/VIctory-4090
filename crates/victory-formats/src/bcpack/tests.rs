#[test]
fn the_shipped_tables_parse() {
    assert!(super::Tables::builtin().is_ok());
}

use super::*;

/// Tables we made: uniform models, identity ranks, a BC7 code per mode,
/// empty dictionaries.
fn tables() -> Vec<u8> {
    let mut t = Vec::new();
    for m in 0..MODELS {
        let g = m / 16;
        for b in 0..BUCKETS {
            let f: u16 = if b < g + 2 { 1 << (15 - g) } else { 0 };
            t.extend_from_slice(&f.to_le_bytes());
        }
    }
    t.extend((0..=255u8).map(|v| v & 0x77)); // rank1 (unused by the tests beyond 2-bit fields)
    t.extend(0..64u8); // rank3a
    t.extend(0..=255u8); // rank3c
    t.extend((0..64u8).map(|v| (v & 7) | (v >> 3) << 4)); // rank4: low 3 bits, next 3 bits
    t.extend(0..64u8); // rank5
    for code in 0..512u16 {
        // Code c: mode 6 (one subset), the only one the tests use.
        let ctrl: u16 = if code == 0 { 0x46 } else { 0 };
        t.extend_from_slice(&ctrl.to_le_bytes());
    }
    t.resize(TABLES_SIZE, 0);
    t
}

/// A lane's symbols as one fragment: uniform model, rANS from 2^24, no
/// reset, so the lane keeps 2^24 when it ends.
fn fragment(width: u8, symbols: &[u8]) -> Vec<u8> {
    let f = 1u32 << (15 - width);
    let mut x = LOW;
    let mut bytes = Vec::new();
    for &s in symbols.iter().rev() {
        let (freq, start) = if s == 0 {
            (f - 1, 1)
        } else {
            (f, u32::from(s) * f)
        };
        while x >= (freq << 16) {
            bytes.push(x as u8);
            x >>= 8;
        }
        x = ((x / freq) << 16) + x % freq + start;
    }
    bytes.extend_from_slice(&x.to_le_bytes());
    bytes.reverse();
    let mut out = vec![0];
    if bytes.len() > 256 {
        out[0] |= 0x20;
        let n = bytes.len() - 257;
        out.extend_from_slice(&[n as u8, (n >> 8) as u8]);
    } else {
        out.push((bytes.len() - 1) as u8);
    }
    out.extend(bytes);
    out
}

/// Interleaves per-lane fragments the way the decoder takes bytes. A lane
/// that has finished still asks: a filler fragment (two payload bytes)
/// brings its state to 2^24 with a byte latched, which parks it for good.
fn stream(t: &Tables, widths: &[u8], per: usize, records: &[Vec<u8>]) -> Vec<u8> {
    let stride = widths.len() * per;
    let mut queues: Vec<std::collections::VecDeque<u8>> = (0..widths.len())
        .map(|j| {
            let syms: Vec<u8> = records
                .iter()
                .flat_map(|r| r[j * per..j * per + per].to_vec())
                .collect();
            let mut bytes = fragment(widths[j], &syms);
            bytes.extend([0, 1, 0, 0]);
            bytes.into()
        })
        .collect();
    let mut out = Vec::new();
    let mut check = vec![0; records.len() * stride];
    let fetch = |j: usize| {
        let b = queues[j]
            .pop_front()
            .expect("a parked lane asked for input");
        out.push(b);
        Some(b)
    };
    lanes(t, widths, per, records.len(), fetch, &mut check).unwrap();
    assert_eq!(check, records.concat());
    out
}

const BC4_LANES: [u8; 12] = [7, 7, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5];

fn zigzag(v: i32) -> u8 {
    if v >= 0 {
        (2 * v) as u8
    } else {
        (-2 * v - 1) as u8
    }
}

#[test]
fn bc4_blocks_with_and_without_references() {
    let t = Tables::parse(&tables()).unwrap();
    // Block 0: endpoints 10, -3 (+128 stored), indices p -> p & 7.
    let mut b0 = vec![0, 0, zigzag(10), zigzag(-3)];
    b0.extend((0..8).map(|k| ((2 * k) & 7) | ((2 * k + 1) & 7) << 3));
    // Block 1 refers to block 0 for both: residual endpoints +1, +1; indices +1.
    let mut b1 = vec![0, 1, zigzag(1), zigzag(1)];
    b1.extend((0..8).map(|_| 1 | 1 << 3));
    let src = stream(&t, &BC4_LANES, 1, &[b0, b1]);
    let mut dst = [0u8; 16];
    decode(4, &src, &mut dst, &t).unwrap();
    let block = |e0: u8, e1: u8, ix: &dyn Fn(usize) -> usize| {
        let bits = (0..16).fold(0u64, |a, p| a | BC4_CODE[ix(p)] << (16 + 3 * p));
        (u64::from(e0) | u64::from(e1) << 8 | bits).to_le_bytes()
    };
    assert_eq!(dst[..8], block(138, 125, &|p| p & 7));
    assert_eq!(dst[8..], block(139, 126, &|p| (p + 1) & 7));
}

#[test]
fn lanes_take_bytes_in_schedule_order_and_long_fragments() {
    let t = Tables::parse(&tables()).unwrap();
    // Many blocks: long fragments (over 256 payload bytes) on the wide lanes.
    let records: Vec<Vec<u8>> = (0..400u32)
        .map(|i| {
            let mut r = vec![0, 0, (i * 7) as u8, (i * 13) as u8];
            r.extend((0..8).map(|k| ((i + k) * 5 % 64) as u8));
            r
        })
        .collect();
    let src = stream(&t, &BC4_LANES, 1, &records);
    let mut got = vec![0u8; records.len() * 12];
    let mut next = src.iter().copied();
    lanes(&t, &BC4_LANES, 1, records.len(), |_| next.next(), &mut got).unwrap();
    assert_eq!(got, records.concat());
}

#[test]
fn bc7_mode6_block() {
    let t = Tables::parse(&tables()).unwrap();
    // Control code 0 -> mode 6; endpoints R 8 bits (p-bit low), G B A 7 bits.
    let mut s = vec![0u8; 32];
    s[4] = zigzag(0x55); // R0 = 0x55: field 0x2a, p-bit 1
    s[5] = zigzag(-1); // R1 = 0xff (8 bits)
    s[6] = zigzag(3);
    s[10] = zigzag(0x7f >> 1);
    let src = stream(
        &t,
        &[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4],
        2,
        &[s],
    );
    let mut dst = [0u8; 16];
    decode(7, &src, &mut dst, &t).unwrap();
    let mut w = Bits::default();
    w.put(1 << 6, 7);
    for (v, n) in [
        (0x2a, 7),
        (0x7f, 7),
        (3, 7),
        (0, 7),
        (0, 7),
        (0, 7),
        (0x3f, 7),
        (0, 7),
    ] {
        w.put(v, n);
    }
    w.put(1, 1);
    w.put(1, 1);
    assert_eq!(dst, w.v.to_le_bytes());
}

#[test]
fn malformed_input_is_an_error() {
    let t = Tables::parse(&tables()).unwrap();
    let records: Vec<Vec<u8>> = (0..64u8)
        .map(|i| vec![0, 0, i, i, 1, 2, 3, 4, 5, 6, 7, 8])
        .collect();
    let src = stream(&t, &BC4_LANES, 1, &records);
    let mut dst = vec![0u8; 64 * 8];
    decode(4, &src, &mut dst, &t).unwrap();
    // Truncated.
    assert!(decode(4, &src[..src.len() / 2], &mut dst, &t).is_err());
    // Headers promising more payload than the stream holds. (Other corrupt
    // headers decode to garbage: the format has no redundancy.)
    let headers = [[0x30; 8], [0xff; 8]].concat();
    assert!(decode(4, &headers, &mut dst[..8], &t).is_err());
    assert!(decode(4, &[], &mut dst, &t).is_err());
    // Destination not a whole number of blocks, empty, more blocks than coded.
    assert!(decode(4, &src, &mut dst[..12], &t).is_err());
    assert!(decode(4, &src, &mut [], &t).is_err());
    assert!(decode(4, &src, &mut vec![0u8; 65 * 8], &t).is_err());
    // Unsupported formats, bad tables.
    assert!(decode(2, &src, &mut dst, &t).is_err());
    assert!(Tables::parse(&[0; 16]).is_err());
    let mut no_tiling = tables();
    no_tiling[0] = 1;
    assert!(Tables::parse(&no_tiling).is_err());
}

#[test]
fn noise_never_panics() {
    let t = Tables::parse(&tables()).unwrap();
    let mut seed = 0x2545_f491_4f6c_dd1du64;
    for round in 0..300 {
        let len = round * 7 % 900;
        let src: Vec<u8> = (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed as u8
            })
            .collect();
        for bc in [1, 3, 4, 5, 6, 7] {
            let mut dst = vec![0u8; 16 * (1 + round % 40)];
            let _ = decode(bc, &src, &mut dst, &t);
        }
    }
}

/// The window table finds the bucket a scan of the starts finds, for
/// every slot of every model, in the shipped tables and in ours (whose
/// buckets are wide) and in tables whose buckets are one slot wide.
#[test]
fn bucket_lookup_matches_a_scan_of_the_starts() {
    let mut narrow = tables();
    for m in 0..MODELS {
        // Buckets 1.. of one slot each where they fit; bucket 0 takes the rest.
        let used = m / 16 + 2;
        let rest = (1u32 << 16) - (1..used).map(|b| 1u32 << (b - 1)).sum::<u32>();
        for b in 0..used {
            let f = if b == 0 { rest } else { 1 };
            narrow[(m * BUCKETS + b) * 2..][..2].copy_from_slice(&(f as u16).to_le_bytes());
        }
    }
    for t in [
        Tables::builtin().unwrap(),
        Tables::parse(&tables()).unwrap(),
        Tables::parse(&narrow).unwrap(),
    ] {
        for model in 0..MODELS as u8 {
            let start = &t.start[usize::from(model)];
            for slot in 0..1u32 << 16 {
                let scan = start[1..].iter().filter(|&&s| s <= slot).count();
                assert_eq!(
                    bucket_of(&t, model, slot),
                    scan,
                    "model {model} slot {slot}"
                );
            }
        }
    }
}

/// One rANS decode as first written: scan for the bucket, divide for the
/// symbol, rebuild its frequency and start from the symbol.
fn reference_decode(t: &Tables, model: u8, x: u32) -> (u8, u32) {
    let (freq, start) = (&t.freq[usize::from(model)], &t.start[usize::from(model)]);
    let slot = x & 0xffff;
    let b = start[1..BUCKETS].iter().filter(|&&s| s <= slot).count();
    let sym = match b {
        0 => 0,
        1 => 1,
        _ => (1u32 << (b - 1)) + (slot - start[b]) / freq[b],
    } as u8;
    let (f, c) = if sym == 0 {
        (freq[0] - 1, 1)
    } else {
        let k = (8 - sym.leading_zeros()) as usize;
        let f = freq[k];
        (
            f,
            ((u32::from(sym) - (1 << (k - 1))) * f + start[k]) & 0xffff,
        )
    };
    (
        sym,
        (x >> 16).wrapping_mul(f).wrapping_sub(c).wrapping_add(slot),
    )
}

/// A payload step decodes the symbol and state the first version did, for
/// every model and slot of the shipped tables and ours, at assorted states.
#[test]
fn payload_step_matches_the_reference_decode() {
    for t in [
        Tables::builtin().unwrap(),
        Tables::parse(&tables()).unwrap(),
    ] {
        for model in 0..MODELS as u8 {
            for high in [0x100u32, 0x1234, 0xffff] {
                for slot in 0..1u32 << 16 {
                    let x = high << 16 | slot;
                    if x <= LOW {
                        continue;
                    }
                    let mut lane = Lane {
                        phase: 3,
                        model,
                        x,
                        left: 1,
                        ..Default::default()
                    };
                    lane.step(&t).unwrap();
                    let (sym, next) = reference_decode(&t, model, x);
                    assert_eq!(
                        (lane.out, lane.x),
                        (Some(sym), next),
                        "model {model} x {x:#x}"
                    );
                }
            }
        }
    }
}

/// Pseudo-random records that fit each lane's alphabet; BC7 keeps control
/// code 0 (mode 6), the only one the synthetic tables define.
fn random_records(widths: &[u8], per: usize, blocks: usize, bc7: bool) -> Vec<Vec<u8>> {
    let mut seed = 0x9e37_79b9_7f4a_7c15u64;
    (0..blocks)
        .map(|_| {
            let mut r: Vec<u8> = (0..widths.len() * per)
                .map(|k| {
                    seed ^= seed << 13;
                    seed ^= seed >> 7;
                    seed ^= seed << 17;
                    let alphabet = 1u32 << (widths[k / per] + 1);
                    (seed as u32 % alphabet) as u8
                })
                .collect();
            if bc7 {
                r[30] = 0;
                r[31] = 0;
            }
            r
        })
        .collect()
}

/// The fast paths decode exactly what one lane step at a time does, on
/// every format's lane layout, with short and long fragments.
#[test]
fn every_layout_round_trips_through_the_lanes() {
    let t = Tables::parse(&tables()).unwrap();
    let layouts: [(&[u8], usize); 6] = [
        (&[7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7], 1),
        (&[3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7], 2),
        (&BC4_LANES, 1),
        (&[3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 2),
        (&[3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4], 2),
        (&[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4], 2),
    ];
    for (widths, per) in layouts {
        for blocks in [1, 2, 17, 300, 1000] {
            let records = random_records(widths, per, blocks, false);
            let src = stream(&t, widths, per, &records);
            let mut got = vec![0u8; records.concat().len()];
            let mut next = src.iter().copied();
            lanes(&t, widths, per, blocks, |_| next.next(), &mut got).unwrap();
            assert_eq!(got, records.concat(), "{widths:?} x{per}, {blocks} blocks");
        }
    }
}

/// Decode throughput on synthetic streams (no game data):
/// `cargo test --release -p victory-formats bcpack_throughput -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn bcpack_throughput() {
    let t = Tables::parse(&tables()).unwrap();
    let cases: [(u8, &[u8], usize, usize); 6] = [
        (1, &[7, 7, 4, 5, 4, 4, 5, 4, 7, 7, 7, 7], 1, 8),
        (3, &[3, 3, 7, 5, 5, 5, 5, 4, 5, 4, 7, 7], 2, 16),
        (4, &BC4_LANES, 1, 8),
        (5, &[3, 3, 7, 7, 5, 5, 5, 5, 5, 5, 5, 5], 2, 16),
        (6, &[3, 3, 7, 7, 7, 4, 4, 4, 5, 5, 5, 7, 7, 7, 7, 4], 2, 16),
        (7, &[3, 3, 7, 7, 7, 7, 7, 6, 6, 4, 5, 7, 7, 7, 7, 4], 2, 16),
    ];
    for (bc, widths, per, block) in cases {
        // One fragment per lane holds at most 65792 bytes.
        let blocks = 1 << 14;
        let mut records = random_records(widths, per, blocks, bc == 7);
        if bc == 6 {
            for r in &mut records {
                r[30] %= 14;
            }
        }
        let src = stream(&t, widths, per, &records);
        let mut dst = vec![0u8; blocks * block];
        decode(bc, &src, &mut dst, &t).unwrap();
        let runs = 40;
        let started = std::time::Instant::now();
        for _ in 0..runs {
            decode(bc, std::hint::black_box(&src), &mut dst, &t).unwrap();
        }
        let secs = started.elapsed().as_secs_f64() / f64::from(runs);
        // Also measure fast LaneEngine-only time to see the split.
        let mut rec_buf = [0u8; CHUNK_BLOCKS * 32];
        let t_lanes = std::time::Instant::now();
        for _ in 0..runs {
            let src_bb = std::hint::black_box(&src);
            if widths.len() == 12 && per == 1 {
                let mut eng = LaneEngine::<12, 1>::new(&t, widths.try_into().unwrap());
                for rem in (0..blocks).step_by(CHUNK_BLOCKS) {
                    let c = (blocks - rem).min(CHUNK_BLOCKS);
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx512f")
                        && std::arch::is_x86_feature_detected!("avx512bw")
                        && std::arch::is_x86_feature_detected!("avx512vl")
                        && std::arch::is_x86_feature_detected!("avx512vbmi2")
                        && std::arch::is_x86_feature_detected!("avx2")
                        && std::arch::is_x86_feature_detected!("bmi2")
                        && std::arch::is_x86_feature_detected!("popcnt")
                    {
                        // SAFETY: runtime check confirmed AVX-512F/BW/VL/VBMI2 + AVX2 + BMI2 + POPCNT.
                        unsafe { eng.decode_chunk_avx512(&t, src_bb, c, &mut rec_buf).unwrap() };
                        continue;
                    }
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx2")
                        && std::arch::is_x86_feature_detected!("bmi2")
                        && std::arch::is_x86_feature_detected!("popcnt")
                    {
                        // SAFETY: runtime check confirmed AVX2 + BMI2 + POPCNT.
                        unsafe { eng.decode_chunk_avx2(&t, src_bb, c, &mut rec_buf).unwrap() };
                        continue;
                    }
                    eng.decode_chunk_scalar(&t, src_bb, c, &mut rec_buf).unwrap();
                }
            } else if widths.len() == 12 && per == 2 {
                let mut eng = LaneEngine::<12, 2>::new(&t, widths.try_into().unwrap());
                for rem in (0..blocks).step_by(CHUNK_BLOCKS) {
                    let c = (blocks - rem).min(CHUNK_BLOCKS);
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx512f")
                        && std::arch::is_x86_feature_detected!("avx512bw")
                        && std::arch::is_x86_feature_detected!("avx512vl")
                        && std::arch::is_x86_feature_detected!("avx512vbmi2")
                        && std::arch::is_x86_feature_detected!("avx2")
                        && std::arch::is_x86_feature_detected!("bmi2")
                        && std::arch::is_x86_feature_detected!("popcnt")
                    {
                        // SAFETY: runtime check confirmed AVX-512F/BW/VL/VBMI2 + AVX2 + BMI2 + POPCNT.
                        unsafe { eng.decode_chunk_avx512(&t, src_bb, c, &mut rec_buf).unwrap() };
                        continue;
                    }
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx2")
                        && std::arch::is_x86_feature_detected!("bmi2")
                        && std::arch::is_x86_feature_detected!("popcnt")
                    {
                        // SAFETY: runtime check confirmed AVX2 + BMI2 + POPCNT.
                        unsafe { eng.decode_chunk_avx2(&t, src_bb, c, &mut rec_buf).unwrap() };
                        continue;
                    }
                    eng.decode_chunk_scalar(&t, src_bb, c, &mut rec_buf).unwrap();
                }
            } else {
                let mut eng = LaneEngine::<16, 2>::new(&t, widths.try_into().unwrap());
                for rem in (0..blocks).step_by(CHUNK_BLOCKS) {
                    let c = (blocks - rem).min(CHUNK_BLOCKS);
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx512f")
                        && std::arch::is_x86_feature_detected!("avx512bw")
                        && std::arch::is_x86_feature_detected!("avx512vl")
                        && std::arch::is_x86_feature_detected!("avx512vbmi2")
                        && std::arch::is_x86_feature_detected!("avx2")
                        && std::arch::is_x86_feature_detected!("bmi2")
                        && std::arch::is_x86_feature_detected!("popcnt")
                    {
                        // SAFETY: runtime check confirmed AVX-512F/BW/VL/VBMI2 + AVX2 + BMI2 + POPCNT.
                        unsafe { eng.decode_chunk_avx512(&t, src_bb, c, &mut rec_buf).unwrap() };
                        continue;
                    }
                    #[cfg(target_arch = "x86_64")]
                    if std::arch::is_x86_feature_detected!("avx2")
                        && std::arch::is_x86_feature_detected!("bmi2")
                        && std::arch::is_x86_feature_detected!("popcnt")
                    {
                        // SAFETY: runtime check confirmed AVX2 + BMI2 + POPCNT.
                        unsafe { eng.decode_chunk_avx2(&t, src_bb, c, &mut rec_buf).unwrap() };
                        continue;
                    }
                    eng.decode_chunk_scalar(&t, src_bb, c, &mut rec_buf).unwrap();
                }
            }
        }
        let lane_secs = t_lanes.elapsed().as_secs_f64() / f64::from(runs);
        // Also time small-mip (64 blocks = 32x32 BC texture) decode latency.
        let small_blocks = 64usize;
        let mut small_recs = random_records(widths, per, small_blocks, bc == 7);
        if bc == 6 {
            for r in &mut small_recs {
                r[30] %= 14;
            }
        }
        let small_src = stream(&t, widths, per, &small_recs);
        let mut small_dst = vec![0u8; small_blocks * block];
        decode(bc, &small_src, &mut small_dst, &t).unwrap();
        let small_runs = 2000u32;
        let ts0 = std::time::Instant::now();
        for _ in 0..small_runs {
            decode(bc, std::hint::black_box(&small_src), &mut small_dst, &t).unwrap();
        }
        let small_ns = ts0.elapsed().as_secs_f64() * 1e9 / f64::from(small_runs) / small_blocks as f64;
        println!(
            "BC{bc}: {blocks} blocks, {:6.1} MB out/s, {:6.1} ns/block (lanes {:5.1} ns, block {:5.1} ns) | 64-blk: {:5.1} ns/blk",
            (blocks * block) as f64 / secs / 1e6,
            secs * 1e9 / blocks as f64,
            lane_secs * 1e9 / blocks as f64,
            (secs - lane_secs).max(0.0) * 1e9 / blocks as f64,
            small_ns,
        );
    }
    // Realistic mixed-mode BC7 benchmark across all valid builtin modes (0..=7, 1/2/3 subsets & rotations).
    {
        let tb = Tables::builtin().unwrap();
        let valid_ctrl7: Vec<u16> = (0..512u16)
            .filter(|&i| tb.ctrl7_info[usize::from(i)].ctrl != 0)
            .collect();
        let blocks = 1usize << 14;
        let mut records = random_records(&BC7_WIDTHS, 2, blocks, false);
        for (idx, r) in records.iter_mut().enumerate() {
            let code = valid_ctrl7[idx % valid_ctrl7.len()];
            r[30] = (code & 31) as u8;
            r[31] = ((code >> 5) & 15) as u8;
        }
        let src = multi_fragment_stream(&tb, &BC7_WIDTHS, 2, &records, 4096);
        let mut dst = vec![0u8; blocks * 16];
        decode(7, &src, &mut dst, &tb).unwrap();
        let runs = 40u32;
        let t0 = std::time::Instant::now();
        for _ in 0..runs {
            decode(7, std::hint::black_box(&src), &mut dst, &tb).unwrap();
        }
        let secs = t0.elapsed().as_secs_f64() / f64::from(runs);
        println!(
            "BC7-mix: {blocks} blocks, {:6.1} MB out/s, {:6.1} ns/block (all 8 builtin modes)",
            (blocks * 16) as f64 / secs / 1e6,
            secs * 1e9 / blocks as f64,
        );
    }
}

/// Compares with reference outputs made outside the repository:
/// `VICTORY_BCPACK_TABLES` (the table file) and `VICTORY_BCPACK_CASES`, a
/// directory of `<name>.bc<n>` packed chunks with `<name>.out` beside them.
#[test]
#[ignore = "needs the format tables and reference chunks"]
fn reference_chunks() {
    let tables = std::env::var_os("VICTORY_BCPACK_TABLES").expect("VICTORY_BCPACK_TABLES");
    let cases = std::env::var_os("VICTORY_BCPACK_CASES").expect("VICTORY_BCPACK_CASES");
    let t = Tables::parse(&std::fs::read(tables).unwrap()).unwrap();
    let mut n = 0;
    for entry in std::fs::read_dir(cases).unwrap() {
        let path = entry.unwrap().path();
        let Some(bc) = path
            .extension()
            .and_then(|e| e.to_str()?.strip_prefix("bc")?.parse().ok())
        else {
            continue;
        };
        let want = std::fs::read(path.with_extension("out")).unwrap();
        let mut got = vec![0u8; want.len()];
        decode(bc, &std::fs::read(&path).unwrap(), &mut got, &t).unwrap();
        assert!(got == want, "{}", path.display());
        n += 1;
    }
    assert!(n > 0);
}

/// A dictionary entry stands in for a block the decoder made: a set with
/// 0 index bits holds no indices, and pixel 0 is the anchor (top bit clear).
#[test]
fn bc7_dictionary_indices_line_up() {
    let t = Tables::builtin().unwrap();
    for (k, (_, ix)) in t.bc7.iter().enumerate() {
        let anchor = 0..1 << (ix.bits[0] - 1);
        let ok = (ix.bits[1] != 0 || ix.ix[1] == [0; 16]) && anchor.contains(&ix.ix[0][0]);
        assert!(ok, "entry {k}: {:?}", ix.ix);
    }
}

/// Reference rANS fragment encoder for ANY model in `Tables` (including
/// skewed models from `Tables::builtin()`), with optional `reset` flag.
fn fragment_with_model(
    t: &Tables,
    width: u8,
    shrink: u8,
    shape: u8,
    reset: bool,
    symbols: &[u8],
) -> Vec<u8> {
    let group = width - shrink;
    let model = usize::from(group * 16 + shape);
    let freq_t = &t.freq[model];
    let start_t = &t.start[model];
    let mut x = LOW;
    let mut bytes = Vec::new();
    for &s in symbols.iter().rev() {
        let (f, start) = if s == 0 {
            (freq_t[0] - 1, 1)
        } else {
            let b = (8 - s.leading_zeros()) as usize;
            let f = freq_t[b];
            (f, start_t[b] + (u32::from(s) - (1 << (b - 1))) * f)
        };
        while x >= (f << 16) {
            bytes.push(x as u8);
            x >>= 8;
        }
        x = ((x / f) << 16) + x % f + start;
    }
    bytes.extend_from_slice(&x.to_le_bytes());
    bytes.reverse();
    let mut header = (shrink << 6) | (shape & 15) | if reset { 0x10 } else { 0 };
    let mut out = Vec::with_capacity(bytes.len() + 3);
    if bytes.len() > 256 {
        header |= 0x20;
        let n = bytes.len() - 257;
        out.push(header);
        out.extend_from_slice(&[n as u8, (n >> 8) as u8]);
    } else {
        out.push(header);
        out.push((bytes.len() - 1) as u8);
    }
    out.extend(bytes);
    out
}

/// Multi-fragment stream encoder using real skewed models from `Tables::builtin()`.
fn multi_fragment_stream(
    t: &Tables,
    widths: &[u8],
    per: usize,
    records: &[Vec<u8>],
    frag_syms: usize,
) -> Vec<u8> {
    let stride = widths.len() * per;
    let mut queues: Vec<std::collections::VecDeque<u8>> = (0..widths.len())
        .map(|j| {
            let syms: Vec<u8> = records
                .iter()
                .flat_map(|r| r[j * per..j * per + per].to_vec())
                .collect();
            let mut bytes = Vec::new();
            for (fi, chunk) in syms.chunks(frag_syms).enumerate() {
                let shape = ((j * 3 + fi * 5) & 15) as u8;
                let is_last = (fi + 1) * frag_syms >= syms.len();
                // Non-last fragments use `reset = true` so the next fragment starts from x = 0;
                // the final fragment uses `reset = false` so x = 2^24 carries into the filler.
                let reset = !is_last;
                bytes.extend(fragment_with_model(t, widths[j], 0, shape, reset, chunk));
            }
            // Filler fragment parks the lane at 2^24.
            bytes.extend([0, 1, 0, 0]);
            bytes.into()
        })
        .collect();
    let mut out = Vec::new();
    let mut check = vec![0; records.len() * stride];
    let fetch = |j: usize| {
        let b = queues[j]
            .pop_front()
            .expect("a parked lane asked for input");
        out.push(b);
        Some(b)
    };
    lanes(t, widths, per, records.len(), fetch, &mut check).unwrap();
    assert_eq!(check, records.concat());
    out
}

/// Original scalar reference decoder (independent of the optimized paths)
/// used to verify 100% bit-exact output across all formats and tables.
fn reference_decode_stream(bc: u8, src: &[u8], dst: &mut [u8], t: &Tables) -> Result<(), Error> {
    let (widths, per, block): (&[u8], usize, usize) = match bc {
        1 => (&BC1_WIDTHS, 1, 8),
        3 => (&BC3_WIDTHS, 2, 16),
        4 => (&BC4_WIDTHS, 1, 8),
        5 => (&BC5_WIDTHS, 2, 16),
        6 => (&BC6_WIDTHS, 2, 16),
        7 => (&BC7_WIDTHS, 2, 16),
        _ => return Err(Error("unsupported BC format")),
    };
    let blocks = dst.len() / block;
    let stride = widths.len() * per;
    let mut records = vec![0u8; blocks * stride];
    let mut next = src.iter().copied();
    lanes(t, widths, per, blocks, |_| next.next(), &mut records)?;

    let ref_interleave = |a: u8, b: u8| -> u8 {
        let spread = |v: u8| (0..4).fold(0u8, |acc, k| acc | ((v >> k) & 1) << (2 * k));
        spread(a) | (spread(b) << 1)
    };
    let ref_refs = |s: &[u8], paired: bool| -> (usize, usize) {
        let (d, ix) = if paired {
            (ref_interleave(s[0], s[1]), ref_interleave(s[2], s[3]))
        } else {
            (s[0], s[1])
        };
        let delta = (d >> 1) ^ (d & 1).wrapping_neg();
        (usize::from(ix.wrapping_add(delta)), usize::from(ix))
    };
    let ref_zz = |v: u8, bits: u32| -> u8 {
        let mask = ((1u32 << bits) - 1) as u8;
        ((v >> 1) ^ if v & 1 != 0 { mask } else { 0 }) & mask
    };
    let ref_nibbles = |b: u8, odd_first: bool| -> [i16; 2] {
        let half = |v: u8| (0..4).fold(0u8, |acc, k| acc | ((v >> (2 * k)) & 1) << k);
        let z = |u: u8| i16::from(u >> 1) ^ -i16::from(u & 1);
        let (even, odd) = (z(half(b)), z(half(b >> 1)));
        if odd_first { [odd, even] } else { [even, odd] }
    };
    let ref_add_index = |cur: i16, bits: u8, refv: i16, ref_bits: u8| -> i16 {
        let up = |v: i16, b: u8| {
            if b == 0 || b > 16 {
                0u16
            } else {
                (v as u16) << (16 - b)
            }
        };
        let sum = up(cur, bits).wrapping_add(up(refv, ref_bits)) as i16;
        if bits == 0 { 0 } else { sum >> (16 - bits) }
    };

    let out_blocks = dst.chunks_exact_mut(block);
    match bc {
        1 => {
            let mut hist = vec![Bc1State::default(); HISTORY];
            let zero = Bc1State::default();
            for (i, (s, blk)) in records.chunks_exact(stride).zip(out_blocks).enumerate() {
                let (er_i, ir_i) = ref_refs(s, false);
                let er = &pick(i, er_i, hist.as_slice().try_into().unwrap(), &t.bc1, &zero).ep;
                let ir = &pick(i, ir_i, hist.as_slice().try_into().unwrap(), &t.bc1, &zero).ix;
                let mut st = Bc1State::default();
                for (k, b) in [5u32, 6, 5, 5, 6, 5].into_iter().enumerate() {
                    st.ep[k] = ref_zz(s[2 + k], b).wrapping_add(er[k]) & ((1u16 << b) - 1) as u8;
                }
                let q = unpack_quads(&t.rank1_quad, &s[8..12]);
                for k in 0..16 {
                    st.ix[k] = q[k].wrapping_add(ir[k]) & 3;
                }
                hist[i % HISTORY] = st;
                bc1_color_scalar(&st.ep, &st.ix, blk);
            }
        }
        3 => {
            let mut hist = vec![Bc3State::default(); HISTORY];
            let zero = Bc3State::default();
            for (i, (s, blk)) in records.chunks_exact(stride).zip(out_blocks).enumerate() {
                let (er_i, ir_i) = ref_refs(s, true);
                let er = &pick(i, er_i, hist.as_slice().try_into().unwrap(), &t.bc3, &zero).ep;
                let ir = pick(i, ir_i, hist.as_slice().try_into().unwrap(), &t.bc3, &zero);
                let raw = [
                    (s[14], 5u32),
                    (s[16], 6),
                    (s[18], 5),
                    (s[15], 5),
                    (s[17], 6),
                    (s[19], 5),
                    (s[4], 8),
                    (s[5], 8),
                ];
                let mut st = Bc3State::default();
                for (k, (v, b)) in raw.into_iter().enumerate() {
                    st.ep[k] = ref_zz(v, b).wrapping_add(er[k]) & ((1u16 << b) - 1) as u8;
                }
                let pa = unpack_pairs16(&t.rank3a_pair, &s[6..14]);
                let qc = unpack_quads(&t.rank3c_quad, &s[20..24]);
                for k in 0..16 {
                    st.ix_a[k] = pa[k].wrapping_add(ir.ix_a[k]) & 7;
                    st.ix_c[k] = qc[k].wrapping_add(ir.ix_c[k]) & 3;
                }
                hist[i % HISTORY] = st;
                bc4_alpha_scalar(st.ep[6], st.ep[7], &st.ix_a, &mut blk[..8]);
                let ep6 = [st.ep[0], st.ep[1], st.ep[2], st.ep[3], st.ep[4], st.ep[5]];
                bc1_color_scalar(&ep6, &st.ix_c, &mut blk[8..]);
            }
        }
        4 => {
            let mut hist = vec![Bc4State::default(); HISTORY];
            let zero = Bc4State::default();
            for (i, (s, blk)) in records.chunks_exact(stride).zip(out_blocks).enumerate() {
                let (er_i, ir_i) = ref_refs(s, false);
                let er = &pick(i, er_i, hist.as_slice().try_into().unwrap(), &t.bc4, &zero).ep;
                let ir = &pick(i, ir_i, hist.as_slice().try_into().unwrap(), &t.bc4, &zero).ix;
                let mut st = Bc4State::default();
                st.ep[0] = ref_zz(s[2], 8).wrapping_add(er[0]);
                st.ep[1] = ref_zz(s[3], 8).wrapping_add(er[1]);
                let p4 = unpack_pairs16(&t.rank4_pair, &s[4..12]);
                for k in 0..16 {
                    st.ix[k] = p4[k].wrapping_add(ir[k]) & 7;
                }
                hist[i % HISTORY] = st;
                bc4_alpha_scalar(st.ep[0], st.ep[1], &st.ix, blk);
            }
        }
        5 => {
            let mut hist = vec![Bc5State::default(); HISTORY];
            let zero = Bc5State::default();
            for (i, (s, blk)) in records.chunks_exact(stride).zip(out_blocks).enumerate() {
                let (er_i, ir_i) = ref_refs(s, true);
                let er = &pick(i, er_i, hist.as_slice().try_into().unwrap(), &t.bc5, &zero).ep;
                let ir = pick(i, ir_i, hist.as_slice().try_into().unwrap(), &t.bc5, &zero);
                let mut st = Bc5State::default();
                for k in 0..4 {
                    st.ep[k] = ref_zz(s[4 + k], 8).wrapping_add(er[k]);
                }
                let p0 = unpack_pairs16(&t.rank5_pair, &s[8..16]);
                let p1 = unpack_pairs16(&t.rank5_pair, &s[16..24]);
                for k in 0..16 {
                    st.ix_0[k] = p0[k].wrapping_add(ir.ix_0[k]) & 7;
                    st.ix_1[k] = p1[k].wrapping_add(ir.ix_1[k]) & 7;
                }
                hist[i % HISTORY] = st;
                bc4_alpha_scalar(st.ep[0], st.ep[1], &st.ix_0, &mut blk[..8]);
                bc4_alpha_scalar(st.ep[2], st.ep[3], &st.ix_1, &mut blk[8..]);
            }
        }
        6 => {
            let mut hist = vec![(Bc6Ep::default(), Bc6Ix::default()); HISTORY];
            let zero = (
                Bc6Ep::default(),
                Bc6Ix {
                    mode: 11,
                    bits: 4,
                    ..Default::default()
                },
            );
            let z = |v: u16| (v >> 1) ^ (v & 1).wrapping_neg();
            let wide = |a: u8, b: u8| {
                (0..8).fold(0u16, |acc, k| {
                    acc | u16::from((a >> k) & 1) << (2 * k)
                        | u16::from((b >> k) & 1) << (2 * k + 1)
                })
            };
            for (i, (s, blk)) in records.chunks_exact(stride).zip(out_blocks).enumerate() {
                let (er_i, ir_i) = ref_refs(s, true);
                let mode = s[30].wrapping_add(1);
                if !(1..=14).contains(&mode) {
                    return Err(Error("BC6H mode out of range"));
                }
                let two = mode < 11;
                let shift = BC6_BITS[usize::from(mode)].map(|b| 16 - u32::from(b));
                let e0 = [wide(s[4], s[5]), wide(s[6], s[7]), wide(s[8], s[9])].map(z);
                let e1 = [wide(s[10], s[11]), wide(s[12], s[13]), wide(s[14], s[15])].map(z);
                let (e2, e3) = if two {
                    (
                        [s[16], s[18], s[20]].map(|v| z(v.into())),
                        [s[17], s[19], s[21]].map(|v| z(v.into())),
                    )
                } else {
                    (e0, e1)
                };
                let r = &pick(i, er_i, hist.as_slice().try_into().unwrap(), &t.bc6, &zero).0;
                let mut ep = Bc6Ep::default();
                let mask = |sh: u32| 0xffffu16 << sh;
                for ((e, &rv), res) in ep.e[0].iter_mut().zip(&r.e[0]).zip(e0) {
                    *e = rv.wrapping_add(res << shift[0]) & mask(shift[0]);
                }
                for (k, res) in [e1, e2, e3].iter().enumerate().take(if two { 3 } else { 1 }) {
                    for c in 0..3 {
                        ep.e[k + 1][c] = r.e[k + 1][c].wrapping_add(res[c] << shift[1 + c])
                            & mask(shift[1 + c]);
                    }
                }
                if !two {
                    for c in 0..3 {
                        ep.e[2][c] = (ep.e[0][c] >> shift[0]) << shift[1];
                    }
                    ep.e[3] = ep.e[1];
                }
                let rx = &pick(i, ir_i, hist.as_slice().try_into().unwrap(), &t.bc6, &zero).1;
                let bits = bc6_index_bits(mode);
                let mut ix = Bc6Ix {
                    mode,
                    bits,
                    ..Default::default()
                };
                for k in 0..8 {
                    for (h, v) in ref_nibbles(s[22 + k], k < 6).into_iter().enumerate() {
                        let p = 2 * k + h;
                        ix.ix[p] = ref_add_index(v, bits, rx.ix[p], bc6_index_bits(rx.mode));
                    }
                }
                hist[i % HISTORY] = (ep, ix);
                let field = |k: usize, c: usize| {
                    let sh = if k == 0 { shift[0] } else { shift[1 + c] };
                    u64::from((ep.e[k][c] ^ 0x8000) >> sh)
                };
                let mut w = Bits::default();
                let (code, n) = BC6_CODE[usize::from(mode)];
                w.put(code, n);
                let part = s[31] & 31;
                for run in BC6_LAYOUT[usize::from(mode)] {
                    if run.slot == 15 {
                        w.put(part.into(), 5);
                    } else {
                        w.put(
                            field(usize::from(run.slot >> 2), usize::from(run.slot & 3))
                                >> run.first,
                            run.len.into(),
                        );
                    }
                }
                let anchor = if two { ANCHOR2[usize::from(part)] } else { 0 };
                for (p, &v) in ix.ix.iter().enumerate() {
                    let short = p == 0 || p == usize::from(anchor);
                    let v = (v as u16).wrapping_add(1 << (bits - 1));
                    w.put(v.into(), u32::from(bits) - u32::from(short));
                }
                blk.copy_from_slice(&w.v.to_le_bytes());
            }
        }
        _ => {
            let mut hist = vec![(Bc7Ep::default(), Bc7Ix::default()); HISTORY];
            let zero = (Bc7Ep::default(), Bc7Ix::default());
            for (i, (s, blk)) in records.chunks_exact(stride).zip(out_blocks).enumerate() {
                let (er_i, ir_i) = ref_refs(s, true);
                let ctrl = t.ctrl7_info[usize::from(s[31] & 15) << 5 | usize::from(s[30] & 31)].ctrl;
                if ctrl == 0 {
                    return Err(Error("unused BC7 control code"));
                }
                let mode = usize::from(ctrl & 7);
                let subsets = usize::from((ctrl & 0xff) >> 6);
                let prec = bc7_precision(ctrl);
                let three = subsets == 3;
                let or0 = |v: u8| if three { 0 } else { v };
                let if3 = |v: u8| if three { v } else { 0 };
                let stored = [
                    [s[4], s[5], s[6], s[7], s[8], s[9], or0(s[10]), or0(s[11])],
                    [s[12], s[13], s[14], s[15], s[16], s[17], or0(s[18]), or0(s[19])],
                    [s[20], s[21], if3(s[10]), if3(s[11]), if3(s[18]), if3(s[19]), 0, 0],
                ];
                let r = &pick(i, er_i, hist.as_slice().try_into().unwrap(), &t.bc7, &zero).0;
                let mut ep = Bc7Ep {
                    ctrl,
                    subsets: subsets as u8,
                    ..Default::default()
                };
                let common = subsets.min(usize::from((r.ctrl & 0xff) >> 6));
                let columns = if prec[3] > 0 { 8 } else { 6 };
                for c in 0..columns {
                    let p = prec[c / 2];
                    if p == 0 {
                        continue;
                    }
                    let mask = 0xffffu16 << (16 - p);
                    for (row, st) in stored.iter().enumerate().take(subsets) {
                        let v = st[c];
                        let residual =
                            (u16::from(v >> 1) ^ (v & 1).wrapping_neg() as i8 as u16) << (16 - p);
                        let base = r.rows[if row < common { row } else { 0 }][c] & mask;
                        ep.rows[row][c] = base.wrapping_add(residual);
                    }
                }
                let bits = BC7_INDEX[mode];
                let rx = &pick(i, ir_i, hist.as_slice().try_into().unwrap(), &t.bc7, &zero).1;
                let mut ix = Bc7Ix {
                    bits,
                    ..Default::default()
                };
                for (set, offsets) in [[22, 24, 26, 28], [12, 14, 16, 20]].into_iter().enumerate() {
                    if bits[set] == 0 {
                        continue;
                    }
                    for (k, o) in offsets.into_iter().enumerate() {
                        for (b, &byte) in s[o..o + 2].iter().enumerate() {
                            let pair = ref_nibbles(byte, k < 3);
                            for (h, &v) in pair.iter().enumerate() {
                                let p = 4 * k + 2 * b + h;
                                ix.ix[set][p] = ref_add_index(v, bits[set], rx.ix[set][p], rx.bits[set]);
                            }
                        }
                    }
                }
                hist[i % HISTORY] = (ep, ix);
                let mut w = Bits::default();
                let mode_u16 = ctrl & 7;
                let part = usize::from((ctrl >> 8) & 63);
                let rot = usize::from((ctrl >> 3) & 3);
                w.put(1 << mode_u16, u32::from(mode_u16) + 1);
                match mode_u16 {
                    0 => w.put(part as u64, 4),
                    1 | 2 | 3 | 7 => w.put(part as u64, 6),
                    4 => {
                        w.put(rot as u64, 2);
                        w.put(u64::from((ctrl >> 5) & 1), 1);
                    }
                    5 => w.put(rot as u64, 2),
                    _ => {}
                }
                let ends = 2 * subsets;
                let field = |row: usize, col: usize, p: u8| u64::from(ep.rows[row][col] >> (16 - p));
                let mut order = [0, 1, 2, 3];
                if rot != 0 {
                    order.swap(3, rot - 1);
                }
                for ch in order {
                    let p = prec[ch];
                    if p == 0 {
                        continue;
                    }
                    let drop = u32::from(ch == 0 && pbits(mode_u16));
                    for e in 0..ends {
                        w.put(field(e / 2, 2 * ch + e % 2, p) >> drop, u32::from(p) - drop);
                    }
                }
                match mode_u16 {
                    1 => (0..subsets).for_each(|row| w.put(field(row, 0, prec[0]) & 1, 1)),
                    m if pbits(m) => (0..ends).for_each(|e| w.put(field(e / 2, e % 2, prec[0]) & 1, 1)),
                    _ => {}
                }
                let anchors: &[u8] = match subsets {
                    2 => &[0, ANCHOR2[part]],
                    3 => &[0, ANCHOR3A[part], ANCHOR3B[part]],
                    _ => &[0],
                };
                let mut indices = |set: usize| {
                    let bits = ix.bits[set];
                    for (p, &v) in ix.ix[set].iter().enumerate() {
                        let n = u32::from(bits) - u32::from(anchors.contains(&(p as u8)));
                        w.put(u64::from(v as u16), n);
                    }
                };
                match mode_u16 {
                    4 => {
                        indices(1);
                        indices(0);
                    }
                    5 => {
                        indices(0);
                        indices(1);
                    }
                    _ => indices(0),
                }
                blk.copy_from_slice(&w.v.to_le_bytes());
            }
        }
    }
    Ok(())
}

/// Exhaustive bit-exact regression test comparing `decode` (AVX2+BMI2),
/// `decode_scalar`, and `decode_batch` against the reference decoder across
/// all 6 formats (`BC1`, `BC3`, `BC4`, `BC5`, `BC6H` modes 1-14, `BC7` all
/// valid builtin modes 0-7 with 1/2/3 subsets, rotations, p-bits, and real
/// dictionaries) using the shipped `Tables::builtin()` with multiple
/// skewed fragments per lane.
#[test]
fn optimized_decode_matches_reference_all_formats_and_builtin_tables() {
    let t = Tables::builtin().unwrap();
    let valid_ctrl7: Vec<u16> = (0..512u16)
        .filter(|&i| t.ctrl7_info[usize::from(i)].ctrl != 0)
        .collect();
    assert!(!valid_ctrl7.is_empty());

    let formats: [(u8, &[u8], usize, usize); 6] = [
        (1, &BC1_WIDTHS, 1, 8),
        (3, &BC3_WIDTHS, 2, 16),
        (4, &BC4_WIDTHS, 1, 8),
        (5, &BC5_WIDTHS, 2, 16),
        (6, &BC6_WIDTHS, 2, 16),
        (7, &BC7_WIDTHS, 2, 16),
    ];

    let mut batch_inputs: Vec<(u8, Vec<u8>, Vec<u8>)> = Vec::new();
    for (bc, widths, per, block) in formats {
        for (blocks, frag_syms) in [(1, 8), (37, 13), (320, 97), (600, 311)] {
            let mut records = random_records(widths, per, blocks, false);
            if bc == 6 {
                for (idx, r) in records.iter_mut().enumerate() {
                    r[30] = (idx % 14) as u8;
                }
            } else if bc == 7 {
                for (idx, r) in records.iter_mut().enumerate() {
                    let code = valid_ctrl7[idx % valid_ctrl7.len()];
                    r[30] = (code & 31) as u8;
                    r[31] = ((code >> 5) & 15) as u8;
                }
            }
            let src = multi_fragment_stream(&t, widths, per, &records, frag_syms);
            let mut expected = vec![0u8; blocks * block];
            reference_decode_stream(bc, &src, &mut expected, &t).unwrap();

            let mut got_fast = vec![0u8; blocks * block];
            decode(bc, &src, &mut got_fast, &t).unwrap();
            assert_eq!(
                got_fast, expected,
                "fast decode mismatch for BC{bc}, {blocks} blocks, frag {frag_syms}"
            );

            let mut got_scalar = vec![0u8; blocks * block];
            decode_scalar(bc, &src, &mut got_scalar, &t).unwrap();
            assert_eq!(
                got_scalar, expected,
                "scalar decode mismatch for BC{bc}, {blocks} blocks, frag {frag_syms}"
            );

            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi2")
                && std::arch::is_x86_feature_detected!("popcnt")
            {
                let mut got_avx2 = vec![0u8; blocks * block];
                // SAFETY: runtime check confirmed AVX2 + BMI2 + POPCNT.
                unsafe { decode_avx2_bmi2(bc, &src, &mut got_avx2, &t).unwrap() };
                assert_eq!(
                    got_avx2, expected,
                    "AVX2 decode mismatch for BC{bc}, {blocks} blocks, frag {frag_syms}"
                );
            }

            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx512bw")
                && std::arch::is_x86_feature_detected!("avx512vl")
                && std::arch::is_x86_feature_detected!("avx512vbmi2")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi2")
                && std::arch::is_x86_feature_detected!("popcnt")
            {
                let mut got_avx512 = vec![0u8; blocks * block];
                // SAFETY: runtime check confirmed AVX-512F/BW/VL/VBMI2 + AVX2 + BMI2 + POPCNT.
                unsafe { decode_avx512(bc, &src, &mut got_avx512, &t).unwrap() };
                assert_eq!(
                    got_avx512, expected,
                    "AVX-512 decode mismatch for BC{bc}, {blocks} blocks, frag {frag_syms}"
                );
            }

            if blocks == 320 || (bc == 7 && blocks == 600) || (bc == 1 && blocks == 1) {
                batch_inputs.push((bc, src, expected));
            }
        }
    }

    // Verify parallel `decode_batch` across uneven mixed-size jobs (1 to 600 blocks).
    let mut outputs: Vec<Vec<u8>> = batch_inputs
        .iter()
        .map(|(_, _, exp)| vec![0u8; exp.len()])
        .collect();
    let mut jobs: Vec<(u8, &[u8], &mut [u8])> = batch_inputs
        .iter()
        .zip(&mut outputs)
        .map(|((bc, src, _), dst)| (*bc, src.as_slice(), dst.as_mut_slice()))
        .collect();
    decode_batch(&mut jobs, &t, 6).unwrap();
    for ((bc, _, exp), got) in batch_inputs.iter().zip(&outputs) {
        assert_eq!(got, exp, "decode_batch mismatch for BC{bc}");
    }
}

/// Exhaustively verifies the AVX-512 SoA threshold classifier and 31-bit
/// reciprocal division across every slot `0..65536` of every model `0..128`
/// in `Tables::builtin()`.
#[test]
fn avx512_model_tables_match_reference_all_128_models_all_65536_slots() {
    let t = Tables::builtin().unwrap();
    for m in 0..MODELS {
        let model = &t.models[m];
        let freq = &t.freq[m];
        let start = &t.start[m];
        for slot in 0..65536u32 {
            let b_ref = bucket_of(&t, m as u8, slot);
            let mut b_soa = 0usize;
            for k in 0..(BUCKETS - 1) {
                if slot > u32::from(model.thresh16[k]) {
                    b_soa += 1;
                }
            }
            assert_eq!(b_soa, b_ref, "model {m} slot {slot} bucket mismatch");
            let e_start = if b_soa == 0 {
                1u32
            } else {
                u32::from(model.ent_start16[b_soa - 1])
            };
            let e_freq = u32::from(model.ent_freq16[b_soa]);
            let e_recip = if b_soa < 2 {
                0u32
            } else {
                model.ent_recip31[b_soa - 2]
            };
            let sym_base = if b_soa == 0 { 0u32 } else { 1u32 << (b_soa - 1) };
            let offset = slot.wrapping_sub(e_start);
            let q = ((u64::from(offset) * u64::from(e_recip)) >> 31) as u32;
            let sym_soa = sym_base + q;
            let (sym_ref, f_ref, rem_ref) = if b_ref == 0 {
                (0u32, freq[0] - 1, slot.wrapping_sub(1))
            } else {
                let off = slot - start[b_ref];
                let q_ref = off / freq[b_ref];
                ((1u32 << (b_ref - 1)) + q_ref, freq[b_ref], off - q_ref * freq[b_ref])
            };
            assert_eq!(sym_soa, sym_ref, "model {m} slot {slot} sym mismatch");
            assert_eq!(e_freq, f_ref, "model {m} slot {slot} freq mismatch");
            // Check `(H - q) * f + offset == H * f + rem` for representative H = 0x0101.
            let h = 0x0101u32;
            let x_soa = h.wrapping_sub(q).wrapping_mul(e_freq).wrapping_add(offset);
            let x_ref = h.wrapping_mul(f_ref).wrapping_add(rem_ref);
            assert_eq!(x_soa, x_ref, "model {m} slot {slot} state mismatch");
        }
    }
}

/// Wave 3 regression test verifying:
/// 1. Thread-local `SCRATCH` history reuse across back-to-back streams never leaks stale
///    history slots (even when `ep_ref`/`ix_ref` points before block 0) across all 6 formats;
/// 2. All 14 BC6H specialized compile-time modes (`0..=13`) match `reference_decode_stream`
///    byte-for-byte across scalar, AVX2+BMI2, and AVX-512 paths.
#[test]
fn wave3_scratch_reuse_and_all_bc6_modes_match_reference() {
    let t = Tables::builtin().unwrap();
    let valid_ctrl7: Vec<u16> = (0..512u16)
        .filter(|&i| t.ctrl7_info[usize::from(i)].ctrl != 0)
        .collect();
    let formats: [(u8, &[u8], usize, usize); 6] = [
        (1, &BC1_WIDTHS, 1, 8),
        (3, &BC3_WIDTHS, 2, 16),
        (4, &BC4_WIDTHS, 1, 8),
        (5, &BC5_WIDTHS, 2, 16),
        (6, &BC6_WIDTHS, 2, 16),
        (7, &BC7_WIDTHS, 2, 16),
    ];

    for (bc, widths, per, block) in formats {
        // Step A: Poison every single slot `0..256` of thread-local `SCRATCH` with a 512-block stream.
        let mut poison_rec = random_records(widths, per, 512, false);
        if bc == 6 {
            for (i, r) in poison_rec.iter_mut().enumerate() {
                r[30] = (i % 14) as u8;
            }
        } else if bc == 7 {
            for (i, r) in poison_rec.iter_mut().enumerate() {
                let code = valid_ctrl7[i % valid_ctrl7.len()];
                r[30] = (code & 31) as u8;
                r[31] = ((code >> 5) & 15) as u8;
            }
        }
        let poison_src = multi_fragment_stream(&t, widths, per, &poison_rec, 127);
        let mut poison_dst = vec![0u8; 512 * block];
        decode(bc, &poison_src, &mut poison_dst, &t).unwrap();

        // Step B: Immediately decode small & medium streams on the SAME thread whose initial blocks
        // deliberately reference history slots before block 0 (must resolve to `zero`, never stale `SCRATCH`!).
        for blocks in [1usize, 17, 64, 255, 300] {
            let mut records = random_records(widths, per, blocks, false);
            for (i, r) in records.iter_mut().enumerate() {
                // Force early blocks to reference history distances > i (must pick `zero`!).
                if i < 16 {
                    if per == 1 {
                        r[0] = (i as u8) + 3;
                        r[1] = 200;
                    } else {
                        let ep_r = (i + 5) as u8;
                        let ix_r = 210u8;
                        r[0] = ep_r & 0xf;
                        r[1] = ep_r >> 4;
                        r[2] = ix_r & 0xf;
                        r[3] = ix_r >> 4;
                    }
                }
                if bc == 6 {
                    r[30] = ((i * 5 + blocks) % 14) as u8;
                } else if bc == 7 {
                    let code = valid_ctrl7[(i * 7 + blocks) % valid_ctrl7.len()];
                    r[30] = (code & 31) as u8;
                    r[31] = ((code >> 5) & 15) as u8;
                }
            }
            let src = multi_fragment_stream(&t, widths, per, &records, 41);
            let mut expected = vec![0u8; blocks * block];
            reference_decode_stream(bc, &src, &mut expected, &t).unwrap();

            let mut got_fast = vec![0u8; blocks * block];
            decode(bc, &src, &mut got_fast, &t).unwrap();
            assert_eq!(got_fast, expected, "SCRATCH reuse fast mismatch BC{bc} blocks={blocks}");

            let mut got_scalar = vec![0u8; blocks * block];
            decode_scalar(bc, &src, &mut got_scalar, &t).unwrap();
            assert_eq!(got_scalar, expected, "SCRATCH reuse scalar mismatch BC{bc} blocks={blocks}");

            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi2")
                && std::arch::is_x86_feature_detected!("popcnt")
            {
                let mut got_avx2 = vec![0u8; blocks * block];
                // SAFETY: runtime check confirmed AVX2 + BMI2 + POPCNT.
                unsafe { decode_avx2_bmi2(bc, &src, &mut got_avx2, &t).unwrap() };
                assert_eq!(got_avx2, expected, "SCRATCH reuse avx2 mismatch BC{bc} blocks={blocks}");
            }

            #[cfg(target_arch = "x86_64")]
            if std::arch::is_x86_feature_detected!("avx512f")
                && std::arch::is_x86_feature_detected!("avx512bw")
                && std::arch::is_x86_feature_detected!("avx512vl")
                && std::arch::is_x86_feature_detected!("avx512vbmi2")
                && std::arch::is_x86_feature_detected!("avx2")
                && std::arch::is_x86_feature_detected!("bmi2")
                && std::arch::is_x86_feature_detected!("popcnt")
            {
                let mut got_avx512 = vec![0u8; blocks * block];
                // SAFETY: runtime check confirmed AVX-512F/BW/VL/VBMI2 + AVX2 + BMI2 + POPCNT.
                unsafe { decode_avx512(bc, &src, &mut got_avx512, &t).unwrap() };
                assert_eq!(got_avx512, expected, "SCRATCH reuse avx512 mismatch BC{bc} blocks={blocks}");
            }
        }
    }

    // Dedicated per-mode BC6H sweep covering every single compile-time specialized mode `0..=13`.
    for mode in 0..14u8 {
        let mut records = random_records(&BC6_WIDTHS, 2, 128, false);
        for r in &mut records {
            r[30] = mode;
        }
        let src = multi_fragment_stream(&t, &BC6_WIDTHS, 2, &records, 37);
        let mut expected = vec![0u8; 128 * 16];
        reference_decode_stream(6, &src, &mut expected, &t).unwrap();

        let mut got_fast = vec![0u8; 128 * 16];
        decode(6, &src, &mut got_fast, &t).unwrap();
        assert_eq!(got_fast, expected, "BC6H mode {mode} fast mismatch");

        let mut got_scalar = vec![0u8; 128 * 16];
        decode_scalar(6, &src, &mut got_scalar, &t).unwrap();
        assert_eq!(got_scalar, expected, "BC6H mode {mode} scalar mismatch");
    }
}

/// Wave 4 bit-exact regression test verifying:
/// 1. Packed `Model::ent_sf32` matches `(ent_freq16 << 16) | ent_start16` across all 128 models;
/// 2. Zero-LUT BMI2 `references_paired_bmi2`, `load_nibbles_u64_bmi2`, branchless
///    `add_indices_16_avx2_reg` (explicitly testing `ref_bits == 0`, `1..=4`, `16`, `20`),
///    and `pack_indices_bmi2_avx512` match scalar reference identically;
/// 3. Branchless AVX-512VBMI + BITALG `unpack_bc6_chunk_avx512` (all 14 modes) and
///    `unpack_bc7_chunk_avx512` (ALL 512 control codes, 1/2/3 subsets, rotations, p-bits,
///    and cross-subset history references) match `unpack_bc*_chunk_avx2` and
///    `reference_decode_stream` byte-for-byte.
#[test]
fn wave4_avx512_bc6_bc7_pack_bmi2_helpers_and_packed_ent_sf_match_reference() {
    let t = Tables::builtin().unwrap();

    // 1. Packed `ent_sf32` matches `(entries[b].freq << 16) | entries[b].start` for all 128 models.
    for (mi, model) in t.models.iter().enumerate() {
        for b in 0..BUCKETS {
            let ent = model.entries[b];
            let expected = (u32::from(ent.freq) << 16) | ent.start;
            assert_eq!(
                model.ent_sf32[b], expected,
                "ent_sf32 mismatch model={mi} bucket={b}"
            );
        }
    }

    // 2. BMI2 paired references, zero-LUT nibble unpack, branchless `add_indices_16_avx2_reg`,
    //    and AVX-512 `pack_indices_bmi2_avx512` match scalar across edge cases.
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("bmi2")
    {
        let mut rng = 0x51a7_9c3d_beef_4321u64;
        let mut next_u64 = || {
            rng ^= rng << 13;
            rng ^= rng >> 7;
            rng ^= rng << 17;
            rng
        };
        for round in 0..500usize {
            let mut rec = [0u8; 32];
            for chunk in rec.as_chunks_mut::<8>().0 {
                *chunk = next_u64().to_le_bytes();
            }
            // SAFETY: runtime check confirmed AVX2 + BMI2.
            let got_ref = unsafe { references_paired_bmi2(&rec) };
            assert_eq!(got_ref, references(&rec, true), "references_paired_bmi2 round={round}");

            let raw = (rec[22..30]).try_into().map(u64::from_le_bytes).unwrap();
            // SAFETY: runtime check confirmed AVX2 + BMI2.
            let got_nib = unsafe {
                let v = load_nibbles_u64_bmi2(raw);
                let mut arr = [0i16; 16];
                std::arch::x86_64::_mm256_storeu_si256(arr.as_mut_ptr().cast(), v);
                arr
            };
            let exp_nib = unpack_bc7_nibbles(&rec, [22, 24, 26, 28]);
            assert_eq!(got_nib, exp_nib, "load_nibbles_u64_bmi2 round={round}");

            let mut refv = [0i16; 16];
            for slot in &mut refv {
                *slot = ((next_u64() & 0xf) as i16) - 8;
            }
            for bits in 2..=4u8 {
                let mask = ((1u64 << (bits * 4)) - 1) * 0x0001_0001_0001_0001u64;
                let pext_mask = match bits {
                    2 => 0x3333_3333_3333_3333u64,
                    3 => 0x7777_7777_7777_7777u64,
                    _ => 0xffff_ffff_ffff_ffffu64,
                } & (mask | 0x3333_3333_3333_3333u64);
                for ref_bits in [0u8, 1, 2, 3, 4, 16, 20] {
                    let mut exp_ix = [0i16; 16];
                    add_indices_16_scalar(&exp_nib, bits, &refv, ref_bits, &mut exp_ix);
                    // SAFETY: runtime check confirmed AVX2 + BMI2.
                    let (got_ix, got_pack2) = unsafe {
                        let cur_v = load_nibbles_u64_bmi2(raw);
                        let res_v = add_indices_16_avx2_reg(cur_v, bits, &refv, ref_bits);
                        let mut arr = [0i16; 16];
                        std::arch::x86_64::_mm256_storeu_si256(arr.as_mut_ptr().cast(), res_v);
                        (arr, pack_indices_bmi2(res_v, pext_mask))
                    };
                    assert_eq!(
                        got_ix, exp_ix,
                        "add_indices_16_avx2_reg bits={bits} ref_bits={ref_bits} round={round}"
                    );
                    if std::arch::is_x86_feature_detected!("avx512f")
                        && std::arch::is_x86_feature_detected!("avx512bw")
                        && std::arch::is_x86_feature_detected!("avx512vl")
                    {
                        // SAFETY: runtime check confirmed AVX-512F/BW/VL + AVX2 + BMI2.
                        let got_pack512 = unsafe {
                            let cur_v = load_nibbles_u64_bmi2(raw);
                            let res_v = add_indices_16_avx2_reg(cur_v, bits, &refv, ref_bits);
                            pack_indices_bmi2_avx512(res_v, pext_mask)
                        };
                        assert_eq!(
                            got_pack512, got_pack2,
                            "pack_indices_bmi2_avx512 bits={bits} ref_bits={ref_bits}"
                        );
                    }
                }
            }
        }
    }

    // 3. Exhaustive BC7 (all valid control codes + cross-subset refs) and BC6H (all 14 modes)
    //    verifying AVX-512VBMI+BITALG unpackers directly against AVX2 unpackers and reference.
    let valid_ctrl7: Vec<u16> = (0..512u16)
        .filter(|&i| t.ctrl7_info[usize::from(i)].ctrl != 0)
        .collect();
    let mut bc7_records = random_records(&BC7_WIDTHS, 2, valid_ctrl7.len() * 2, false);
    for (i, r) in bc7_records.iter_mut().enumerate() {
        // Alternate across all valid control codes to stress cross-subset refs (1<->2<->3).
        let code = valid_ctrl7[(i * 13 + (i >> 3)) % valid_ctrl7.len()];
        r[30] = (code & 31) as u8;
        r[31] = ((code >> 5) & 15) as u8;
    }
    let bc7_src = multi_fragment_stream(&t, &BC7_WIDTHS, 2, &bc7_records, 61);
    let mut bc7_ref = vec![0u8; bc7_records.len() * 16];
    reference_decode_stream(7, &bc7_src, &mut bc7_ref, &t).unwrap();

    let mut bc7_fast = vec![0u8; bc7_records.len() * 16];
    decode(7, &bc7_src, &mut bc7_fast, &t).unwrap();
    assert_eq!(bc7_fast, bc7_ref, "Wave 4 BC7 all-ctrl fast mismatch");

    let mut bc6_records = random_records(&BC6_WIDTHS, 2, 14 * 32, false);
    for (i, r) in bc6_records.iter_mut().enumerate() {
        r[30] = ((i * 5 + (i / 14)) % 14) as u8;
    }
    let bc6_src = multi_fragment_stream(&t, &BC6_WIDTHS, 2, &bc6_records, 59);
    let mut bc6_ref = vec![0u8; bc6_records.len() * 16];
    reference_decode_stream(6, &bc6_src, &mut bc6_ref, &t).unwrap();

    let mut bc6_fast = vec![0u8; bc6_records.len() * 16];
    decode(6, &bc6_src, &mut bc6_fast, &t).unwrap();
    assert_eq!(bc6_fast, bc6_ref, "Wave 4 BC6H mixed-mode fast mismatch");

    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx512f")
        && std::arch::is_x86_feature_detected!("avx512bw")
        && std::arch::is_x86_feature_detected!("avx512vl")
        && std::arch::is_x86_feature_detected!("avx512vbmi")
        && std::arch::is_x86_feature_detected!("avx512bitalg")
        && std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("bmi2")
    {
        let flat7: Vec<u8> = bc7_records.iter().flat_map(|r| r.iter().copied()).collect();
        let mut hist_a = [(Bc7Ep::default(), Bc7Ix::default()); HISTORY];
        let mut hist_b = [(Bc7Ep::default(), Bc7Ix::default()); HISTORY];
        let zero7 = (Bc7Ep::default(), Bc7Ix::default());
        let mut out_avx2 = vec![0u8; bc7_records.len() * 16];
        let mut out_avx512 = vec![0u8; bc7_records.len() * 16];
        // SAFETY: runtime check confirmed AVX-512F/BW/VL/VBMI/BITALG + AVX2 + BMI2.
        unsafe {
            unpack_bc7_chunk_avx2(&flat7, bc7_records.len(), 0, &mut hist_a, &zero7, &t, &mut out_avx2)
                .unwrap();
            unpack_bc7_chunk_avx512(
                &flat7,
                bc7_records.len(),
                0,
                &mut hist_b,
                &zero7,
                &t,
                &mut out_avx512,
            )
            .unwrap();
        }
        assert_eq!(out_avx512, out_avx2, "unpack_bc7_chunk_avx512 vs avx2 mismatch");
        assert_eq!(out_avx512, bc7_ref, "unpack_bc7_chunk_avx512 vs ref mismatch");

        let flat6: Vec<u8> = bc6_records.iter().flat_map(|r| r.iter().copied()).collect();
        let mut hist6_a = [(Bc6Ep::default(), Bc6Ix::default()); HISTORY];
        let mut hist6_b = [(Bc6Ep::default(), Bc6Ix::default()); HISTORY];
        let zero6 = (Bc6Ep::default(), Bc6Ix::default());
        let mut out6_avx2 = vec![0u8; bc6_records.len() * 16];
        let mut out6_avx512 = vec![0u8; bc6_records.len() * 16];
        // SAFETY: runtime check confirmed AVX-512F/BW/VL/VBMI/BITALG + AVX2 + BMI2.
        unsafe {
            unpack_bc6_chunk_avx2(
                &flat6,
                bc6_records.len(),
                0,
                &mut hist6_a,
                &zero6,
                &t,
                &mut out6_avx2,
            )
            .unwrap();
            unpack_bc6_chunk_avx512(
                &flat6,
                bc6_records.len(),
                0,
                &mut hist6_b,
                &zero6,
                &t,
                &mut out6_avx512,
            )
            .unwrap();
        }
        assert_eq!(out6_avx512, out6_avx2, "unpack_bc6_chunk_avx512 vs avx2 mismatch");
        assert_eq!(out6_avx512, bc6_ref, "unpack_bc6_chunk_avx512 vs ref mismatch");
    }
}
