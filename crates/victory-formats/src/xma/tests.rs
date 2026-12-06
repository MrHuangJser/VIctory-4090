use super::*;

/// Writes `value` as `n` bits, MSB first, at bit `pos`.
fn put_bits(data: &mut [u8], pos: usize, n: u32, value: u32) {
    for i in 0..n as usize {
        if value >> (n as usize - 1 - i) & 1 == 1 {
            data[(pos + i) / 8] |= 1 << (7 - (pos + i) % 8);
        }
    }
}

/// MSB-first bit writer for building valid synthetic XMA2 frames in tests & benchmarks.
struct BitWriter {
    data: Vec<u8>,
    bits: usize,
}

impl BitWriter {
    fn new() -> Self {
        Self { data: Vec::new(), bits: 0 }
    }

    fn put(&mut self, n: u32, value: u32) {
        for i in 0..n as usize {
            let byte = self.bits >> 3;
            if byte >= self.data.len() {
                self.data.push(0);
            }
            if (value >> (n as usize - 1 - i)) & 1 != 0 {
                self.data[byte] |= 1 << (7 - (self.bits & 7));
            }
            self.bits += 1;
        }
    }

    fn put_vlc(&mut self, vlc: &Vlc, sym: i32) {
        let &(code, len, _) = vlc
            .codes
            .iter()
            .find(|&&(_, _, s)| s == sym)
            .expect("symbol in VLC table");
        self.put(u32::from(len), code >> (32 - u32::from(len)));
    }

    /// Patches the 15-bit frame length field at bit 0 and returns `(bytes, bits)`.
    fn finish(mut self) -> (Vec<u8>, usize) {
        // Trailing "more frames" bit = 0; decoder checks `consumed <= len`.
        self.put(2, 0);
        let total = self.bits;
        assert!(total > LENGTH_BITS as usize && total < 0x7fff);
        // Clear and rewrite first 15 bits.
        self.data[0] &= 0x00;
        self.data[1] &= 0x01;
        put_bits(&mut self.data, 0, LENGTH_BITS, total as u32);
        (self.data, total)
    }
}

/// Synthesizes a valid XMA2 frame (mono or stereo, `subframes` in `1, 2, 4`)
/// exercising `tile_header`, `channel_transform`, `scale_factors` (initial + RL
/// reuse), `vec4` (zero, nonzero, and vec2/vec1 escape), `run_level` (normal +
/// escape), dequantization, `imdct_half`, `window_overlap`, and `pcm_convert`.
fn synth_valid_frame(
    channels: usize,
    subframes: usize,
    transform: bool,
    seed: u64,
) -> (Vec<u8>, usize) {
    let c = codes();
    let mut rng = Noise(seed | 1);
    let mut w = BitWriter::new();
    let subframe_len = FRAME_SAMPLES / subframes;
    let shift = match subframe_len {
        512 => 0u32,
        256 => 1,
        128 => 2,
        _ => unreachable!(),
    };
    let dec_ref = Decoder::new(channels, 48_000);
    let table_idx = log2(FRAME_SAMPLES / subframe_len) as usize;
    let num_bands = dec_ref.num_sfb[table_idx];
    let esc_len = log2(subframe_len - 1) + 1;

    // Reserve 15-bit length field.
    w.put(LENGTH_BITS, 0);
    // tile_header: fixed = 1 (all channels share subframe lengths).
    w.put(1, 1);
    for sf in 0..subframes {
        let off = sf * subframe_len;
        if off != FRAME_SAMPLES - MIN_SUBFRAME {
            if shift == 0 {
                w.put(1, 0);
            } else {
                w.put(1, 1);
                w.put(1, shift - 1);
            }
        }
    }
    // Post-processing transform (stereo): 0 (none).
    if channels > 1 {
        w.put(1, 0);
    }
    // DRC gain (8 bits) + trim flag (0).
    w.put(8, 0);
    w.put(1, 0);

    let nz_vec4: Vec<i32> = c
        .vec4
        .codes
        .iter()
        .map(|&(_, _, s)| s)
        .filter(|&s| s > 0)
        .collect();
    let normal_coef0: Vec<i32> = c
        .coef[0]
        .codes
        .iter()
        .map(|&(_, _, s)| s)
        .filter(|&s| s > 1 && COEF0_RUN[s as usize] <= 6)
        .collect();
    let normal_coef1: Vec<i32> = c
        .coef[1]
        .codes
        .iter()
        .map(|&(_, _, s)| s)
        .filter(|&s| s > 1 && COEF1_RUN[s as usize] <= 6)
        .collect();
    let normal_sfrl: Vec<i32> = c
        .scale_rl
        .codes
        .iter()
        .map(|&(_, _, s)| s)
        .filter(|&s| s > 1 && SCALE_RL_RUN[s as usize] <= 3)
        .collect();
    let normal_vec2: Vec<i32> = c.vec2.codes.iter().map(|&(_, _, s)| s).filter(|&s| s >= 0).collect();

    for sf in 0..subframes {
        // Extended header fill bits = 0, reserved bit = 0.
        w.put(1, 0);
        w.put(1, 0);
        // channel_transform.
        if channels > 1 {
            w.put(1, 0); // channel transform bit
            if transform {
                w.put(1, 0); // transform = true
                if sf % 2 == 0 {
                    w.put(1, 1); // all bands transformed
                } else {
                    w.put(1, 0);
                    for b in 0..num_bands {
                        w.put(1, ((b + sf) & 1) as u32);
                    }
                }
            } else {
                w.put(1, 1);
                w.put(1, 0);
            }
        }
        // transmit_coefs = 1 for all channels.
        for _ in 0..channels {
            w.put(1, 1);
        }
        // transmit_num_vec_coeffs = 1 (half vec4, half run-level).
        w.put(1, 1);
        let num_bits = log2(subframe_len.div_ceil(4)) + 1;
        let vec_quads = (subframe_len / 4) / 2;
        for _ in 0..channels {
            w.put(num_bits, vec_quads as u32);
        }
        // quant_step: 6-bit signed (e.g. -8).
        w.put(6, (-8i32 as u32) & 0x3f);
        if channels > 1 {
            w.put(3, 2); // modifier_len = 2
            for ch in 0..channels {
                if ch == 1 {
                    w.put(1, 1);
                    w.put(2, 1);
                } else {
                    w.put(1, 0);
                }
            }
        }
        // scale_factors.
        for _ in 0..channels {
            if sf == 0 {
                // cur_subframe == 0 -> initial scale factors (no reuse bit).
                w.put(2, 1); // scale_factor_step = 2
                for b in 0..num_bands {
                    let delta = [0, 1, -1, 2, -2][(b + rng.below(5)) % 5];
                    w.put_vlc(&c.scale, delta);
                }
            } else {
                w.put(1, 1); // update via scale_rl
                let mut band = 0usize;
                while band + 4 < num_bands {
                    let sym = normal_sfrl[rng.below(normal_sfrl.len())];
                    let skip = SCALE_RL_RUN[sym as usize] as usize;
                    if band + skip >= num_bands {
                        break;
                    }
                    w.put_vlc(&c.scale_rl, sym);
                    w.put(1, (rng.next() & 1) as u32);
                    band += skip + 1;
                }
                w.put_vlc(&c.scale_rl, 1); // EOB
            }
        }
        // coefficients for each channel.
        for ch in 0..channels {
            let table = (sf + ch) & 1;
            w.put(1, table as u32);
            // Vector coefficients: `vec_quads` quads.
            for q in 0..vec_quads {
                let kind = (q + rng.below(16)) % 16;
                if kind == 0 {
                    // All-zero quad.
                    w.put_vlc(&c.vec4, 0);
                } else if kind == 15 {
                    // vec4 escape -> 2 x vec2 (one normal, one vec1 escape).
                    w.put_vlc(&c.vec4, -1);
                    let s2 = normal_vec2[rng.below(normal_vec2.len())];
                    w.put_vlc(&c.vec2, s2);
                    let v0 = (s2 >> 4) & 0xf;
                    let v1 = s2 & 0xf;
                    // Second pair via vec1.
                    w.put_vlc(&c.vec2, -1);
                    let v2 = 1 + rng.below(20) as i32;
                    let v3 = 0;
                    w.put_vlc(&c.vec1, v2);
                    w.put_vlc(&c.vec1, v3);
                    for v in [v0, v1, v2, v3] {
                        if v != 0 {
                            w.put(1, (rng.next() & 1) as u32);
                        }
                    }
                } else {
                    let sym = nz_vec4[rng.below(nz_vec4.len())];
                    w.put_vlc(&c.vec4, sym);
                    for sh in [12, 8, 4, 0] {
                        if ((sym >> sh) & 0xf) != 0 {
                            w.put(1, (rng.next() & 1) as u32);
                        }
                    }
                }
            }
            // Run-level coefficients from `vec_quads * 4` to `subframe_len`.
            let mut off = vec_quads * 4;
            let norm = if table == 1 { &normal_coef1 } else { &normal_coef0 };
            let runs: &[u16] = if table == 1 { &COEF1_RUN } else { &COEF0_RUN };
            let mut did_esc = false;
            while off + 10 < subframe_len {
                if !did_esc && off > vec_quads * 4 + 16 {
                    did_esc = true;
                    // Escape code 0: 8-bit large_value + run + sign.
                    w.put_vlc(&c.coef[table], 0);
                    w.put(1, 0); // 8-bit value
                    w.put(8, 37);
                    w.put(1, 1);
                    w.put(1, 1);
                    w.put(1, 0); // esc_len run + 4
                    w.put(esc_len, 2);
                    w.put(1, 1); // positive
                    off += 7;
                    continue;
                }
                let sym = norm[rng.below(norm.len())];
                let r = runs[sym as usize] as usize;
                if off + r >= subframe_len {
                    break;
                }
                w.put_vlc(&c.coef[table], sym);
                w.put(1, (rng.next() & 1) as u32);
                off += r + 1;
            }
            if off < subframe_len {
                w.put_vlc(&c.coef[table], 1); // EOB
            }
        }
    }
    w.finish()
}

/// A damaged packet whose first frame says it is 0 bits long: finding
/// the frame after a later one must give up, not walk in place forever
/// (found by random-input testing).
#[test]
fn a_zero_length_frame_before_the_start_ends_the_search() {
    let mut data = vec![0u8; PACKET_BYTES];
    // Two frames, the first at payload bit 0; its 15-bit length stays 0.
    put_bits(&mut data, 0, 32, 2 << 26);
    let start = HEADER_BITS + 100;
    put_bits(&mut data, start, LENGTH_BITS, 200);
    let frame = read_frame(&data, start).expect("the frame at `start` is well formed");
    assert_eq!(frame.bits, 200);
    assert_eq!(frame.next, None);
}

/// A frame that crosses a packet where no frame begins (a full
/// continuation) and ends in another such packet, followed by padding: the
/// next frame is the first one of the next packet that has frames, not the
/// padding the frame ended in.
#[test]
fn the_frame_after_continuation_packets_starts_in_the_next_packet_with_frames() {
    let mut data = vec![0u8; 4 * PACKET_BYTES];
    let header = |frames: u32, first: u32| (frames << 26) | (first << 11);
    put_bits(&mut data, 0, 32, header(2, 0));
    // Packet 1 is all of one frame; packet 2 holds only its last 64 bits.
    put_bits(&mut data, PACKET_BITS, 32, header(0, 0x7fff));
    put_bits(&mut data, 2 * PACKET_BITS, 32, header(0, 64));
    put_bits(&mut data, 3 * PACKET_BITS, 32, header(1, 0));
    // A first frame of 16000 bits, then one from the end of its payload
    // through packets 1 and 2.
    let second = HEADER_BITS + 16000;
    put_bits(&mut data, HEADER_BITS, LENGTH_BITS, 16000);
    let tail = PACKET_BITS - second;
    let bits = tail + (PACKET_BITS - HEADER_BITS) + 64;
    put_bits(&mut data, second, LENGTH_BITS, bits as u32);
    put_bits(&mut data, 3 * PACKET_BITS + HEADER_BITS, LENGTH_BITS, 100);
    let first = read_frame(&data, HEADER_BITS).unwrap();
    assert_eq!(first.next, Some(second));
    let frame = read_frame(&data, second).unwrap();
    assert_eq!(frame.bits, bits);
    assert_eq!(frame.next, Some(3 * PACKET_BITS + HEADER_BITS));
    assert_eq!(read_frame(&data, 3 * PACKET_BITS + HEADER_BITS).unwrap().next, None);
}

/// The direct sum `imdct_half` stands for (FFmpeg's naive inverse MDCT:
/// the standard formula, negated).
fn imdct_reference(input: &[f32]) -> Vec<f32> {
    let n = input.len();
    (0..n)
        .map(|j| {
            let t = (j + n / 2) as f64 + 0.5 + n as f64 / 2.0;
            -(input
                .iter()
                .enumerate()
                .map(|(k, &x)| x as f64 * (std::f64::consts::PI / n as f64 * t * (k as f64 + 0.5)).cos())
                .sum::<f64>() as f32)
        })
        .collect()
}

#[test]
fn fast_imdct_matches_the_direct_sum() {
    for n in [128usize, 256, 512] {
        let input: Vec<f32> = (0..n).map(|i| ((i * 7919) % 97) as f32 - 48.0).collect();
        let mut fast = vec![0f32; n];
        imdct_half(&input, &mut fast, 1.0);
        let reference = imdct_reference(&input);
        for (a, b) in fast.iter().zip(&reference) {
            assert!((a - b).abs() < 1e-2 * (1.0 + b.abs()), "n {n}: {a} vs {b}");
        }
    }
}

/// The transform as it was before [`Rotations`]: every rotation worked
/// out again on each call, the FFT on two fresh buffers.
fn imdct_half_untabled(input: &[f32], out: &mut [f32], scale: f32) {
    let n = input.len();
    let m = n / 2;
    let mut re = vec![0f64; m];
    let mut im = vec![0f64; m];
    for k in 0..m {
        let (a, b) = (input[2 * k] as f64, input[n - 1 - 2 * k] as f64);
        let (s, c) = (-std::f64::consts::PI * k as f64 / n as f64).sin_cos();
        (re[k], im[k]) = (a * c - b * s, a * s + b * c);
    }
    let mut j = 0;
    for i in 1..m {
        let mut bit = m >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= m {
        let (ws, wc) = (-2.0 * std::f64::consts::PI / len as f64).sin_cos();
        for start in (0..m).step_by(len) {
            let (mut cr, mut ci) = (1.0, 0.0);
            for k in 0..len / 2 {
                let (a, b) = (start + k, start + k + len / 2);
                let (tr, ti) = (re[b] * cr - im[b] * ci, re[b] * ci + im[b] * cr);
                (re[b], im[b]) = (re[a] - tr, im[a] - ti);
                (re[a], im[a]) = (re[a] + tr, im[a] + ti);
                (cr, ci) = (cr * wc - ci * ws, cr * ws + ci * wc);
            }
        }
        len <<= 1;
    }
    for k in 0..m {
        let (s, c) = (-std::f64::consts::PI * (4 * k + 1) as f64 / (4 * n) as f64).sin_cos();
        let (wr, wi) = (re[k] * c - im[k] * s, re[k] * s + im[k] * c);
        out[n - 1 - 2 * k] = (wr as f32) * scale;
        out[2 * k] = -(wi as f32) * scale;
    }
}

/// Pseudo-random coefficients spread over many magnitudes, as dequantised
/// subframes are.
fn noise(n: usize, seed: u64) -> Vec<f32> {
    let mut state = seed | 1;
    (0..n)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mantissa = (state >> 40) as f32 / (1u64 << 24) as f32 - 0.5;
            mantissa * 2f32.powi((state % 24) as i32 - 4)
        })
        .collect()
}

/// The tables change nothing: every subframe size (and sizes the decoder
/// never uses, which build their tables on the spot) gives the bits the
/// untabled transform gives.
#[test]
fn tabled_imdct_gives_the_same_bits() {
    for n in [2usize, 4, 8, 16, 32, 64, 128, 256, 512, 1024, 2048] {
        for seed in 0..16 {
            let input = noise(n, seed * 7919 + n as u64);
            let scale = 2.0 / n as f32 / 32768.0;
            let mut tabled = vec![0f32; n];
            let mut untabled = vec![0f32; n];
            imdct_half(&input, &mut tabled, scale);
            imdct_half_untabled(&input, &mut untabled, scale);
            let tabled: Vec<u32> = tabled.iter().map(|v| v.to_bits()).collect();
            let untabled: Vec<u32> = untabled.iter().map(|v| v.to_bits()).collect();
            assert_eq!(tabled, untabled, "n {n}, seed {seed}");
        }
    }
    let mut out = [0f32; 0];
    imdct_half(&[], &mut out, 1.0);
}

/// The cached tables are the ones the sizes ask for.
#[test]
fn cached_rotations_match_their_sizes() {
    for (r, n) in rotations().iter().zip([128usize, 256, 512]) {
        let fresh = Rotations::new(n);
        assert_eq!((&r.pre_re, &r.pre_im), (&fresh.pre_re, &fresh.pre_im));
        assert_eq!((&r.post_re, &r.post_im), (&fresh.post_re, &fresh.post_im));
        assert_eq!(r.reversed, fresh.reversed);
        assert_eq!(
            (&r.twiddle_re, &r.twiddle_im),
            (&fresh.twiddle_re, &fresh.twiddle_im)
        );
        assert_eq!(r.pre_re.len(), n / 2);
        assert_eq!(r.twiddle_re.len(), n / 2 - 1);
        // The order is a permutation that undoes itself.
        for (i, &to) in r.reversed.iter().enumerate() {
            assert_eq!(r.reversed[to as usize] as usize, i);
        }
    }
}

/// Release benchmark of one inverse transform per subframe size, tabled
/// against untabled:
/// `cargo test --release -p victory-formats imdct_throughput -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn imdct_throughput() {
    for n in [128usize, 256, 512] {
        let inputs: Vec<Vec<f32>> = (0..64).map(|seed| noise(n, seed)).collect();
        let mut out = vec![0f32; n];
        let rounds = 20_000;
        let mut time = |f: fn(&[f32], &mut [f32], f32)| {
            let mut best = f64::MAX;
            for _ in 0..3 {
                let started = std::time::Instant::now();
                for i in 0..rounds {
                    f(
                        std::hint::black_box(&inputs[i % inputs.len()]),
                        &mut out,
                        1.0,
                    );
                    std::hint::black_box(&out);
                }
                best = best.min(started.elapsed().as_secs_f64() * 1e9 / rounds as f64);
            }
            best
        };
        let before = time(imdct_half_untabled);
        let after = time(imdct_half);
        println!(
            "n {n}: untabled {before:.0} ns, tabled {after:.0} ns, {:.1}x",
            before / after
        );
    }
}

/// Windowed MDCT blocks of a signal, put back together the way the
/// decoder does (half IMDCT, then window and overlap), give the signal.
#[test]
fn imdct_and_window_reconstruct_a_signal() {
    let n = 256;
    let signal: Vec<f32> = (0..n * 6).map(|i| (i as f32 * 0.05).sin() * 0.3).collect();
    // The 2n-sample sine window; its rising half is `sine_window(n)`.
    let window = |i: usize| ((i as f64 + 0.5) * std::f64::consts::PI / (2.0 * n as f64)).sin();
    let mut out = vec![0f32; n * 7];
    for block in 0..5 {
        let base = block * n;
        let coeffs: Vec<f32> = (0..n)
            .map(|k| {
                (0..2 * n)
                    .map(|i| {
                        let t = i as f64 + 0.5 + n as f64 / 2.0;
                        // FFmpeg's forward MDCT pairs with its inverse
                        // by sign.
                        -signal[base + i] as f64
                            * window(i)
                            * (std::f64::consts::PI / n as f64 * t * (k as f64 + 0.5)).cos()
                    })
                    .sum::<f64>() as f32
            })
            .collect();
        // The half output is the middle of the 2n window.
        let at = base + n / 2;
        imdct_half(&coeffs, &mut out[at..at + n], 2.0 / n as f32);
        if block > 0 {
            window_overlap(&mut out[at - n / 2..at + n / 2], &sine_window(n));
        }
    }
    for i in n..5 * n {
        assert!((out[i] - signal[i]).abs() < 1e-3, "{i}: {} vs {}", out[i], signal[i]);
    }
}

#[test]
fn packet_rejects_out_of_range_indices_and_partial_headers() {
    assert!(packet(&[0; 4], usize::MAX / PACKET_BYTES + 1).is_none());
    assert!(packet(&[0; 3], 0).is_none());
}

#[test]
fn payload_bytes_match_bit_reads_at_packet_edges() {
    let mut data: Vec<u8> = (0..3 * PACKET_BYTES).map(|i| (i * 37 + 11) as u8).collect();
    data[..4].copy_from_slice(&1u32.to_be_bytes()); // packet 1 belongs to another stream
    data[PACKET_BYTES..2 * PACKET_BYTES].fill(0xee);
    for edge in [HEADER_BITS + 8, PACKET_BITS, 3 * PACKET_BITS] {
        for pos in edge - 8..=edge {
            let mut bytes = Cursor { data: &data, pos };
            let mut bits = Cursor { data: &data, pos };
            let expected = bits.bits(8).map(|v| v as u8);
            assert_eq!(bytes.byte(), expected, "bit {pos}");
            if expected.is_some() {
                assert_eq!(bytes.pos, bits.pos);
            }
        }
    }
}

#[test]
fn packet_headers_and_frame_walk() {
    // Two packets: frame A (100 bits) and B (16300 bits, crossing into
    // packet 1 by 48 bits), then C (60 bits) in packet 1; the rest is
    // padding.
    let mut data = vec![0xffu8; 2 * PACKET_BYTES];
    let header = |frames: u32, first: u32| (frames << 26) | (first << 11);
    let bits = [(0, header(2, 0), 32), (PACKET_BITS, header(1, 48), 32)];
    let put = |data: &mut Vec<u8>, at: usize, value: u32, width: u32| {
        for i in 0..width as usize {
            let bit = (value >> (width as usize - 1 - i)) & 1;
            let p = at + i;
            data[p / 8] = (data[p / 8] & !(1 << (7 - p % 8))) | ((bit as u8) << (7 - p % 8));
        }
    };
    for &(at, v, w) in &bits {
        put(&mut data, at, v, w);
    }
    put(&mut data, 32, 100, 15);
    put(&mut data, 132, 16300, 15);
    let c_start = PACKET_BITS + 32 + 48;
    put(&mut data, c_start, 60, 15);
    let a = read_frame(&data, 32).unwrap();
    assert_eq!((a.bits, a.next), (100, Some(132)));
    let b = read_frame(&data, 132).unwrap();
    assert_eq!((b.bits, b.next), (16300, Some(c_start)));
    // Its last bits come from after packet 1's header.
    assert_eq!(b.data.len(), 16300usize.div_ceil(8));
    assert_eq!(b.data.last(), Some(&0xf0)); // unused bits stay zero
    let c = read_frame(&data, c_start).unwrap();
    assert_eq!(c.bits, 60);
    // C was packet 1's only frame: the next would be in packet 2.
    assert_eq!(c.next, None);
}

/// Deterministic noise: xorshift64, as in BCPack's noise test.
struct Noise(u64);

impl Noise {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    /// A number below `n`.
    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }

    /// `len` bytes of even noise, or of mostly zeros (`density` 1) or
    /// mostly ones (2), which take other paths through a frame.
    fn bytes(&mut self, len: usize, density: usize) -> Vec<u8> {
        (0..len)
            .map(|_| {
                let r = self.next();
                let (a, b, c) = (r as u8, (r >> 8) as u8, (r >> 16) as u8);
                match density {
                    0 => a,
                    1 => a & b & c,
                    _ => a | b | c,
                }
            })
            .collect()
    }
}

/// Writes `value` as `n` bits, MSB first, at bit `pos`, over what is there.
fn set_bits(data: &mut [u8], pos: usize, n: u32, value: u32) {
    for i in 0..n as usize {
        let (p, bit) = (pos + i, (value >> (n as usize - 1 - i)) & 1);
        data[p / 8] = (data[p / 8] & !(0x80 >> (p % 8))) | ((bit as u8) << (7 - p % 8));
    }
}

/// `packets` packets of one stream: back-to-back frames of noise after
/// their length fields, 300 to 4299 bits long (so every packet but the
/// last has a frame start, and at most 55 do), then padding of ones.
/// The headers count the frames that begin in each packet. Also gives
/// the number of frames.
fn noise_stream(noise: &mut Noise, packets: usize, density: usize) -> (Vec<u8>, usize) {
    const PAYLOAD: usize = PACKET_BITS - HEADER_BITS;
    let mut data = noise.bytes(packets * PACKET_BYTES, density);
    // Where payload bit `q` of the stream is in the buffer.
    let at = |q: usize| q / PAYLOAD * PACKET_BITS + HEADER_BITS + q % PAYLOAD;
    let mut headers = vec![(0u32, 0u32); packets];
    let (mut q, mut frames) = (0, 0);
    loop {
        let len = 300 + noise.below(4000);
        if q + len > packets * PAYLOAD {
            break;
        }
        let header = &mut headers[q / PAYLOAD];
        if header.0 == 0 {
            header.1 = (q % PAYLOAD) as u32;
        }
        header.0 += 1;
        for i in 0..LENGTH_BITS {
            let bit = (len >> (LENGTH_BITS - 1 - i)) as u32 & 1;
            set_bits(&mut data, at(q + i as usize), 1, bit);
        }
        q += len;
        frames += 1;
    }
    for padding in q..packets * PAYLOAD {
        set_bits(&mut data, at(padding), 1, 1);
    }
    for (p, &(count, first)) in headers.iter().enumerate() {
        set_bits(&mut data, p * PACKET_BITS, 32, count << 26 | first << 11);
    }
    (data, frames)
}

/// Packets of noise, streams of frames of noise, and such streams with
/// headers and bits damaged: walking the frames from the first packet
/// and decoding each, mono and stereo, gives a frame of samples per
/// frame and ends within the frames the buffer can hold (each is over
/// 15 bits and the walk only moves on).
#[test]
fn noise_packets_walk_and_decode() {
    let mut noise = Noise(0x2545_f491_4f6c_dd1d);
    for round in 0..60 {
        let packets = 1 + round % 4;
        let density = [0, 0, 1, 2][round / 3 % 4];
        let (mut data, written) = match round % 3 {
            0 => (noise.bytes(packets * PACKET_BYTES, density), 0),
            _ => noise_stream(&mut noise, packets, density),
        };
        if round % 3 == 2 {
            for _ in 0..1 + noise.below(3) {
                let p = noise.below(packets);
                set_bits(&mut data, p * PACKET_BITS, 32, noise.next() as u32);
            }
            for _ in 0..noise.below(16) {
                let bit = noise.below(data.len() * 8);
                data[bit / 8] ^= 0x80 >> (bit % 8);
            }
        }
        let budget = data.len() * 8 / 16;
        for channels in [1, 2] {
            let mut decoder = Decoder::new(channels, 48_000);
            let per_frame = FRAME_SAMPLES * channels;
            let (mut pcm, mut frames) = (Vec::new(), 0);
            let mut at = packet(&data, 0).map(|p| HEADER_BITS + p.first_frame_bit as usize);
            while let Some(frame) = at.and_then(|bit| read_frame(&data, bit)) {
                frames += 1;
                let moves_on = frame.next.is_none_or(|next| next > frame.start);
                assert!(frames <= budget && moves_on, "round {round}");
                let _ = decoder.decode(&frame.data, frame.bits, &mut pcm);
                assert_eq!(pcm.len(), frames * per_frame, "round {round}");
                at = frame.next;
            }
            if round % 3 == 1 {
                // A clean stream: every frame is walked.
                assert_eq!(frames, written, "round {round}");
            }
            decoder.flush(&mut pcm);
            assert_eq!(pcm.len(), frames * per_frame + per_frame / 2);
        }
    }
}

/// Frames of noise, mono and stereo at each sample rate, with bit
/// counts up to the end of the data: every decode gives one frame of
/// samples, whether the frame decodes or not.
#[test]
fn noise_frames_decode_to_a_frame_of_samples() {
    let mut noise = Noise(0x9e37_79b9_7f4a_7c15);
    for channels in [1, 2] {
        for rate in [24_000, 32_000, 44_100, 48_000] {
            let mut decoder = Decoder::new(channels, rate);
            let mut pcm = Vec::new();
            for round in 0..48 {
                let data = noise.bytes(round * 89 % 4096, [0, 0, 1, 2][round % 4]);
                let bits = match round % 2 {
                    0 => data.len() * 8,
                    _ => noise.below(data.len() * 8 + 1),
                };
                pcm.clear();
                let _ = decoder.decode(&data, bits, &mut pcm);
                assert_eq!(
                    pcm.len(),
                    FRAME_SAMPLES * channels,
                    "{channels} channels, {rate} Hz, round {round}"
                );
                if round % 16 == 15 {
                    decoder.reset();
                }
            }
            pcm.clear();
            decoder.flush(&mut pcm);
            assert_eq!(pcm.len(), FRAME_SAMPLES / 2 * channels);
        }
    }
}

/// Bit counts past the end of a frame's data, up to `usize::MAX`: the
/// decoding ends, with a frame of samples. A stereo tile header that ran
/// out of data used to loop on the zeros past it for good (found by
/// this test).
#[test]
fn noise_frames_with_bit_counts_past_the_data() {
    let mut noise = Noise(0xd1b5_4a32_d192_ed03);
    for channels in [1, 2] {
        let mut decoder = Decoder::new(channels, 48_000);
        let mut pcm = Vec::new();
        for round in 0..48 {
            let len = [0, 1, 2, 3, 5, 8, 40, 300][round % 8];
            let data = noise.bytes(len, [0, 0, 1, 2][round / 8 % 4]);
            let bits = match round % 3 {
                0 => data.len() * 8 + 1 + noise.below(1 << 16),
                1 => usize::MAX / 2 + noise.below(1 << 20),
                _ => usize::MAX,
            };
            pcm.clear();
            let _ = decoder.decode(&data, bits, &mut pcm);
            assert_eq!(
                pcm.len(),
                FRAME_SAMPLES * channels,
                "{channels} channels, round {round}"
            );
        }
    }
}

/// `read_frame` from any bit of a buffer of noise and past it, and
/// `packet` at any index: a frame read stays inside its limits.
#[test]
fn noise_offsets_read_a_frame_or_nothing() {
    let mut noise = Noise(0x6a09_e667_f3bc_c908);
    for round in 0..24 {
        let packets = 1 + round % 3;
        let data = noise.bytes(packets * PACKET_BYTES, [0, 0, 1, 2][round % 4]);
        let all = data.len() * 8;
        let edges = [
            0,
            1,
            HEADER_BITS - 1,
            HEADER_BITS,
            PACKET_BITS - LENGTH_BITS as usize,
            PACKET_BITS - 1,
            PACKET_BITS,
            all - 1,
            all,
            all + 1,
            usize::MAX / 2,
            usize::MAX - PACKET_BITS + 1,
            usize::MAX,
        ];
        let mut starts = edges.to_vec();
        starts.extend((0..32).map(|_| noise.below(all)));
        for start in starts {
            if let Some(frame) = read_frame(&data, start) {
                let lengths = LENGTH_BITS as usize + 1..0x7fff;
                assert!(lengths.contains(&frame.bits), "start {start}");
                assert_eq!(frame.data.len(), frame.bits.div_ceil(8));
                if let Some(next) = frame.next {
                    assert!(next > start && next / 8 < data.len(), "start {start}");
                }
            }
        }
        let far = usize::MAX / PACKET_BYTES;
        for index in [0, packets - 1, packets, far, usize::MAX] {
            assert_eq!(packet(&data, index).is_some(), index < packets, "{index}");
        }
    }
}

/// Walks and decodes saved input buffers (`VICTORY_XMA_STREAMS=<dir>` of
/// `*.xma` files with their `*.ctx` context words, made outside the
/// repository): the frames walked from the first packet must be the
/// frames the packet headers count, and every frame must decode.
#[test]
#[ignore = "needs streams outside the repository"]
fn walks_saved_streams() {
    let dir = std::env::var("VICTORY_XMA_STREAMS").unwrap();
    let mut bad = 0;
    let mut streams = 0;
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "xma") {
            continue;
        }
        streams += 1;
        let data = std::fs::read(&path).unwrap();
        let counted: u32 = (0..data.len() / PACKET_BYTES)
            .map(|i| packet(&data, i).unwrap().frames)
            .sum();
        // Context word 1: sample rate in bits 27-28, stereo in bit 29.
        let ctx = std::fs::read(path.with_extension("ctx")).unwrap();
        let word = u32::from_le_bytes(ctx[4..8].try_into().unwrap());
        let rate = [24_000, 32_000, 44_100, 48_000][(word >> 27 & 3) as usize];
        let mut decoder = Decoder::new(1 + (word >> 29 & 1) as usize, rate);
        let (mut walked, mut errors, mut peak, mut pcm) = (0, 0, 0i16, Vec::new());
        let mut at = Some(HEADER_BITS + packet(&data, 0).unwrap().first_frame_bit as usize);
        while let Some(frame) = at.and_then(|bit| read_frame(&data, bit)) {
            pcm.clear();
            errors += decoder.decode(&frame.data, frame.bits, &mut pcm).is_err() as u32;
            peak = pcm.iter().fold(peak, |p, s| p.max(s.saturating_abs()));
            walked += 1;
            at = frame.next;
        }
        println!(
            "{}: {} packets, {counted} frames counted, {walked} walked, {errors} bad, peak {peak}",
            path.display(),
            data.len() / PACKET_BYTES
        );
        bad += u32::from(walked != counted || errors > 0);
    }
    assert!(streams > 0, "VICTORY_XMA_STREAMS contains no .xma files");
    assert_eq!(bad, 0);
}

/// Decodes a stream's packets and compares with a reference decode of
/// the same file (16-bit PCM): `VICTORY_XMA_REFERENCE=<dir>` holding
/// `mono.xmadata`/`mono.ref` and `stereo.xmadata`/`stereo.ref` (made
/// outside the repository).
#[test]
#[ignore = "needs reference files outside the repository"]
fn matches_a_reference_decoder() {
    let dir = std::path::PathBuf::from(std::env::var("VICTORY_XMA_REFERENCE").unwrap());
    for (name, channels) in [("mono", 1), ("stereo", 2)] {
        let data = std::fs::read(dir.join(format!("{name}.xmadata"))).unwrap();
        let reference: Vec<i16> = std::fs::read(dir.join(format!("{name}.ref")))
            .unwrap()
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&b| i16::from_le_bytes(b))
            .collect();
        let mut decoder = Decoder::new(channels, 48_000);
        let mut pcm = Vec::new();
        let mut at = Some(HEADER_BITS + packet(&data, 0).unwrap().first_frame_bit as usize);
        let mut errors = 0;
        while let Some(frame) = at.and_then(|bit| read_frame(&data, bit)) {
            errors += decoder.decode(&frame.data, frame.bits, &mut pcm).is_err() as usize;
            at = frame.next;
        }
        // Find the decoder delay, then measure the error.
        let best = (0..2048 / channels)
            .map(|d| {
                let n = reference.len().min(pcm.len() - d * channels);
                let e: f64 = (0..n)
                    .map(|i| (pcm[d * channels + i] as f64 - reference[i] as f64).powi(2))
                    .sum();
                (e, d, n)
            })
            .min_by(|a, b| a.0.total_cmp(&b.0))
            .unwrap();
        let signal: f64 = reference.iter().map(|&s| (s as f64).powi(2)).sum();
        let snr = 10.0 * (signal / best.0.max(1.0)).log10();
        println!(
            "{name}: {} samples, {errors} bad frames, delay {} samples, SNR {snr:.1} dB",
            pcm.len() / channels,
            best.1
        );
        assert!(errors == 0 && snr > 40.0);
    }
}

/// Release benchmark of VLC decoding, window overlap, and frame bit reading:
/// `cargo test --release -p victory-formats xma_throughput -- --ignored --nocapture`.
#[test]
#[ignore = "benchmark"]
fn xma_throughput() {
    let c = codes();
    let mut noise = Noise(0x2545_f491_4f6c_dd1d);
    let buf = noise.bytes(65536, 0);
    let tables: [(&str, &Vlc); 7] = [
        ("scale", &c.scale),
        ("scale_rl", &c.scale_rl),
        ("coef0", &c.coef[0]),
        ("coef1", &c.coef[1]),
        ("vec4", &c.vec4),
        ("vec2", &c.vec2),
        ("vec1", &c.vec1),
    ];
    let mut total_syms = 0usize;
    let t0 = std::time::Instant::now();
    let mut checksum = 0i64;
    for _ in 0..20 {
        for (_, vlc) in tables {
            let mut b = Bits::new(&buf, 0, buf.len() * 8 - 64);
            while b.pos < b.end {
                checksum = checksum.wrapping_add(i64::from(vlc.read(&mut b)));
                total_syms += 1;
            }
        }
    }
    let vlc_s = t0.elapsed().as_secs_f64();
    println!(
        "VLC decode: {:.1} Msyms/s ({:.2} ns/sym) checksum={checksum}",
        total_syms as f64 / vlc_s / 1e6,
        vlc_s * 1e9 / total_syms as f64
    );

    // Benchmark window_overlap (512 samples)
    let mut block = [0.25f32; 512];
    let win = &windows()[2];
    let rounds = 200_000;
    let t1 = std::time::Instant::now();
    for _ in 0..rounds {
        window_overlap(std::hint::black_box(&mut block), win);
    }
    let win_ns = t1.elapsed().as_secs_f64() * 1e9 / rounds as f64;
    println!("window_overlap(512): {win_ns:.1} ns ({:.1} GB/s)", 2048.0 / win_ns);

    // Benchmark read_frame over synthetic packet stream
    let (pkt_data, num_frames) = noise_stream(&mut noise, 32, 0);
    let rf_rounds = 500;
    let t2 = std::time::Instant::now();
    let mut read_bytes = 0usize;
    for _ in 0..rf_rounds {
        let mut at = packet(&pkt_data, 0).map(|p| HEADER_BITS + p.first_frame_bit as usize);
        while let Some(frame) = at.and_then(|bit| read_frame(std::hint::black_box(&pkt_data), bit)) {
            read_bytes += frame.data.len();
            at = frame.next;
        }
    }
    let rf_s = t2.elapsed().as_secs_f64();
    println!(
        "read_frame ({num_frames} frames/stream): {:.1} MB/s ({:.0} ns/frame)",
        read_bytes as f64 / rf_s / 1e6,
        rf_s * 1e9 / (rf_rounds * num_frames) as f64
    );

    let mut reuse_buf = Vec::with_capacity(4096);
    let t3 = std::time::Instant::now();
    let mut read_bytes_zero = 0usize;
    for _ in 0..rf_rounds {
        let mut at = packet(&pkt_data, 0).map(|p| HEADER_BITS + p.first_frame_bit as usize);
        while let Some(meta) =
            at.and_then(|bit| read_frame_into(std::hint::black_box(&pkt_data), bit, &mut reuse_buf))
        {
            read_bytes_zero += reuse_buf.len();
            at = meta.next;
        }
    }
    let rfz_s = t3.elapsed().as_secs_f64();
    println!(
        "read_frame_into ({num_frames} frames/stream): {:.1} MB/s ({:.0} ns/frame)",
        read_bytes_zero as f64 / rfz_s / 1e6,
        rfz_s * 1e9 / (rf_rounds * num_frames) as f64
    );

    // Benchmark stereo 512-sample f32 -> i16 PCM conversion (scalar vs AVX2).
    let s0: Vec<f32> = (0..FRAME_SAMPLES).map(|i| (i as f32 / 256.0) - 1.0).collect();
    let s1: Vec<f32> = (0..FRAME_SAMPLES).map(|i| 1.0 - (i as f32 / 256.0)).collect();
    let mut pcm_out = [0i16; FRAME_SAMPLES * 2];
    let pcm_rounds = 100_000usize;
    let tp_sc = std::time::Instant::now();
    for _ in 0..pcm_rounds {
        for i in 0..FRAME_SAMPLES {
            pcm_out[2 * i] = to_i16(std::hint::black_box(s0[i]));
            pcm_out[2 * i + 1] = to_i16(std::hint::black_box(s1[i]));
        }
    }
    let pcm_sc_ns = tp_sc.elapsed().as_secs_f64() * 1e9 / pcm_rounds as f64;
    let tp_av = std::time::Instant::now();
    for _ in 0..pcm_rounds {
        pcm_convert_stereo(
            std::hint::black_box(&s0),
            std::hint::black_box(&s1),
            &mut pcm_out,
        );
    }
    let pcm_av_ns = tp_av.elapsed().as_secs_f64() * 1e9 / pcm_rounds as f64;
    println!(
        "pcm_convert_stereo(512x2): scalar {pcm_sc_ns:.1} ns -> SIMD {pcm_av_ns:.1} ns ({:.1}x)",
        pcm_sc_ns / pcm_av_ns
    );

    // Benchmark shifted packet bit-unpacking (2040 bytes, shift=3): scalar vs AVX2.
    let src_shift = vec![0xA5u8; 2048];
    let mut dst_shift = vec![0u8; 2040];
    let sh_rounds = 100_000usize;
    let ts_sc = std::time::Instant::now();
    for _ in 0..sh_rounds {
        // SAFETY: `src_shift.len() == 2048 > 2040 == dst_shift.len()`.
        unsafe {
            copy_shifted_scalar(
                std::hint::black_box(&src_shift),
                dst_shift.as_mut_ptr(),
                2040,
                3,
            );
        }
    }
    let sh_sc_s = ts_sc.elapsed().as_secs_f64();
    let ts_av = std::time::Instant::now();
    for _ in 0..sh_rounds {
        // SAFETY: `src_shift.len() == 2048 > 2040 == dst_shift.len()`.
        unsafe {
            copy_shifted_bytes(
                std::hint::black_box(&src_shift),
                dst_shift.as_mut_ptr(),
                2040,
                3,
            );
        }
    }
    let sh_av_s = ts_av.elapsed().as_secs_f64();
    println!(
        "copy_shifted(2040B, shift=3): scalar {:.1} MB/s -> SIMD {:.1} MB/s ({:.1}x)",
        (sh_rounds * 2040) as f64 / sh_sc_s / 1e6,
        (sh_rounds * 2040) as f64 / sh_av_s / 1e6,
        sh_sc_s / sh_av_s,
    );

    // End-to-end `Decoder::decode_into` benchmark on realistic valid XMA2 frames.
    for (label, channels, subframes, transform) in [
        ("stereo 1x512 (xform)", 2usize, 1usize, true),
        ("stereo 2x256 (xform)", 2, 2, true),
        ("stereo 4x128 (xform)", 2, 4, true),
        ("mono   1x512", 1, 1, false),
    ] {
        let frames: Vec<(Vec<u8>, usize)> = (0..16u64)
            .map(|i| synth_valid_frame(channels, subframes, transform, 0x3141_5926 + i * 97))
            .collect();
        let mut dec = Decoder::new(channels, 48_000);
        let mut out = vec![0i16; FRAME_SAMPLES * channels];
        for (data, bits) in &frames {
            let n = dec.decode_into(data, *bits, &mut out).expect("valid synth frame");
            assert_eq!(n, FRAME_SAMPLES * channels);
        }
        let dec_rounds = 40_000usize;
        let td = std::time::Instant::now();
        let mut acc = 0i64;
        for i in 0..dec_rounds {
            let (data, bits) = &frames[i & 15];
            dec.decode_into(std::hint::black_box(data), *bits, &mut out)
                .expect("valid synth frame");
            acc = acc.wrapping_add(i64::from(out[0]));
        }
        let ns = td.elapsed().as_secs_f64() * 1e9 / dec_rounds as f64;
        // 512 samples @ 48 kHz = 10.6667 ms of audio per frame.
        let realtime_x = (512.0 / 48_000.0) / (ns * 1e-9);
        println!(
            "decode_into {label:22}: {ns:7.1} ns/frame ({realtime_x:6.0}x realtime) acc={acc}"
        );
    }
}

/// Exhaustively verifies the 2-level VLC lookup tables match the exact
/// sorted binary search on every code boundary and 10,000 random inputs.
#[test]
fn vlc_lut_matches_binary_search_for_all_tables() {
    let c = codes();
    let tables: [(&str, &Vlc); 7] = [
        ("scale", &c.scale),
        ("scale_rl", &c.scale_rl),
        ("coef0", &c.coef[0]),
        ("coef1", &c.coef[1]),
        ("vec4", &c.vec4),
        ("vec2", &c.vec2),
        ("vec1", &c.vec1),
    ];
    let mut rng = Noise(0x1234_5678_9abc_def1);
    for (name, vlc) in tables {
        let mut probes: Vec<u32> = Vec::with_capacity(vlc.codes.len() * 3 + 10_000);
        for &(code, len, _) in &vlc.codes {
            probes.push(code);
            if code > 0 {
                probes.push(code - 1);
            }
            let span = 1u64 << (32 - len);
            probes.push((u64::from(code) + span - 1) as u32);
        }
        probes.push(0);
        probes.push(u32::MAX);
        for _ in 0..10_000 {
            probes.push(rng.next() as u32);
        }
        for v in probes {
            let mut buf = [0u8; 8];
            buf[..4].copy_from_slice(&v.to_be_bytes());
            let mut b = Bits::new(&buf, 0, 64);
            let got_sym = vlc.read(&mut b);
            let got_len = b.pos;
            let ref_i = vlc.codes.partition_point(|c| c.0 <= v) - 1;
            let (_, ref_len, ref_sym) = vlc.codes[ref_i];
            assert_eq!(
                (got_sym, got_len),
                (ref_sym, usize::from(ref_len)),
                "{name} v={v:#010x}"
            );
        }
    }
}

#[test]
fn window_overlap_avx2_matches_scalar_bits() {
    for (idx, n) in [128usize, 256, 512].into_iter().enumerate() {
        let win = &windows()[idx];
        for seed in 0..8u64 {
            let mut fast = noise(n, seed * 31337 + n as u64);
            let mut scalar = fast.clone();
            window_overlap(&mut fast, win);
            window_overlap_scalar(&mut scalar, win, n / 2);
            let fb: Vec<u32> = fast.iter().map(|v| v.to_bits()).collect();
            let sb: Vec<u32> = scalar.iter().map(|v| v.to_bits()).collect();
            assert_eq!(fb, sb, "window_overlap n={n} seed={seed}");
        }
    }
}

#[test]
fn pow10_db_matches_libm_bits() {
    for exp in -200..=300 {
        assert_eq!(
            pow10_db(exp).to_bits(),
            10f32.powf(exp as f32 / 20.0).to_bits(),
            "exp={exp}"
        );
    }
}

#[test]
fn read_frame_into_and_decode_into_match_allocating_apis() {
    let mut rng = Noise(0xf00d_cafe_beef_1235);
    let (data, _) = noise_stream(&mut rng, 6, 0);
    let mut at = packet(&data, 0).map(|p| HEADER_BITS + p.first_frame_bit as usize);
    let mut buf = Vec::new();
    let mut dec_alloc = Decoder::new(2, 48_000);
    let mut dec_into = Decoder::new(2, 48_000);
    let mut pcm_alloc = Vec::new();
    let mut pcm_into = [0i16; FRAME_SAMPLES * 2];
    while let Some(pos) = at {
        let frame = read_frame(&data, pos).unwrap();
        let meta = read_frame_into(&data, pos, &mut buf).unwrap();
        assert_eq!(meta.bits, frame.bits);
        assert_eq!(meta.start, frame.start);
        assert_eq!(meta.next, frame.next);
        assert_eq!(buf, frame.data);

        pcm_alloc.clear();
        let r1 = dec_alloc.decode(&frame.data, frame.bits, &mut pcm_alloc);
        let r2 = dec_into.decode_into(&buf, meta.bits, &mut pcm_into);
        assert_eq!(r1.is_ok(), r2.is_ok());
        assert_eq!(pcm_alloc.as_slice(), &pcm_into[..]);
        at = frame.next;
    }
}

/// Exhaustive Wave 2 bit-exact verification across:
/// 1. `copy_shifted_avx2` vs `copy_shifted_scalar` for all 7 shifts and all lengths `0..=137`;
/// 2. `pcm_convert_mono` / `pcm_convert_stereo` vs `to_i16` across exact half-integer ties,
///    adjacent ULPs, subnormals, ±0, ±inf, NaNs, and 50,000 random floats;
/// 3. `scale_band_f32`, `scale_band_inplace`, `butterfly_channel_band` vs scalar;
/// 4. `imdct_half_avx512` vs `imdct_half_avx2` vs `imdct_half_scalar` (`f32::to_bits()` exact);
/// 5. `window_overlap_avx512` vs `window_overlap_avx2` vs `window_overlap_scalar` (`to_bits()`);
/// 6. `Vlc::read_with_tail` vs `Vlc::read` + `Bits::peek32()` across all 7 VLC tables.
#[test]
fn wave2_simd_bit_unpack_pcm_band_and_avx512_match_scalar_bits() {
    // 1. Shifted bit-unpack across all 7 shifts and lengths 0..=137.
    let src: Vec<u8> = (0..140u8)
        .map(|i| i.wrapping_mul(0x5d) ^ 0xa7)
        .collect();
    for shift in 1..=7u32 {
        for len in 0..=137usize {
            let mut got = vec![0xeeu8; len];
            let mut expected = vec![0xeeu8; len];
            // SAFETY: `src.len() == 140 > len`.
            unsafe {
                copy_shifted_bytes(&src[..len + 1], got.as_mut_ptr(), len, shift);
                copy_shifted_scalar(&src[..len + 1], expected.as_mut_ptr(), len, shift);
            }
            assert_eq!(got, expected, "copy_shifted shift={shift} len={len}");
        }
    }

    // 2. Bit-exact PCM conversion (ties away from zero, NaN, ±Inf, ±0, subnormals, ULP edges).
    let mut vals = vec![
        0.0f32,
        -0.0,
        f32::MIN_POSITIVE,
        -f32::MIN_POSITIVE,
        f32::from_bits(1),
        f32::from_bits(0x8000_0001),
        f32::NAN,
        f32::from_bits(0x7fc0_1234),
        f32::from_bits(0xffc0_5678),
        f32::INFINITY,
        f32::NEG_INFINITY,
        1.0,
        -1.0,
        1.5,
        -1.5,
        1e20,
        -1e20,
        32767.0 / 32768.0,
        -32768.0 / 32768.0,
    ];
    // Every integer tie `(k + 0.5) / 32768.0` and its immediate ULP neighbors across the full i16 range.
    for k in [-32769i32, -32768, -32767, -16385, -16384, -2, -1, 0, 1, 2, 16384, 32766, 32767, 32768] {
        for frac in [-0.5f32, 0.0, 0.5] {
            let base = (k as f32 + frac) / 32768.0;
            vals.push(base);
            vals.push(base.next_down());
            vals.push(base.next_up());
        }
    }
    let mut rng = Noise(0xdead_beef_cafe_1337);
    for _ in 0..50_000 {
        let bits = rng.next() as u32;
        let f = f32::from_bits(bits);
        vals.push(f);
        // Also dense uniform samples in [-1.2, 1.2].
        let u = ((rng.next() & 0x00ff_ffff) as f32 / (1 << 23) as f32) * 1.2 - 1.2;
        vals.push(u);
    }
    let mut mono_got = vec![0i16; vals.len()];
    pcm_convert_mono(&vals, &mut mono_got);
    for (idx, (&v, &g)) in vals.iter().zip(&mono_got).enumerate() {
        assert_eq!(g, to_i16(v), "pcm_convert_mono mismatch at {idx} v={v:?} ({:#010x})", v.to_bits());
    }

    let half = vals.len() / 2;
    let s0 = &vals[..half];
    let s1 = &vals[half..2 * half];
    let mut stereo_got = vec![0i16; 2 * half];
    pcm_convert_stereo(s0, s1, &mut stereo_got);
    for i in 0..half {
        assert_eq!(stereo_got[2 * i], to_i16(s0[i]), "stereo L mismatch at {i}");
        assert_eq!(stereo_got[2 * i + 1], to_i16(s1[i]), "stereo R mismatch at {i}");
    }

    // 3. Band scale & butterfly bit-exactness.
    let src_f = noise(131, 0x7777);
    let mut dst_f = vec![0.0f32; 131];
    scale_band_f32(&src_f, &mut dst_f, 1.375);
    for i in 0..131 {
        assert_eq!(dst_f[i].to_bits(), (src_f[i] * 1.375).to_bits());
    }
    let mut inp = src_f.clone();
    scale_band_inplace(&mut inp, 181.0 / 128.0);
    for i in 0..131 {
        assert_eq!(inp[i].to_bits(), (src_f[i] * (181.0 / 128.0)).to_bits());
    }
    let mut a = noise(131, 0x1111);
    let mut b = noise(131, 0x2222);
    let a_ref = a.clone();
    let b_ref = b.clone();
    butterfly_channel_band(&mut a, &mut b);
    for i in 0..131 {
        assert_eq!(a[i].to_bits(), (a_ref[i] - b_ref[i]).to_bits());
        assert_eq!(b[i].to_bits(), (a_ref[i] + b_ref[i]).to_bits());
    }

    // 4. IMDCT AVX-512 vs AVX2 vs scalar bit-exactness (`f32::to_bits()`).
    for n in [128usize, 256, 512] {
        let input = noise(n, 0x5120 + n as u64);
        let rot = &rotations()[log2(n) as usize - 7];
        let scale = 2.0 / n as f32 / 32768.0;
        let mut out_scalar = vec![0.0f32; n];
        imdct_half_scalar(&input, &mut out_scalar, scale, rot);
        let sb: Vec<u32> = out_scalar.iter().map(|v| v.to_bits()).collect();

        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            let mut out_avx2 = vec![0.0f32; n];
            // SAFETY: runtime check confirmed AVX2 and `n` is 128/256/512.
            unsafe { imdct_half_avx2(&input, &mut out_avx2, scale, rot) };
            let ab: Vec<u32> = out_avx2.iter().map(|v| v.to_bits()).collect();
            assert_eq!(ab, sb, "imdct_half_avx2 mismatch n={n}");
        }
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx512f") {
            let mut out_avx512 = vec![0.0f32; n];
            // SAFETY: runtime check confirmed AVX-512F and `n` is 128/256/512.
            unsafe { imdct_half_avx512(&input, &mut out_avx512, scale, rot) };
            let zb: Vec<u32> = out_avx512.iter().map(|v| v.to_bits()).collect();
            assert_eq!(zb, sb, "imdct_half_avx512 mismatch n={n}");
        }
    }

    // 5. `window_overlap` AVX-512 vs AVX2 vs scalar bit-exactness.
    for (idx, n) in [128usize, 256, 512].into_iter().enumerate() {
        let win = &windows()[idx];
        let orig = noise(n, 0x9999 + n as u64);
        let mut sc = orig.clone();
        window_overlap_scalar(&mut sc, win, n / 2);
        let sb: Vec<u32> = sc.iter().map(|v| v.to_bits()).collect();
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            let mut av = orig.clone();
            // SAFETY: runtime check confirmed AVX2 and `n` is 128/256/512.
            unsafe { window_overlap_avx2(&mut av, win, n / 2) };
            assert_eq!(av.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), sb);
        }
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx512f") {
            let mut z = orig.clone();
            // SAFETY: runtime check confirmed AVX-512F and `n` is 128/256/512.
            unsafe { window_overlap_avx512(&mut z, win, n / 2) };
            assert_eq!(z.iter().map(|v| v.to_bits()).collect::<Vec<_>>(), sb);
        }
    }

    // 6. `Vlc::read_with_tail` matches `Vlc::read` + trailing bits across all 7 tables.
    let c = codes();
    let tables: [&Vlc; 7] = [
        &c.scale,
        &c.scale_rl,
        &c.coef[0],
        &c.coef[1],
        &c.vec4,
        &c.vec2,
        &c.vec1,
    ];
    let mut stream = [0u8; 256];
    for b in &mut stream {
        *b = rng.next() as u8;
    }
    for vlc in tables {
        for start in 0..1024usize {
            let mut b1 = Bits::new(&stream, start, stream.len() * 8);
            let mut b2 = Bits::new(&stream, start, stream.len() * 8);
            let sym1 = vlc.read(&mut b1);
            let expected_top8 = b1.peek32() >> 24;
            let (sym2, tail) = vlc.read_with_tail(&mut b2);
            assert_eq!((sym2, b2.pos), (sym1, b1.pos));
            assert_eq!(tail >> 24, expected_top8);
        }
    }
}

/// Exhaustive Wave 3 bit-exact regression test covering:
/// 1. `CoefVlc` compact 4-byte lookup tables vs `Vlc` + `COEF*_RUN`/`COEF*_LEVEL` for both `COEF0` & `COEF1`;
/// 2. `Vec4Info` + `vec4_idx` branchless decoding vs exact reference `VEC4` element decoding across
///    all 127 non-escape quads, all 16 sign combinations, all `zero_limit` (0..=2), and incoming `num_zeros` (0..=4);
/// 3. Explicit AVX-512 vs AVX2 vs scalar `pcm_convert_mono` / `pcm_convert_stereo` bit-exactness;
/// 4. Hoisted `dequantize_subframe` and `inverse_channel_transform_avx2` vs scalar (`f32::to_bits()`);
/// 5. End-to-end multi-frame `Decoder::decode` vs `decode_into` + `Decoder::flush` across mono/stereo
///    and 1x512 / 2x256 / 4x128 subframes (with and without channel transform).
#[test]
fn wave3_coef_vec4_dequant_xform_pcm_and_end_to_end_match_reference() {
    let c = codes();
    let mut rng = Noise(0x9e37_79b9_7f4a_7c15);

    // 1. `CoefVlc` matches `Vlc` + `COEF*_RUN`/`COEF*_LEVEL` on every code boundary + random probes.
    let coef_tables: [(&str, &Vlc, &CoefVlc, &[u16], &[f32]); 2] = [
        ("coef0", &c.coef[0], &c.coef_fast[0], &COEF0_RUN, &COEF0_LEVEL),
        ("coef1", &c.coef[1], &c.coef_fast[1], &COEF1_RUN, &COEF1_LEVEL),
    ];
    for (name, vlc, fast, runs, levels) in coef_tables {
        let mut probes = Vec::with_capacity(vlc.codes.len() * 3 + 5_000);
        for &(code, len, _) in &vlc.codes {
            probes.push(code);
            if code > 0 {
                probes.push(code - 1);
            }
            let span = 1u64 << (32 - len);
            probes.push((u64::from(code) + span - 1) as u32);
        }
        for _ in 0..5_000 {
            probes.push(rng.next() as u32);
        }
        for v in probes {
            let mut buf = [0u8; 8];
            buf[..4].copy_from_slice(&v.to_be_bytes());
            let mut b_ref = Bits::new(&buf, 0, 64);
            let sym = vlc.read(&mut b_ref);
            let ref_len = b_ref.pos as u32;

            let mut b_fast = Bits::new(&buf, 0, 64);
            b_fast.ensure32();
            let (level, run, len) = fast.decode_bits(b_fast.buf);
            assert_eq!(len, ref_len, "{name} len mismatch v={v:#010x}");
            if sym > 1 {
                let s = sym as usize;
                assert_eq!(u16::from(run), runs[s], "{name} run mismatch sym={sym}");
                assert_eq!(
                    f32::from_bits(COEF_LEVEL_BITS[usize::from(level)]).to_bits(),
                    levels[s].to_bits(),
                    "{name} level mismatch sym={sym}"
                );
            } else {
                assert_eq!(level, 0, "{name} special level mismatch sym={sym}");
                assert_eq!(i32::from(run), sym, "{name} special sym mismatch sym={sym}");
            }
        }
    }

    // 2. `Vec4Info` + `vec4_idx` branchless logic matches reference `VEC4` quad decode exhaustively.
    assert_eq!(c.vec4.codes.len(), c.vec4_idx.codes.len());
    for (&(code, len, sym), &(code2, len2, idx)) in
        c.vec4.codes.iter().zip(c.vec4_idx.codes.iter())
    {
        assert_eq!((code, len), (code2, len2));
        if sym < 0 {
            assert_eq!(idx, -1);
            continue;
        }
        let info = &c.vec4_info[idx as usize];
        for sign_bits in 0..16u32 {
            for zero_limit in 0..=2usize {
                for init_zeros in 0..=4usize {
                    // Reference element-by-element decode (XMA sign bit 0 = negative, 1 = positive).
                    let mut ref_out = [0f32; 4];
                    let mut ref_nz = init_zeros;
                    let mut ref_rl = init_zeros > zero_limit;
                    let mut shift = 0u32;
                    for (j, slot) in ref_out.iter_mut().enumerate() {
                        let val = (sym >> (12 - 4 * j)) & 0xf;
                        if val != 0 {
                            let positive = ((sign_bits >> (3 - shift)) & 1) != 0;
                            shift += 1;
                            *slot = if positive { val as f32 } else { -(val as f32) };
                            ref_nz = 0;
                        } else {
                            ref_nz += 1;
                            if ref_nz > zero_limit {
                                ref_rl = true;
                            }
                        }
                    }

                    // Exact branchless `Vec4Info` decode matching `coefficients`.
                    let inv4 = (!(sign_bits << 28)) & 0xf000_0000;
                    let mut fast_out = [0f32; 4];
                    for (j, slot) in fast_out.iter_mut().enumerate() {
                        *slot = f32::from_bits(
                            info.bits[j] | ((inv4 << info.sign_sh[j]) & 0x8000_0000),
                        );
                    }
                    let keep_mask = usize::from(info.keep_zeros).wrapping_neg();
                    let fast_rl = (init_zeros > zero_limit)
                        | (init_zeros + usize::from(info.lead_zeros) > zero_limit)
                        | (usize::from(info.max_after_nz) > zero_limit);
                    let fast_nz = (init_zeros & keep_mask) + usize::from(info.trail_zeros);

                    assert_eq!(
                        fast_out.map(f32::to_bits),
                        ref_out.map(f32::to_bits),
                        "vec4 out sym={sym:#x} signs={sign_bits:#x}"
                    );
                    assert_eq!(
                        (fast_nz, fast_rl, u32::from(info.nz_count)),
                        (ref_nz, ref_rl, shift),
                        "vec4 zeros sym={sym:#x} lim={zero_limit} init={init_zeros}"
                    );
                }
            }
        }
    }

    // 3. Explicit AVX-512 vs AVX2 vs scalar PCM conversion bit-exactness.
    let mut vals = vec![
        0.0f32,
        -0.0,
        f32::NAN,
        f32::INFINITY,
        f32::NEG_INFINITY,
        32767.0 / 32768.0,
        -32768.0 / 32768.0,
        0.5 / 32768.0,
        -0.5 / 32768.0,
        (1.5 / 32768.0f32).next_down(),
        (1.5 / 32768.0f32),
        (1.5 / 32768.0f32).next_up(),
    ];
    for _ in 0..20_000 {
        vals.push(f32::from_bits(rng.next() as u32));
        vals.push(((rng.next() & 0x00ff_ffff) as f32 / (1 << 23) as f32) * 1.2 - 1.2);
    }
    // Keep an odd tail (`len % 16 == 7`) to test both vector body and scalar tail.
    let odd_len = (vals.len() & !15) - 9;
    let vals = &vals[..odd_len];
    let ref_mono: Vec<i16> = vals.iter().copied().map(to_i16).collect();
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            let mut got = vec![0i16; vals.len()];
            // SAFETY: runtime check confirmed AVX2.
            unsafe { pcm_convert_mono_avx2(vals, &mut got, vals.len()) };
            assert_eq!(got, ref_mono, "pcm_convert_mono_avx2 mismatch");
        }
        if std::arch::is_x86_feature_detected!("avx512f") {
            let mut got = vec![0i16; vals.len()];
            // SAFETY: runtime check confirmed AVX-512F.
            unsafe { pcm_convert_mono_avx512(vals, &mut got, vals.len()) };
            assert_eq!(got, ref_mono, "pcm_convert_mono_avx512 mismatch");
        }
    }
    let frames = (vals.len() / 2) - 3;
    let s0 = &vals[..frames];
    let s1 = &vals[frames..2 * frames];
    let mut ref_stereo = vec![0i16; 2 * frames];
    for i in 0..frames {
        ref_stereo[2 * i] = to_i16(s0[i]);
        ref_stereo[2 * i + 1] = to_i16(s1[i]);
    }
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx2") {
            let mut got = vec![0i16; 2 * frames];
            // SAFETY: runtime check confirmed AVX2.
            unsafe { pcm_convert_stereo_avx2(s0, s1, &mut got, frames) };
            assert_eq!(got, ref_stereo, "pcm_convert_stereo_avx2 mismatch");
        }
        if std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512bw")
        {
            let mut got = vec![0i16; 2 * frames];
            // SAFETY: runtime check confirmed AVX-512F + AVX-512BW.
            unsafe { pcm_convert_stereo_avx512(s0, s1, &mut got, frames) };
            assert_eq!(got, ref_stereo, "pcm_convert_stereo_avx512 mismatch");
        }
    }

    // 4. `dequantize_subframe` and `inverse_channel_transform_avx2` vs scalar (`f32::to_bits()`).
    let dec_tmp = Decoder::new(2, 48_000);
    let pow_table = pow10_db_table();
    for (table_idx, n) in [(0usize, 512usize), (1, 256), (2, 128)] {
        let sfb = &dec_tmp.sfb_offsets[table_idx][..dec_tmp.num_sfb[table_idx] + 1];
        let src = noise(n, 0x3333 + n as u64);
        let mut sf = [0i32; SF_STRIDE];
        for (b, slot) in sf.iter_mut().enumerate().take(sfb.len() - 1) {
            *slot = (b as i32 * 5) % 41;
        }
        let max_sf = sf[..sfb.len() - 1].iter().copied().max().unwrap_or(0);
        let mut uninit = [std::mem::MaybeUninit::<f32>::uninit(); FRAME_SAMPLES];
        let fast = dequantize_subframe(&src, &mut uninit[..n], sfb, &sf, 37, max_sf, 2, pow_table);
        let mut ref_deq = vec![0f32; n];
        for band in 0..sfb.len() - 1 {
            let exp = 37 - (max_sf - sf[band]) * 2;
            let quant = 10f32.powf(exp as f32 / 20.0);
            for i in usize::from(sfb[band])..usize::from(sfb[band + 1]) {
                ref_deq[i] = src[i] * quant;
            }
        }
        assert_eq!(
            fast.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            ref_deq.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
            "dequantize_subframe mismatch n={n}"
        );

        let mut a_ref = noise(n, 0x4444 + n as u64);
        let mut b_ref = noise(n, 0x5555 + n as u64);
        let mut a_fast = a_ref.clone();
        let mut b_fast = b_ref.clone();
        let mut xform_band = [false; MAX_BANDS];
        for (b, slot) in xform_band.iter_mut().enumerate().take(sfb.len() - 1) {
            *slot = (b % 3) != 0;
        }
        for band in 0..sfb.len() - 1 {
            for i in usize::from(sfb[band])..usize::from(sfb[band + 1]) {
                if xform_band[band] {
                    let (l, r) = (a_ref[i], b_ref[i]);
                    (a_ref[i], b_ref[i]) = (l - r, l + r);
                } else {
                    a_ref[i] *= 181.0 / 128.0;
                    b_ref[i] *= 181.0 / 128.0;
                }
            }
        }
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime check confirmed AVX2.
            unsafe { inverse_channel_transform_avx2(&mut a_fast, &mut b_fast, sfb, &xform_band) };
            assert_eq!(
                a_fast.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                a_ref.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "inverse_channel_transform_avx2 L mismatch n={n}"
            );
            assert_eq!(
                b_fast.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                b_ref.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "inverse_channel_transform_avx2 R mismatch n={n}"
            );
        }
    }

    // 5. Valid multi-frame end-to-end decode / decode_into / flush across mono/stereo & subframe configs.
    for (channels, subframes, transform) in [
        (1usize, 1usize, false),
        (1, 2, false),
        (1, 4, false),
        (2, 1, false),
        (2, 1, true),
        (2, 2, true),
        (2, 4, true),
    ] {
        let mut dec_alloc = Decoder::new(channels, 48_000);
        let mut dec_into = Decoder::new(channels, 48_000);
        let mut pcm_alloc = Vec::new();
        let mut pcm_into = vec![0i16; FRAME_SAMPLES * channels];
        let mut nonzero_samples = 0usize;
        for f in 0..8u64 {
            let (data, bits) = synth_valid_frame(
                channels,
                subframes,
                transform,
                0xabcd_0001 + f * 313 + (subframes as u64) * 17,
            );
            pcm_alloc.clear();
            dec_alloc
                .decode(&data, bits, &mut pcm_alloc)
                .expect("valid synthetic frame decode");
            let written = dec_into
                .decode_into(&data, bits, &mut pcm_into)
                .expect("valid synthetic frame decode_into");
            assert_eq!(written, FRAME_SAMPLES * channels);
            assert_eq!(
                pcm_alloc.as_slice(),
                pcm_into.as_slice(),
                "decode vs decode_into ch={channels} sub={subframes} xform={transform} frame={f}"
            );
            nonzero_samples += pcm_into.iter().filter(|&&s| s != 0).count();
        }
        assert!(nonzero_samples > 0, "expected non-silent decoded PCM");

        // Verify `Decoder::flush` SIMD output matches scalar `to_i16` on `ch[c].out[..FRAME_SAMPLES / 2]`.
        let mut expected_flush = Vec::new();
        if channels == 1 {
            expected_flush.extend(
                dec_alloc.ch[0].out[..FRAME_SAMPLES / 2]
                    .iter()
                    .copied()
                    .map(to_i16),
            );
        } else {
            for (&l, &r) in dec_alloc.ch[0].out[..FRAME_SAMPLES / 2]
                .iter()
                .zip(&dec_alloc.ch[1].out[..FRAME_SAMPLES / 2])
            {
                expected_flush.push(to_i16(l));
                expected_flush.push(to_i16(r));
            }
        }
        let mut flushed = Vec::new();
        dec_alloc.flush(&mut flushed);
        assert_eq!(
            flushed, expected_flush,
            "flush SIMD mismatch ch={channels} sub={subframes}"
        );
    }
}

/// Exhaustive Wave 4 bit-exact regression test verifying:
/// 1. Compact `ScaleVlc`, `ScaleRlVlc`, `Vec4Vlc`, and `CoefVlc` (zero binary-search
///    escape fallbacks, pre-packed `adv`/`total`/`rshift`) match reference `Vlc` across
///    every code boundary + 5,000 random probes;
/// 2. `coefficients_avx2` vs `coefficients_scalar` bit-exactness across `transmit_num_vec`
///    both `true` and `false` (`rl_mode` transition), escapes, short `< 8`-byte streams
///    (`refill_slow_vals`), and exact error parity (`"vector coefficients"`, `"run level coefficients"`,
///    EOB overread);
/// 3. `scale_factors_avx2` + `max_i32_bands_avx2` vs `scale_factors_scalar` across all 4
///    `scale_factor_step` values, primary/secondary/14-bit escape `scale_rl`, cross-table
///    `512 -> 256 -> 128` remapping, `!update` reuse, out-of-range error, and all `num_bands`
///    `0..=MAX_BANDS` (including negative scale factors);
/// 4. `dequantize_subframe_avx512` and `inverse_channel_transform_avx512` (both `all_bands=true`
///    and `false`) match scalar `f32::to_bits()` bit-for-bit.
#[test]
fn wave4_fast_vlcs_avx2_coeffs_sf_and_avx512_dsp_match_reference() {
    let c = codes();
    let mut rng = Noise(0x4a1f_9d2e_73c8_5b01);

    // 1a. `ScaleVlc` matches `Vlc` (`scale`) exhaustively on all code boundaries + random probes.
    let mut probes = Vec::with_capacity(c.scale.codes.len() * 3 + 5_000);
    for &(code, len, _) in &c.scale.codes {
        probes.push(code);
        if code > 0 {
            probes.push(code - 1);
        }
        probes.push((u64::from(code) + (1u64 << (32 - len)) - 1) as u32);
    }
    for _ in 0..5_000 {
        probes.push(rng.next() as u32);
    }
    for v in probes {
        let mut buf = [0u8; 8];
        buf[..4].copy_from_slice(&v.to_be_bytes());
        let mut b = Bits::new(&buf, 0, 64);
        let ref_sym = c.scale.read(&mut b);
        let ref_len = b.pos as u32;
        let raw_buf = u64::from_be_bytes(buf);
        let pidx = (raw_buf >> (64 - VLC_PRIMARY_BITS)) as usize;
        let e = c.scale_fast.primary[pidx];
        let (got_sym, got_len) = if e.len != 0 {
            (i32::from(e.val), u32::from(e.len))
        } else {
            let (base, rshift) = c.scale_fast.subs[e.val as u8 as usize];
            let se = c.scale_fast.secondary
                [usize::from(base) + (((raw_buf << VLC_PRIMARY_BITS) >> rshift) as usize)];
            (i32::from(se.val), u32::from(se.len))
        };
        assert_eq!((got_sym, got_len), (ref_sym, ref_len), "ScaleVlc mismatch v={v:#010x}");
    }

    // 1b. `ScaleRlVlc` matches `Vlc` (`scale_rl`) + `SCALE_RL_RUN`/`SCALE_RL_LEVEL`.
    let mut srl_probes = Vec::with_capacity(c.scale_rl.codes.len() * 3 + 5_000);
    for &(code, len, _) in &c.scale_rl.codes {
        srl_probes.push(code);
        if code > 0 {
            srl_probes.push(code - 1);
        }
        srl_probes.push((u64::from(code) + (1u64 << (32 - len)) - 1) as u32);
    }
    for _ in 0..5_000 {
        srl_probes.push(rng.next() as u32);
    }
    for v in srl_probes {
        let mut buf = [0u8; 8];
        buf[..4].copy_from_slice(&v.to_be_bytes());
        let mut b = Bits::new(&buf, 0, 64);
        let ref_sym = c.scale_rl.read(&mut b);
        let ref_len = b.pos as u32;
        let raw_buf = u64::from_be_bytes(buf);
        let pidx = (raw_buf >> (64 - VLC_PRIMARY_BITS)) as usize;
        let raw = c.scale_rl_fast.primary[pidx];
        let (got_len, got_lvl, got_run) = if (raw as i16) >= 0 {
            (u32::from(raw & 0xf) - 1, u8::try_from((raw >> 4) & 0xf).unwrap(), (raw >> 8) as u8)
        } else if (raw & 0x4000) == 0 {
            (u32::from(raw & 0x1f), 0u8, ((raw >> 8) & 1) as u8)
        } else {
            let (base, rshift) = c.scale_rl_fast.subs[(raw & 0x3fff) as usize];
            let sraw = c.scale_rl_fast.secondary
                [usize::from(base) + (((raw_buf << VLC_PRIMARY_BITS) >> rshift) as usize)];
            let lvl = ((sraw >> 5) & 0xf) as u8;
            let run = ((sraw >> 9) & 0x1f) as u8;
            let len = if lvl != 0 {
                u32::from(sraw & 0x1f) - 1
            } else {
                u32::from(sraw & 0x1f)
            };
            (len, lvl, run)
        };
        assert_eq!(got_len, ref_len, "ScaleRlVlc len mismatch v={v:#010x}");
        if ref_sym > 1 {
            assert_eq!(got_lvl, SCALE_RL_LEVEL[ref_sym as usize]);
            assert_eq!(got_run, SCALE_RL_RUN[ref_sym as usize]);
        } else {
            assert_eq!((got_lvl, i32::from(got_run)), (0, ref_sym));
        }
    }

    // 1c. `Vec4Vlc` matches `Vlc` (`vec4_idx`) + pre-packed `total = len + nz_count`.
    let mut v4_probes = Vec::with_capacity(c.vec4_idx.codes.len() * 3 + 5_000);
    for &(code, len, _) in &c.vec4_idx.codes {
        v4_probes.push(code);
        if code > 0 {
            v4_probes.push(code - 1);
        }
        v4_probes.push((u64::from(code) + (1u64 << (32 - len)) - 1) as u32);
    }
    for _ in 0..5_000 {
        v4_probes.push(rng.next() as u32);
    }
    for v in v4_probes {
        let mut buf = [0u8; 8];
        buf[..4].copy_from_slice(&v.to_be_bytes());
        let mut b = Bits::new(&buf, 0, 64);
        let ref_idx = c.vec4_idx.read(&mut b);
        let ref_len = b.pos as u32;
        let raw_buf = u64::from_be_bytes(buf);
        let pidx = (raw_buf >> (64 - VLC_PRIMARY_BITS)) as usize;
        let raw = c.vec4_fast.primary[pidx];
        let term = if (raw as i16) >= 0 || (raw & 0x4000) == 0 {
            raw
        } else {
            let (base, rshift) = c.vec4_fast.subs[(raw & 0x3fff) as usize];
            c.vec4_fast.secondary
                [usize::from(base) + (((raw_buf << VLC_PRIMARY_BITS) >> rshift) as usize)]
        };
        if (term as i16) >= 0 {
            let total = u32::from(term & 0x1f);
            let nz = u32::from((term >> 5) & 7);
            let idx = i32::from(term >> 8);
            assert_eq!(idx, ref_idx, "Vec4Vlc idx mismatch v={v:#010x}");
            assert_eq!(nz, u32::from(c.vec4_info[idx as usize].nz_count));
            assert_eq!(total - nz, ref_len, "Vec4Vlc len mismatch v={v:#010x}");
        } else {
            assert_eq!(ref_idx, -1, "Vec4Vlc escape mismatch v={v:#010x}");
            assert_eq!(u32::from(term & 0xff), ref_len);
        }
    }

    // 2. `coefficients_avx2` vs `coefficients_scalar` across `transmit_num_vec` true/false,
    //    escapes, short `< 8`B buffers (`refill_slow_vals`), and exact error parity.
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx2")
        && std::arch::is_x86_feature_detected!("bmi2")
    {
        for &transmit_num_vec in &[true, false] {
            for &(subframe_len, num_vec) in &[(512usize, 256usize), (256, 256), (128, 64), (128, 0)] {
                let esc_len = log2(subframe_len - 1) + 1;
                // Mix structured streams + raw noise + truncated short streams (< 8 bytes).
                for kind in 0..8usize {
                    let stream: Vec<u8> = match kind {
                        0..=3 => {
                            let (d, _) = synth_valid_frame(
                                1,
                                FRAME_SAMPLES / subframe_len,
                                false,
                                0xfeed_0001 + kind as u64 * 79 + subframe_len as u64,
                            );
                            d
                        }
                        4 => rng.bytes(5, 0),  // < 8 bytes (`safe_bytes == 0`)
                        5 => rng.bytes(7, 1),  // < 8 bytes
                        6 => rng.bytes(16, 0), // short overread boundary
                        _ => rng.bytes(128, 0),
                    };
                    let bit_len = if kind == 6 { 23 } else { stream.len() * 8 };
                    for start_bit in [0usize, 1, 7, 13] {
                        let start = start_bit.min(bit_len);
                        let mut b_sc = Bits::new(&stream, start, bit_len);
                        let mut b_av = Bits::new(&stream, start, bit_len);
                        let mut c_sc = [0.25f32; FRAME_SAMPLES];
                        let mut c_av = [0.25f32; FRAME_SAMPLES];
                        let r_sc = coefficients_scalar(
                            c,
                            &mut b_sc,
                            &mut c_sc,
                            num_vec,
                            subframe_len,
                            esc_len,
                            transmit_num_vec,
                        );
                        // SAFETY: runtime check confirmed AVX2 + BMI2.
                        let r_av = unsafe {
                            coefficients_avx2(
                                c,
                                &mut b_av,
                                &mut c_av,
                                num_vec,
                                subframe_len,
                                esc_len,
                                transmit_num_vec,
                            )
                        };
                        assert_eq!(
                            r_av, r_sc,
                            "coefficients error mismatch tnv={transmit_num_vec} len={subframe_len} nv={num_vec} kind={kind} start={start}"
                        );
                        if r_sc.is_ok() {
                            assert_eq!(
                                (b_av.pos, b_av.avail, b_av.buf),
                                (b_sc.pos, b_sc.avail, b_sc.buf),
                                "coefficients Bits state mismatch"
                            );
                            assert_eq!(
                                c_av[..subframe_len].iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                                c_sc[..subframe_len].iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                                "coefficients output mismatch"
                            );
                        }
                    }
                }
            }
        }

        // 3. `scale_factors_avx2` + `max_i32_bands_avx2` vs `scale_factors_scalar`.
        // 3a. `max_i32_bands_avx2` for every `num_bands in 0..=MAX_BANDS`, including all-negative inputs.
        let mut sf_arr = [0i32; SF_STRIDE];
        for (i, slot) in sf_arr.iter_mut().enumerate() {
            *slot = -200 + ((i as i32 * 37) % 150);
        }
        for nb in 0..=MAX_BANDS {
            let expected = sf_arr[..nb].iter().copied().max().unwrap_or(0);
            // SAFETY: runtime check confirmed AVX2.
            let got = unsafe { max_i32_bands_avx2(&sf_arr, nb) };
            assert_eq!(got, expected, "max_i32_bands_avx2 mismatch nb={nb}");
        }

        // 3b. End-to-end `scale_factors_avx2` vs `scale_factors_scalar` across all 4 `step` values,
        //     14-bit escapes, secondary `scale_rl`, cross-table `0 -> 1 -> 2` remap, `!update`, and error!
        let dec_layout = Decoder::new(2, 48_000);
        for step_bits in 0..4u32 {
            let mut w = BitWriter::new();
            let nb0 = dec_layout.num_sfb[0];
            // Subframe 0 (initial): 2 channels.
            for ch_i in 0..2usize {
                w.put(2, step_bits);
                for b in 0..nb0 {
                    let delta = if (b + ch_i) % 7 == 0 {
                        -40 + (b as i32) // exercises secondary `SCALE` (19-bit code!)
                    } else {
                        [-2, -1, 0, 1, 2][(b + ch_i) % 5]
                    };
                    w.put_vlc(&c.scale, delta);
                }
            }
            // Subframe 1 (same table 0): ch0 `!update`, ch1 `update` with primary + secondary + 14-bit escape + EOB.
            w.put(1, 0); // ch0 no update
            w.put(1, 1); // ch1 update
            w.put_vlc(&c.scale_rl, 3); // primary normal
            w.put(1, 1); // +
            w.put_vlc(&c.scale_rl, 96); // 21-bit secondary normal!
            w.put(1, 0); // -
            w.put_vlc(&c.scale_rl, 0); // escape
            w.put(14, (12u32 << 6) | (2u32 << 1) | 1); // val=12, skip=2, positive
            w.put_vlc(&c.scale_rl, 1); // EOB
            // Subframe 2 (cross-table 0 -> 1 remap): ch0 & ch1 update with EOB.
            w.put(1, 1);
            w.put_vlc(&c.scale_rl, 4);
            w.put(1, 0);
            w.put_vlc(&c.scale_rl, 1);
            w.put(1, 0); // ch1 remap only, no update
            // Subframe 3 (cross-table 1 -> 2 remap): out-of-range run triggering `Err("scale factor run")`.
            w.put(1, 1);
            w.put_vlc(&c.scale_rl, 0); // escape with skip=31 >= num_bands
            w.put(14, (5u32 << 6) | (31u32 << 1) | 1);
            w.put(32, 0);

            let (stream, bit_len) = (w.data, w.bits);
            let mut ch_sc = [Channel::new(), Channel::new()];
            let mut ch_av = [Channel::new(), Channel::new()];
            let mut b_sc = Bits::new(&stream, 0, bit_len);
            let mut b_av = Bits::new(&stream, 0, bit_len);
            for (sf_i, tbl) in [(0usize, 0usize), (1, 0), (2, 1), (3, 2)] {
                for c_i in 0..2 {
                    ch_sc[c_i].cur_subframe = sf_i;
                    ch_av[c_i].cur_subframe = sf_i;
                }
                let nb = dec_layout.num_sfb[tbl];
                let r_sc = scale_factors_scalar(
                    c,
                    &mut b_sc,
                    &mut ch_sc,
                    [0, 1],
                    2,
                    tbl,
                    nb,
                    &dec_layout.sf_offsets[tbl],
                );
                // SAFETY: runtime check confirmed AVX2 + BMI2.
                let r_av = unsafe {
                    scale_factors_avx2(
                        c,
                        &mut b_av,
                        &mut ch_av,
                        [0, 1],
                        2,
                        tbl,
                        nb,
                        &dec_layout.sf_offsets[tbl],
                    )
                };
                assert_eq!(r_av, r_sc, "scale_factors result mismatch step={step_bits} sf={sf_i}");
                if sf_i == 3 {
                    assert_eq!(r_av, Err(Error("scale factor run")));
                } else {
                    assert!(r_av.is_ok());
                    assert_eq!((b_av.pos, b_av.avail, b_av.buf), (b_sc.pos, b_sc.avail, b_sc.buf));
                    for c_i in 0..2 {
                        assert_eq!(ch_av[c_i].scale_factor_step, ch_sc[c_i].scale_factor_step);
                        assert_eq!(ch_av[c_i].max_scale_factor, ch_sc[c_i].max_scale_factor);
                        assert_eq!(ch_av[c_i].scale_factors, ch_sc[c_i].scale_factors);
                        assert_eq!(ch_av[c_i].scale_factor_idx, ch_sc[c_i].scale_factor_idx);
                        assert_eq!(
                            ch_av[c_i].saved_scale_factors[ch_av[c_i].scale_factors][..nb],
                            ch_sc[c_i].saved_scale_factors[ch_sc[c_i].scale_factors][..nb],
                            "scale_factors values mismatch step={step_bits} sf={sf_i} ch={c_i}"
                        );
                    }
                }
            }
        }
    }

    // 4. Explicit AVX-512F `dequantize_subframe_avx512` and `inverse_channel_transform_avx512`
    //    (both `all_bands = true` and `false`) match scalar `f32::to_bits()`.
    #[cfg(target_arch = "x86_64")]
    if std::arch::is_x86_feature_detected!("avx512f") {
        let dec_tmp = Decoder::new(2, 48_000);
        let pow_table = pow10_db_table();
        for (table_idx, n) in [(0usize, 512usize), (1, 256), (2, 128)] {
            let sfb = &dec_tmp.sfb_offsets[table_idx][..dec_tmp.num_sfb[table_idx] + 1];
            let src = noise(n, 0x7711 + n as u64);
            let mut sf = [0i32; SF_STRIDE];
            for (b, slot) in sf.iter_mut().enumerate().take(sfb.len() - 1) {
                *slot = -10 + (b as i32 * 7) % 53;
            }
            let max_sf = sf[..sfb.len() - 1].iter().copied().max().unwrap_or(0);
            let mut ref_deq = vec![0f32; n];
            for band in 0..sfb.len() - 1 {
                let exp = 29 - (max_sf - sf[band]) * 3;
                let quant = 10f32.powf(exp as f32 / 20.0);
                for i in usize::from(sfb[band])..usize::from(sfb[band + 1]) {
                    ref_deq[i] = src[i] * quant;
                }
            }
            let mut dst_z = vec![0f32; n];
            // SAFETY: runtime check confirmed AVX-512F.
            unsafe {
                dequantize_subframe_avx512(
                    &src,
                    dst_z.as_mut_ptr(),
                    sfb,
                    &sf,
                    29,
                    max_sf,
                    3,
                    pow_table,
                );
            }
            assert_eq!(
                dst_z.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                ref_deq.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                "dequantize_subframe_avx512 mismatch n={n}"
            );

            for &all_bands in &[false, true] {
                let mut a_ref = noise(n, 0x8811 + n as u64);
                let mut b_ref = noise(n, 0x9911 + n as u64);
                let mut a_z = a_ref.clone();
                let mut b_z = b_ref.clone();
                let mut xform_band = [all_bands; MAX_BANDS];
                if !all_bands {
                    for (b, slot) in xform_band.iter_mut().enumerate().take(sfb.len() - 1) {
                        *slot = (b & 1) == 0;
                    }
                }
                for band in 0..sfb.len() - 1 {
                    for i in usize::from(sfb[band])..usize::from(sfb[band + 1]) {
                        if xform_band[band] {
                            let (l, r) = (a_ref[i], b_ref[i]);
                            (a_ref[i], b_ref[i]) = (l - r, l + r);
                        } else {
                            a_ref[i] *= 181.0 / 128.0;
                            b_ref[i] *= 181.0 / 128.0;
                        }
                    }
                }
                // SAFETY: runtime check confirmed AVX-512F.
                unsafe {
                    inverse_channel_transform_avx512(
                        &mut a_z,
                        &mut b_z,
                        sfb,
                        &xform_band,
                        all_bands,
                    );
                }
                assert_eq!(
                    a_z.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    a_ref.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "inverse_channel_transform_avx512 L mismatch n={n} all={all_bands}"
                );
                assert_eq!(
                    b_z.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    b_ref.iter().map(|v| v.to_bits()).collect::<Vec<_>>(),
                    "inverse_channel_transform_avx512 R mismatch n={n} all={all_bands}"
                );
            }
        }
    }
}
