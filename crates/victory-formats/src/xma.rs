//! XMA2, the console's hardware audio codec: mono or stereo WMA Pro frames of
//! 512 samples per channel, packed into 2048-byte packets.
//!
//! A packet starts with a 32-bit header (MSB first): the number of frames
//! that begin in it (6 bits), the number of bits that finish the previous
//! frame before the first new one (15), metadata (3) and how many packets of
//! other streams follow before this stream's next packet (8). Every frame
//! starts with its length in bits (15) and ends with a "more frames" bit.
//!
//! The frame decoder follows FFmpeg's `wmaprodec.c` (LGPL-2.1-or-later, used
//! under GPL-3.0-or-later) restricted to what XMA needs: at most two
//! channels, four subframe sizes (512 down to 128), no LFE channel.

mod tables;

use std::sync::OnceLock;

use tables::*;

pub const PACKET_BYTES: usize = 2048;
const PACKET_BITS: usize = PACKET_BYTES * 8;
const HEADER_BITS: usize = 32;
/// Samples per channel in one frame.
pub const FRAME_SAMPLES: usize = 512;
/// Samples per channel in one subframe, the unit of skips and loop ends.
pub const SUBFRAME_SAMPLES: usize = 128;
const LENGTH_BITS: u32 = 15;
/// 512 >> 2: the smallest subframe.
const MIN_SUBFRAME: usize = SUBFRAME_SAMPLES;
const BLOCK_SIZES: usize = 3;
const MAX_BANDS: usize = 29;
const MAX_SUBFRAMES: usize = 32;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Error(pub &'static str);

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "XMA: {}", self.0)
    }
}

impl std::error::Error for Error {}

// Packets.

/// A packet's header fields.
#[derive(Debug, Clone, Copy)]
pub struct Packet {
    pub frames: u32,
    pub first_frame_bit: u32,
    pub skip: u32,
}

pub fn packet(data: &[u8], index: usize) -> Option<Packet> {
    let start = index.checked_mul(PACKET_BYTES)?;
    let b = data.get(start..)?.get(..4)?;
    let h = u32::from_be_bytes([b[0], b[1], b[2], b[3]]);
    Some(Packet {
        frames: h >> 26,
        first_frame_bit: (h >> 11) & 0x7fff,
        skip: h & 0xff,
    })
}

/// One frame's bits gathered out of its packets.
#[derive(Debug, Clone)]
pub struct Frame {
    /// The frame from its length field on, MSB first.
    pub data: Vec<u8>,
    pub bits: usize,
    /// Bit offset in the buffer where it starts, and where the next frame
    /// starts (`None` when the buffer has no further frame).
    pub start: usize,
    pub next: Option<usize>,
}

/// Metadata for a frame read into a caller-owned buffer by [`read_frame_into`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMeta {
    pub bits: usize,
    pub start: usize,
    pub next: Option<usize>,
}

/// Bit positions in a buffer of packets, skipping each packet's header and
/// the packets of other streams.
struct Cursor<'a> {
    data: &'a [u8],
    pos: usize,
}

impl Cursor<'_> {
    #[inline]
    fn bit(&mut self) -> Option<u32> {
        if self.pos.is_multiple_of(PACKET_BITS) {
            // Leaving a packet: jump over the other streams' packets.
            let previous = self.pos / PACKET_BITS;
            if previous > 0 {
                let skip = packet(self.data, previous - 1)?.skip as usize;
                self.pos = (previous + skip) * PACKET_BITS;
            }
            self.pos += HEADER_BITS;
        }
        let byte = *self.data.get(self.pos >> 3)?;
        let bit = (byte >> (7 - (self.pos & 7))) & 1;
        self.pos += 1;
        Some(bit as u32)
    }

    #[inline]
    fn bits(&mut self, n: u32) -> Option<u32> {
        let in_packet = self.pos % PACKET_BITS;
        if n > 0 && n <= 24 && in_packet > 0 && in_packet + n as usize <= PACKET_BITS {
            let at = self.pos >> 3;
            let shift = (self.pos & 7) as u32;
            let bytes_needed = ((shift + n + 7) >> 3) as usize;
            if at + bytes_needed <= self.data.len() {
                let mut raw = 0u32;
                for i in 0..bytes_needed {
                    // SAFETY: `at + bytes_needed <= self.data.len()`.
                    raw = (raw << 8) | u32::from(unsafe { *self.data.get_unchecked(at + i) });
                }
                let total_bits = (bytes_needed as u32) * 8;
                let v = (raw >> (total_bits - shift - n)) & ((1u32 << n) - 1);
                self.pos += n as usize;
                return Some(v);
            }
        }
        (0..n).try_fold(0, |v, _| Some(v << 1 | self.bit()?))
    }

    /// A payload byte, MSB first. At a packet edge the individual bits
    /// may be separated by a header and other streams' packets.
    #[inline]
    fn byte(&mut self) -> Option<u8> {
        let in_packet = self.pos % PACKET_BITS;
        if in_packet == 0 || in_packet > PACKET_BITS - 8 {
            return self.bits(8).map(|v| v as u8);
        }
        let at = self.pos >> 3;
        let shift = self.pos & 7;
        let first = *self.data.get(at)?;
        let byte = if shift == 0 {
            first
        } else {
            (first << shift) | (self.data.get(at + 1)? >> (8 - shift))
        };
        self.pos += 8;
        Some(byte)
    }

    /// Bulk-copies `total_bytes` payload bytes into `out`, using wide unaligned
    /// reads within each packet and falling back to [`Cursor::byte`] only at
    /// packet edges.
    fn copy_bytes(&mut self, mut total_bytes: usize, out: &mut Vec<u8>) -> Option<()> {
        while total_bytes > 0 {
            let in_packet = self.pos % PACKET_BITS;
            if in_packet == 0 || in_packet > PACKET_BITS - 8 {
                out.push(self.byte()?);
                total_bytes -= 1;
                continue;
            }
            let avail_bytes = (PACKET_BITS - in_packet) >> 3;
            let take = total_bytes.min(avail_bytes);
            let at = self.pos >> 3;
            let shift = (self.pos & 7) as u32;
            if shift == 0 {
                let end = at.checked_add(take)?;
                let slice = self.data.get(at..end)?;
                out.extend_from_slice(slice);
            } else {
                let end = at.checked_add(take)?.checked_add(1)?;
                if end > self.data.len() {
                    return None;
                }
                let src = &self.data[at..end];
                out.reserve(take);
                let base = out.len();
                // SAFETY: `out.reserve(take)` guarantees `take` spare bytes at `base`,
                // `copy_shifted_bytes` initializes every byte in `0..take`, and `src.len() == take + 1`.
                unsafe {
                    let dst_ptr = out.as_mut_ptr().add(base);
                    copy_shifted_bytes(src, dst_ptr, take, shift);
                    out.set_len(base + take);
                }
            }
            self.pos += take * 8;
            total_bytes -= take;
        }
        Some(())
    }
}

/// Copies `take` left-shifted bytes `dst[i] = (src[i] << shift) | (src[i+1] >> (8 - shift))`
/// for `shift` in `1..=7`, initializing every byte in `dst[0..take]`.
///
/// # Safety
/// `src.len() >= take + 1` and `dst` must be valid for `take` writable bytes.
#[inline]
unsafe fn copy_shifted_bytes(src: &[u8], dst: *mut u8, take: usize, shift: u32) {
    debug_assert!((1..=7).contains(&shift) && src.len() > take);
    #[cfg(target_arch = "x86_64")]
    if take >= 16 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: runtime check confirmed AVX2, and caller guarantees `src`/`dst` bounds.
        unsafe { copy_shifted_avx2(src, dst, take, shift) };
        return;
    }
    // SAFETY: caller guarantees `src.len() >= take + 1` and `dst` has `take` writable bytes.
    unsafe { copy_shifted_scalar(src, dst, take, shift) };
}

#[inline]
unsafe fn copy_shifted_scalar(src: &[u8], dst: *mut u8, take: usize, shift: u32) {
    let rshift = 8 - shift;
    let mut i = 0usize;
    while i + 8 <= take {
        // SAFETY: `i + 8 <= take` and `src.len() >= take + 1`.
        let (w, next_b) = unsafe {
            let w = u64::from_be_bytes((src.as_ptr().add(i) as *const [u8; 8]).read_unaligned());
            let nb = *src.get_unchecked(i + 8);
            (w, nb)
        };
        let shifted = (w << shift) | (u64::from(next_b) >> rshift);
        // SAFETY: `i + 8 <= take`.
        unsafe {
            (dst.add(i) as *mut [u8; 8]).write_unaligned(shifted.to_be_bytes());
        }
        i += 8;
    }
    while i < take {
        // SAFETY: `i + 1 < src.len()` and `i < take`.
        unsafe {
            let a = *src.get_unchecked(i);
            let b = *src.get_unchecked(i + 1);
            dst.add(i).write((a << shift) | (b >> rshift));
        }
        i += 1;
    }
}

/// AVX2 32-byte/iter (plus 16B SSE2 / 8B / 1B tails) bit-shifted frame unpacker.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn copy_shifted_avx2(src: &[u8], dst: *mut u8, take: usize, shift: u32) {
    use std::arch::x86_64::*;
    let rshift = 8 - shift;
    let sh = _mm_cvtsi32_si128(shift as i32);
    let rsh = _mm_cvtsi32_si128(rshift as i32);
    let lo_mask256 = _mm256_set1_epi8((0xffu8 << shift) as i8);
    let hi_mask256 = _mm256_set1_epi8((0xffu8 >> rshift) as i8);
    let mut i = 0usize;
    while i + 32 <= take {
        // SAFETY: `i + 32 <= take` and `src.len() >= take + 1`, so `src[i..i+33]` is valid.
        unsafe {
            let a = _mm256_loadu_si256(src.as_ptr().add(i).cast());
            let b = _mm256_loadu_si256(src.as_ptr().add(i + 1).cast());
            let left = _mm256_and_si256(_mm256_sll_epi16(a, sh), lo_mask256);
            let right = _mm256_and_si256(_mm256_srl_epi16(b, rsh), hi_mask256);
            _mm256_storeu_si256(dst.add(i).cast(), _mm256_or_si256(left, right));
        }
        i += 32;
    }
    if i + 16 <= take {
        let lo_mask128 = _mm256_castsi256_si128(lo_mask256);
        let hi_mask128 = _mm256_castsi256_si128(hi_mask256);
        // SAFETY: `i + 16 <= take` and `src.len() >= take + 1`, so `src[i..i+17]` is valid.
        unsafe {
            let a = _mm_loadu_si128(src.as_ptr().add(i).cast());
            let b = _mm_loadu_si128(src.as_ptr().add(i + 1).cast());
            let left = _mm_and_si128(_mm_sll_epi16(a, sh), lo_mask128);
            let right = _mm_and_si128(_mm_srl_epi16(b, rsh), hi_mask128);
            _mm_storeu_si128(dst.add(i).cast(), _mm_or_si128(left, right));
        }
        i += 16;
    }
    if i < take {
        // SAFETY: `src[i..]` has length `>= (take - i) + 1` and `dst.add(i)` has `take - i` bytes.
        unsafe { copy_shifted_scalar(&src[i..], dst.add(i), take - i, shift) };
    }
}

/// Reads the frame starting at bit `start` into a caller-reusable byte buffer
/// `buf` without allocating when `buf` already has sufficient capacity.
pub fn read_frame_into(data: &[u8], start: usize, buf: &mut Vec<u8>) -> Option<FrameMeta> {
    let mut cursor = Cursor { data, pos: start };
    let bits = cursor.bits(LENGTH_BITS)? as usize;
    if bits <= LENGTH_BITS as usize || bits == 0x7fff {
        return None;
    }
    buf.clear();
    buf.reserve(bits.div_ceil(8));
    let mut cursor = Cursor { data, pos: start };
    cursor.copy_bytes(bits >> 3, buf)?;
    let tail = (bits & 7) as u32;
    if tail != 0 {
        buf.push((cursor.bits(tail)? << (8 - tail)) as u8);
    }
    let end = cursor.pos;
    let next = next_frame(data, start, end);
    Some(FrameMeta { bits, start, next })
}

/// Reads the frame starting at bit `start` (a frame start inside a packet's
/// payload) of `data`, a buffer of whole packets of one stream.
pub fn read_frame(data: &[u8], start: usize) -> Option<Frame> {
    let mut out = Vec::new();
    let meta = read_frame_into(data, start, &mut out)?;
    Some(Frame {
        data: out,
        bits: meta.bits,
        start: meta.start,
        next: meta.next,
    })
}

/// Where the frame after the one at `start`..`end` begins: right after it,
/// unless it was the last frame to begin in its packet and the rest of that
/// packet is padding.
fn next_frame(data: &[u8], start: usize, end: usize) -> Option<usize> {
    let index = start / PACKET_BITS;
    let header = packet(data, index)?;
    let mut at = index * PACKET_BITS + HEADER_BITS + header.first_frame_bit as usize;
    let mut number = 0;
    while at < start {
        let mut cursor = Cursor { data, pos: at };
        let bits = cursor.bits(LENGTH_BITS)? as usize;
        // The same rule as `read_frame`: a length that does not cover its own
        // field is not a frame. A zero length would never move `at`, so a
        // damaged packet would loop here for good.
        if bits <= LENGTH_BITS as usize {
            return None;
        }
        at += bits;
        number += 1;
    }
    let last = number + 1 >= header.frames;
    let mut end = end;
    // A frame that ends in a packet where no frame begins (the tail of a frame
    // that crossed packets, then padding) is the last one before the next
    // packet that has frames.
    let ends_in_packet_without_frames =
        end / PACKET_BITS != index && !end.is_multiple_of(PACKET_BITS) && packet(data, end / PACKET_BITS)?.frames == 0;
    if end.is_multiple_of(PACKET_BITS) || (last && end / PACKET_BITS == index) || ends_in_packet_without_frames {
        // The next frame begins in the next packet of this stream that has one;
        // a packet with none (a frame spans all of it) holds no start.
        let mut next = (end - 1) / PACKET_BITS + 1 + packet(data, (end - 1) / PACKET_BITS)?.skip as usize;
        let mut header = packet(data, next)?;
        while header.frames == 0 {
            next += 1 + header.skip as usize;
            header = packet(data, next)?;
        }
        end = next * PACKET_BITS + HEADER_BITS + header.first_frame_bit as usize;
    }
    (end / 8 < data.len()).then_some(end)
}

// Bitstream reading inside a frame.

/// MSB-first bitstream reader with a 64-bit register cache (`buf`/`avail`).
/// Refills 57..64 bits at a time via a single unaligned 64-bit big-endian load,
/// avoiding per-symbol memory loads and byte swaps in hot VLC loops.
struct Bits<'a> {
    data: &'a [u8],
    /// `data.len() - 7` when `data.len() >= 8`, else `0`; `byte < safe_bytes`
    /// guarantees `byte + 8 <= data.len()` in a single unsigned compare.
    safe_bytes: usize,
    pos: usize,
    end: usize,
    buf: u64,
    avail: u32,
}

#[cold]
fn refill_slow_vals(data: &[u8], byte: usize, bit: u32) -> (u64, u32) {
    let mut v = 0u64;
    for i in 0..8 {
        v = (v << 8) | u64::from(*data.get(byte + i).unwrap_or(&0));
    }
    (v << bit, 64 - bit)
}

impl<'a> Bits<'a> {
    #[inline(always)]
    fn new(data: &'a [u8], pos: usize, end: usize) -> Self {
        let safe_bytes = if data.len() >= 8 { data.len() - 7 } else { 0 };
        Self {
            data,
            safe_bytes,
            pos,
            end,
            buf: 0,
            avail: 0,
        }
    }

    #[inline(always)]
    fn refill(&mut self) {
        let byte = self.pos >> 3;
        let bit = (self.pos & 7) as u32;
        if byte < self.safe_bytes {
            // SAFETY: `byte < self.safe_bytes` implies `self.data.len() >= 8` and
            // `byte + 8 <= self.data.len()`.
            let raw = unsafe { (self.data.as_ptr().add(byte) as *const [u8; 8]).read_unaligned() };
            self.buf = u64::from_be_bytes(raw) << bit;
            self.avail = 64 - bit;
        } else {
            let (nbuf, navail) = refill_slow_vals(self.data, byte, bit);
            self.buf = nbuf;
            self.avail = navail;
        }
    }

    #[inline(always)]
    fn ensure32(&mut self) {
        if self.avail < 32 {
            self.refill();
        }
    }

    #[inline(always)]
    fn consume(&mut self, n: u32) {
        debug_assert!(n <= self.avail && n < 64);
        self.pos += n as usize;
        self.buf <<= n;
        self.avail -= n;
    }

    #[inline(always)]
    fn skip(&mut self, n: usize) {
        if n <= self.avail as usize && n < 64 {
            self.pos += n;
            self.buf <<= n as u32;
            self.avail -= n as u32;
        } else {
            self.pos += n;
            self.buf = 0;
            self.avail = 0;
        }
    }

    #[inline(always)]
    fn peek32(&mut self) -> u32 {
        self.ensure32();
        (self.buf >> 32) as u32
    }

    #[inline(always)]
    fn read(&mut self, n: u32) -> u32 {
        if n == 0 {
            return 0;
        }
        debug_assert!(n <= 32);
        if self.avail < n {
            self.refill();
        }
        let v = (self.buf >> (64 - n)) as u32;
        self.consume(n);
        v
    }

    #[inline(always)]
    fn bit(&mut self) -> bool {
        if self.avail == 0 {
            self.refill();
        }
        let v = (self.buf as i64) < 0;
        self.pos += 1;
        self.buf <<= 1;
        self.avail -= 1;
        v
    }

    #[inline(always)]
    fn signed(&mut self, n: u32) -> i32 {
        debug_assert!(n > 0 && n <= 32);
        if self.avail < n {
            self.refill();
        }
        let v = ((self.buf as i64) >> (64 - n)) as i32;
        self.consume(n);
        v
    }

    #[inline(always)]
    fn consumed(&self) -> usize {
        self.pos
    }

    #[inline(always)]
    fn overread(&self) -> bool {
        self.pos > self.end
    }
}

/// Primary lookup width for 2-level Huffman VLC tables (4096 entries: 8 KiB for
/// compact 2-byte `SCALE`/`SCALE_RL`/`VEC4` tables and 16 KiB for 4-byte
/// `COEF0`/`COEF1` tables). Covers 100% of `VEC2`/`VEC1`, 99.98% of `VEC4`,
/// 99.95% of `SCALE`, and 99.85% of `SCALE_RL` in a single lookup.
const VLC_PRIMARY_BITS: u32 = 12;
const VLC_PRIMARY_SIZE: usize = 1 << VLC_PRIMARY_BITS;
/// Maximum secondary subtable width (`12 + 10 = 22` bits, covering 100% of all
/// XMA Huffman codes up to 22 bits in <= 2 O(1) lookups with zero binary search).
const VLC_MAX_SUB_BITS: u32 = 10;

/// Packed 4-byte entry in the primary/secondary VLC lookup tables.
///
/// - `len > 0`: terminal symbol (`value` as `i16`, `len` bits consumed).
/// - `len == 0 && sub_bits > 0`: secondary subtable starting at `secondary[value as u16]`
///   indexed by the next `sub_bits` bits.
/// - `len == 0 && sub_bits == 0`: exact subrange fallback into `codes`.
#[derive(Clone, Copy, Default)]
struct VlcEntry {
    value: i16,
    len: u8,
    sub_bits: u8,
}

/// A prefix code built like FFmpeg's `ff_vlc_init_from_lengths`: codes are
/// handed out in table order, each the next free one of its length.
struct Vlc {
    primary: Box<[VlcEntry; VLC_PRIMARY_SIZE]>,
    secondary: Vec<VlcEntry>,
    /// Left-aligned code, length, symbol; sorted by code (used for >18-bit
    /// escape codes and bit-exact verification).
    codes: Vec<(u32, u8, i32)>,
}

impl Vlc {
    fn new(entries: impl Iterator<Item = (i32, u8)>) -> Vlc {
        let mut code = 0u64;
        let mut codes = Vec::new();
        for (symbol, len) in entries {
            codes.push((code as u32, len, symbol));
            code += 1 << (32 - len);
        }
        let mut primary = Box::new([VlcEntry::default(); VLC_PRIMARY_SIZE]);
        let mut secondary = Vec::new();
        let shift = 32 - VLC_PRIMARY_BITS;
        for prefix in 0..VLC_PRIMARY_SIZE {
            let lo_v = (prefix as u32) << shift;
            let hi_v = lo_v | ((1u32 << shift) - 1);
            let i_lo = codes.partition_point(|c| c.0 <= lo_v) - 1;
            let i_hi = codes.partition_point(|c| c.0 <= hi_v) - 1;
            if i_lo == i_hi {
                let (_, len, sym) = codes[i_lo];
                primary[prefix] = VlcEntry {
                    value: sym as i16,
                    len,
                    sub_bits: 0,
                };
            } else {
                let max_len = codes[i_lo..=i_hi]
                    .iter()
                    .map(|c| u32::from(c.1))
                    .max()
                    .unwrap_or(VLC_PRIMARY_BITS);
                let sub_bits = max_len.saturating_sub(VLC_PRIMARY_BITS);
                if sub_bits <= VLC_MAX_SUB_BITS && secondary.len() + (1 << sub_bits) <= i16::MAX as usize {
                    let base = secondary.len();
                    let sub_shift = shift - sub_bits;
                    for s in 0..(1usize << sub_bits) {
                        let sv = lo_v | ((s as u32) << sub_shift);
                        let idx = codes.partition_point(|c| c.0 <= sv) - 1;
                        let (_, len, sym) = codes[idx];
                        secondary.push(VlcEntry {
                            value: sym as i16,
                            len,
                            sub_bits: 0,
                        });
                    }
                    primary[prefix] = VlcEntry {
                        value: base as i16,
                        len: 0,
                        sub_bits: sub_bits as u8,
                    };
                } else {
                    // Prefix has >18-bit codes; store start index in `codes` for fast fallback.
                    primary[prefix] = VlcEntry {
                        value: i_lo as i16,
                        len: 0,
                        sub_bits: 0,
                    };
                }
            }
        }
        Vlc {
            primary,
            secondary,
            codes,
        }
    }

    #[inline(always)]
    fn read(&self, bits: &mut Bits) -> i32 {
        bits.ensure32();
        let idx = (bits.buf >> (64 - VLC_PRIMARY_BITS)) as usize;
        // SAFETY: `idx < VLC_PRIMARY_SIZE`.
        let e = unsafe { *self.primary.get_unchecked(idx) };
        if e.len != 0 {
            bits.consume(u32::from(e.len));
            return i32::from(e.value);
        }
        self.read_long_with_tail(bits, (bits.buf >> 32) as u32, e).0
    }

    /// Decodes one VLC symbol and returns `(symbol, tail_bits)` where `tail_bits`
    /// holds the bits immediately following the code, left-aligned at bit 31
    /// (valid for up to `32 - code_len` trailing bits; all XMA VLC tables have
    /// `code_len <= 22`, leaving at least 10 valid trailing bits).
    #[cfg(test)]
    #[inline(always)]
    fn read_with_tail(&self, bits: &mut Bits) -> (i32, u32) {
        bits.ensure32();
        let idx = (bits.buf >> (64 - VLC_PRIMARY_BITS)) as usize;
        // SAFETY: `idx < VLC_PRIMARY_SIZE`.
        let e = unsafe { *self.primary.get_unchecked(idx) };
        if e.len != 0 {
            bits.consume(u32::from(e.len));
            return (i32::from(e.value), (bits.buf >> 32) as u32);
        }
        self.read_long_with_tail(bits, (bits.buf >> 32) as u32, e)
    }

    #[inline]
    fn read_long_with_tail(&self, bits: &mut Bits, v: u32, e: VlcEntry) -> (i32, u32) {
        if e.sub_bits != 0 {
            let sub_shift = 32 - VLC_PRIMARY_BITS - u32::from(e.sub_bits);
            let sub_mask = (1u32 << e.sub_bits) - 1;
            let sub_idx = (e.value as u16 as usize) + (((v >> sub_shift) & sub_mask) as usize);
            // SAFETY: `sub_idx` was bounded when constructing `secondary`.
            let se = unsafe { *self.secondary.get_unchecked(sub_idx) };
            bits.consume(u32::from(se.len));
            return (i32::from(se.value), (bits.buf >> 32) as u32);
        }
        self.read_escape_with_tail(bits, v, e.value as u16 as usize)
    }

    #[cold]
    fn read_escape_with_tail(&self, bits: &mut Bits, v: u32, start: usize) -> (i32, u32) {
        let i = start + self.codes[start..].partition_point(|c| c.0 <= v) - 1;
        let (_, len, symbol) = self.codes[i];
        bits.consume(u32::from(len));
        (symbol, (bits.buf >> 32) as u32)
    }
}

/// Precomputed `f32::to_bits()` for integer levels `0..=55` (`COEF0`/`COEF1` max level is 52).
const COEF_LEVEL_BITS: [u32; 56] = {
    let mut t = [0u32; 56];
    let mut i = 1usize;
    while i < 56 {
        t[i] = (i as f32).to_bits();
        i += 1;
    }
    t
};

/// Packed 4-byte (`u32`) direct-lookup run-level coefficient VLC table
/// (zero binary-search escape fallbacks):
///
/// - Bit 31 == 0 (`(raw as i32) >= 0`): normal terminal symbol
///   (`adv = (raw & 0xff) == len + 1` including trailing sign bit,
///   `level = (raw >> 8) & 0xff`, `run = raw >> 16`).
/// - Bit 31 == 1, Bit 30 == 0: special terminal symbol (`level == 0`,
///   `len = raw & 0xff`, `run = (raw >> 16) & 0xff`: `1` = EOB, `0` = escape).
/// - Bit 31 == 1, Bit 30 == 1 (primary only): secondary subtable
///   (`base = raw & 0xffff`, `rshift = (raw >> 16) & 0x3f == 64 - sub_bits`).
struct CoefVlc {
    primary: Box<[u32; VLC_PRIMARY_SIZE]>,
    secondary: Vec<u32>,
}

impl CoefVlc {
    fn from_vlc(vlc: &Vlc, runs: &[u16], levels: &[f32]) -> Self {
        let pack_terminal = |sym: i32, len: u8| -> u32 {
            debug_assert!(len > 0 && len < 32);
            if sym > 1 {
                let s = sym as usize;
                let lvl = levels[s] as u8;
                debug_assert!(lvl > 0 && (lvl as usize) < COEF_LEVEL_BITS.len());
                debug_assert!(runs[s] <= u16::from(u8::MAX));
                (u32::from(runs[s] as u8) << 16) | (u32::from(lvl) << 8) | u32::from(len + 1)
            } else {
                0x8000_0000 | (u32::from(sym as u8) << 16) | u32::from(len)
            }
        };
        let mut primary = Box::new([0u32; VLC_PRIMARY_SIZE]);
        for (dst, src) in primary.iter_mut().zip(vlc.primary.iter()) {
            *dst = if src.len != 0 {
                pack_terminal(i32::from(src.value), src.len)
            } else {
                assert!(src.sub_bits > 0, "CoefVlc requires 100% 2-level coverage");
                let base = src.value as u16;
                let rshift = 64u32 - u32::from(src.sub_bits);
                0xC000_0000 | (rshift << 16) | u32::from(base)
            };
        }
        let secondary: Vec<u32> = vlc
            .secondary
            .iter()
            .map(|se| pack_terminal(i32::from(se.value), se.len))
            .collect();
        Self { primary, secondary }
    }

    #[cfg(test)]
    #[inline]
    fn decode_bits(&self, buf: u64) -> (u8, u8, u32) {
        let pidx = (buf >> (64 - VLC_PRIMARY_BITS)) as usize;
        let raw = self.primary[pidx];
        let term = if (raw as i32) >= 0 || (raw & 0x4000_0000) == 0 {
            raw
        } else {
            let base = (raw & 0xffff) as usize;
            let rshift = (raw >> 16) & 0x3f;
            let sub_idx = base + (((buf << VLC_PRIMARY_BITS) >> rshift) as usize);
            self.secondary[sub_idx]
        };
        let level = ((term >> 8) & 0xff) as u8;
        let run = ((term >> 16) & 0xff) as u8;
        let len = if (term as i32) >= 0 {
            (term & 0xff) - 1
        } else {
            term & 0xff
        };
        (level, run, len)
    }
}

/// Compact 2-byte VLC entry for small signed-byte symbols (`SCALE` in `-60..=60`).
///
/// - `len > 0`: terminal (`val` is symbol, `len` bits consumed).
/// - `len == 0`: secondary subtable descriptor index `val as u8` into `subs`.
#[derive(Clone, Copy, Default)]
struct SmallVlcEntry {
    val: i8,
    len: u8,
}

/// Compact 2-byte/entry 2-level table for `SCALE` deltas (`-60..=60`).
/// `subs` stores `(base, rshift = 64 - sub_bits)` for single-shift secondary indexing.
struct ScaleVlc {
    primary: Box<[SmallVlcEntry; VLC_PRIMARY_SIZE]>,
    secondary: Vec<SmallVlcEntry>,
    subs: Vec<(u16, u8)>,
}

impl ScaleVlc {
    fn from_vlc(vlc: &Vlc) -> Self {
        let mut primary = Box::new([SmallVlcEntry::default(); VLC_PRIMARY_SIZE]);
        let mut subs: Vec<(u16, u8)> = Vec::new();
        for (dst, src) in primary.iter_mut().zip(vlc.primary.iter()) {
            *dst = if src.len != 0 {
                debug_assert!((-128..=127).contains(&src.value));
                SmallVlcEntry {
                    val: src.value as i8,
                    len: src.len,
                }
            } else {
                assert!(src.sub_bits > 0, "ScaleVlc requires 100% 2-level coverage");
                let meta_idx = subs.len();
                assert!(meta_idx <= u8::MAX as usize);
                subs.push((src.value as u16, 64 - src.sub_bits));
                SmallVlcEntry {
                    val: meta_idx as u8 as i8,
                    len: 0,
                }
            };
        }
        let secondary: Vec<SmallVlcEntry> = vlc
            .secondary
            .iter()
            .map(|se| {
                debug_assert!((-128..=127).contains(&se.value));
                SmallVlcEntry {
                    val: se.value as i8,
                    len: se.len,
                }
            })
            .collect();
        Self {
            primary,
            secondary,
            subs,
        }
    }
}

/// Compact 2-byte (`u16`) single-branch run-level scale-factor VLC table
/// (eliminating secondary `SCALE_RL_RUN`/`SCALE_RL_LEVEL` loads and binary search):
///
/// Primary (`u16`):
/// - Bit 15 == 0 (`(raw as i16) >= 0`): normal symbol (`adv = (raw & 0xf) == len + 1`
///   in `2..=13` including sign bit, `level = (raw >> 4) & 0xf` in `1..=9`,
///   `run = raw >> 8` in `0..=24`).
/// - Bit 15 == 1, Bit 14 == 0: special symbol (`len = raw & 0x1f`,
///   bit 8 set => EOB (`sym == 1`), clear => escape (`sym == 0`)).
/// - Bit 15 == 1, Bit 14 == 1: secondary descriptor index `raw & 0x3fff` into `subs`
///   (`(base, rshift = 64 - sub_bits)`).
///
/// Secondary (`u16`):
/// - When `level != 0`: `adv = (sraw & 0x1f) == len + 1` (`14..=22`), `level = (sraw >> 5) & 0xf`,
///   `run = (sraw >> 9) & 0x1f`.
/// - When `level == 0`: `len = sraw & 0x1f`, `run == 1` EOB, `run == 0` escape.
struct ScaleRlVlc {
    primary: Box<[u16; VLC_PRIMARY_SIZE]>,
    secondary: Vec<u16>,
    subs: Vec<(u16, u8)>,
}

impl ScaleRlVlc {
    fn from_vlc(vlc: &Vlc) -> Self {
        let mut primary = Box::new([0u16; VLC_PRIMARY_SIZE]);
        let mut subs: Vec<(u16, u8)> = Vec::new();
        for (dst, src) in primary.iter_mut().zip(vlc.primary.iter()) {
            *dst = if src.len != 0 {
                let sym = i32::from(src.value);
                if sym > 1 {
                    let s = sym as usize;
                    let run = u16::from(SCALE_RL_RUN[s]);
                    let lvl = u16::from(SCALE_RL_LEVEL[s]);
                    let adv = u16::from(src.len) + 1;
                    debug_assert!(adv <= 15 && lvl > 0 && lvl <= 15 && run <= 31);
                    (run << 8) | (lvl << 4) | adv
                } else {
                    0x8000 | ((sym as u16) << 8) | u16::from(src.len)
                }
            } else {
                assert!(src.sub_bits > 0, "ScaleRlVlc requires 100% 2-level coverage");
                let meta_idx = subs.len();
                assert!(meta_idx <= 0x3fff);
                subs.push((src.value as u16, 64 - src.sub_bits));
                0xC000 | (meta_idx as u16)
            };
        }
        let secondary: Vec<u16> = vlc
            .secondary
            .iter()
            .map(|se| {
                let sym = i32::from(se.value);
                debug_assert!(se.len > 0 && se.len < 31);
                if sym > 1 {
                    let s = sym as usize;
                    let run = u16::from(SCALE_RL_RUN[s]);
                    let lvl = u16::from(SCALE_RL_LEVEL[s]);
                    debug_assert!(lvl > 0 && lvl <= 15 && run <= 31);
                    (run << 9) | (lvl << 5) | u16::from(se.len + 1)
                } else {
                    ((sym as u16) << 9) | u16::from(se.len)
                }
            })
            .collect();
        Self {
            primary,
            secondary,
            subs,
        }
    }
}

/// Compact 2-byte (`u16`) single-branch `VEC4` index VLC table with pre-packed
/// `total = len + nz_count` so advancing `buf` never waits on a serial `Vec4Info`
/// load (cutting the `vec4` critical loop-carried latency chain from 11 to 6 cycles):
///
/// Primary & Secondary non-escape (`(raw as i16) >= 0`):
/// - `bits 0..5`: `total = len + nz_count` (`1..=18`, `<= 31`)
/// - `bits 5..8`: `nz_count` (`0..=4`)
/// - `bits 8..15`: `idx` (`0..=125`)
///
/// Primary/Secondary escape (`bit 15 == 1, bit 14 == 0`):
/// - `0x8000 | len` (`idx == -1`)
///
/// Primary secondary pointer (`bit 15 == 1, bit 14 == 1`):
/// - `0xC000 | sub_meta_idx` into `subs` (`(base, rshift = 64 - sub_bits)`).
struct Vec4Vlc {
    primary: Box<[u16; VLC_PRIMARY_SIZE]>,
    secondary: Vec<u16>,
    subs: Vec<(u16, u8)>,
}

impl Vec4Vlc {
    fn from_vlc(vlc: &Vlc, info: &[Vec4Info]) -> Self {
        let pack_terminal = |val: i16, len: u8| -> u16 {
            if val >= 0 {
                let idx = val as usize;
                let nz = info[idx].nz_count;
                let total = len + nz;
                debug_assert!(val <= 127 && nz <= 4 && total <= 31);
                ((val as u16) << 8) | (u16::from(nz) << 5) | u16::from(total)
            } else {
                0x8000 | u16::from(len)
            }
        };
        let mut primary = Box::new([0u16; VLC_PRIMARY_SIZE]);
        let mut subs: Vec<(u16, u8)> = Vec::new();
        for (dst, src) in primary.iter_mut().zip(vlc.primary.iter()) {
            *dst = if src.len != 0 {
                pack_terminal(src.value, src.len)
            } else {
                assert!(src.sub_bits > 0, "Vec4Vlc requires 100% 2-level coverage");
                let meta_idx = subs.len();
                assert!(meta_idx <= 0x3fff);
                subs.push((src.value as u16, 64 - src.sub_bits));
                0xC000 | (meta_idx as u16)
            };
        }
        let secondary: Vec<u16> = vlc
            .secondary
            .iter()
            .map(|se| pack_terminal(se.value, se.len))
            .collect();
        Self {
            primary,
            secondary,
            subs,
        }
    }
}

/// Precomputed branchless decode metadata for all non-escape `VEC4` 4-tuples
/// (index `0` is the all-zero quad, `1..` are non-zero 4-tuples).
/// 32-byte aligned so every entry fits inside a single half cache line with
/// zero cache-line splits and shift-only indexing.
///
/// `sign_sh[j]` stores `0..=3` for non-zero lanes and `4` for zero lanes; paired
/// with `inv4 = (!(after >> 32) as u32) & 0xf000_0000`, shifting left by `4`
/// clears zero lanes without extra negation masks and stays strictly `< 32` so
/// LLVM emits bare AVX2 `VPSLLVD` with zero clamping instructions.
#[repr(C, align(32))]
#[derive(Clone, Copy, Default)]
struct Vec4Info {
    bits: [u32; 4],
    sign_sh: [u8; 4],
    nz_count: u8,
    lead_zeros: u8,
    max_after_nz: u8,
    trail_zeros: u8,
    /// `1` for the all-zero quad (preserving prior `num_zeros`), `0` otherwise.
    keep_zeros: u8,
    _pad: [u8; 7],
}

impl Vec4Info {
    fn all_zero() -> Self {
        Self {
            bits: [0; 4],
            sign_sh: [4; 4],
            nz_count: 0,
            lead_zeros: 4,
            max_after_nz: 0,
            trail_zeros: 4,
            keep_zeros: 1,
            _pad: [0; 7],
        }
    }

    fn from_sym(sym: i32) -> Self {
        let vals = [
            ((sym >> 12) & 0xf) as u32,
            ((sym >> 8) & 0xf) as u32,
            ((sym >> 4) & 0xf) as u32,
            (sym & 0xf) as u32,
        ];
        let mut bits = [0u32; 4];
        let mut sign_sh = [4u8; 4];
        let mut nz_count = 0u8;
        let mut seen_nz = false;
        let mut lead_zeros = 0u8;
        let mut cur_zeros = 0u8;
        let mut max_after_nz = 0u8;
        for (j, &v) in vals.iter().enumerate() {
            if v != 0 {
                bits[j] = (v as f32).to_bits();
                sign_sh[j] = nz_count;
                nz_count += 1;
                seen_nz = true;
                cur_zeros = 0;
            } else if !seen_nz {
                lead_zeros += 1;
            } else {
                cur_zeros += 1;
                max_after_nz = max_after_nz.max(cur_zeros);
            }
        }
        Self {
            bits,
            sign_sh,
            nz_count,
            lead_zeros,
            max_after_nz,
            trail_zeros: cur_zeros,
            keep_zeros: 0,
            _pad: [0; 7],
        }
    }
}

struct Codes {
    #[cfg(test)]
    scale: Vlc,
    scale_fast: ScaleVlc,
    #[cfg(test)]
    scale_rl: Vlc,
    scale_rl_fast: ScaleRlVlc,
    #[cfg(test)]
    coef: [Vlc; 2],
    coef_fast: [CoefVlc; 2],
    #[cfg(test)]
    vec4: Vlc,
    #[cfg(test)]
    vec4_idx: Vlc,
    /// Maps `VEC4` codes to `-1` (escape), `0` (all-zero), or `1..=vec4_info.len()-1`.
    vec4_fast: Vec4Vlc,
    vec4_info: Vec<Vec4Info>,
    vec2: Vlc,
    vec1: Vlc,
}

fn codes() -> &'static Codes {
    static CODES: OnceLock<Codes> = OnceLock::new();
    CODES.get_or_init(|| {
        let pairs = |t: &'static [(u16, u8)], offset: i32| {
            Vlc::new(t.iter().map(move |&(s, l)| (s as i32 + offset, l)))
        };
        let scale = pairs(&SCALE, -60);
        let scale_fast = ScaleVlc::from_vlc(&scale);
        let scale_rl = pairs(&SCALE_RL, 0);
        let scale_rl_fast = ScaleRlVlc::from_vlc(&scale_rl);
        let coef0 = Vlc::new(COEF0_SYMS.iter().zip(COEF0_LENS).map(|(&s, l)| (s as i32, l)));
        let coef1 = pairs(&COEF1, 0);
        let coef_fast = [
            CoefVlc::from_vlc(&coef0, &COEF0_RUN, &COEF0_LEVEL),
            CoefVlc::from_vlc(&coef1, &COEF1_RUN, &COEF1_LEVEL),
        ];
        let mut vec4_info = vec![Vec4Info::all_zero()];
        let mut vec4_idx_entries = Vec::with_capacity(VEC4_SYMS.len());
        for (&s, &l) in VEC4_SYMS.iter().zip(VEC4_LENS.iter()) {
            let sym = i32::from(s) - 1;
            let mapped = if sym <= 0 {
                sym
            } else {
                let id = vec4_info.len() as i32;
                vec4_info.push(Vec4Info::from_sym(sym));
                id
            };
            vec4_idx_entries.push((mapped, l));
        }
        let vec4_idx = Vlc::new(vec4_idx_entries.into_iter());
        let vec4_fast = Vec4Vlc::from_vlc(&vec4_idx, &vec4_info);
        Codes {
            #[cfg(test)]
            scale,
            scale_fast,
            #[cfg(test)]
            scale_rl,
            scale_rl_fast,
            #[cfg(test)]
            coef: [coef0, coef1],
            coef_fast,
            #[cfg(test)]
            vec4: Vlc::new(VEC4_SYMS.iter().zip(VEC4_LENS).map(|(&s, l)| (s as i32 - 1, l))),
            #[cfg(test)]
            vec4_idx,
            vec4_fast,
            vec4_info,
            vec2: pairs(&VEC2, -1),
            vec1: pairs(&VEC1, 0),
        }
    })
}

/// `ff_wma_get_large_val`.
fn large_value(bits: &mut Bits) -> u32 {
    let mut n = 8;
    if bits.bit() {
        n += 8;
        if bits.bit() {
            n += 8;
            if bits.bit() {
                n += 7;
            }
        }
    }
    bits.read(n)
}

fn log2(v: usize) -> u32 {
    usize::BITS - 1 - v.max(1).leading_zeros()
}

// The inverse transform.

/// Half-length inverse MDCT as FFmpeg defines it (`av_tx` MDCT, inverse):
/// `n` coefficients to the middle `n` samples of the 2n-sample window,
/// negated and scaled by `scale`. Computed as a DCT-IV through an
/// n/2-point complex FFT.
///
/// The rotations come from [`Rotations`], built once per subframe size, so
/// a subframe costs no sines or cosines and no allocation.
#[inline]
fn imdct_half_with_rotations(input: &[f32], out: &mut [f32], scale: f32, rotations: &Rotations) {
    let n = input.len();
    let m = n / 2;
    #[cfg(target_arch = "x86_64")]
    if m.is_power_of_two() && n == 2 * m && out.len() >= n {
        if m >= 16 && std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F support, `m >= 16` is a power of two,
            // `input.len() == n == 2 * m`, `out.len() >= n`, and `rotations` was built for `n`.
            unsafe { imdct_half_avx512(input, out, scale, rotations) };
            return;
        }
        if m >= 4 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime check confirmed AVX2 support, `m >= 4` is a power of two,
            // `input.len() == n == 2 * m`, `out.len() >= n`, and `rotations` was built for `n`.
            unsafe { imdct_half_avx2(input, out, scale, rotations) };
            return;
        }
    }
    imdct_half_scalar(input, out, scale, rotations);
}

#[cfg(test)]
fn imdct_half(input: &[f32], out: &mut [f32], scale: f32) {
    let n = input.len();
    if n == 0 {
        return;
    }
    let m = n / 2;
    let built;
    let rotations = match rotations().get(log2(n).wrapping_sub(7) as usize) {
        Some(r) if r.pre_re_rev.len() == m => r,
        _ => {
            built = Rotations::new(n);
            &built
        }
    };
    imdct_half_with_rotations(input, out, scale, rotations);
}

fn imdct_half_scalar(input: &[f32], out: &mut [f32], scale: f32, rotations: &Rotations) {
    let n = input.len();
    let m = n / 2;
    let mut stack = [std::mem::MaybeUninit::<f64>::uninit(); FRAME_SAMPLES];
    let mut heap = Vec::new();
    let (re_ptr, im_ptr): (*mut f64, *mut f64) = if m <= FRAME_SAMPLES / 2 {
        let ptr = stack.as_mut_ptr().cast::<f64>();
        // SAFETY: `2 * m <= FRAME_SAMPLES == stack.len()`.
        (ptr, unsafe { ptr.add(m) })
    } else {
        heap.resize(2 * m, 0f64);
        let ptr = heap.as_mut_ptr();
        // SAFETY: `heap.len() == 2 * m`.
        (ptr, unsafe { ptr.add(m) })
    };
    // Write every `0..m` element through raw pointers before forming `&mut [f64]`.
    for i in 0..m {
        let k = rotations.reversed[i] as usize;
        let (a, b) = (input[2 * k] as f64, input[n - 1 - 2 * k] as f64);
        let (c, s) = (rotations.pre_re_rev[i], rotations.pre_im_rev[i]);
        // SAFETY: `i < m` and `re_ptr`/`im_ptr` point to disjoint `m`-element regions.
        unsafe {
            re_ptr.add(i).write(a * c - b * s);
            im_ptr.add(i).write(a * s + b * c);
        }
    }
    // SAFETY: all `0..m` elements of both disjoint `m`-element regions were just initialized.
    let (re, im) = unsafe {
        (
            std::slice::from_raw_parts_mut(re_ptr, m),
            std::slice::from_raw_parts_mut(im_ptr, m),
        )
    };
    rotations.butterflies(re, im);
    let post = rotations.post_re.iter().zip(&rotations.post_im);
    for (k, ((&re, &im), (&c, &s))) in re.iter().zip(im.iter()).zip(post).enumerate() {
        let (wr, wi) = (re * c - im * s, re * s + im * c);
        // DCT-IV: c[2k] = Re, c[n-1-2k] = -Im; output j is c[n-1-j].
        out[n - 1 - 2 * k] = (wr as f32) * scale;
        out[2 * k] = -(wi as f32) * scale;
    }
}

/// IEEE-754 bit-exact AVX2 inverse MDCT (no FMA, exact `vmulpd` + `vaddpd`/`vsubpd`
/// matching scalar `f64` rounding bit-for-bit).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn imdct_half_avx2(input: &[f32], out: &mut [f32], scale: f32, rotations: &Rotations) {
    use std::arch::x86_64::*;
    let n = input.len();
    let m = n / 2;
    let mut stack = [std::mem::MaybeUninit::<f64>::uninit(); FRAME_SAMPLES];
    let mut heap = Vec::new();
    let (re_ptr, im_ptr): (*mut f64, *mut f64) = if m <= FRAME_SAMPLES / 2 {
        let ptr = stack.as_mut_ptr().cast::<f64>();
        // SAFETY: `2 * m <= FRAME_SAMPLES == stack.len()`.
        (ptr, unsafe { ptr.add(m) })
    } else {
        heap.resize(2 * m, 0f64);
        let ptr = heap.as_mut_ptr();
        // SAFETY: `heap.len() == 2 * m`.
        (ptr, unsafe { ptr.add(m) })
    };

    // Pre-rotation: initialize every `0..m` element via raw pointers before forming `&mut [f64]`.
    // Caller guarantees `m >= 4` is a power of two, so `m` is an exact multiple of 4.
    let mut i = 0usize;
    while i + 4 <= m {
        // SAFETY: `i + 4 <= m`, `reversed[i..i+4] < m`, `2*k < n`, `n-1-2*k < n`,
        // and `re_ptr`/`im_ptr` point to disjoint `m`-element allocations.
        unsafe {
            let k0 = *rotations.reversed.get_unchecked(i) as usize;
            let k1 = *rotations.reversed.get_unchecked(i + 1) as usize;
            let k2 = *rotations.reversed.get_unchecked(i + 2) as usize;
            let k3 = *rotations.reversed.get_unchecked(i + 3) as usize;
            let a = _mm256_setr_pd(
                *input.get_unchecked(2 * k0) as f64,
                *input.get_unchecked(2 * k1) as f64,
                *input.get_unchecked(2 * k2) as f64,
                *input.get_unchecked(2 * k3) as f64,
            );
            let b = _mm256_setr_pd(
                *input.get_unchecked(n - 1 - 2 * k0) as f64,
                *input.get_unchecked(n - 1 - 2 * k1) as f64,
                *input.get_unchecked(n - 1 - 2 * k2) as f64,
                *input.get_unchecked(n - 1 - 2 * k3) as f64,
            );
            let c = _mm256_loadu_pd(rotations.pre_re_rev.as_ptr().add(i));
            let s = _mm256_loadu_pd(rotations.pre_im_rev.as_ptr().add(i));
            let rr = _mm256_sub_pd(_mm256_mul_pd(a, c), _mm256_mul_pd(b, s));
            let ii = _mm256_add_pd(_mm256_mul_pd(a, s), _mm256_mul_pd(b, c));
            _mm256_storeu_pd(re_ptr.add(i), rr);
            _mm256_storeu_pd(im_ptr.add(i), ii);
        }
        i += 4;
    }
    // SAFETY: `m` is a multiple of 4, so the loop above initialized every element in `0..m`
    // of both disjoint `m`-element regions.
    let (re, im) = unsafe {
        (
            std::slice::from_raw_parts_mut(re_ptr, m),
            std::slice::from_raw_parts_mut(im_ptr, m),
        )
    };

    // FFT butterfly stages (100% IEEE-754 exact).
    // Stage 1: len = 2, half = 1, twiddle = (1.0, 0.0).
    let one = _mm256_set1_pd(1.0);
    let zero = _mm256_setzero_pd();
    if m >= 8 {
        let mut p = 0usize;
        while p + 8 <= m {
            // SAFETY: `p + 8 <= m`.
            unsafe {
                let r0 = _mm256_loadu_pd(re.as_ptr().add(p));
                let r1 = _mm256_loadu_pd(re.as_ptr().add(p + 4));
                let i0 = _mm256_loadu_pd(im.as_ptr().add(p));
                let i1 = _mm256_loadu_pd(im.as_ptr().add(p + 4));
                let ar = _mm256_unpacklo_pd(r0, r1);
                let br = _mm256_unpackhi_pd(r0, r1);
                let ai = _mm256_unpacklo_pd(i0, i1);
                let bi = _mm256_unpackhi_pd(i0, i1);
                let tr = _mm256_sub_pd(_mm256_mul_pd(br, one), _mm256_mul_pd(bi, zero));
                let ti = _mm256_add_pd(_mm256_mul_pd(br, zero), _mm256_mul_pd(bi, one));
                let sum_r = _mm256_add_pd(ar, tr);
                let dif_r = _mm256_sub_pd(ar, tr);
                let sum_i = _mm256_add_pd(ai, ti);
                let dif_i = _mm256_sub_pd(ai, ti);
                _mm256_storeu_pd(re.as_mut_ptr().add(p), _mm256_unpacklo_pd(sum_r, dif_r));
                _mm256_storeu_pd(re.as_mut_ptr().add(p + 4), _mm256_unpackhi_pd(sum_r, dif_r));
                _mm256_storeu_pd(im.as_mut_ptr().add(p), _mm256_unpacklo_pd(sum_i, dif_i));
                _mm256_storeu_pd(im.as_mut_ptr().add(p + 4), _mm256_unpackhi_pd(sum_i, dif_i));
            }
            p += 8;
        }
    } else {
        for p in (0..m).step_by(2) {
            let (ar, ai, br, bi) = (re[p], im[p], re[p + 1], im[p + 1]);
            let (tr, ti) = (br * 1.0 - bi * 0.0, br * 0.0 + bi * 1.0);
            re[p + 1] = ar - tr;
            im[p + 1] = ai - ti;
            re[p] = ar + tr;
            im[p] = ai + ti;
        }
    }

    // Stage 2: len = 4, half = 2.
    if m >= 8 {
        let wr0 = rotations.twiddle_re[1];
        let wr1 = rotations.twiddle_re[2];
        let wi0 = rotations.twiddle_im[1];
        let wi1 = rotations.twiddle_im[2];
        let cr = _mm256_setr_pd(wr0, wr1, wr0, wr1);
        let ci = _mm256_setr_pd(wi0, wi1, wi0, wi1);
        let mut p = 0usize;
        while p + 8 <= m {
            // SAFETY: `p + 8 <= m`.
            unsafe {
                let r0 = _mm256_loadu_pd(re.as_ptr().add(p));
                let r1 = _mm256_loadu_pd(re.as_ptr().add(p + 4));
                let i0 = _mm256_loadu_pd(im.as_ptr().add(p));
                let i1 = _mm256_loadu_pd(im.as_ptr().add(p + 4));
                let ar = _mm256_permute2f128_pd::<0x20>(r0, r1);
                let br = _mm256_permute2f128_pd::<0x31>(r0, r1);
                let ai = _mm256_permute2f128_pd::<0x20>(i0, i1);
                let bi = _mm256_permute2f128_pd::<0x31>(i0, i1);
                let tr = _mm256_sub_pd(_mm256_mul_pd(br, cr), _mm256_mul_pd(bi, ci));
                let ti = _mm256_add_pd(_mm256_mul_pd(br, ci), _mm256_mul_pd(bi, cr));
                let sum_r = _mm256_add_pd(ar, tr);
                let dif_r = _mm256_sub_pd(ar, tr);
                let sum_i = _mm256_add_pd(ai, ti);
                let dif_i = _mm256_sub_pd(ai, ti);
                _mm256_storeu_pd(re.as_mut_ptr().add(p), _mm256_permute2f128_pd::<0x20>(sum_r, dif_r));
                _mm256_storeu_pd(
                    re.as_mut_ptr().add(p + 4),
                    _mm256_permute2f128_pd::<0x31>(sum_r, dif_r),
                );
                _mm256_storeu_pd(im.as_mut_ptr().add(p), _mm256_permute2f128_pd::<0x20>(sum_i, dif_i));
                _mm256_storeu_pd(
                    im.as_mut_ptr().add(p + 4),
                    _mm256_permute2f128_pd::<0x31>(sum_i, dif_i),
                );
            }
            p += 8;
        }
    } else if m == 4 {
        let wr = &rotations.twiddle_re[1..3];
        let wi = &rotations.twiddle_im[1..3];
        let (are, bre) = re.split_at_mut(2);
        let (aim, bim) = im.split_at_mut(2);
        butterfly_block(are, aim, bre, bim, wr, wi);
    }

    // Stages 3+: len >= 8, half >= 4 (exact multiples of 4 f64 lanes).
    let mut len = 8usize;
    while len <= m {
        let half = len / 2;
        // SAFETY: `half - 1 + half == len - 1 <= m - 1 == twiddle_re.len()`.
        let wr_ptr = unsafe { rotations.twiddle_re.as_ptr().add(half - 1) };
        // SAFETY: `half - 1 + half == len - 1 <= m - 1 == twiddle_im.len()`.
        let wi_ptr = unsafe { rotations.twiddle_im.as_ptr().add(half - 1) };
        let mut start = 0usize;
        while start < m {
            let mut k = 0usize;
            while k < half {
                // SAFETY: `start + k + half + 4 <= start + len <= m` and `k + 4 <= half`.
                unsafe {
                    let ar = _mm256_loadu_pd(re.as_ptr().add(start + k));
                    let ai = _mm256_loadu_pd(im.as_ptr().add(start + k));
                    let br = _mm256_loadu_pd(re.as_ptr().add(start + half + k));
                    let bi = _mm256_loadu_pd(im.as_ptr().add(start + half + k));
                    let cr = _mm256_loadu_pd(wr_ptr.add(k));
                    let ci = _mm256_loadu_pd(wi_ptr.add(k));
                    let tr = _mm256_sub_pd(_mm256_mul_pd(br, cr), _mm256_mul_pd(bi, ci));
                    let ti = _mm256_add_pd(_mm256_mul_pd(br, ci), _mm256_mul_pd(bi, cr));
                    _mm256_storeu_pd(re.as_mut_ptr().add(start + half + k), _mm256_sub_pd(ar, tr));
                    _mm256_storeu_pd(im.as_mut_ptr().add(start + half + k), _mm256_sub_pd(ai, ti));
                    _mm256_storeu_pd(re.as_mut_ptr().add(start + k), _mm256_add_pd(ar, tr));
                    _mm256_storeu_pd(im.as_mut_ptr().add(start + k), _mm256_add_pd(ai, ti));
                }
                k += 4;
            }
            start += len;
        }
        len <<= 1;
    }

    // Post-rotation: 4 complex points per iteration -> 8 f32 outputs.
    let scale_v = _mm_set1_ps(scale);
    let sign_mask = _mm_set1_ps(-0.0f32);
    let mut k = 0usize;
    while k + 4 <= m {
        // SAFETY: `k + 4 <= m`, `2 * (k + 3) < n`, `n - 1 - 2 * (k + 3) < n`.
        unsafe {
            let rv = _mm256_loadu_pd(re.as_ptr().add(k));
            let iv = _mm256_loadu_pd(im.as_ptr().add(k));
            let cv = _mm256_loadu_pd(rotations.post_re.as_ptr().add(k));
            let sv = _mm256_loadu_pd(rotations.post_im.as_ptr().add(k));
            let wr = _mm256_sub_pd(_mm256_mul_pd(rv, cv), _mm256_mul_pd(iv, sv));
            let wi = _mm256_add_pd(_mm256_mul_pd(rv, sv), _mm256_mul_pd(iv, cv));
            let wr_f = _mm_mul_ps(_mm256_cvtpd_ps(wr), scale_v);
            let wi_f = _mm_mul_ps(_mm_xor_ps(_mm256_cvtpd_ps(wi), sign_mask), scale_v);
            let mut wr_arr = [0f32; 4];
            let mut wi_arr = [0f32; 4];
            _mm_storeu_ps(wr_arr.as_mut_ptr(), wr_f);
            _mm_storeu_ps(wi_arr.as_mut_ptr(), wi_f);
            *out.get_unchecked_mut(n - 1 - 2 * k) = wr_arr[0];
            *out.get_unchecked_mut(2 * k) = wi_arr[0];
            *out.get_unchecked_mut(n - 3 - 2 * k) = wr_arr[1];
            *out.get_unchecked_mut(2 * k + 2) = wi_arr[1];
            *out.get_unchecked_mut(n - 5 - 2 * k) = wr_arr[2];
            *out.get_unchecked_mut(2 * k + 4) = wi_arr[2];
            *out.get_unchecked_mut(n - 7 - 2 * k) = wr_arr[3];
            *out.get_unchecked_mut(2 * k + 6) = wi_arr[3];
        }
        k += 4;
    }
}

#[repr(C, align(64))]
struct AlignedF64Buf([std::mem::MaybeUninit<f64>; FRAME_SAMPLES]);

/// IEEE-754 bit-exact AVX-512F 8-wide `f64` inverse MDCT (strict separate
/// `vmulpd` + `vaddpd`/`vsubpd`, never FMA, matching scalar `f64` rounding bit-for-bit).
/// Fuses pre-rotation and FFT stages 1..=4 inside four 512-bit ZMM registers per
/// 16-point block, eliminating four full stack load/store passes.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)] // AVX-512 intrinsics stabilized in 1.89; workspace toolchain is 1.98.1 with runtime CPUID dispatch.
unsafe fn imdct_half_avx512(input: &[f32], out: &mut [f32], scale: f32, rotations: &Rotations) {
    use std::arch::x86_64::*;
    let n = input.len();
    let m = n / 2;
    let mut stack = AlignedF64Buf([std::mem::MaybeUninit::<f64>::uninit(); FRAME_SAMPLES]);
    let mut heap = Vec::new();
    let (re_ptr, im_ptr): (*mut f64, *mut f64) = if m <= FRAME_SAMPLES / 2 {
        let ptr = stack.0.as_mut_ptr().cast::<f64>();
        // SAFETY: `2 * m <= FRAME_SAMPLES == stack.0.len()`.
        (ptr, unsafe { ptr.add(m) })
    } else {
        heap.resize(2 * m, 0f64);
        let ptr = heap.as_mut_ptr();
        // SAFETY: `heap.len() == 2 * m`.
        (ptr, unsafe { ptr.add(m) })
    };

    // Constants for fused Stages 1..=4 (16 points per iteration).
    let one = _mm512_set1_pd(1.0);
    let zero = _mm512_setzero_pd();
    let (cr2, ci2) = {
        let wr0 = rotations.twiddle_re[1];
        let wr1 = rotations.twiddle_re[2];
        let wi0 = rotations.twiddle_im[1];
        let wi1 = rotations.twiddle_im[2];
        (
            _mm512_setr_pd(wr0, wr0, wr0, wr0, wr1, wr1, wr1, wr1),
            _mm512_setr_pd(wi0, wi0, wi0, wi0, wi1, wi1, wi1, wi1),
        )
    };
    let (cr3, ci3) = {
        let wr = &rotations.twiddle_re;
        let wi = &rotations.twiddle_im;
        (
            _mm512_setr_pd(wr[3], wr[3], wr[4], wr[4], wr[5], wr[5], wr[6], wr[6]),
            _mm512_setr_pd(wi[3], wi[3], wi[4], wi[4], wi[5], wi[5], wi[6], wi[6]),
        )
    };
    // SAFETY: caller guarantees `m >= 16`, so `twiddle_re/im.len() == m - 1 >= 15`.
    let (cr4, ci4) = unsafe {
        (
            _mm512_loadu_pd(rotations.twiddle_re.as_ptr().add(7)),
            _mm512_loadu_pd(rotations.twiddle_im.as_ptr().add(7)),
        )
    };
    let idx_lo = _mm512_setr_epi64(0, 2, 4, 6, 8, 10, 12, 14);
    let idx_hi = _mm512_setr_epi64(1, 3, 5, 7, 9, 11, 13, 15);

    // Helper: pre-rotate 8 consecutive bit-reversed points `base..base+8`.
    // Kept as a local macro so it inherits `#[target_feature(enable = "avx512f")]`
    // directly with zero function-call boundary.
    macro_rules! pre_rot8 {
        ($base:expr) => {{
            let base: usize = $base;
            let k0 = *rotations.reversed.get_unchecked(base) as usize;
            let k1 = *rotations.reversed.get_unchecked(base + 1) as usize;
            let k2 = *rotations.reversed.get_unchecked(base + 2) as usize;
            let k3 = *rotations.reversed.get_unchecked(base + 3) as usize;
            let k4 = *rotations.reversed.get_unchecked(base + 4) as usize;
            let k5 = *rotations.reversed.get_unchecked(base + 5) as usize;
            let k6 = *rotations.reversed.get_unchecked(base + 6) as usize;
            let k7 = *rotations.reversed.get_unchecked(base + 7) as usize;
            let a_f32 = _mm256_setr_ps(
                *input.get_unchecked(2 * k0),
                *input.get_unchecked(2 * k1),
                *input.get_unchecked(2 * k2),
                *input.get_unchecked(2 * k3),
                *input.get_unchecked(2 * k4),
                *input.get_unchecked(2 * k5),
                *input.get_unchecked(2 * k6),
                *input.get_unchecked(2 * k7),
            );
            let b_f32 = _mm256_setr_ps(
                *input.get_unchecked(n - 1 - 2 * k0),
                *input.get_unchecked(n - 1 - 2 * k1),
                *input.get_unchecked(n - 1 - 2 * k2),
                *input.get_unchecked(n - 1 - 2 * k3),
                *input.get_unchecked(n - 1 - 2 * k4),
                *input.get_unchecked(n - 1 - 2 * k5),
                *input.get_unchecked(n - 1 - 2 * k6),
                *input.get_unchecked(n - 1 - 2 * k7),
            );
            let a = _mm512_cvtps_pd(a_f32);
            let b = _mm512_cvtps_pd(b_f32);
            let c = _mm512_loadu_pd(rotations.pre_re_rev.as_ptr().add(base));
            let s = _mm512_loadu_pd(rotations.pre_im_rev.as_ptr().add(base));
            (
                _mm512_sub_pd(_mm512_mul_pd(a, c), _mm512_mul_pd(b, s)),
                _mm512_add_pd(_mm512_mul_pd(a, s), _mm512_mul_pd(b, c)),
            )
        }};
    }

    // Fused Pre-rotation + Stages 1, 2, 3, and 4 on each 16-point block.
    // Caller guarantees `m >= 16` is a power of two, so `m` is a multiple of 16.
    let mut p = 0usize;
    while p < m {
        // SAFETY: `p + 16 <= m` and `re_ptr`/`im_ptr` are disjoint `m`-element buffers.
        unsafe {
            let (r0, i0) = pre_rot8!(p);
            let (r1, i1) = pre_rot8!(p + 8);

            // Stage 1 (len=2, half=1, w=(1,0)):
            // a1=[0,8,2,10,4,12,6,14], b1=[1,9,3,11,5,13,7,15].
            let a1_r = _mm512_unpacklo_pd(r0, r1);
            let b1_r = _mm512_unpackhi_pd(r0, r1);
            let a1_i = _mm512_unpacklo_pd(i0, i1);
            let b1_i = _mm512_unpackhi_pd(i0, i1);
            let t1_r = _mm512_sub_pd(_mm512_mul_pd(b1_r, one), _mm512_mul_pd(b1_i, zero));
            let t1_i = _mm512_add_pd(_mm512_mul_pd(b1_r, zero), _mm512_mul_pd(b1_i, one));
            let s1_r = _mm512_add_pd(a1_r, t1_r);
            let d1_r = _mm512_sub_pd(a1_r, t1_r);
            let s1_i = _mm512_add_pd(a1_i, t1_i);
            let d1_i = _mm512_sub_pd(a1_i, t1_i);

            // Stage 2 (len=4, half=2):
            // a2=[0,8,4,12,1,9,5,13], b2=[2,10,6,14,3,11,7,15].
            let a2_r = _mm512_shuffle_f64x2::<0x88>(s1_r, d1_r);
            let b2_r = _mm512_shuffle_f64x2::<0xDD>(s1_r, d1_r);
            let a2_i = _mm512_shuffle_f64x2::<0x88>(s1_i, d1_i);
            let b2_i = _mm512_shuffle_f64x2::<0xDD>(s1_i, d1_i);
            let t2_r = _mm512_sub_pd(_mm512_mul_pd(b2_r, cr2), _mm512_mul_pd(b2_i, ci2));
            let t2_i = _mm512_add_pd(_mm512_mul_pd(b2_r, ci2), _mm512_mul_pd(b2_i, cr2));
            let s2_r = _mm512_add_pd(a2_r, t2_r);
            let d2_r = _mm512_sub_pd(a2_r, t2_r);
            let s2_i = _mm512_add_pd(a2_i, t2_i);
            let d2_i = _mm512_sub_pd(a2_i, t2_i);

            // Stage 3 (len=8, half=4):
            // a3=[0,8,1,9,2,10,3,11], b3=[4,12,5,13,6,14,7,15].
            let a3_r = _mm512_shuffle_f64x2::<0x88>(s2_r, d2_r);
            let b3_r = _mm512_shuffle_f64x2::<0xDD>(s2_r, d2_r);
            let a3_i = _mm512_shuffle_f64x2::<0x88>(s2_i, d2_i);
            let b3_i = _mm512_shuffle_f64x2::<0xDD>(s2_i, d2_i);
            let t3_r = _mm512_sub_pd(_mm512_mul_pd(b3_r, cr3), _mm512_mul_pd(b3_i, ci3));
            let t3_i = _mm512_add_pd(_mm512_mul_pd(b3_r, ci3), _mm512_mul_pd(b3_i, cr3));
            let s3_r = _mm512_add_pd(a3_r, t3_r);
            let d3_r = _mm512_sub_pd(a3_r, t3_r);
            let s3_i = _mm512_add_pd(a3_i, t3_i);
            let d3_i = _mm512_sub_pd(a3_i, t3_i);

            // Stage 4 (len=16, half=8): unpack directly into linear order [0..8] and [8..16].
            let a4_r = _mm512_permutex2var_pd(s3_r, idx_lo, d3_r);
            let b4_r = _mm512_permutex2var_pd(s3_r, idx_hi, d3_r);
            let a4_i = _mm512_permutex2var_pd(s3_i, idx_lo, d3_i);
            let b4_i = _mm512_permutex2var_pd(s3_i, idx_hi, d3_i);
            let t4_r = _mm512_sub_pd(_mm512_mul_pd(b4_r, cr4), _mm512_mul_pd(b4_i, ci4));
            let t4_i = _mm512_add_pd(_mm512_mul_pd(b4_r, ci4), _mm512_mul_pd(b4_i, cr4));
            _mm512_storeu_pd(re_ptr.add(p), _mm512_add_pd(a4_r, t4_r));
            _mm512_storeu_pd(re_ptr.add(p + 8), _mm512_sub_pd(a4_r, t4_r));
            _mm512_storeu_pd(im_ptr.add(p), _mm512_add_pd(a4_i, t4_i));
            _mm512_storeu_pd(im_ptr.add(p + 8), _mm512_sub_pd(a4_i, t4_i));
        }
        p += 16;
    }

    // SAFETY: `m` is a multiple of 16, so all `0..m` elements in both regions were just initialized.
    let (re, im) = unsafe {
        (
            std::slice::from_raw_parts_mut(re_ptr, m),
            std::slice::from_raw_parts_mut(im_ptr, m),
        )
    };

    // Stages 5+: len >= 32, half >= 16 (exact multiples of 8 f64 lanes).
    let mut len = 32usize;
    while len <= m {
        let half = len / 2;
        // SAFETY: `half - 1 + half == len - 1 <= m - 1 == twiddle_re.len()`.
        let wr_ptr = unsafe { rotations.twiddle_re.as_ptr().add(half - 1) };
        // SAFETY: `half - 1 + half == len - 1 <= m - 1 == twiddle_im.len()`.
        let wi_ptr = unsafe { rotations.twiddle_im.as_ptr().add(half - 1) };
        let mut start = 0usize;
        while start < m {
            let mut k = 0usize;
            while k < half {
                // SAFETY: `start + k + half + 8 <= start + len <= m` and `k + 8 <= half`.
                unsafe {
                    let ar = _mm512_loadu_pd(re.as_ptr().add(start + k));
                    let ai = _mm512_loadu_pd(im.as_ptr().add(start + k));
                    let br = _mm512_loadu_pd(re.as_ptr().add(start + half + k));
                    let bi = _mm512_loadu_pd(im.as_ptr().add(start + half + k));
                    let cr = _mm512_loadu_pd(wr_ptr.add(k));
                    let ci = _mm512_loadu_pd(wi_ptr.add(k));
                    let tr = _mm512_sub_pd(_mm512_mul_pd(br, cr), _mm512_mul_pd(bi, ci));
                    let ti = _mm512_add_pd(_mm512_mul_pd(br, ci), _mm512_mul_pd(bi, cr));
                    _mm512_storeu_pd(re.as_mut_ptr().add(start + half + k), _mm512_sub_pd(ar, tr));
                    _mm512_storeu_pd(im.as_mut_ptr().add(start + half + k), _mm512_sub_pd(ai, ti));
                    _mm512_storeu_pd(re.as_mut_ptr().add(start + k), _mm512_add_pd(ar, tr));
                    _mm512_storeu_pd(im.as_mut_ptr().add(start + k), _mm512_add_pd(ai, ti));
                }
                k += 8;
            }
            start += len;
        }
        len <<= 1;
    }

    // Post-rotation: pair symmetric blocks `k` and `m - 8 - k` so `wi(k)` (even
    // outputs) and reversed `wr(m - 8 - k)` (odd outputs) interleave directly into
    // contiguous 64-byte ZMM stores with zero scalar scatter or STLF stalls.
    let scale_v = _mm256_set1_ps(scale);
    let sign_mask = _mm256_set1_ps(-0.0f32);
    let interleave_rev =
        _mm512_setr_epi32(0, 15, 1, 14, 2, 13, 3, 12, 4, 11, 5, 10, 6, 9, 7, 8);
    let half_m = m / 2;
    let mut k = 0usize;
    while k + 8 <= half_m {
        let k2 = m - 8 - k;
        // SAFETY: `k + 8 <= half_m <= k2` and `k2 + 8 <= m`, so `2 * k + 16 <= n`
        // and `n - 16 - 2 * k >= 2 * k + 16` (disjoint 16-element output windows).
        unsafe {
            let rv0 = _mm512_loadu_pd(re.as_ptr().add(k));
            let iv0 = _mm512_loadu_pd(im.as_ptr().add(k));
            let cv0 = _mm512_loadu_pd(rotations.post_re.as_ptr().add(k));
            let sv0 = _mm512_loadu_pd(rotations.post_im.as_ptr().add(k));
            let wr0 = _mm512_sub_pd(_mm512_mul_pd(rv0, cv0), _mm512_mul_pd(iv0, sv0));
            let wi0 = _mm512_add_pd(_mm512_mul_pd(rv0, sv0), _mm512_mul_pd(iv0, cv0));
            let wr0_f = _mm256_mul_ps(_mm512_cvtpd_ps(wr0), scale_v);
            let wi0_f = _mm256_mul_ps(_mm256_xor_ps(_mm512_cvtpd_ps(wi0), sign_mask), scale_v);

            let rv1 = _mm512_loadu_pd(re.as_ptr().add(k2));
            let iv1 = _mm512_loadu_pd(im.as_ptr().add(k2));
            let cv1 = _mm512_loadu_pd(rotations.post_re.as_ptr().add(k2));
            let sv1 = _mm512_loadu_pd(rotations.post_im.as_ptr().add(k2));
            let wr1 = _mm512_sub_pd(_mm512_mul_pd(rv1, cv1), _mm512_mul_pd(iv1, sv1));
            let wi1 = _mm512_add_pd(_mm512_mul_pd(rv1, sv1), _mm512_mul_pd(iv1, cv1));
            let wr1_f = _mm256_mul_ps(_mm512_cvtpd_ps(wr1), scale_v);
            let wi1_f = _mm256_mul_ps(_mm256_xor_ps(_mm512_cvtpd_ps(wi1), sign_mask), scale_v);

            let lo_pair = _mm512_castpd_ps(_mm512_insertf64x4::<1>(
                _mm512_castpd256_pd512(_mm256_castps_pd(wi0_f)),
                _mm256_castps_pd(wr1_f),
            ));
            let hi_pair = _mm512_castpd_ps(_mm512_insertf64x4::<1>(
                _mm512_castpd256_pd512(_mm256_castps_pd(wi1_f)),
                _mm256_castps_pd(wr0_f),
            ));
            _mm512_storeu_ps(
                out.as_mut_ptr().add(2 * k),
                _mm512_permutexvar_ps(interleave_rev, lo_pair),
            );
            _mm512_storeu_ps(
                out.as_mut_ptr().add(n - 16 - 2 * k),
                _mm512_permutexvar_ps(interleave_rev, hi_pair),
            );
        }
        k += 8;
    }
}

/// Everything [`imdct_half`] needs for one size `n` that does not depend on
/// the coefficients: the pre-rotation `exp(-iπk/n)` and post-rotation
/// `exp(-iπ(4k+1)/4n)` of each of the n/2 FFT points, the FFT's bit-reversed
/// order and its butterfly rotations. Each value is computed with the same
/// expression (for the butterflies the same running product) the transform
/// used to work out on every call, so it gives the same bits.
struct Rotations {
    #[cfg(test)]
    pre_re: Vec<f64>,
    #[cfg(test)]
    pre_im: Vec<f64>,
    /// Pre-rotation factors permuted into bit-reversed order for sequential FFT init.
    pre_re_rev: Vec<f64>,
    pre_im_rev: Vec<f64>,
    post_re: Vec<f64>,
    post_im: Vec<f64>,
    /// Where the bit-reversal permutation puts each point.
    reversed: Vec<u16>,
    /// The butterfly rotations of every stage, the stage of length `len`
    /// starting at `len / 2 - 1`.
    twiddle_re: Vec<f64>,
    twiddle_im: Vec<f64>,
}

impl Rotations {
    fn new(n: usize) -> Rotations {
        let m = n / 2;
        let (pre_re, pre_im): (Vec<f64>, Vec<f64>) = (0..m)
            .map(|k| {
                let (s, c) = (-std::f64::consts::PI * k as f64 / n as f64).sin_cos();
                (c, s)
            })
            .unzip();
        let (post_re, post_im) = (0..m)
            .map(|k| {
                let (s, c) =
                    (-std::f64::consts::PI * (4 * k + 1) as f64 / (4 * n) as f64).sin_cos();
                (c, s)
            })
            .unzip();
        // The swaps of the in-place bit-reversal, applied to the identity.
        let mut reversed: Vec<u16> = (0..m as u16).collect();
        let mut j = 0;
        for i in 1..m {
            let mut bit = m >> 1;
            while j & bit != 0 {
                j ^= bit;
                bit >>= 1;
            }
            j |= bit;
            if i < j {
                reversed.swap(i, j);
            }
        }
        let pre_re_rev: Vec<f64> = reversed.iter().map(|&k| pre_re[k as usize]).collect();
        let pre_im_rev: Vec<f64> = reversed.iter().map(|&k| pre_im[k as usize]).collect();
        let mut twiddle_re = Vec::with_capacity(m.saturating_sub(1));
        let mut twiddle_im = Vec::with_capacity(m.saturating_sub(1));
        let mut len = 2;
        while len <= m {
            let (ws, wc) = (-2.0 * std::f64::consts::PI / len as f64).sin_cos();
            let (mut cr, mut ci) = (1.0, 0.0);
            for _ in 0..len / 2 {
                twiddle_re.push(cr);
                twiddle_im.push(ci);
                (cr, ci) = (cr * wc - ci * ws, cr * ws + ci * wc);
            }
            len <<= 1;
        }
        Rotations {
            #[cfg(test)]
            pre_re,
            #[cfg(test)]
            pre_im,
            pre_re_rev,
            pre_im_rev,
            post_re,
            post_im,
            reversed,
            twiddle_re,
            twiddle_im,
        }
    }

    /// The butterfly stages of an in-place radix-2 forward DFT
    /// (`exp(-2πi nk/N)`) on points already in bit-reversed order.
    fn butterflies(&self, re: &mut [f64], im: &mut [f64]) {
        let m = re.len().min(im.len());
        let mut len = 2;
        while len <= m {
            let half = len / 2;
            let wr = &self.twiddle_re[half - 1..][..half];
            let wi = &self.twiddle_im[half - 1..][..half];
            let blocks = re[..m]
                .chunks_exact_mut(len)
                .zip(im[..m].chunks_exact_mut(len));
            for (re, im) in blocks {
                let (are, bre) = re.split_at_mut(half);
                let (aim, bim) = im.split_at_mut(half);
                butterfly_block(are, aim, bre, bim, wr, wi);
            }
            len <<= 1;
        }
    }
}

/// One block of butterflies: `a + w·b` into `a`, `a − w·b` into `b`.
#[inline(always)]
fn butterfly_block(
    are: &mut [f64],
    aim: &mut [f64],
    bre: &mut [f64],
    bim: &mut [f64],
    wr: &[f64],
    wi: &[f64],
) {
    let lanes = are
        .iter_mut()
        .zip(aim)
        .zip(bre.iter_mut().zip(bim))
        .zip(wr.iter().zip(wi));
    for (((ar, ai), (br, bi)), (&cr, &ci)) in lanes {
        let (tr, ti) = (*br * cr - *bi * ci, *br * ci + *bi * cr);
        (*br, *bi) = (*ar - tr, *ai - ti);
        (*ar, *ai) = (*ar + tr, *ai + ti);
    }
}

/// [`Rotations`] for subframes of 128, 256 and 512 samples.
fn rotations() -> &'static [Rotations; 3] {
    static ROTATIONS: OnceLock<[Rotations; 3]> = OnceLock::new();
    ROTATIONS.get_or_init(|| {
        [
            Rotations::new(128),
            Rotations::new(256),
            Rotations::new(512),
        ]
    })
}

/// `ff_sine_windows`: the rising half of a sine window of length `n`.
fn sine_window(n: usize) -> Vec<f32> {
    (0..n)
        .map(|i| ((i as f64 + 0.5) * std::f64::consts::PI / (2.0 * n as f64)).sin() as f32)
        .collect()
}

// The frame decoder.

/// Scale-factor storage slot width padded to 32 `i32`s (`>= MAX_BANDS = 29`) so
/// AVX2 copy and horizontal-max operations touch 4 full 256-bit vectors without
/// scalar tails or `memcpy@PLT` calls.
const SF_STRIDE: usize = 32;

#[derive(Clone)]
struct Channel {
    prev_block_len: usize,
    transmit_coefs: bool,
    num_subframes: usize,
    subframe_len: [u16; MAX_SUBFRAMES],
    cur_subframe: usize,
    decoded_samples: usize,
    quant_step: i32,
    reuse_sf: bool,
    scale_factor_step: i32,
    max_scale_factor: i32,
    saved_scale_factors: [[i32; SF_STRIDE]; 2],
    scale_factor_idx: usize,
    /// Which of the two saved sets is in use for this subframe.
    scale_factors: usize,
    table_idx: usize,
    num_vec_coeffs: usize,
    coeffs: [f32; FRAME_SAMPLES],
    /// The frame's output, then half a frame of overlap for the next one.
    out: [f32; FRAME_SAMPLES + FRAME_SAMPLES / 2],
}

impl Channel {
    fn new() -> Self {
        Channel {
            prev_block_len: FRAME_SAMPLES,
            transmit_coefs: false,
            num_subframes: 0,
            subframe_len: [0; MAX_SUBFRAMES],
            cur_subframe: 0,
            decoded_samples: 0,
            quant_step: 0,
            reuse_sf: false,
            scale_factor_step: 1,
            max_scale_factor: 0,
            saved_scale_factors: [[0; SF_STRIDE]; 2],
            scale_factor_idx: 0,
            scale_factors: 0,
            table_idx: 0,
            num_vec_coeffs: 0,
            coeffs: [0.0; FRAME_SAMPLES],
            out: [0.0; FRAME_SAMPLES + FRAME_SAMPLES / 2],
        }
    }
}

/// What a [`Decoder`] carries from one frame into the next.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Carry {
    /// Each channel's last block length (unused channels as new).
    pub block_len: [u16; 2],
    /// Half a frame per channel, interleaved.
    pub samples: Vec<i16>,
}

/// Decodes the frames of one mono or stereo stream.
#[derive(Clone)]
pub struct Decoder {
    channels: usize,
    num_sfb: [usize; BLOCK_SIZES],
    sfb_offsets: [[u16; MAX_BANDS + 1]; BLOCK_SIZES],
    sf_offsets: [[[u8; MAX_BANDS]; BLOCK_SIZES]; BLOCK_SIZES],
    ch: [Channel; 2],
    // Per subframe.
    subframe_len: usize,
    channels_for_cur_subframe: usize,
    channel_indexes: [usize; 2],
    num_bands: usize,
    table_idx: usize,
    esc_len: u32,
    transmit_num_vec_coeffs: bool,
    transform: bool,
    all_transform_bands: bool,
    transform_band: [bool; MAX_BANDS],
    parsed_all_subframes: bool,
}

/// What the decoder needs from the stream format: the channel count and
/// the sample rate, which sets the scale factor band layout.
impl Decoder {
    pub fn new(channels: usize, sample_rate: u32) -> Decoder {
        let channels = channels.clamp(1, 2);
        let rate = match sample_rate {
            r if r > 44_100 => 48_000,
            r if r > 32_000 => 44_100,
            r if r > 24_000 => 32_000,
            _ => 24_000,
        };
        let mut sfb_offsets = [[0u16; MAX_BANDS + 1]; BLOCK_SIZES];
        let mut num_sfb = [0usize; BLOCK_SIZES];
        for i in 0..BLOCK_SIZES {
            let subframe_len = FRAME_SAMPLES >> i;
            let offsets = &mut sfb_offsets[i];
            let mut band = 1;
            for &freq in CRITICAL_FREQ.iter().take(MAX_BANDS - 1) {
                if usize::from(offsets[band - 1]) >= subframe_len {
                    break;
                }
                let offset = ((subframe_len * 2 * freq as usize) / rate + 2) & !3;
                if offset > usize::from(offsets[band - 1]) {
                    offsets[band] = offset as u16;
                    band += 1;
                }
                if offset >= subframe_len {
                    break;
                }
            }
            offsets[band - 1] = subframe_len as u16;
            num_sfb[i] = band - 1;
        }
        let mut sf_offsets = [[[0u8; MAX_BANDS]; BLOCK_SIZES]; BLOCK_SIZES];
        for i in 0..BLOCK_SIZES {
            for b in 0..num_sfb[i] {
                let offset =
                    ((usize::from(sfb_offsets[i][b]) + usize::from(sfb_offsets[i][b + 1]) - 1) << i) >> 1;
                for x in 0..BLOCK_SIZES {
                    let mut v = 0usize;
                    while v + 1 < MAX_BANDS && (usize::from(sfb_offsets[x][v + 1]) << x) < offset {
                        v += 1;
                    }
                    sf_offsets[i][x][b] = v as u8;
                }
            }
        }
        Decoder {
            channels,
            num_sfb,
            sfb_offsets,
            sf_offsets,
            ch: [Channel::new(), Channel::new()],
            subframe_len: FRAME_SAMPLES,
            channels_for_cur_subframe: 0,
            channel_indexes: [0, 1],
            num_bands: 0,
            table_idx: 0,
            esc_len: 0,
            transmit_num_vec_coeffs: false,
            transform: false,
            all_transform_bands: false,
            transform_band: [false; MAX_BANDS],
            parsed_all_subframes: false,
        }
    }

    pub fn channels(&self) -> usize {
        self.channels
    }

    /// Forgets the overlap with earlier frames (a new stream or a seek).
    pub fn reset(&mut self) {
        self.ch = [Channel::new(), Channel::new()];
    }

    /// Decodes one frame (`frame.data`, `frame.bits`) into a caller-provided
    /// slice of at least `FRAME_SAMPLES * self.channels()` interleaved samples,
    /// returning the number of samples written (zero heap allocations).
    pub fn decode_into(
        &mut self,
        data: &[u8],
        bits: usize,
        out: &mut [i16],
    ) -> Result<usize, Error> {
        let samples = FRAME_SAMPLES * self.channels;
        if out.len() < samples {
            return Err(Error("output buffer too small"));
        }
        let mut b = Bits::new(
            data,
            0,
            // Past the data there are only zeros to read. A count beyond it
            // would never let a stereo tile header overread, and its loop
            // takes no subframe on zero bits, so it would spin for good.
            bits.min(data.len().saturating_mul(8)),
        );
        let len = b.read(LENGTH_BITS) as usize;
        let result = self.frame(&mut b, len);
        if result.is_err() {
            // Whatever the frame held is lost; keep the stream's timing.
            for c in 0..self.channels {
                self.ch[c].out = [0.0; FRAME_SAMPLES + FRAME_SAMPLES / 2];
            }
        }
        if self.channels == 1 {
            pcm_convert_mono(&self.ch[0].out[..FRAME_SAMPLES], &mut out[..FRAME_SAMPLES]);
        } else {
            pcm_convert_stereo(
                &self.ch[0].out[..FRAME_SAMPLES],
                &self.ch[1].out[..FRAME_SAMPLES],
                &mut out[..FRAME_SAMPLES * 2],
            );
        }
        for c in 0..self.channels {
            self.ch[c].out.copy_within(FRAME_SAMPLES.., 0);
        }
        result.map(|()| samples)
    }

    /// Decodes one frame (`frame.data`, `frame.bits`) and appends
    /// `FRAME_SAMPLES` interleaved samples per channel to `out`.
    pub fn decode(&mut self, data: &[u8], bits: usize, out: &mut Vec<i16>) -> Result<(), Error> {
        let samples = FRAME_SAMPLES * self.channels;
        let base = out.len();
        out.resize(base + samples, 0);
        self.decode_into(data, bits, &mut out[base..base + samples])
            .map(|_| ())
    }

    /// What goes on in another decoder (the console's XMA contexts of one voice
    /// chain through an overlap buffer): each channel's last block length and
    /// the half frame of overlap still to be added to.
    pub fn carry(&self) -> Carry {
        let mut samples = vec![0i16; (FRAME_SAMPLES / 2) * self.channels];
        if self.channels == 1 {
            pcm_convert_mono(&self.ch[0].out[..FRAME_SAMPLES / 2], &mut samples);
        } else {
            pcm_convert_stereo(
                &self.ch[0].out[..FRAME_SAMPLES / 2],
                &self.ch[1].out[..FRAME_SAMPLES / 2],
                &mut samples,
            );
        }
        Carry {
            block_len: [0, 1].map(|c| self.ch[c].prev_block_len as u16),
            samples,
        }
    }

    /// Goes on from what another decoder of the same channels carried
    /// ([`Decoder::carry`]); one of other channels is not taken.
    pub fn resume(&mut self, carry: &Carry) -> bool {
        if carry.samples.len() != (FRAME_SAMPLES / 2) * self.channels {
            return false;
        }
        self.reset();
        for c in 0..self.channels {
            let len = usize::from(carry.block_len[c]);
            if !(MIN_SUBFRAME..=FRAME_SAMPLES).contains(&len) || !len.is_power_of_two() {
                return false;
            }
            self.ch[c].prev_block_len = len;
            for i in 0..FRAME_SAMPLES / 2 {
                self.ch[c].out[i] = f32::from(carry.samples[i * self.channels + c]) / 32768.0;
            }
        }
        true
    }

    /// The overlap left after the last frame, then silence: half a frame of
    /// samples per channel.
    pub fn flush(&mut self, out: &mut Vec<i16>) {
        let samples = (FRAME_SAMPLES / 2) * self.channels;
        let base = out.len();
        out.resize(base + samples, 0);
        if self.channels == 1 {
            pcm_convert_mono(&self.ch[0].out[..FRAME_SAMPLES / 2], &mut out[base..base + samples]);
        } else {
            pcm_convert_stereo(
                &self.ch[0].out[..FRAME_SAMPLES / 2],
                &self.ch[1].out[..FRAME_SAMPLES / 2],
                &mut out[base..base + samples],
            );
        }
        self.reset();
    }

    fn frame(&mut self, b: &mut Bits, len: usize) -> Result<(), Error> {
        self.tile_header(b)?;
        // Post-processing transform.
        if self.channels > 1 && b.bit() && b.bit() {
            b.read((self.channels * self.channels * 4) as u32);
        }
        // Dynamic range compression gain, unused.
        b.read(8);
        if b.bit() {
            // Trim at start and end, which only WMA Pro files apply.
            if b.bit() {
                b.read(log2(FRAME_SAMPLES * 2));
            }
            if b.bit() {
                b.read(log2(FRAME_SAMPLES * 2));
            }
        }
        self.parsed_all_subframes = false;
        for c in 0..self.channels {
            let ch = &mut self.ch[c];
            ch.decoded_samples = 0;
            ch.cur_subframe = 0;
            ch.reuse_sf = false;
        }
        while !self.parsed_all_subframes {
            self.subframe(b)?;
        }
        // FFmpeg flags `len != consumed + 2` but keeps the samples; so do we.
        if b.overread() || b.consumed() > len {
            return Err(Error("frame overread"));
        }
        Ok(())
    }

    fn subframe_length(&self, b: &mut Bits, offset: usize) -> Result<usize, Error> {
        if offset == FRAME_SAMPLES - MIN_SUBFRAME {
            return Ok(MIN_SUBFRAME);
        }
        // Four subframe sizes: a 1-bit "not maximal", then 1 bit of shift.
        let shift = if b.bit() { 1 + b.read(1) } else { 0 };
        let len = FRAME_SAMPLES >> shift;
        if len < MIN_SUBFRAME {
            return Err(Error("subframe length"));
        }
        Ok(len)
    }

    fn tile_header(&mut self, b: &mut Bits) -> Result<(), Error> {
        let mut num_samples = [0usize; 2];
        let mut contains = [false; 2];
        let mut channels_for_cur_subframe = self.channels;
        let mut min_channel_len = 0;
        for c in 0..self.channels {
            self.ch[c].num_subframes = 0;
        }
        let fixed = b.bit();
        loop {
            for c in 0..self.channels {
                contains[c] = num_samples[c] == min_channel_len
                    && (fixed
                        || channels_for_cur_subframe == 1
                        || min_channel_len == FRAME_SAMPLES - MIN_SUBFRAME
                        || b.bit());
            }
            let subframe_len = self.subframe_length(b, min_channel_len)?;
            min_channel_len += subframe_len;
            for c in 0..self.channels {
                let ch = &mut self.ch[c];
                if contains[c] {
                    if ch.num_subframes >= MAX_SUBFRAMES {
                        return Err(Error("too many subframes"));
                    }
                    ch.subframe_len[ch.num_subframes] = subframe_len as u16;
                    num_samples[c] += subframe_len;
                    ch.num_subframes += 1;
                    if num_samples[c] > FRAME_SAMPLES {
                        return Err(Error("channel longer than a frame"));
                    }
                } else if num_samples[c] <= min_channel_len {
                    if num_samples[c] < min_channel_len {
                        channels_for_cur_subframe = 0;
                        min_channel_len = num_samples[c];
                    }
                    channels_for_cur_subframe += 1;
                }
            }
            if min_channel_len >= FRAME_SAMPLES || b.overread() {
                break;
            }
        }
        if b.overread() {
            return Err(Error("tile header"));
        }
        Ok(())
    }

    fn channel_transform(&mut self, b: &mut Bits) -> Result<(), Error> {
        self.transform = false;
        self.all_transform_bands = false;
        if self.channels == 1 {
            return Ok(());
        }
        if b.bit() {
            return Err(Error("channel transform bit"));
        }
        // One group holding every channel of the subframe.
        if self.channels_for_cur_subframe == 2 {
            if b.bit() {
                if b.bit() {
                    return Err(Error("channel transform type"));
                }
            } else {
                self.transform = true;
            }
        }
        if self.transform {
            if !b.bit() {
                for i in 0..self.num_bands {
                    self.transform_band[i] = b.bit();
                }
            } else {
                self.all_transform_bands = true;
                self.transform_band = [true; MAX_BANDS];
            }
        }
        Ok(())
    }

    #[cold]
    #[inline(never)]
    fn decode_vec4_escape(
        codes: &Codes,
        b: &mut Bits,
        coeffs: &mut [f32; FRAME_SAMPLES],
        mut cur: usize,
        mut num_zeros: usize,
        mut rl_mode: bool,
        zero_limit: usize,
    ) -> (usize, usize, bool) {
        let mut vals = [0u32; 4];
        for i in (0..4).step_by(2) {
            let idx = codes.vec2.read(b);
            if idx < 0 {
                for v in &mut vals[i..i + 2] {
                    let mut x = codes.vec1.read(b) as u32;
                    if x as usize == VEC1.len() - 1 {
                        x += large_value(b);
                    }
                    *v = x;
                }
            } else {
                vals[i] = (idx >> 4) as u32;
                vals[i + 1] = (idx & 0xf) as u32;
            }
        }
        let mut sign_bits = b.peek32();
        let mut signs = 0u32;
        debug_assert!(cur + 3 < FRAME_SAMPLES);
        for v in vals {
            if v != 0 {
                let negative = (sign_bits >> 31) == 0;
                sign_bits <<= 1;
                signs += 1;
                // SAFETY: caller guarantees `cur + 3 < num_vec <= FRAME_SAMPLES`.
                unsafe {
                    *coeffs.get_unchecked_mut(cur) = if negative { -(v as f32) } else { v as f32 };
                }
                num_zeros = 0;
            } else {
                // SAFETY: caller guarantees `cur + 3 < num_vec <= FRAME_SAMPLES`.
                unsafe { *coeffs.get_unchecked_mut(cur) = 0.0 };
                num_zeros += 1;
                rl_mode |= num_zeros > zero_limit;
            }
            cur += 1;
        }
        b.consume(signs);
        (cur, num_zeros, rl_mode)
    }

    #[cold]
    #[inline(never)]
    fn decode_rl_escape(
        b: &mut Bits,
        coeffs: &mut [f32; FRAME_SAMPLES],
        mut offset: usize,
        mask: usize,
        esc_len: u32,
    ) -> (usize, bool) {
        let value = large_value(b) as i32;
        if b.bit() {
            if b.bit() {
                if b.bit() {
                    // A broken escape ends the channel's coefficients, as in FFmpeg.
                    return (offset, true);
                }
                offset += b.read(esc_len) as usize + 4;
            } else {
                offset += b.read(2) as usize + 1;
            }
        }
        let negative = !b.bit();
        coeffs[offset & mask] = if negative { -value } else { value } as f32;
        (offset, false)
    }

    fn coefficients(&mut self, b: &mut Bits, c: usize) -> Result<(), Error> {
        let codes = codes();
        let subframe_len = self.subframe_len;
        let esc_len = self.esc_len;
        let transmit_num_vec = self.transmit_num_vec_coeffs;
        let ch = &mut self.ch[c];
        let num_vec = ch.num_vec_coeffs;
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("bmi2")
        {
            // SAFETY: runtime check confirmed AVX2 + BMI2 support.
            return unsafe {
                coefficients_avx2(
                    codes,
                    b,
                    &mut ch.coeffs,
                    num_vec,
                    subframe_len,
                    esc_len,
                    transmit_num_vec,
                )
            };
        }
        coefficients_scalar(
            codes,
            b,
            &mut ch.coeffs,
            num_vec,
            subframe_len,
            esc_len,
            transmit_num_vec,
        )
    }

    fn scale_factors(&mut self, b: &mut Bits) -> Result<(), Error> {
        let codes = codes();
        let table_idx = self.table_idx;
        let num_bands = self.num_bands;
        let sf_offsets_table = &self.sf_offsets[table_idx];
        let nch = self.channels_for_cur_subframe;
        let ch_idx = self.channel_indexes;
        #[cfg(target_arch = "x86_64")]
        if std::arch::is_x86_feature_detected!("avx2")
            && std::arch::is_x86_feature_detected!("bmi2")
        {
            // SAFETY: runtime check confirmed AVX2 + BMI2 support.
            return unsafe {
                scale_factors_avx2(
                    codes,
                    b,
                    &mut self.ch,
                    ch_idx,
                    nch,
                    table_idx,
                    num_bands,
                    sf_offsets_table,
                )
            };
        }
        scale_factors_scalar(
            codes,
            b,
            &mut self.ch,
            ch_idx,
            nch,
            table_idx,
            num_bands,
            sf_offsets_table,
        )
    }

    fn subframe(&mut self, b: &mut Bits) -> Result<(), Error> {
        let mut offset = FRAME_SAMPLES;
        let mut subframe_len = FRAME_SAMPLES;
        let mut total_samples = FRAME_SAMPLES * self.channels;
        for c in 0..self.channels {
            let ch = &self.ch[c];
            if offset > ch.decoded_samples {
                offset = ch.decoded_samples;
                subframe_len = usize::from(ch.subframe_len[ch.cur_subframe.min(MAX_SUBFRAMES - 1)]);
            }
        }
        self.channels_for_cur_subframe = 0;
        for c in 0..self.channels {
            let ch = &mut self.ch[c];
            total_samples -= ch.decoded_samples;
            if offset == ch.decoded_samples
                && ch.cur_subframe < ch.num_subframes
                && subframe_len == usize::from(ch.subframe_len[ch.cur_subframe])
            {
                total_samples -= subframe_len;
                ch.decoded_samples += subframe_len;
                self.channel_indexes[self.channels_for_cur_subframe] = c;
                self.channels_for_cur_subframe += 1;
            }
        }
        if self.channels_for_cur_subframe == 0 {
            return Err(Error("no channel in subframe"));
        }
        if total_samples == 0 {
            self.parsed_all_subframes = true;
        }
        self.table_idx = log2(FRAME_SAMPLES / subframe_len) as usize;
        self.num_bands = self.num_sfb[self.table_idx];
        self.subframe_len = subframe_len;
        self.esc_len = log2(subframe_len - 1) + 1;

        // Extended header: fill bits.
        if b.bit() {
            let mut fill = b.read(2) as usize;
            if fill == 0 {
                let len = b.read(4);
                fill = b.read(len) as usize + 1;
            }
            b.skip(fill);
        }
        if b.bit() {
            return Err(Error("reserved bit"));
        }
        self.channel_transform(b)?;

        let mut transmit_coeffs = false;
        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes[i];
            self.ch[c].transmit_coefs = b.bit();
            transmit_coeffs |= self.ch[c].transmit_coefs;
        }
        if transmit_coeffs {
            self.transmit_num_vec_coeffs = b.bit();
            if self.transmit_num_vec_coeffs {
                let num_bits = log2(subframe_len.div_ceil(4)) + 1;
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.channel_indexes[i];
                    let n = (b.read(num_bits) << 2) as usize;
                    if n > subframe_len {
                        return Err(Error("vector coefficient count"));
                    }
                    self.ch[c].num_vec_coeffs = n;
                }
            } else {
                for i in 0..self.channels_for_cur_subframe {
                    self.ch[self.channel_indexes[i]].num_vec_coeffs = subframe_len;
                }
            }
            // Quantisation step (16-bit samples: 90 * 16 >> 4).
            let mut quant_step = 90;
            let mut step = b.signed(6);
            quant_step += step;
            if step == -32 || step == 31 {
                let negative = step == -32;
                let mut quant = 0;
                while b.pos + 5 < b.end {
                    step = b.read(5) as i32;
                    if step != 31 {
                        break;
                    }
                    quant += 31;
                }
                quant_step += if negative { -(quant + step) } else { quant + step };
            }
            if self.channels_for_cur_subframe == 1 {
                self.ch[self.channel_indexes[0]].quant_step = quant_step;
            } else {
                let modifier_len = b.read(3);
                for i in 0..self.channels_for_cur_subframe {
                    let c = self.channel_indexes[i];
                    self.ch[c].quant_step = quant_step;
                    if b.bit() {
                        self.ch[c].quant_step += if modifier_len > 0 {
                            b.read(modifier_len) as i32 + 1
                        } else {
                            1
                        };
                    }
                }
            }
            self.scale_factors(b)?;
        }

        for i in 0..self.channels_for_cur_subframe {
            let c = self.channel_indexes[i];
            if self.ch[c].transmit_coefs && b.pos < b.end {
                self.coefficients(b, c)?;
            } else {
                self.ch[c].coeffs[..subframe_len].fill(0.0);
            }
        }

        // Where this subframe's samples go in the channel output.
        let at = offset + FRAME_SAMPLES / 2;
        if transmit_coeffs {
            self.inverse_channel_transform();
            // Output in [-1, 1] for 16-bit streams.
            let scale = 2.0 / subframe_len as f32 / 32768.0;
            let sfb = &self.sfb_offsets[self.table_idx][..=self.num_bands];
            let pow_table = pow10_db_table();
            let mut tmp = AlignedF32Buf([std::mem::MaybeUninit::<f32>::uninit(); FRAME_SAMPLES]);
            let rot = &rotations()[2 - self.table_idx];
            for i in 0..self.channels_for_cur_subframe {
                let ch = &mut self.ch[self.channel_indexes[i]];
                let sf = &ch.saved_scale_factors[ch.scale_factors];
                let dequant = dequantize_subframe(
                    &ch.coeffs[..subframe_len],
                    &mut tmp.0[..subframe_len],
                    sfb,
                    sf,
                    ch.quant_step,
                    ch.max_scale_factor,
                    ch.scale_factor_step,
                    pow_table,
                );
                imdct_half_with_rotations(dequant, &mut ch.out[at..at + subframe_len], scale, rot);
            }
        } else {
            for i in 0..self.channels_for_cur_subframe {
                self.ch[self.channel_indexes[i]].out[at..at + subframe_len].fill(0.0);
            }
        }

        // Window and overlap-add with the previous block.
        for i in 0..self.channels_for_cur_subframe {
            let ch = &mut self.ch[self.channel_indexes[i]];
            let mut winlen = ch.prev_block_len;
            let mut start = at - winlen / 2;
            if subframe_len < winlen {
                start += (winlen - subframe_len) / 2;
                winlen = subframe_len;
            }
            window_overlap(&mut ch.out[start..start + winlen], &windows()[log2(winlen) as usize - 7]);
            ch.prev_block_len = subframe_len;
        }

        for i in 0..self.channels_for_cur_subframe {
            let ch = &mut self.ch[self.channel_indexes[i]];
            if ch.cur_subframe >= ch.num_subframes {
                return Err(Error("subframe overrun"));
            }
            ch.cur_subframe += 1;
        }
        if b.overread() {
            return Err(Error("subframe overread"));
        }
        Ok(())
    }

    fn inverse_channel_transform(&mut self) {
        if !self.transform || self.channels_for_cur_subframe != 2 {
            return;
        }
        let sfb = &self.sfb_offsets[self.table_idx][..=self.num_bands];
        let sub_len = self.subframe_len;
        let all_bands = self.all_transform_bands;
        let [a, b] = &mut self.ch;
        #[cfg(target_arch = "x86_64")]
        {
            if std::arch::is_x86_feature_detected!("avx512f") {
                // SAFETY: runtime check confirmed AVX-512F support.
                unsafe {
                    inverse_channel_transform_avx512(
                        &mut a.coeffs[..sub_len],
                        &mut b.coeffs[..sub_len],
                        sfb,
                        &self.transform_band,
                        all_bands,
                    );
                }
                return;
            }
            if std::arch::is_x86_feature_detected!("avx2") {
                // SAFETY: runtime check confirmed AVX2 support.
                unsafe {
                    inverse_channel_transform_avx2(
                        &mut a.coeffs[..sub_len],
                        &mut b.coeffs[..sub_len],
                        sfb,
                        &self.transform_band,
                    );
                }
                return;
            }
        }
        for band in 0..self.num_bands {
            let start = usize::from(sfb[band]);
            let end = usize::from(sfb[band + 1]).min(sub_len);
            if self.transform_band[band] {
                for i in start..end {
                    let (l, r) = (a.coeffs[i], b.coeffs[i]);
                    (a.coeffs[i], b.coeffs[i]) = (l - r, l + r);
                }
            } else {
                for i in start..end {
                    a.coeffs[i] *= 181.0 / 128.0;
                    b.coeffs[i] *= 181.0 / 128.0;
                }
            }
        }
    }
}

#[repr(C, align(64))]
struct AlignedF32Buf([std::mem::MaybeUninit<f32>; FRAME_SAMPLES]);

/// Initial differential scale-factor baseline `45 / scale_factor_step` for
/// `scale_factor_step` in `1..=4`, avoiding integer division per channel.
const INIT_SF_BASE: [i32; 4] = [45, 22, 15, 11];

/// Register-resident AVX2 + BMI2 coefficient decoder (`vec4` + `run_level`):
/// - Keeps `(buf, pos, avail)` in GPRs across the entire channel decode (zero
///   per-symbol `Bits` memory traffic or stack spills);
/// - Uses AVX2 `VPSLLVD` (`sign_sh[j] = 32` for zero lanes) replacing 21-insn
///   SSE2 float-emulated variable shifts with 5 vector instructions;
/// - Specializes `transmit_num_vec` vs `!rl_mode` tracking;
/// - Uses inline AVX2 zero-fill (zero `memset@PLT`) and single-branch `Vec4Vlc`/
///   `CoefVlc` 2-level tables with zero binary-search escape fallbacks.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi2")]
#[allow(clippy::too_many_arguments)]
unsafe fn coefficients_avx2(
    codes: &Codes,
    b: &mut Bits,
    coeffs: &mut [f32; FRAME_SAMPLES],
    num_vec: usize,
    subframe_len: usize,
    esc_len: u32,
    transmit_num_vec: bool,
) -> Result<(), Error> {
    use std::arch::x86_64::*;

    let data = b.data;
    let data_ptr = data.as_ptr();
    let safe_bytes = b.safe_bytes;
    let end = b.end;
    let mut buf = b.buf;
    let mut pos = b.pos;
    let mut avail = b.avail;

    macro_rules! ensure32 {
        () => {
            if avail < 32 {
                let byte = pos >> 3;
                let bit = (pos & 7) as u32;
                if byte < safe_bytes {
                    // SAFETY: `byte < safe_bytes` implies `byte + 8 <= data.len()`.
                    let raw = unsafe { (data_ptr.add(byte) as *const [u8; 8]).read_unaligned() };
                    buf = u64::from_be_bytes(raw) << bit;
                    avail = 64 - bit;
                } else {
                    let (nbuf, navail) = refill_slow_vals(data, byte, bit);
                    buf = nbuf;
                    avail = navail;
                }
            }
        };
    }

    macro_rules! flush_bits {
        () => {
            b.buf = buf;
            b.pos = pos;
            b.avail = avail;
        };
    }

    macro_rules! reload_bits {
        () => {
            buf = b.buf;
            pos = b.pos;
            avail = b.avail;
        };
    }

    // Read 1-bit run-level table selector.
    ensure32!();
    let table = (buf >> 63) as usize;
    buf <<= 1;
    pos += 1;
    avail -= 1;

    let zero_limit = subframe_len >> 8;
    let mut cur = 0usize;
    let mut num_zeros = 0usize;
    let mut rl_mode = false;
    let coeffs_ptr = coeffs.as_mut_ptr();

    let vec4_primary = codes.vec4_fast.primary.as_ptr();
    let vec4_sec = codes.vec4_fast.secondary.as_ptr();
    let vec4_subs = codes.vec4_fast.subs.as_ptr();
    let vec4_info_ptr = codes.vec4_info.as_ptr();
    let sign_mask = _mm_set1_epi32(i32::MIN);
    let sh_clamp = _mm_set1_epi32(7);

    macro_rules! emit_vec4_quad {
        ($raw:expr, $track_zeros:expr) => {{
            let raw: u16 = $raw;
            let total = u32::from(raw & 0x1f);
            let nz = u32::from((raw >> 5) & 7);
            let idx = usize::from(raw >> 8);
            let old_buf = buf;
            // Critical path: advance `buf`/`pos`/`avail` directly from `raw` without
            // waiting on the `Vec4Info` memory load!
            buf <<= total;
            pos += total as usize;
            avail -= total;
            let len = total - nz;
            // SAFETY: `idx < codes.vec4_info.len()` and `cur + 3 < num_vec <= FRAME_SAMPLES`.
            unsafe {
                let info = vec4_info_ptr.add(idx);
                let inv4 = (!((old_buf << len) >> 32) as u32) & 0xf000_0000;
                let bits_v = _mm_loadu_si128((*info).bits.as_ptr().cast());
                let sh_raw = ((*info).sign_sh.as_ptr() as *const i32).read_unaligned();
                let sh_v = _mm_and_si128(_mm_cvtepu8_epi32(_mm_cvtsi32_si128(sh_raw)), sh_clamp);
                let signs_v =
                    _mm_and_si128(_mm_sllv_epi32(_mm_set1_epi32(inv4 as i32), sh_v), sign_mask);
                _mm_storeu_si128(coeffs_ptr.add(cur).cast(), _mm_or_si128(bits_v, signs_v));
                if $track_zeros {
                    let keep_mask = usize::from((*info).keep_zeros).wrapping_neg();
                    rl_mode |= (num_zeros + usize::from((*info).lead_zeros) > zero_limit)
                        | (usize::from((*info).max_after_nz) > zero_limit);
                    num_zeros = (num_zeros & keep_mask) + usize::from((*info).trail_zeros);
                }
            }
            cur += 4;
        }};
    }

    if transmit_num_vec {
        while cur + 3 < num_vec {
            ensure32!();
            let pidx = (buf >> (64 - VLC_PRIMARY_BITS)) as usize;
            // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
            let raw = unsafe { *vec4_primary.add(pidx) };
            if (raw as i16) >= 0 {
                emit_vec4_quad!(raw, false);
            } else if (raw & 0x4000) == 0 {
                let len = u32::from(raw & 0xff);
                buf <<= len;
                pos += len as usize;
                avail -= len;
                flush_bits!();
                (cur, num_zeros, rl_mode) =
                    Decoder::decode_vec4_escape(codes, b, coeffs, cur, num_zeros, rl_mode, zero_limit);
                reload_bits!();
            } else {
                // SAFETY: secondary descriptor and subtable indices were bounded at init.
                let sraw = unsafe {
                    let (base, rshift) = *vec4_subs.add((raw & 0x3fff) as usize);
                    let sub_idx = usize::from(base) + (((buf << VLC_PRIMARY_BITS) >> rshift) as usize);
                    *vec4_sec.add(sub_idx)
                };
                if (sraw as i16) >= 0 {
                    emit_vec4_quad!(sraw, false);
                } else {
                    let len = u32::from(sraw & 0xff);
                    buf <<= len;
                    pos += len as usize;
                    avail -= len;
                    flush_bits!();
                    (cur, num_zeros, rl_mode) = Decoder::decode_vec4_escape(
                        codes, b, coeffs, cur, num_zeros, rl_mode, zero_limit,
                    );
                    reload_bits!();
                }
            }
        }
    } else {
        while !rl_mode && cur + 3 < num_vec {
            ensure32!();
            let pidx = (buf >> (64 - VLC_PRIMARY_BITS)) as usize;
            // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
            let raw = unsafe { *vec4_primary.add(pidx) };
            if (raw as i16) >= 0 {
                emit_vec4_quad!(raw, true);
            } else if (raw & 0x4000) == 0 {
                let len = u32::from(raw & 0xff);
                buf <<= len;
                pos += len as usize;
                avail -= len;
                flush_bits!();
                (cur, num_zeros, rl_mode) =
                    Decoder::decode_vec4_escape(codes, b, coeffs, cur, num_zeros, rl_mode, zero_limit);
                reload_bits!();
            } else {
                // SAFETY: secondary descriptor and subtable indices were bounded at init.
                let sraw = unsafe {
                    let (base, rshift) = *vec4_subs.add((raw & 0x3fff) as usize);
                    let sub_idx = usize::from(base) + (((buf << VLC_PRIMARY_BITS) >> rshift) as usize);
                    *vec4_sec.add(sub_idx)
                };
                if (sraw as i16) >= 0 {
                    emit_vec4_quad!(sraw, true);
                } else {
                    let len = u32::from(sraw & 0xff);
                    buf <<= len;
                    pos += len as usize;
                    avail -= len;
                    flush_bits!();
                    (cur, num_zeros, rl_mode) = Decoder::decode_vec4_escape(
                        codes, b, coeffs, cur, num_zeros, rl_mode, zero_limit,
                    );
                    reload_bits!();
                }
            }
        }
    }

    if pos > end && cur > 0 {
        flush_bits!();
        return Err(Error("vector coefficients"));
    }

    if cur < subframe_len {
        // Inline AVX2 zero-fill of `coeffs[cur..subframe_len]` (avoids external `memset@PLT`
        // call and caller-saved register clobbers).
        let z256 = _mm256_setzero_ps();
        let mut zi = cur;
        if (zi & 4) != 0 && zi + 4 <= subframe_len {
            // SAFETY: `zi + 4 <= subframe_len <= FRAME_SAMPLES`.
            unsafe { _mm_storeu_ps(coeffs_ptr.add(zi), _mm_setzero_ps()) };
            zi += 4;
        }
        while zi + 8 <= subframe_len {
            // SAFETY: `zi + 8 <= subframe_len <= FRAME_SAMPLES`.
            unsafe { _mm256_storeu_ps(coeffs_ptr.add(zi), z256) };
            zi += 8;
        }
        while zi < subframe_len {
            // SAFETY: `zi < subframe_len <= FRAME_SAMPLES`.
            unsafe { coeffs_ptr.add(zi).write(0.0) };
            zi += 1;
        }

        // `ff_wma_run_level_decode`, version 1.
        let coef_vlc = &codes.coef_fast[table];
        let coef_primary = coef_vlc.primary.as_ptr();
        let coef_secondary = coef_vlc.secondary.as_ptr();
        let level_bits_ptr = COEF_LEVEL_BITS.as_ptr();
        let mask = subframe_len - 1;
        let mut offset = cur;

        macro_rules! emit_rl_norm {
            ($term:expr) => {{
                let term: u32 = $term;
                let adv = term & 0xff;
                let level = ((term >> 8) & 0xff) as usize;
                let run = (term >> 16) as usize;
                let old_buf = buf;
                // Critical path: single shift advances `buf` past both code and sign bit!
                buf <<= adv;
                pos += adv as usize;
                avail -= adv;
                let sign_bit = (((old_buf >> (64 - adv)) as u32) ^ 1) << 31;
                offset += run;
                // SAFETY: `level < COEF_LEVEL_BITS.len()` and `offset & mask < subframe_len <= FRAME_SAMPLES`.
                unsafe {
                    let level_bits = *level_bits_ptr.add(level);
                    *coeffs_ptr.add(offset & mask) = f32::from_bits(level_bits | sign_bit);
                }
                offset += 1;
            }};
        }

        while offset < subframe_len {
            ensure32!();
            let pidx = (buf >> (64 - VLC_PRIMARY_BITS)) as usize;
            let tail_buf = buf << VLC_PRIMARY_BITS;
            // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
            let raw = unsafe { *coef_primary.add(pidx) };
            if (raw as i32) >= 0 {
                emit_rl_norm!(raw);
            } else {
                let term = if (raw & 0x4000_0000) != 0 {
                    let base = (raw & 0xffff) as usize;
                    let rshift = (raw >> 16) & 0x3f;
                    let sub_idx = base + ((tail_buf >> rshift) as usize);
                    // SAFETY: `sub_idx` was bounded when constructing `CoefVlc::secondary`.
                    unsafe { *coef_secondary.add(sub_idx) }
                } else {
                    raw
                };
                if (term as i32) >= 0 {
                    emit_rl_norm!(term);
                } else {
                    let len = term & 0xff;
                    let is_eob = (term & 0x0001_0000) != 0;
                    if pos > end {
                        flush_bits!();
                        return Err(Error("run level coefficients"));
                    }
                    buf <<= len;
                    pos += len as usize;
                    avail -= len;
                    if is_eob {
                        break;
                    }
                    flush_bits!();
                    let (next_off, stop) =
                        Decoder::decode_rl_escape(b, coeffs, offset, mask, esc_len);
                    reload_bits!();
                    offset = next_off;
                    if stop {
                        break;
                    }
                    if pos > end {
                        flush_bits!();
                        return Err(Error("run level coefficients"));
                    }
                    offset += 1;
                }
            }
        }
        if offset >= subframe_len && pos > end {
            flush_bits!();
            return Err(Error("run level coefficients"));
        }
    }

    flush_bits!();
    Ok(())
}

/// Scalar fallback matching [`coefficients_avx2`] bit-for-bit on non-AVX2/BMI2 CPUs.
#[allow(clippy::too_many_arguments)]
fn coefficients_scalar(
    codes: &Codes,
    b: &mut Bits,
    coeffs: &mut [f32; FRAME_SAMPLES],
    num_vec: usize,
    subframe_len: usize,
    esc_len: u32,
    transmit_num_vec: bool,
) -> Result<(), Error> {
    let table = b.bit() as usize;
    let zero_limit = subframe_len >> 8;
    let mut rl_mode = false;
    let mut cur = 0usize;
    let mut num_zeros = 0usize;
    let vec4_primary = codes.vec4_fast.primary.as_ptr();
    let vec4_sec = codes.vec4_fast.secondary.as_ptr();
    let vec4_subs = codes.vec4_fast.subs.as_ptr();
    let vec4_info = codes.vec4_info.as_slice();
    while (transmit_num_vec || !rl_mode) && cur + 3 < num_vec {
        b.ensure32();
        let pidx = (b.buf >> (64 - VLC_PRIMARY_BITS)) as usize;
        // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
        let raw = unsafe { *vec4_primary.add(pidx) };
        let term = if (raw as i16) >= 0 || (raw & 0x4000) == 0 {
            raw
        } else {
            // SAFETY: secondary indices were bounded when constructing `Vec4Vlc`.
            unsafe {
                let (base, rshift) = *vec4_subs.add((raw & 0x3fff) as usize);
                let sub_idx = usize::from(base) + (((b.buf << VLC_PRIMARY_BITS) >> rshift) as usize);
                *vec4_sec.add(sub_idx)
            }
        };
        if (term as i16) >= 0 {
            let total = u32::from(term & 0x1f);
            let nz = u32::from((term >> 5) & 7);
            let idx = usize::from(term >> 8);
            let len = total - nz;
            // SAFETY: `idx` was assigned from `0..vec4_info.len()`.
            let info = unsafe { *vec4_info.get_unchecked(idx) };
            let old_buf = b.buf;
            b.buf <<= total;
            b.pos += total as usize;
            b.avail -= total;
            let inv4 = (!((old_buf << len) >> 32) as u32) & 0xf000_0000;
            // SAFETY: `cur + 3 < num_vec <= FRAME_SAMPLES`.
            unsafe {
                let dst = coeffs.as_mut_ptr().add(cur);
                dst.write(f32::from_bits(
                    info.bits[0] | ((inv4 << info.sign_sh[0]) & 0x8000_0000),
                ));
                dst.add(1).write(f32::from_bits(
                    info.bits[1] | ((inv4 << info.sign_sh[1]) & 0x8000_0000),
                ));
                dst.add(2).write(f32::from_bits(
                    info.bits[2] | ((inv4 << info.sign_sh[2]) & 0x8000_0000),
                ));
                dst.add(3).write(f32::from_bits(
                    info.bits[3] | ((inv4 << info.sign_sh[3]) & 0x8000_0000),
                ));
            }
            if !transmit_num_vec {
                let keep_mask = usize::from(info.keep_zeros).wrapping_neg();
                rl_mode |= (num_zeros + usize::from(info.lead_zeros) > zero_limit)
                    | (usize::from(info.max_after_nz) > zero_limit);
                num_zeros = (num_zeros & keep_mask) + usize::from(info.trail_zeros);
            }
            cur += 4;
        } else {
            b.consume(u32::from(term & 0xff));
            (cur, num_zeros, rl_mode) =
                Decoder::decode_vec4_escape(codes, b, coeffs, cur, num_zeros, rl_mode, zero_limit);
        }
    }
    if cur > 0 && b.overread() {
        return Err(Error("vector coefficients"));
    }
    if cur < subframe_len {
        coeffs[cur..subframe_len].fill(0.0);
        let coef_vlc = &codes.coef_fast[table];
        let coef_primary = coef_vlc.primary.as_ptr();
        let coef_secondary = coef_vlc.secondary.as_ptr();
        let mask = subframe_len - 1;
        let mut offset = cur;
        while offset < subframe_len {
            b.ensure32();
            let pidx = (b.buf >> (64 - VLC_PRIMARY_BITS)) as usize;
            // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
            let raw = unsafe { *coef_primary.add(pidx) };
            let term = if (raw as i32) >= 0 || (raw & 0x4000_0000) == 0 {
                raw
            } else {
                let base = (raw & 0xffff) as usize;
                let rshift = (raw >> 16) & 0x3f;
                let sub_idx = base + (((b.buf << VLC_PRIMARY_BITS) >> rshift) as usize);
                // SAFETY: `sub_idx` was bounded when constructing `CoefVlc::secondary`.
                unsafe { *coef_secondary.add(sub_idx) }
            };
            if (term as i32) >= 0 {
                let adv = term & 0xff;
                let level = ((term >> 8) & 0xff) as usize;
                let run = (term >> 16) as usize;
                let old_buf = b.buf;
                b.buf <<= adv;
                b.pos += adv as usize;
                b.avail -= adv;
                let sign_bit = (((old_buf >> (64 - adv)) as u32) ^ 1) << 31;
                offset += run;
                // SAFETY: `level < COEF_LEVEL_BITS.len()` and `offset & mask < subframe_len <= FRAME_SAMPLES`.
                unsafe {
                    let level_bits = *COEF_LEVEL_BITS.get_unchecked(level);
                    *coeffs.get_unchecked_mut(offset & mask) =
                        f32::from_bits(level_bits | sign_bit);
                }
                offset += 1;
            } else {
                let len = term & 0xff;
                let is_eob = (term & 0x0001_0000) != 0;
                if b.overread() {
                    return Err(Error("run level coefficients"));
                }
                b.consume(len);
                if is_eob {
                    break;
                }
                let (next_off, stop) =
                    Decoder::decode_rl_escape(b, coeffs, offset, mask, esc_len);
                offset = next_off;
                if stop {
                    break;
                }
                if b.overread() {
                    return Err(Error("run level coefficients"));
                }
                offset += 1;
            }
        }
        if offset >= subframe_len && b.overread() {
            return Err(Error("run level coefficients"));
        }
    }
    Ok(())
}

/// Branchless 4-YMM AVX2 maximum over `sf[0..num_bands]` (`0 <= num_bands <= SF_STRIDE`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn max_i32_bands_avx2(sf: &[i32; SF_STRIDE], num_bands: usize) -> i32 {
    use std::arch::x86_64::*;
    if num_bands == 0 {
        return 0;
    }
    let ptr = sf.as_ptr();
    let nb = _mm256_set1_epi32(num_bands as i32);
    let min_v = _mm256_set1_epi32(i32::MIN);
    // SAFETY: `sf` has `SF_STRIDE == 32` `i32` elements (4 full 256-bit vectors).
    unsafe {
        let v0 = _mm256_blendv_epi8(
            min_v,
            _mm256_loadu_si256(ptr.cast()),
            _mm256_cmpgt_epi32(nb, _mm256_setr_epi32(0, 1, 2, 3, 4, 5, 6, 7)),
        );
        let v1 = _mm256_blendv_epi8(
            min_v,
            _mm256_loadu_si256(ptr.add(8).cast()),
            _mm256_cmpgt_epi32(nb, _mm256_setr_epi32(8, 9, 10, 11, 12, 13, 14, 15)),
        );
        let v2 = _mm256_blendv_epi8(
            min_v,
            _mm256_loadu_si256(ptr.add(16).cast()),
            _mm256_cmpgt_epi32(nb, _mm256_setr_epi32(16, 17, 18, 19, 20, 21, 22, 23)),
        );
        let v3 = _mm256_blendv_epi8(
            min_v,
            _mm256_loadu_si256(ptr.add(24).cast()),
            _mm256_cmpgt_epi32(nb, _mm256_setr_epi32(24, 25, 26, 27, 28, 29, 30, 31)),
        );
        let m01 = _mm256_max_epi32(v0, v1);
        let m23 = _mm256_max_epi32(v2, v3);
        let m8 = _mm256_max_epi32(m01, m23);
        let m4 = _mm_max_epi32(_mm256_castsi256_si128(m8), _mm256_extracti128_si256::<1>(m8));
        let m2 = _mm_max_epi32(m4, _mm_shuffle_epi32::<0x0E>(m4));
        let m1 = _mm_max_epi32(m2, _mm_shuffle_epi32::<0x01>(m2));
        _mm_cvtsi128_si32(m1)
    }
}

/// Register-resident AVX2 + BMI2 scale-factor decoder (`SCALE` + `SCALE_RL`):
/// - Keeps `(buf, pos, avail)` in GPRs across all channels in the subframe;
/// - Uses compact 2-byte `ScaleVlc` (`4 KiB`) and fused single-branch `ScaleRlVlc`
///   (`4 KiB`, zero `SCALE_RL_RUN`/`SCALE_RL_LEVEL` loads or binary search);
/// - Uses inline 4-YMM copy (zero `memcpy@PLT`), compact unchecked `u8` band
///   remapping, and branchless 4-YMM AVX2 `max_scale_factor`.
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2,bmi2")]
#[allow(clippy::too_many_arguments)]
unsafe fn scale_factors_avx2(
    codes: &Codes,
    b: &mut Bits,
    channels: &mut [Channel; 2],
    channel_indexes: [usize; 2],
    nch: usize,
    table_idx: usize,
    num_bands: usize,
    sf_offsets_table: &[[u8; MAX_BANDS]; BLOCK_SIZES],
) -> Result<(), Error> {
    use std::arch::x86_64::*;

    let data = b.data;
    let data_ptr = data.as_ptr();
    let safe_bytes = b.safe_bytes;
    let mut buf = b.buf;
    let mut pos = b.pos;
    let mut avail = b.avail;

    macro_rules! ensure32 {
        () => {
            if avail < 32 {
                let byte = pos >> 3;
                let bit = (pos & 7) as u32;
                if byte < safe_bytes {
                    // SAFETY: `byte < safe_bytes` implies `byte + 8 <= data.len()`.
                    let raw = unsafe { (data_ptr.add(byte) as *const [u8; 8]).read_unaligned() };
                    buf = u64::from_be_bytes(raw) << bit;
                    avail = 64 - bit;
                } else {
                    let (nbuf, navail) = refill_slow_vals(data, byte, bit);
                    buf = nbuf;
                    avail = navail;
                }
            }
        };
    }

    macro_rules! flush_bits {
        () => {
            b.buf = buf;
            b.pos = pos;
            b.avail = avail;
        };
    }

    let scale_primary = codes.scale_fast.primary.as_ptr();
    let scale_sec = codes.scale_fast.secondary.as_ptr();
    let scale_subs = codes.scale_fast.subs.as_ptr();
    let srl_primary = codes.scale_rl_fast.primary.as_ptr();
    let srl_sec = codes.scale_rl_fast.secondary.as_ptr();
    let srl_subs = codes.scale_rl_fast.subs.as_ptr();

    for &c in channel_indexes.iter().take(nch) {
        let ch = &mut channels[c];
        let ch_table_idx = ch.table_idx;
        let target = 1 - ch.scale_factor_idx;
        ch.scale_factors = target;
        if ch.reuse_sf {
            let src_idx = ch.scale_factor_idx;
            let (src, dst) = if src_idx == 0 {
                let [a, b_slot] = &mut ch.saved_scale_factors;
                (&*a, b_slot)
            } else {
                let [a, b_slot] = &mut ch.saved_scale_factors;
                (&*b_slot, a)
            };
            if table_idx == ch_table_idx {
                let sp = src.as_ptr();
                let dp = dst.as_mut_ptr();
                // SAFETY: `SF_STRIDE == 32` (`4 * 8` `i32`s), `src` and `dst` are disjoint.
                unsafe {
                    _mm256_storeu_si256(dp.cast(), _mm256_loadu_si256(sp.cast()));
                    _mm256_storeu_si256(dp.add(8).cast(), _mm256_loadu_si256(sp.add(8).cast()));
                    _mm256_storeu_si256(dp.add(16).cast(), _mm256_loadu_si256(sp.add(16).cast()));
                    _mm256_storeu_si256(dp.add(24).cast(), _mm256_loadu_si256(sp.add(24).cast()));
                }
            } else {
                let map = &sf_offsets_table[ch_table_idx];
                let sp = src.as_ptr();
                let dp = dst.as_mut_ptr();
                let mp = map.as_ptr();
                for band in 0..num_bands {
                    // SAFETY: `band < num_bands <= MAX_BANDS` and `*mp.add(band) < MAX_BANDS < SF_STRIDE`.
                    unsafe {
                        let si = usize::from(*mp.add(band));
                        *dp.add(band) = *sp.add(si);
                    }
                }
            }
        }
        let update = if ch.cur_subframe == 0 {
            true
        } else {
            ensure32!();
            let bit = (buf as i64) < 0;
            buf <<= 1;
            pos += 1;
            avail -= 1;
            bit
        };
        if update {
            if !ch.reuse_sf {
                ensure32!();
                let step_idx = (buf >> 62) as usize;
                buf <<= 2;
                pos += 2;
                avail -= 2;
                ch.scale_factor_step = step_idx as i32 + 1;
                let mut val = INIT_SF_BASE[step_idx];
                let dst = &mut ch.saved_scale_factors[target];
                let dp = dst.as_mut_ptr();
                let mut max_sf = i32::MIN;
                for band in 0..num_bands {
                    ensure32!();
                    let pidx = (buf >> (64 - VLC_PRIMARY_BITS)) as usize;
                    // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
                    let e = unsafe { *scale_primary.add(pidx) };
                    let (delta, len) = if e.len != 0 {
                        (i32::from(e.val), u32::from(e.len))
                    } else {
                        // SAFETY: secondary descriptor and subtable indices were bounded at init.
                        let se = unsafe {
                            let (base, rshift) = *scale_subs.add(e.val as u8 as usize);
                            let sub_idx = usize::from(base)
                                + (((buf << VLC_PRIMARY_BITS) >> rshift) as usize);
                            *scale_sec.add(sub_idx)
                        };
                        (i32::from(se.val), u32::from(se.len))
                    };
                    buf <<= len;
                    pos += len as usize;
                    avail -= len;
                    val += delta;
                    // SAFETY: `band < num_bands <= MAX_BANDS < SF_STRIDE`.
                    unsafe { *dp.add(band) = val };
                    max_sf = max_sf.max(val);
                }
                ch.scale_factor_idx = target;
                ch.table_idx = table_idx;
                ch.reuse_sf = true;
                ch.max_scale_factor = if num_bands > 0 { max_sf } else { 0 };
                continue;
            } else {
                let dp = ch.saved_scale_factors[target].as_mut_ptr();
                let mut band = 0usize;
                while band < num_bands {
                    ensure32!();
                    let pidx = (buf >> (64 - VLC_PRIMARY_BITS)) as usize;
                    let tail_buf = buf << VLC_PRIMARY_BITS;
                    // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
                    let raw = unsafe { *srl_primary.add(pidx) };
                    if (raw as i16) >= 0 {
                        let adv = u32::from(raw & 0xf);
                        let val = i32::from((raw >> 4) & 0xf);
                        let skip = usize::from(raw >> 8);
                        let old_buf = buf;
                        buf <<= adv;
                        pos += adv as usize;
                        avail -= adv;
                        let delta = if ((old_buf >> (64 - adv)) & 1) != 0 { val } else { -val };
                        band += skip;
                        if band >= num_bands {
                            flush_bits!();
                            return Err(Error("scale factor run"));
                        }
                        // SAFETY: `band < num_bands <= MAX_BANDS < SF_STRIDE`.
                        unsafe { *dp.add(band) += delta };
                        band += 1;
                    } else {
                        let (skip, delta) = if (raw & 0x4000) == 0 {
                            let len = u32::from(raw & 0x1f);
                            let is_eob = (raw & 0x0100) != 0;
                            buf <<= len;
                            pos += len as usize;
                            avail -= len;
                            if is_eob {
                                break;
                            }
                            ensure32!();
                            let code = (buf >> 50) as u32;
                            buf <<= 14;
                            pos += 14;
                            avail -= 14;
                            let v = (code >> 6) as i32;
                            (((code & 0x3f) >> 1) as usize, if code & 1 == 0 { -v } else { v })
                        } else {
                            // SAFETY: secondary descriptor and subtable indices were bounded at init.
                            let sraw = unsafe {
                                let (base, rshift) = *srl_subs.add((raw & 0x3fff) as usize);
                                let sub_idx = usize::from(base) + ((tail_buf >> rshift) as usize);
                                *srl_sec.add(sub_idx)
                            };
                            let lvl = i32::from((sraw >> 5) & 0xf);
                            let run = usize::from((sraw >> 9) & 0x1f);
                            if lvl != 0 {
                                let adv = u32::from(sraw & 0x1f);
                                let old_buf = buf;
                                buf <<= adv;
                                pos += adv as usize;
                                avail -= adv;
                                let delta =
                                    if ((old_buf >> (64 - adv)) & 1) != 0 { lvl } else { -lvl };
                                (run, delta)
                            } else {
                                let len = u32::from(sraw & 0x1f);
                                buf <<= len;
                                pos += len as usize;
                                avail -= len;
                                if run == 1 {
                                    break;
                                }
                                ensure32!();
                                let code = (buf >> 50) as u32;
                                buf <<= 14;
                                pos += 14;
                                avail -= 14;
                                let v = (code >> 6) as i32;
                                (((code & 0x3f) >> 1) as usize, if code & 1 == 0 { -v } else { v })
                            }
                        };
                        band += skip;
                        if band >= num_bands {
                            flush_bits!();
                            return Err(Error("scale factor run"));
                        }
                        // SAFETY: `band < num_bands <= MAX_BANDS < SF_STRIDE`.
                        unsafe { *dp.add(band) += delta };
                        band += 1;
                    }
                }
            }
            ch.scale_factor_idx = target;
            ch.table_idx = table_idx;
            ch.reuse_sf = true;
        }
        // SAFETY: AVX2 is active in this function.
        ch.max_scale_factor = unsafe {
            max_i32_bands_avx2(&ch.saved_scale_factors[ch.scale_factors], num_bands)
        };
    }

    flush_bits!();
    Ok(())
}

/// Scalar fallback matching [`scale_factors_avx2`] bit-for-bit on non-AVX2/BMI2 CPUs.
#[allow(clippy::too_many_arguments)]
fn scale_factors_scalar(
    codes: &Codes,
    b: &mut Bits,
    channels: &mut [Channel; 2],
    channel_indexes: [usize; 2],
    nch: usize,
    table_idx: usize,
    num_bands: usize,
    sf_offsets_table: &[[u8; MAX_BANDS]; BLOCK_SIZES],
) -> Result<(), Error> {
    let scale_primary = codes.scale_fast.primary.as_ptr();
    let scale_sec = codes.scale_fast.secondary.as_ptr();
    let scale_subs = codes.scale_fast.subs.as_ptr();
    let srl_primary = codes.scale_rl_fast.primary.as_ptr();
    let srl_sec = codes.scale_rl_fast.secondary.as_ptr();
    let srl_subs = codes.scale_rl_fast.subs.as_ptr();

    for &c in channel_indexes.iter().take(nch) {
        let ch = &mut channels[c];
        let ch_table_idx = ch.table_idx;
        let target = 1 - ch.scale_factor_idx;
        ch.scale_factors = target;
        if ch.reuse_sf {
            let src_idx = ch.scale_factor_idx;
            let (src, dst) = if src_idx == 0 {
                let [a, b_slot] = &mut ch.saved_scale_factors;
                (&*a, b_slot)
            } else {
                let [a, b_slot] = &mut ch.saved_scale_factors;
                (&*b_slot, a)
            };
            if table_idx == ch_table_idx {
                dst[..num_bands].copy_from_slice(&src[..num_bands]);
            } else {
                let map = &sf_offsets_table[ch_table_idx];
                for band in 0..num_bands {
                    dst[band] = src[usize::from(map[band])];
                }
            }
        }
        if ch.cur_subframe == 0 || b.bit() {
            if !ch.reuse_sf {
                let step_idx = b.read(2) as usize;
                ch.scale_factor_step = step_idx as i32 + 1;
                let mut val = INIT_SF_BASE[step_idx];
                let dst = &mut ch.saved_scale_factors[target];
                let mut max_sf = i32::MIN;
                for slot in dst.iter_mut().take(num_bands) {
                    b.ensure32();
                    let pidx = (b.buf >> (64 - VLC_PRIMARY_BITS)) as usize;
                    // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
                    let e = unsafe { *scale_primary.add(pidx) };
                    let (delta, len) = if e.len != 0 {
                        (i32::from(e.val), u32::from(e.len))
                    } else {
                        // SAFETY: secondary descriptor and subtable indices were bounded at init.
                        let se = unsafe {
                            let (base, rshift) = *scale_subs.add(e.val as u8 as usize);
                            let sub_idx = usize::from(base)
                                + (((b.buf << VLC_PRIMARY_BITS) >> rshift) as usize);
                            *scale_sec.add(sub_idx)
                        };
                        (i32::from(se.val), u32::from(se.len))
                    };
                    b.consume(len);
                    val += delta;
                    *slot = val;
                    max_sf = max_sf.max(val);
                }
                ch.scale_factor_idx = target;
                ch.table_idx = table_idx;
                ch.reuse_sf = true;
                ch.max_scale_factor = if num_bands > 0 { max_sf } else { 0 };
                continue;
            } else {
                let mut band = 0usize;
                while band < num_bands {
                    b.ensure32();
                    let pidx = (b.buf >> (64 - VLC_PRIMARY_BITS)) as usize;
                    // SAFETY: `pidx < VLC_PRIMARY_SIZE`.
                    let raw = unsafe { *srl_primary.add(pidx) };
                    let (skip, delta) = if (raw as i16) >= 0 {
                        let adv = u32::from(raw & 0xf);
                        let val = i32::from((raw >> 4) & 0xf);
                        let skip = usize::from(raw >> 8);
                        let old_buf = b.buf;
                        b.buf <<= adv;
                        b.pos += adv as usize;
                        b.avail -= adv;
                        let delta = if ((old_buf >> (64 - adv)) & 1) != 0 { val } else { -val };
                        (skip, delta)
                    } else if (raw & 0x4000) == 0 {
                        let len = u32::from(raw & 0x1f);
                        let is_eob = (raw & 0x0100) != 0;
                        b.consume(len);
                        if is_eob {
                            break;
                        }
                        let code = b.read(14);
                        let v = (code >> 6) as i32;
                        (((code & 0x3f) >> 1) as usize, if code & 1 == 0 { -v } else { v })
                    } else {
                        // SAFETY: secondary descriptor and subtable indices were bounded at init.
                        let sraw = unsafe {
                            let (base, rshift) = *srl_subs.add((raw & 0x3fff) as usize);
                            let sub_idx = usize::from(base)
                                + (((b.buf << VLC_PRIMARY_BITS) >> rshift) as usize);
                            *srl_sec.add(sub_idx)
                        };
                        let lvl = i32::from((sraw >> 5) & 0xf);
                        let run = usize::from((sraw >> 9) & 0x1f);
                        if lvl != 0 {
                            let adv = u32::from(sraw & 0x1f);
                            let old_buf = b.buf;
                            b.buf <<= adv;
                            b.pos += adv as usize;
                            b.avail -= adv;
                            let delta =
                                if ((old_buf >> (64 - adv)) & 1) != 0 { lvl } else { -lvl };
                            (run, delta)
                        } else {
                            let len = u32::from(sraw & 0x1f);
                            b.consume(len);
                            if run == 1 {
                                break;
                            }
                            let code = b.read(14);
                            let v = (code >> 6) as i32;
                            (((code & 0x3f) >> 1) as usize, if code & 1 == 0 { -v } else { v })
                        }
                    };
                    band += skip;
                    if band >= num_bands {
                        return Err(Error("scale factor run"));
                    }
                    ch.saved_scale_factors[target][band] += delta;
                    band += 1;
                }
            }
            ch.scale_factor_idx = target;
            ch.table_idx = table_idx;
            ch.reuse_sf = true;
        }
        let sf = &ch.saved_scale_factors[ch.scale_factors][..num_bands];
        ch.max_scale_factor = sf.iter().copied().max().unwrap_or(0);
    }
    Ok(())
}

const POW10_MIN_EXP: i32 = -128;
const POW10_LEN: usize = 384;

#[inline(always)]
fn pow10_db_table() -> &'static [f32; POW10_LEN] {
    static TABLE: OnceLock<[f32; POW10_LEN]> = OnceLock::new();
    TABLE.get_or_init(|| {
        std::array::from_fn(|i| 10f32.powf((i as i32 + POW10_MIN_EXP) as f32 / 20.0))
    })
}

/// Bit-exact cached lookup for `10f32.powf(exp as f32 / 20.0)`.
#[inline(always)]
fn pow10_db_from(table: &[f32; POW10_LEN], exp: i32) -> f32 {
    let idx = exp.wrapping_sub(POW10_MIN_EXP) as usize;
    if idx < POW10_LEN {
        // SAFETY: `idx < POW10_LEN`.
        unsafe { *table.get_unchecked(idx) }
    } else {
        10f32.powf(exp as f32 / 20.0)
    }
}

#[cfg(test)]
#[inline(always)]
fn pow10_db(exp: i32) -> f32 {
    pow10_db_from(pow10_db_table(), exp)
}

/// Hoisted single-dispatch whole-subframe dequantizer writing `dst[0..src.len()]`
/// in place without pre-zeroing `dst` or repeating per-band CPUID / `OnceLock` checks.
#[allow(clippy::too_many_arguments)]
fn dequantize_subframe<'a>(
    src: &[f32],
    dst: &'a mut [std::mem::MaybeUninit<f32>],
    sfb: &[u16],
    sf: &[i32; SF_STRIDE],
    quant_step: i32,
    max_sf: i32,
    sf_step: i32,
    pow_table: &[f32; POW10_LEN],
) -> &'a [f32] {
    let n = src.len();
    debug_assert!(
        dst.len() >= n && sfb.len() >= 2 && sfb[0] == 0 && usize::from(sfb[sfb.len() - 1]) == n
    );
    let dst_ptr = dst.as_mut_ptr().cast::<f32>();
    #[cfg(target_arch = "x86_64")]
    {
        if std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F, `sfb` covers `0..n` contiguously,
            // and `dst_ptr` has `n` writable `f32` slots.
            unsafe {
                dequantize_subframe_avx512(
                    src, dst_ptr, sfb, sf, quant_step, max_sf, sf_step, pow_table,
                );
                return std::slice::from_raw_parts(dst_ptr, n);
            }
        }
        if std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime check confirmed AVX2, `sfb` covers `0..n` contiguously,
            // and `dst_ptr` has `n` writable `f32` slots.
            unsafe {
                dequantize_subframe_avx2(
                    src, dst_ptr, sfb, sf, quant_step, max_sf, sf_step, pow_table,
                );
                return std::slice::from_raw_parts(dst_ptr, n);
            }
        }
    }
    let num_bands = sfb.len() - 1;
    for band in 0..num_bands {
        let start = usize::from(sfb[band]);
        let end = usize::from(sfb[band + 1]).min(n);
        let exp = quant_step - (max_sf - sf[band]) * sf_step;
        let quant = pow10_db_from(pow_table, exp);
        for i in start..end {
            // SAFETY: `i < n == src.len() <= dst.len()`.
            unsafe { dst_ptr.add(i).write(*src.get_unchecked(i) * quant) };
        }
    }
    // SAFETY: `sfb` partitions `0..n` completely, so every element in `0..n` is initialized.
    unsafe { std::slice::from_raw_parts(dst_ptr, n) }
}

/// Bit-exact AVX-512F 16-wide `f32` subframe dequantizer (plus 8/4/1 tails).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)] // AVX-512 intrinsics stabilized in 1.89; workspace toolchain is 1.98.1 with runtime CPUID dispatch.
#[allow(clippy::too_many_arguments)]
unsafe fn dequantize_subframe_avx512(
    src: &[f32],
    dst: *mut f32,
    sfb: &[u16],
    sf: &[i32; SF_STRIDE],
    quant_step: i32,
    max_sf: i32,
    sf_step: i32,
    pow_table: &[f32; POW10_LEN],
) {
    use std::arch::x86_64::*;
    let n = src.len();
    let src_ptr = src.as_ptr();
    let num_bands = sfb.len() - 1;
    for band in 0..num_bands {
        // SAFETY: `band + 1 < sfb.len()` and `band < MAX_BANDS < SF_STRIDE`.
        let (start, end, sf_b) = unsafe {
            (
                usize::from(*sfb.get_unchecked(band)),
                usize::from(*sfb.get_unchecked(band + 1)).min(n),
                *sf.get_unchecked(band),
            )
        };
        let exp = quant_step - (max_sf - sf_b) * sf_step;
        let quant = pow10_db_from(pow_table, exp);
        let mut i = start;
        if end - i >= 16 {
            let qv16 = _mm512_set1_ps(quant);
            while i + 16 <= end {
                // SAFETY: `i + 16 <= end <= n`.
                unsafe {
                    _mm512_storeu_ps(
                        dst.add(i),
                        _mm512_mul_ps(_mm512_loadu_ps(src_ptr.add(i)), qv16),
                    );
                }
                i += 16;
            }
        }
        if i + 8 <= end {
            let qv8 = _mm256_set1_ps(quant);
            // SAFETY: `i + 8 <= end <= n`.
            unsafe {
                _mm256_storeu_ps(dst.add(i), _mm256_mul_ps(_mm256_loadu_ps(src_ptr.add(i)), qv8));
            }
            i += 8;
        }
        if i + 4 <= end {
            let qv4 = _mm_set1_ps(quant);
            // SAFETY: `i + 4 <= end <= n`.
            unsafe {
                _mm_storeu_ps(dst.add(i), _mm_mul_ps(_mm_loadu_ps(src_ptr.add(i)), qv4));
            }
            i += 4;
        }
        while i < end {
            // SAFETY: `i < end <= n`.
            unsafe { dst.add(i).write(*src_ptr.add(i) * quant) };
            i += 1;
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[allow(clippy::too_many_arguments)]
unsafe fn dequantize_subframe_avx2(
    src: &[f32],
    dst: *mut f32,
    sfb: &[u16],
    sf: &[i32; SF_STRIDE],
    quant_step: i32,
    max_sf: i32,
    sf_step: i32,
    pow_table: &[f32; POW10_LEN],
) {
    use std::arch::x86_64::*;
    let n = src.len();
    let src_ptr = src.as_ptr();
    let num_bands = sfb.len() - 1;
    for band in 0..num_bands {
        // SAFETY: `band + 1 < sfb.len()` and `band < MAX_BANDS < SF_STRIDE`.
        let (start, end, sf_b) = unsafe {
            (
                usize::from(*sfb.get_unchecked(band)),
                usize::from(*sfb.get_unchecked(band + 1)).min(n),
                *sf.get_unchecked(band),
            )
        };
        let exp = quant_step - (max_sf - sf_b) * sf_step;
        let quant = pow10_db_from(pow_table, exp);
        let mut i = start;
        if end - i >= 8 {
            let qv = _mm256_set1_ps(quant);
            while i + 8 <= end {
                // SAFETY: `i + 8 <= end <= n`.
                unsafe {
                    _mm256_storeu_ps(dst.add(i), _mm256_mul_ps(_mm256_loadu_ps(src_ptr.add(i)), qv));
                }
                i += 8;
            }
        }
        if i + 4 <= end {
            let qv = _mm_set1_ps(quant);
            // SAFETY: `i + 4 <= end <= n`.
            unsafe {
                _mm_storeu_ps(dst.add(i), _mm_mul_ps(_mm_loadu_ps(src_ptr.add(i)), qv));
            }
            i += 4;
        }
        while i < end {
            // SAFETY: `i < end <= n`.
            unsafe { dst.add(i).write(*src_ptr.add(i) * quant) };
            i += 1;
        }
    }
}

/// Bit-exact AVX-512F 16-wide stereo inverse channel transform with flat
/// fast-path when all bands are transformed (`all_bands == true`).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)] // AVX-512 intrinsics stabilized in 1.89; workspace toolchain is 1.98.1 with runtime CPUID dispatch.
unsafe fn inverse_channel_transform_avx512(
    a: &mut [f32],
    b: &mut [f32],
    sfb: &[u16],
    transform_band: &[bool; MAX_BANDS],
    all_bands: bool,
) {
    use std::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa_base = a.as_mut_ptr();
    let pb_base = b.as_mut_ptr();
    if all_bands {
        let mut i = 0usize;
        while i + 16 <= n {
            // SAFETY: `i + 16 <= n` and `a` & `b` are disjoint slices.
            unsafe {
                let pa = pa_base.add(i);
                let pb = pb_base.add(i);
                let l = _mm512_loadu_ps(pa);
                let r = _mm512_loadu_ps(pb);
                _mm512_storeu_ps(pa, _mm512_sub_ps(l, r));
                _mm512_storeu_ps(pb, _mm512_add_ps(l, r));
            }
            i += 16;
        }
        while i < n {
            // SAFETY: `i < n`.
            unsafe {
                let l = *pa_base.add(i);
                let r = *pb_base.add(i);
                *pa_base.add(i) = l - r;
                *pb_base.add(i) = l + r;
            }
            i += 1;
        }
        return;
    }
    let factor = 181.0f32 / 128.0f32;
    let fv16 = _mm512_set1_ps(factor);
    let fv8 = _mm256_set1_ps(factor);
    let fv4 = _mm_set1_ps(factor);
    let num_bands = sfb.len() - 1;
    for band in 0..num_bands {
        // SAFETY: `band + 1 < sfb.len()` and `band < MAX_BANDS`.
        let (start, end, xform) = unsafe {
            (
                usize::from(*sfb.get_unchecked(band)),
                usize::from(*sfb.get_unchecked(band + 1)).min(n),
                *transform_band.get_unchecked(band),
            )
        };
        let mut i = start;
        if xform {
            while i + 16 <= end {
                // SAFETY: `i + 16 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    let l = _mm512_loadu_ps(pa);
                    let r = _mm512_loadu_ps(pb);
                    _mm512_storeu_ps(pa, _mm512_sub_ps(l, r));
                    _mm512_storeu_ps(pb, _mm512_add_ps(l, r));
                }
                i += 16;
            }
            if i + 8 <= end {
                // SAFETY: `i + 8 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    let l = _mm256_loadu_ps(pa);
                    let r = _mm256_loadu_ps(pb);
                    _mm256_storeu_ps(pa, _mm256_sub_ps(l, r));
                    _mm256_storeu_ps(pb, _mm256_add_ps(l, r));
                }
                i += 8;
            }
            if i + 4 <= end {
                // SAFETY: `i + 4 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    let l = _mm_loadu_ps(pa);
                    let r = _mm_loadu_ps(pb);
                    _mm_storeu_ps(pa, _mm_sub_ps(l, r));
                    _mm_storeu_ps(pb, _mm_add_ps(l, r));
                }
                i += 4;
            }
            while i < end {
                // SAFETY: `i < end <= n`.
                unsafe {
                    let l = *pa_base.add(i);
                    let r = *pb_base.add(i);
                    *pa_base.add(i) = l - r;
                    *pb_base.add(i) = l + r;
                }
                i += 1;
            }
        } else {
            while i + 16 <= end {
                // SAFETY: `i + 16 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    _mm512_storeu_ps(pa, _mm512_mul_ps(_mm512_loadu_ps(pa), fv16));
                    _mm512_storeu_ps(pb, _mm512_mul_ps(_mm512_loadu_ps(pb), fv16));
                }
                i += 16;
            }
            if i + 8 <= end {
                // SAFETY: `i + 8 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    _mm256_storeu_ps(pa, _mm256_mul_ps(_mm256_loadu_ps(pa), fv8));
                    _mm256_storeu_ps(pb, _mm256_mul_ps(_mm256_loadu_ps(pb), fv8));
                }
                i += 8;
            }
            if i + 4 <= end {
                // SAFETY: `i + 4 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    _mm_storeu_ps(pa, _mm_mul_ps(_mm_loadu_ps(pa), fv4));
                    _mm_storeu_ps(pb, _mm_mul_ps(_mm_loadu_ps(pb), fv4));
                }
                i += 4;
            }
            while i < end {
                // SAFETY: `i < end <= n`.
                unsafe {
                    *pa_base.add(i) *= factor;
                    *pb_base.add(i) *= factor;
                }
                i += 1;
            }
        }
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn inverse_channel_transform_avx2(
    a: &mut [f32],
    b: &mut [f32],
    sfb: &[u16],
    transform_band: &[bool; MAX_BANDS],
) {
    use std::arch::x86_64::*;
    let n = a.len().min(b.len());
    let pa_base = a.as_mut_ptr();
    let pb_base = b.as_mut_ptr();
    let factor = 181.0f32 / 128.0f32;
    let fv8 = _mm256_set1_ps(factor);
    let fv4 = _mm_set1_ps(factor);
    let num_bands = sfb.len() - 1;
    for band in 0..num_bands {
        // SAFETY: `band + 1 < sfb.len()` and `band < MAX_BANDS`.
        let (start, end, xform) = unsafe {
            (
                usize::from(*sfb.get_unchecked(band)),
                usize::from(*sfb.get_unchecked(band + 1)).min(n),
                *transform_band.get_unchecked(band),
            )
        };
        let mut i = start;
        if xform {
            while i + 8 <= end {
                // SAFETY: `i + 8 <= end <= n`, and `a` & `b` are disjoint slices.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    let l = _mm256_loadu_ps(pa);
                    let r = _mm256_loadu_ps(pb);
                    _mm256_storeu_ps(pa, _mm256_sub_ps(l, r));
                    _mm256_storeu_ps(pb, _mm256_add_ps(l, r));
                }
                i += 8;
            }
            if i + 4 <= end {
                // SAFETY: `i + 4 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    let l = _mm_loadu_ps(pa);
                    let r = _mm_loadu_ps(pb);
                    _mm_storeu_ps(pa, _mm_sub_ps(l, r));
                    _mm_storeu_ps(pb, _mm_add_ps(l, r));
                }
                i += 4;
            }
            while i < end {
                // SAFETY: `i < end <= n`.
                unsafe {
                    let l = *pa_base.add(i);
                    let r = *pb_base.add(i);
                    *pa_base.add(i) = l - r;
                    *pb_base.add(i) = l + r;
                }
                i += 1;
            }
        } else {
            while i + 8 <= end {
                // SAFETY: `i + 8 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    _mm256_storeu_ps(pa, _mm256_mul_ps(_mm256_loadu_ps(pa), fv8));
                    _mm256_storeu_ps(pb, _mm256_mul_ps(_mm256_loadu_ps(pb), fv8));
                }
                i += 8;
            }
            if i + 4 <= end {
                // SAFETY: `i + 4 <= end <= n`.
                unsafe {
                    let pa = pa_base.add(i);
                    let pb = pb_base.add(i);
                    _mm_storeu_ps(pa, _mm_mul_ps(_mm_loadu_ps(pa), fv4));
                    _mm_storeu_ps(pb, _mm_mul_ps(_mm_loadu_ps(pb), fv4));
                }
                i += 4;
            }
            while i < end {
                // SAFETY: `i < end <= n`.
                unsafe {
                    *pa_base.add(i) *= factor;
                    *pb_base.add(i) *= factor;
                }
                i += 1;
            }
        }
    }
}

/// Sine windows for blocks of 128, 256 and 512 samples.
fn windows() -> &'static [Vec<f32>; 3] {
    static WINDOWS: OnceLock<[Vec<f32>; 3]> = OnceLock::new();
    WINDOWS.get_or_init(|| [sine_window(128), sine_window(256), sine_window(512)])
}

/// FFmpeg's `vector_fmul_window` in place: the first half of `block` holds
/// the previous block's tail, the second half the current block's head.
fn window_overlap(block: &mut [f32], window: &[f32]) {
    let len = block.len() / 2;
    #[cfg(target_arch = "x86_64")]
    if window.len() >= 2 * len {
        if len >= 16 && len.is_multiple_of(16) && std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F support, `len` is a positive multiple of 16,
            // `block.len() >= 2 * len`, and `window.len() >= 2 * len`.
            unsafe { window_overlap_avx512(block, window, len) };
            return;
        }
        if len >= 8 && len.is_multiple_of(8) && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime check confirmed AVX2 support, `len` is a positive multiple of 8,
            // `block.len() >= 2 * len`, and `window.len() >= 2 * len`.
            unsafe { window_overlap_avx2(block, window, len) };
            return;
        }
    }
    window_overlap_scalar(block, window, len);
}

fn window_overlap_scalar(block: &mut [f32], window: &[f32], len: usize) {
    for k in 0..len {
        let (i, j) = (k, 2 * len - 1 - k);
        let (s0, s1) = (block[i], block[j]);
        let (wi, wj) = (window[i], window[j]);
        block[i] = s0 * wj - s1 * wi;
        block[j] = s0 * wi + s1 * wj;
    }
}

/// IEEE-754 bit-exact AVX-512F 16-wide `window_overlap` (no FMA).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)] // AVX-512 intrinsics stabilized in 1.89; workspace toolchain is 1.98.1 with runtime CPUID dispatch.
unsafe fn window_overlap_avx512(block: &mut [f32], window: &[f32], len: usize) {
    use std::arch::x86_64::*;
    debug_assert!(2 * len <= block.len() && 2 * len <= window.len() && len.is_multiple_of(16));
    let rev = _mm512_setr_epi32(15, 14, 13, 12, 11, 10, 9, 8, 7, 6, 5, 4, 3, 2, 1, 0);
    let total = 2 * len;
    let mut k = 0usize;
    while k < len {
        let hi_off = total - 16 - k;
        // SAFETY: `k + 16 <= len` and `hi_off >= len`, so `[k..k+16]` and
        // `[hi_off..hi_off+16]` are disjoint and within `block` and `window`.
        unsafe {
            let s0 = _mm512_loadu_ps(block.as_ptr().add(k));
            let s1 = _mm512_permutexvar_ps(rev, _mm512_loadu_ps(block.as_ptr().add(hi_off)));
            let wi = _mm512_loadu_ps(window.as_ptr().add(k));
            let wj = _mm512_permutexvar_ps(rev, _mm512_loadu_ps(window.as_ptr().add(hi_off)));
            let out_i = _mm512_sub_ps(_mm512_mul_ps(s0, wj), _mm512_mul_ps(s1, wi));
            let out_j = _mm512_add_ps(_mm512_mul_ps(s0, wi), _mm512_mul_ps(s1, wj));
            let out_j_rev = _mm512_permutexvar_ps(rev, out_j);
            _mm512_storeu_ps(block.as_mut_ptr().add(k), out_i);
            _mm512_storeu_ps(block.as_mut_ptr().add(hi_off), out_j_rev);
        }
        k += 16;
    }
}

/// IEEE-754 bit-exact AVX2 8-wide `window_overlap` (no FMA).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn window_overlap_avx2(block: &mut [f32], window: &[f32], len: usize) {
    use std::arch::x86_64::*;
    debug_assert!(2 * len <= block.len() && 2 * len <= window.len());
    let mut k = 0usize;
    let total = 2 * len;
    while k < len {
        let hi_off = total - 8 - k;
        // SAFETY: `k + 8 <= len` and `hi_off >= len`, so `[k..k+8]` and
        // `[hi_off..hi_off+8]` are disjoint and within `block` and `window`.
        unsafe {
            let s0 = _mm256_loadu_ps(block.as_ptr().add(k));
            let s1_raw = _mm256_loadu_ps(block.as_ptr().add(hi_off));
            let s1_p = _mm256_permute_ps::<0x1B>(s1_raw);
            let s1 = _mm256_permute2f128_ps::<0x01>(s1_p, s1_p);
            let wi = _mm256_loadu_ps(window.as_ptr().add(k));
            let wj_raw = _mm256_loadu_ps(window.as_ptr().add(hi_off));
            let wj_p = _mm256_permute_ps::<0x1B>(wj_raw);
            let wj = _mm256_permute2f128_ps::<0x01>(wj_p, wj_p);
            let out_i = _mm256_sub_ps(_mm256_mul_ps(s0, wj), _mm256_mul_ps(s1, wi));
            let out_j = _mm256_add_ps(_mm256_mul_ps(s0, wi), _mm256_mul_ps(s1, wj));
            let out_j_p = _mm256_permute_ps::<0x1B>(out_j);
            let out_j_rev = _mm256_permute2f128_ps::<0x01>(out_j_p, out_j_p);
            _mm256_storeu_ps(block.as_mut_ptr().add(k), out_i);
            _mm256_storeu_ps(block.as_mut_ptr().add(hi_off), out_j_rev);
        }
        k += 8;
    }
}

#[cfg(test)]
#[inline]
fn scale_band_f32(src: &[f32], dst: &mut [f32], quant: f32) {
    let len = src.len().min(dst.len());
    #[cfg(target_arch = "x86_64")]
    if len >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: runtime check confirmed AVX2 and `len <= src.len().min(dst.len())`.
        unsafe { scale_band_f32_avx2(src, dst, len, quant) };
        return;
    }
    for i in 0..len {
        dst[i] = src[i] * quant;
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn scale_band_f32_avx2(src: &[f32], dst: &mut [f32], len: usize, quant: f32) {
    use std::arch::x86_64::*;
    let qv = _mm256_set1_ps(quant);
    let mut i = 0usize;
    while i + 8 <= len {
        // SAFETY: `i + 8 <= len <= src.len().min(dst.len())`.
        unsafe {
            let v = _mm256_loadu_ps(src.as_ptr().add(i));
            _mm256_storeu_ps(dst.as_mut_ptr().add(i), _mm256_mul_ps(v, qv));
        }
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len <= src.len().min(dst.len())`.
        unsafe { *dst.get_unchecked_mut(i) = *src.get_unchecked(i) * quant };
        i += 1;
    }
}

#[cfg(test)]
#[inline]
fn scale_band_inplace(data: &mut [f32], factor: f32) {
    let len = data.len();
    #[cfg(target_arch = "x86_64")]
    if len >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: runtime check confirmed AVX2 and `len == data.len()`.
        unsafe { scale_band_inplace_avx2(data, len, factor) };
        return;
    }
    for v in data {
        *v *= factor;
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn scale_band_inplace_avx2(data: &mut [f32], len: usize, factor: f32) {
    use std::arch::x86_64::*;
    let fv = _mm256_set1_ps(factor);
    let mut i = 0usize;
    while i + 8 <= len {
        // SAFETY: `i + 8 <= len == data.len()`.
        unsafe {
            let p = data.as_mut_ptr().add(i);
            _mm256_storeu_ps(p, _mm256_mul_ps(_mm256_loadu_ps(p), fv));
        }
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len == data.len()`.
        unsafe { *data.get_unchecked_mut(i) *= factor };
        i += 1;
    }
}

#[cfg(test)]
#[inline]
fn butterfly_channel_band(a: &mut [f32], b: &mut [f32]) {
    let len = a.len().min(b.len());
    #[cfg(target_arch = "x86_64")]
    if len >= 8 && std::arch::is_x86_feature_detected!("avx2") {
        // SAFETY: runtime check confirmed AVX2 and `len <= a.len().min(b.len())`.
        unsafe { butterfly_channel_band_avx2(a, b, len) };
        return;
    }
    for i in 0..len {
        let (l, r) = (a[i], b[i]);
        (a[i], b[i]) = (l - r, l + r);
    }
}

#[cfg(all(test, target_arch = "x86_64"))]
#[target_feature(enable = "avx2")]
unsafe fn butterfly_channel_band_avx2(a: &mut [f32], b: &mut [f32], len: usize) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 8 <= len {
        // SAFETY: `i + 8 <= len <= a.len().min(b.len())`, and `a` & `b` are disjoint `&mut` slices.
        unsafe {
            let pa = a.as_mut_ptr().add(i);
            let pb = b.as_mut_ptr().add(i);
            let l = _mm256_loadu_ps(pa);
            let r = _mm256_loadu_ps(pb);
            _mm256_storeu_ps(pa, _mm256_sub_ps(l, r));
            _mm256_storeu_ps(pb, _mm256_add_ps(l, r));
        }
        i += 8;
    }
    while i < len {
        // SAFETY: `i < len <= a.len().min(b.len())`.
        unsafe {
            let l = *a.get_unchecked(i);
            let r = *b.get_unchecked(i);
            *a.get_unchecked_mut(i) = l - r;
            *b.get_unchecked_mut(i) = l + r;
        }
        i += 1;
    }
}

/// Bit-exact AVX-512F conversion of 16 `f32` samples matching `to_i16(v)`:
/// `(v * 32768.0).round().clamp(-32768.0, 32767.0) as i16` (ties away from zero,
/// NaN -> 0, ±Inf -> ±max).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)] // AVX-512 intrinsics stabilized in 1.89; workspace toolchain is 1.98.1 with runtime CPUID dispatch.
#[inline]
unsafe fn f32x16_to_i32_exact_avx512(
    v: std::arch::x86_64::__m512,
) -> std::arch::x86_64::__m512i {
    use std::arch::x86_64::*;
    let scale = _mm512_set1_ps(32768.0);
    let sign_bit = _mm512_set1_epi32(i32::MIN);
    let half_down = _mm512_set1_epi32(0x3eff_ffff);
    let lo = _mm512_set1_ps(-32768.0);
    let hi = _mm512_set1_ps(32767.0);
    let s = _mm512_mul_ps(v, scale);
    let bias = _mm512_castsi512_ps(_mm512_or_si512(
        half_down,
        _mm512_and_si512(_mm512_castps_si512(s), sign_bit),
    ));
    let biased = _mm512_add_ps(s, bias);
    let clamped = _mm512_min_ps(_mm512_max_ps(biased, lo), hi);
    let ordered = _mm512_cmp_ps_mask::<_CMP_ORD_Q>(s, s);
    _mm512_maskz_cvttps_epi32(ordered, clamped)
}

/// Bit-exact AVX2 conversion of 8 `f32` samples matching `to_i16(v)`:
/// `(v * 32768.0).round().clamp(-32768.0, 32767.0) as i16` (ties away from zero,
/// NaN -> 0, ±Inf -> ±max).
#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
#[inline]
unsafe fn f32x8_to_i32_exact_avx2(v: std::arch::x86_64::__m256) -> std::arch::x86_64::__m256i {
    use std::arch::x86_64::*;
    let scale = _mm256_set1_ps(32768.0);
    let sign_bit = _mm256_set1_ps(-0.0);
    // Largest f32 strictly less than 0.5 (`0.5 - 2^-25`): adding copysign(half_down, s)
    // and truncating toward zero matches IEEE round-ties-away-from-zero bit-for-bit across
    // all f32 values within [-32768, 32767].
    let half_down = _mm256_set1_ps(f32::from_bits(0x3eff_ffff));
    let lo = _mm256_set1_ps(-32768.0);
    let hi = _mm256_set1_ps(32767.0);
    let s = _mm256_mul_ps(v, scale);
    let bias = _mm256_or_ps(half_down, _mm256_and_ps(s, sign_bit));
    let biased = _mm256_add_ps(s, bias);
    let clamped = _mm256_min_ps(_mm256_max_ps(biased, lo), hi);
    let ordered = _mm256_cmp_ps::<_CMP_ORD_Q>(s, s);
    _mm256_cvttps_epi32(_mm256_and_ps(clamped, ordered))
}

fn pcm_convert_mono(src: &[f32], dst: &mut [i16]) {
    let len = src.len().min(dst.len());
    #[cfg(target_arch = "x86_64")]
    {
        if len >= 16 && std::arch::is_x86_feature_detected!("avx512f") {
            // SAFETY: runtime check confirmed AVX-512F and `len <= src.len().min(dst.len())`.
            unsafe { pcm_convert_mono_avx512(src, dst, len) };
            return;
        }
        if len >= 16 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime check confirmed AVX2 and `len <= src.len().min(dst.len())`.
            unsafe { pcm_convert_mono_avx2(src, dst, len) };
            return;
        }
    }
    for i in 0..len {
        dst[i] = to_i16(src[i]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f")]
#[allow(clippy::incompatible_msrv)] // AVX-512 intrinsics stabilized in 1.89; workspace toolchain is 1.98.1 with runtime CPUID dispatch.
unsafe fn pcm_convert_mono_avx512(src: &[f32], dst: &mut [i16], len: usize) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= src.len().min(dst.len())`.
        unsafe {
            let a = f32x16_to_i32_exact_avx512(_mm512_loadu_ps(src.as_ptr().add(i)));
            _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), _mm512_cvtepi32_epi16(a));
        }
        i += 16;
    }
    while i < len {
        // SAFETY: `i < len <= src.len().min(dst.len())`.
        unsafe { *dst.get_unchecked_mut(i) = to_i16(*src.get_unchecked(i)) };
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pcm_convert_mono_avx2(src: &[f32], dst: &mut [i16], len: usize) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 16 <= len {
        // SAFETY: `i + 16 <= len <= src.len().min(dst.len())`.
        unsafe {
            let a = f32x8_to_i32_exact_avx2(_mm256_loadu_ps(src.as_ptr().add(i)));
            let b = f32x8_to_i32_exact_avx2(_mm256_loadu_ps(src.as_ptr().add(i + 8)));
            let packed = _mm256_permute4x64_epi64::<0xD8>(_mm256_packs_epi32(a, b));
            _mm256_storeu_si256(dst.as_mut_ptr().add(i).cast(), packed);
        }
        i += 16;
    }
    while i < len {
        // SAFETY: `i < len <= src.len().min(dst.len())`.
        unsafe { *dst.get_unchecked_mut(i) = to_i16(*src.get_unchecked(i)) };
        i += 1;
    }
}

fn pcm_convert_stereo(s0: &[f32], s1: &[f32], dst: &mut [i16]) {
    let frames = s0.len().min(s1.len()).min(dst.len() / 2);
    #[cfg(target_arch = "x86_64")]
    {
        if frames >= 16
            && std::arch::is_x86_feature_detected!("avx512f")
            && std::arch::is_x86_feature_detected!("avx512bw")
        {
            // SAFETY: runtime check confirmed AVX-512F + AVX-512BW and `frames` is within bounds.
            unsafe { pcm_convert_stereo_avx512(s0, s1, dst, frames) };
            return;
        }
        if frames >= 8 && std::arch::is_x86_feature_detected!("avx2") {
            // SAFETY: runtime check confirmed AVX2 and `frames <= s0.len().min(s1.len())`
            // with `2 * frames <= dst.len()`.
            unsafe { pcm_convert_stereo_avx2(s0, s1, dst, frames) };
            return;
        }
    }
    for i in 0..frames {
        dst[2 * i] = to_i16(s0[i]);
        dst[2 * i + 1] = to_i16(s1[i]);
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx512f,avx512bw")]
#[allow(clippy::incompatible_msrv)] // AVX-512 intrinsics stabilized in 1.89; workspace toolchain is 1.98.1 with runtime CPUID dispatch.
unsafe fn pcm_convert_stereo_avx512(s0: &[f32], s1: &[f32], dst: &mut [i16], frames: usize) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 16 <= frames {
        // SAFETY: `i + 16 <= frames`, so `s0[i..i+16]`, `s1[i..i+16]`, and `dst[2*i..2*i+32]` are valid.
        unsafe {
            let l = f32x16_to_i32_exact_avx512(_mm512_loadu_ps(s0.as_ptr().add(i)));
            let r = f32x16_to_i32_exact_avx512(_mm512_loadu_ps(s1.as_ptr().add(i)));
            let lo = _mm512_unpacklo_epi32(l, r);
            let hi = _mm512_unpackhi_epi32(l, r);
            _mm512_storeu_si512(dst.as_mut_ptr().add(2 * i).cast(), _mm512_packs_epi32(lo, hi));
        }
        i += 16;
    }
    while i < frames {
        // SAFETY: `i < frames` and `2 * i + 1 < dst.len()`.
        unsafe {
            *dst.get_unchecked_mut(2 * i) = to_i16(*s0.get_unchecked(i));
            *dst.get_unchecked_mut(2 * i + 1) = to_i16(*s1.get_unchecked(i));
        }
        i += 1;
    }
}

#[cfg(target_arch = "x86_64")]
#[target_feature(enable = "avx2")]
unsafe fn pcm_convert_stereo_avx2(s0: &[f32], s1: &[f32], dst: &mut [i16], frames: usize) {
    use std::arch::x86_64::*;
    let mut i = 0usize;
    while i + 8 <= frames {
        // SAFETY: `i + 8 <= frames`, so `s0[i..i+8]`, `s1[i..i+8]`, and `dst[2*i..2*i+16]` are valid.
        unsafe {
            let l = f32x8_to_i32_exact_avx2(_mm256_loadu_ps(s0.as_ptr().add(i)));
            let r = f32x8_to_i32_exact_avx2(_mm256_loadu_ps(s1.as_ptr().add(i)));
            let lo = _mm256_unpacklo_epi32(l, r);
            let hi = _mm256_unpackhi_epi32(l, r);
            let interleaved = _mm256_packs_epi32(lo, hi);
            _mm256_storeu_si256(dst.as_mut_ptr().add(2 * i).cast(), interleaved);
        }
        i += 8;
    }
    while i < frames {
        // SAFETY: `i < frames` and `2 * i + 1 < dst.len()`.
        unsafe {
            *dst.get_unchecked_mut(2 * i) = to_i16(*s0.get_unchecked(i));
            *dst.get_unchecked_mut(2 * i + 1) = to_i16(*s1.get_unchecked(i));
        }
        i += 1;
    }
}

fn to_i16(v: f32) -> i16 {
    (v * 32768.0).round().clamp(-32768.0, 32767.0) as i16
}

#[cfg(test)]
#[path = "../tests/unit/xma.rs"]
mod tests;
