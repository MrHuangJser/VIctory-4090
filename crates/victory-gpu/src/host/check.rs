//! GPU-side shadow sync & compare subsystem (`CardShared`, `CardWork`,
//! `CARD_COMPARE*` compute shaders, `victory-check` worker, `card_take`,
//! `card_record`, `prepare_card_check`) extracted from `host.rs`.

use std::sync::atomic::Ordering;
use std::sync::{Mutex, OnceLock};

use windows::core::Interface;

use super::*;

pub(super) struct CardShared {
    pub(super) root: ID3D12RootSignature,
    pub(super) pso: ID3D12PipelineState,
    /// Batched piece-table variant ([`CARD_COMPARE_BATCH`]): collapses many
    /// scattered spans of one copy into a single dispatch.
    pub(super) batch_root: ID3D12RootSignature,
    pub(super) batch_pso: ID3D12PipelineState,
    /// 12-slot multi-buffer SM 6.0 variant ([`CARD_COMPARE_MULTI_SM6`]):
    /// collapses up to 12 distinct `(shadow, before)` buffers into a single
    /// compute dispatch so small per-shadow dispatches run in parallel across
    /// all GPU SMs instead of draining serially.
    pub(super) multi: Option<(ID3D12RootSignature, ID3D12PipelineState)>,
    /// Persistent upload ring of `[piece, out_at_bytes]` job entries read by
    /// [`CARD_COMPARE_BATCH`] for `card_sync` (buffer, mapping, bytes). A plan
    /// writes only the entries it took ([`take_card_jobs`]).
    pub(super) jobs: (ID3D12Resource, usize, u64),
    /// Dedicated upload ring of `[piece, out_at_bytes]` job entries for
    /// `card_check`, allowing `victory-check` to record post-submission compare
    /// lists in parallel with `send::take` and `card_sync`.
    pub(super) check_jobs: (ID3D12Resource, usize, u64),
    /// One dword per piece compared, odd where the piece differs: PC
    /// memory, mapped (buffer, mapping, bytes).
    pub(super) differs: (ID3D12Resource, usize, u64),
    /// Device-local VRAM buffer written by `CARD_COMPARE` and copied to
    /// `differs` in one coalesced DMA transfer (no scattered 4B PCIe writes).
    pub(super) differs_vram: ID3D12Resource,
}

// SAFETY: D3D12 objects (free-threaded) and persistent readback mapping,
// published once via `OnceLock` and read-only afterward.
unsafe impl Send for CardShared {}
unsafe impl Sync for CardShared {}

pub(super) static CARD_SHARED: OnceLock<CardShared> = OnceLock::new();

/// What the host keeps for copies in the card's own memory
/// ([`crate::shadow::cards`]): three lists of ours and the compare.
pub(super) struct CardWork {
    /// Before a submission's lists: what changed on the copies' CPU side
    /// goes to their card side. Those not in use: a plan takes one and
    /// gives it back when its submission has run (`Host::card_done`), so
    /// that submissions sent ahead ([`late`]) each have their own.
    pub(super) sync: Vec<Prelude>,
    /// After them, in the same submission: the compare of the declared
    /// ranges with their bytes from before. As `sync`.
    pub(super) check: Vec<Prelude>,
    /// After it ran: the pieces that differ come down.
    pub(super) fetch: Prelude,
    /// Entries of [`CardShared::jobs`] taken by plans still in flight
    /// ([`take_card_jobs`]).
    pub(super) jobs_taken: u32,
    /// Entries of [`CardShared::check_jobs`] taken by plans still in flight.
    pub(super) check_jobs_taken: u32,
    /// Where the pieces that differ are fetched to: PC memory, mapped.
    pub(super) fetched: Option<(ID3D12Resource, usize, u64)>,
    /// Last time this capacity was needed, not merely read from.
    pub(super) fetched_large_at: u64,
    /// The dwords of `differs` taken by plans whose results were not read
    /// yet.
    pub(super) taken: u32,
    /// Plans made and not done with (`Host::card_done`).
    pub(super) out: u32,
}

// SAFETY: D3D12 objects (free-threaded) and persistent mappings, guarded by
// `CARD_WORK`.
unsafe impl Send for CardWork {}

pub(super) static CARD_WORK: Mutex<Option<CardWork>> = Mutex::new(None);

/// Takes `n` entries of [`CardShared::jobs`] for the plan being made, or
/// `None` when fewer are left. The first a plan takes counts it as out
/// (`counted`, which the plan's compare then does not count again), so
/// that `Host::card_done` of another plan does not start the entries again
/// under it: the lock is not held while a plan records its lists.
pub(super) fn take_card_jobs(n: u32, cap: u32, counted: &mut bool) -> Option<u32> {
    let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
    let work = work.as_mut()?;
    if n > cap.saturating_sub(work.jobs_taken) {
        return None;
    }
    if !*counted {
        work.out += 1;
        *counted = true;
    }
    let first = work.jobs_taken;
    work.jobs_taken += n;
    Some(first)
}

/// The compare of a declared range of a copy in the card's memory with
/// its bytes from before, one group per 64 KiB piece (cut at multiples of
/// 64 KiB of title memory, as `Shadow::card_piece` cuts them): `differs`
/// gets a dword per piece, odd where a byte differs. The offsets are widened
/// to 16 bytes; buffers are multiples of 64 KiB, and a piece flagged for a
/// byte just outside the range costs a fetch that finds nothing.
///
/// A piece's 64 threads walk it side by side, each every 64th 16 bytes, and
/// one of them hashes their 64 hashes: 64 steps after one another. One thread
/// walked the piece before, 4,096 steps; the passes took 24.8 ms of a frame's
/// 82 on the card (capture replay1, 405 of them), most of it waiting for
/// those steps.
pub(crate) const CARD_COMPARE: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0), UAV(u1)"
cbuffer Span : register(b0) {
    uint first;    // the first piece
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint pieces;
    uint out_at;   // the first piece's dword in `differs`, in bytes
    uint compare;  // 0: the hashes are stored; else compared with those stored (2: and then stored)
};
ByteAddressBuffer now : register(t0);
// 16 bytes per piece of the copy: the hash of its bytes when they were
// last sent up (or hashed whole, the first time).
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[256];
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint piece = first + id.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    // Eight loads at once across 256 threads (32 KiB per step -> 2 iterations per 64 KiB piece).
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint s = 128u; s > 0u; s >>= 1u) {
        if (thread < s) {
            uint4 o = parts[thread + s];
            h = (h ^ o) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            h = h.yzwx ^ (h >> 15);
            parts[thread] = h;
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        // The flag, and above it 31 bits of the hash (`torn`).
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at + id.x * 4u, (folded << 1u) | (changed ? 1u : 0u));
        // With the copy-back on its own thread: the next compare of the
        // piece finds what is written from here on; skip rewriting unchanged
        // hashes (>95% of pieces) to cut VRAM write traffic.
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// The hash [`CARD_COMPARE`] gives of a piece with its flag.
#[cfg(test)]
pub(crate) fn piece_hash(bytes: &[u8]) -> u32 {
    torn::hash(bytes)
}

/// One pass of [`CARD_COMPARE`] over a span's pieces, into `differs` from
/// dword `at` on (`mode` as the shader's `compare`): a group per piece, in
/// parts a dispatch can hold.
///
/// # Safety
/// The list is open with the compare's root signature, pipeline and buffers
/// set, and the pieces lie in the buffer.
pub(super) unsafe fn card_pass(list: &ID3D12GraphicsCommandList, span: &crate::shadow::CardSpan, size: u32, at: u32, mode: u32) {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0;
    while done < span.pieces {
        let n = (span.pieces - done).min(MOST);
        let constants = [span.first + done, span.skew, size, n, (at + done) * 4, mode];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 6, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
    }
}

/// Batched piece-table variant of [`CARD_COMPARE`]: instead of one `Dispatch`
/// per contiguous piece span, one dispatch processes an arbitrary list of
/// `(piece, out_at_bytes)` jobs for a `(copy, hashes, mode)` group. Produces
/// bit-identical hashes and `differs` dwords to [`CARD_COMPARE`].
pub(crate) const CARD_COMPARE_BATCH: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Batch : register(b0) {
    uint skew;     // where the copy starts in its piece 0
    uint size;     // the copy's buffer, in bytes (a multiple of 64 KiB)
    uint job_base; // byte offset of the first uint2(piece, out_at_bytes) job in `jobs`
    uint compare;  // 0: store hashes; 1: compare; 2: compare and store
};
ByteAddressBuffer now : register(t0);
ByteAddressBuffer jobs : register(t1);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[256];
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint2 job = jobs.Load2(job_base + id.x * 8u);
    uint piece = job.x;
    uint out_at = job.y;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = (h ^ v0) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v1) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v2) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v3) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v4) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v5) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v6) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
        h = (h ^ v7) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = (h ^ now.Load4(at)) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
        h = h.yzwx ^ (h >> 15);
    }
    parts[thread] = h;
    GroupMemoryBarrierWithGroupSync();
    [unroll]
    for (uint s = 128u; s > 0u; s >>= 1u) {
        if (thread < s) {
            uint4 o = parts[thread + s];
            h = (h ^ o) * uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
            h = h.yzwx ^ (h >> 15);
            parts[thread] = h;
        }
        GroupMemoryBarrierWithGroupSync();
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at, (folded << 1u) | (changed ? 1u : 0u));
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// SM 6.0 wave-shuffle variant of [`CARD_COMPARE`]: halves `groupshared` from
/// 4 KiB to 2 KiB (`parts[128]`) and cuts threadgroup barriers from 9 to 3 by
/// reducing the final 32 lanes inside Wave 0 via register-only `WaveReadLaneAt`
/// (`WaveGetLaneCount() >= 32`, falling back to `parts` on narrower waves).
/// Produces bit-identical hashes and `differs` dwords to [`CARD_COMPARE`] and
/// [`torn::hash`].
pub(crate) const CARD_COMPARE_SM6: &str = r#"
#define RS "RootConstants(num32BitConstants=6, b0), SRV(t0), UAV(u0), UAV(u1)"
cbuffer Span : register(b0) {
    uint first;
    uint skew;
    uint size;
    uint pieces;
    uint out_at;
    uint compare;
};
ByteAddressBuffer now : register(t0);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[128];
static const uint4 K_MUL = uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
uint4 mix_hash(uint4 h, uint4 v) {
    h = (h ^ v) * K_MUL;
    return h.yzwx ^ (h >> 15);
}
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint piece = first + id.x;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = mix_hash(h, v0);
        h = mix_hash(h, v1);
        h = mix_hash(h, v2);
        h = mix_hash(h, v3);
        h = mix_hash(h, v4);
        h = mix_hash(h, v5);
        h = mix_hash(h, v6);
        h = mix_hash(h, v7);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = mix_hash(h, now.Load4(at));
    }
    if (thread >= 128u) parts[thread - 128u] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread < 128u) {
        h = mix_hash(h, parts[thread]);
        if (thread >= 64u) parts[thread] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 64u) {
        h = mix_hash(h, parts[thread + 64u]);
        if (thread >= 32u) parts[thread - 32u] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 32u) {
        h = mix_hash(h, parts[thread]);
        if (WaveGetLaneCount() >= 32u) {
            [unroll]
            for (uint s = 16u; s > 0u; s >>= 1u) {
                uint4 o = WaveReadLaneAt(h, (thread + s) & 31u);
                h = mix_hash(h, o);
            }
        }
    }
    if (WaveGetLaneCount() < 32u) {
        GroupMemoryBarrierWithGroupSync();
        if (thread < 32u) parts[thread] = h;
        GroupMemoryBarrierWithGroupSync();
        [unroll]
        for (uint s = 16u; s > 0u; s >>= 1u) {
            if (thread < s) {
                h = mix_hash(h, parts[thread + s]);
                parts[thread] = h;
            }
            GroupMemoryBarrierWithGroupSync();
        }
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at + id.x * 4u, (folded << 1u) | (changed ? 1u : 0u));
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// SM 6.0 wave-shuffle variant of [`CARD_COMPARE_BATCH`]: bit-identical to
/// [`CARD_COMPARE_BATCH`] and [`torn::hash`] with half the `groupshared` memory
/// and 3 barriers instead of 9.
pub(crate) const CARD_COMPARE_BATCH_SM6: &str = r#"
#define RS "RootConstants(num32BitConstants=4, b0), SRV(t0), SRV(t1), UAV(u0), UAV(u1)"
cbuffer Batch : register(b0) {
    uint skew;
    uint size;
    uint job_base;
    uint compare;
};
ByteAddressBuffer now : register(t0);
ByteAddressBuffer jobs : register(t1);
RWByteAddressBuffer hashes : register(u0);
RWByteAddressBuffer differs : register(u1);
groupshared uint4 parts[128];
static const uint4 K_MUL = uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
uint4 mix_hash(uint4 h, uint4 v) {
    h = (h ^ v) * K_MUL;
    return h.yzwx ^ (h >> 15);
}
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint2 job = jobs.Load2(job_base + id.x * 8u);
    uint piece = job.x;
    uint out_at = job.y;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    [loop]
    for (; at + 28672u < hi; at += 32768u) {
        uint4 v0 = now.Load4(at + 0u);
        uint4 v1 = now.Load4(at + 4096u);
        uint4 v2 = now.Load4(at + 8192u);
        uint4 v3 = now.Load4(at + 12288u);
        uint4 v4 = now.Load4(at + 16384u);
        uint4 v5 = now.Load4(at + 20480u);
        uint4 v6 = now.Load4(at + 24576u);
        uint4 v7 = now.Load4(at + 28672u);
        h = mix_hash(h, v0);
        h = mix_hash(h, v1);
        h = mix_hash(h, v2);
        h = mix_hash(h, v3);
        h = mix_hash(h, v4);
        h = mix_hash(h, v5);
        h = mix_hash(h, v6);
        h = mix_hash(h, v7);
    }
    [loop]
    for (; at < hi; at += 4096u) {
        h = mix_hash(h, now.Load4(at));
    }
    if (thread >= 128u) parts[thread - 128u] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread < 128u) {
        h = mix_hash(h, parts[thread]);
        if (thread >= 64u) parts[thread] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 64u) {
        h = mix_hash(h, parts[thread + 64u]);
        if (thread >= 32u) parts[thread - 32u] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 32u) {
        h = mix_hash(h, parts[thread]);
        if (WaveGetLaneCount() >= 32u) {
            [unroll]
            for (uint s = 16u; s > 0u; s >>= 1u) {
                uint4 o = WaveReadLaneAt(h, (thread + s) & 31u);
                h = mix_hash(h, o);
            }
        }
    }
    if (WaveGetLaneCount() < 32u) {
        GroupMemoryBarrierWithGroupSync();
        if (thread < 32u) parts[thread] = h;
        GroupMemoryBarrierWithGroupSync();
        [unroll]
        for (uint s = 16u; s > 0u; s >>= 1u) {
            if (thread < s) {
                h = mix_hash(h, parts[thread + s]);
                parts[thread] = h;
            }
            GroupMemoryBarrierWithGroupSync();
        }
    }
    if (thread != 0u) return;
    if (compare != 0u) {
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u);
        bool changed = any(h != hashes.Load4(piece * 16u));
        differs.Store(out_at, (folded << 1u) | (changed ? 1u : 0u));
        if (compare == 2u && changed) hashes.Store4(piece * 16u, h);
    } else {
        hashes.Store4(piece * 16u, h);
    }
}
"#;

/// Maximum distinct `(shadow, before)` buffer pairs dispatched in one
/// [`CARD_COMPARE_MULTI_SM6`] pass (1 root constant + 13 SRVs + 13 UAVs =
/// 53 / 64 root-signature dwords, zero descriptor heap needed).
pub(crate) const CARD_MULTI_SLOTS: usize = 12;

/// Whether multi-buffer 12-slot SM 6.0 card hashing/comparison is enabled
/// (`VICTORY_CARD_COMPARE_MULTI=0` disables; on by default).
pub(super) fn card_compare_multi() -> bool {
    crate::toggled!("VICTORY_CARD_COMPARE_MULTI")
}

/// 12-slot multi-buffer SM 6.0 wave-shuffle variant of [`CARD_COMPARE_BATCH_SM6`]:
/// executes scattered 64 KiB piece hashes/compares across up to 12 distinct
/// `(now, hashes)` buffer pairs in a single `Dispatch`, eliminating GPU wave
/// drain stalls between tiny per-shadow dispatches while remaining bit-identical
/// to [`CARD_COMPARE`] and [`torn::hash`].
pub(crate) const CARD_COMPARE_MULTI_SM6: &str = r#"
#define RS "RootConstants(num32BitConstants=1, b0), SRV(t12), UAV(u12), SRV(t0), SRV(t1), SRV(t2), SRV(t3), SRV(t4), SRV(t5), SRV(t6), SRV(t7), SRV(t8), SRV(t9), SRV(t10), SRV(t11), UAV(u0), UAV(u1), UAV(u2), UAV(u3), UAV(u4), UAV(u5), UAV(u6), UAV(u7), UAV(u8), UAV(u9), UAV(u10), UAV(u11)"
cbuffer Multi : register(b0) {
    uint job_base;
};
ByteAddressBuffer jobs : register(t12);
RWByteAddressBuffer differs : register(u12);
ByteAddressBuffer now0 : register(t0);
ByteAddressBuffer now1 : register(t1);
ByteAddressBuffer now2 : register(t2);
ByteAddressBuffer now3 : register(t3);
ByteAddressBuffer now4 : register(t4);
ByteAddressBuffer now5 : register(t5);
ByteAddressBuffer now6 : register(t6);
ByteAddressBuffer now7 : register(t7);
ByteAddressBuffer now8 : register(t8);
ByteAddressBuffer now9 : register(t9);
ByteAddressBuffer now10 : register(t10);
ByteAddressBuffer now11 : register(t11);
RWByteAddressBuffer hashes0 : register(u0);
RWByteAddressBuffer hashes1 : register(u1);
RWByteAddressBuffer hashes2 : register(u2);
RWByteAddressBuffer hashes3 : register(u3);
RWByteAddressBuffer hashes4 : register(u4);
RWByteAddressBuffer hashes5 : register(u5);
RWByteAddressBuffer hashes6 : register(u6);
RWByteAddressBuffer hashes7 : register(u7);
RWByteAddressBuffer hashes8 : register(u8);
RWByteAddressBuffer hashes9 : register(u9);
RWByteAddressBuffer hashes10 : register(u10);
RWByteAddressBuffer hashes11 : register(u11);
groupshared uint4 parts[128];
static const uint4 K_MUL = uint4(0x01000193u, 0x9E3779B1u, 0x85EBCA77u, 0xC2B2AE3Du);
uint4 mix_hash(uint4 h, uint4 v) {
    h = (h ^ v) * K_MUL;
    return h.yzwx ^ (h >> 15);
}
#define LOAD_PIECE(NOW) \
    [loop] \
    for (; at + 28672u < hi; at += 32768u) { \
        uint4 v0 = NOW.Load4(at + 0u); \
        uint4 v1 = NOW.Load4(at + 4096u); \
        uint4 v2 = NOW.Load4(at + 8192u); \
        uint4 v3 = NOW.Load4(at + 12288u); \
        uint4 v4 = NOW.Load4(at + 16384u); \
        uint4 v5 = NOW.Load4(at + 20480u); \
        uint4 v6 = NOW.Load4(at + 24576u); \
        uint4 v7 = NOW.Load4(at + 28672u); \
        h = mix_hash(h, v0); \
        h = mix_hash(h, v1); \
        h = mix_hash(h, v2); \
        h = mix_hash(h, v3); \
        h = mix_hash(h, v4); \
        h = mix_hash(h, v5); \
        h = mix_hash(h, v6); \
        h = mix_hash(h, v7); \
    } \
    [loop] \
    for (; at < hi; at += 4096u) { \
        h = mix_hash(h, NOW.Load4(at)); \
    }
#define FINISH_PIECE(HASHES) \
    if (compare != 0u) { \
        uint folded = h.x ^ (h.y * 3u) ^ (h.z * 5u) ^ (h.w * 7u); \
        bool changed = any(h != HASHES.Load4(piece * 16u)); \
        differs.Store(out_at, (folded << 1u) | (changed ? 1u : 0u)); \
        if (compare == 2u && changed) HASHES.Store4(piece * 16u, h); \
    } else { \
        HASHES.Store4(piece * 16u, h); \
    }
[RootSignature(RS)]
[numthreads(256, 1, 1)]
void main(uint3 id : SV_GroupID, uint thread : SV_GroupIndex) {
    uint4 job = jobs.Load4(job_base + id.x * 16u);
    uint piece = job.x;
    uint out_at = job.y;
    uint size = job.z;
    uint meta = job.w;
    uint slot = meta & 15u;
    uint compare = (meta >> 4u) & 3u;
    uint skew = meta >> 8u;
    uint lo = piece * 65536u;
    lo = lo > skew ? lo - skew : 0u;
    uint hi = min((piece + 1u) * 65536u - skew, size);
    lo = lo & ~15u;
    hi = (hi + 15u) & ~15u;
    uint4 h = uint4(0x9E3779B9u, 0x85EBCA6Bu, 0xC2B2AE35u, 0x27D4EB2Fu) + thread;
    uint at = lo + thread * 16u;
    switch (slot) {
        case 0u: { LOAD_PIECE(now0) } break;
        case 1u: { LOAD_PIECE(now1) } break;
        case 2u: { LOAD_PIECE(now2) } break;
        case 3u: { LOAD_PIECE(now3) } break;
        case 4u: { LOAD_PIECE(now4) } break;
        case 5u: { LOAD_PIECE(now5) } break;
        case 6u: { LOAD_PIECE(now6) } break;
        case 7u: { LOAD_PIECE(now7) } break;
        case 8u: { LOAD_PIECE(now8) } break;
        case 9u: { LOAD_PIECE(now9) } break;
        case 10u: { LOAD_PIECE(now10) } break;
        default: { LOAD_PIECE(now11) } break;
    }
    if (thread >= 128u) parts[thread - 128u] = h;
    GroupMemoryBarrierWithGroupSync();
    if (thread < 128u) {
        h = mix_hash(h, parts[thread]);
        if (thread >= 64u) parts[thread] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 64u) {
        h = mix_hash(h, parts[thread + 64u]);
        if (thread >= 32u) parts[thread - 32u] = h;
    }
    GroupMemoryBarrierWithGroupSync();
    if (thread < 32u) {
        h = mix_hash(h, parts[thread]);
        if (WaveGetLaneCount() >= 32u) {
            [unroll]
            for (uint s = 16u; s > 0u; s >>= 1u) {
                uint4 o = WaveReadLaneAt(h, (thread + s) & 31u);
                h = mix_hash(h, o);
            }
        }
    }
    if (WaveGetLaneCount() < 32u) {
        GroupMemoryBarrierWithGroupSync();
        if (thread < 32u) parts[thread] = h;
        GroupMemoryBarrierWithGroupSync();
        [unroll]
        for (uint s = 16u; s > 0u; s >>= 1u) {
            if (thread < s) {
                h = mix_hash(h, parts[thread + s]);
                parts[thread] = h;
            }
            GroupMemoryBarrierWithGroupSync();
        }
    }
    if (thread != 0u) return;
    switch (slot) {
        case 0u: { FINISH_PIECE(hashes0) } break;
        case 1u: { FINISH_PIECE(hashes1) } break;
        case 2u: { FINISH_PIECE(hashes2) } break;
        case 3u: { FINISH_PIECE(hashes3) } break;
        case 4u: { FINISH_PIECE(hashes4) } break;
        case 5u: { FINISH_PIECE(hashes5) } break;
        case 6u: { FINISH_PIECE(hashes6) } break;
        case 7u: { FINISH_PIECE(hashes7) } break;
        case 8u: { FINISH_PIECE(hashes8) } break;
        case 9u: { FINISH_PIECE(hashes9) } break;
        case 10u: { FINISH_PIECE(hashes10) } break;
        default: { FINISH_PIECE(hashes11) } break;
    }
}
"#;

/// Dispatches `count` pre-written 16-byte `[piece, out_at_bytes, size, meta]`
/// entries starting at 8-byte slot `first_slot` via [`CARD_COMPARE_MULTI_SM6`].
///
/// # Safety
/// The list is open with `multi` root/PSO, `jobs`, `differs`, and all 12
/// `(now, hashes)` root descriptors bound, and all job entries lie within
/// `jobs`, `now*`, `hashes*`, and `differs`.
unsafe fn card_multi_pass(
    list: &ID3D12GraphicsCommandList,
    first_slot: u32,
    count: u32,
) -> u64 {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0u32;
    let mut dispatches = 0u64;
    while done < count {
        let n = (count - done).min(MOST);
        let job_base = (first_slot + done * 2) * 8;
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 1, (&job_base as *const u32).cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
        dispatches += 1;
    }
    dispatches
}

/// Dispatches `count` pre-written `[piece, out_at_bytes]` entries starting at
/// job index `first_job` via [`CARD_COMPARE_BATCH`]. Returns the number of
/// `Dispatch` calls emitted.
///
/// # Safety
/// The list is open with `batch_root`, `batch_pso`, `now`, `jobs`, `hashes`,
/// and `differs` bound, and all job entries lie within `now`, `hashes`, and
/// `differs`.
unsafe fn card_batch_pass(
    list: &ID3D12GraphicsCommandList,
    skew: u32,
    size: u32,
    first_job: u32,
    count: u32,
    mode: u32,
) -> u64 {
    const MOST: u32 = D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION;
    let mut done = 0u32;
    let mut dispatches = 0u64;
    while done < count {
        let n = (count - done).min(MOST);
        let constants = [skew, size, (first_job + done) * 8, mode];
        // SAFETY: the caller's.
        unsafe {
            list.SetComputeRoot32BitConstants(0, 4, constants.as_ptr().cast(), 0);
            list.Dispatch(n, 1, 1);
        }
        done += n;
        dispatches += 1;
    }
    dispatches
}

/// Whether the pieces hashed again after ranges were sent up to a copy in
/// the card's memory are hashed in runs of pieces that touch, each piece
/// once (`VICTORY_CARD_REHASH_RUNS=1`; off by default), and not in a pass
/// per range sent up.
///
/// These passes are ours, they run on the card before every submission's
/// lists: a pass takes the time of one piece however few its pieces are.
/// Run 102 sent up 514 ranges a frame: 514 such passes. The same pieces are hashed either way;
/// a piece hashed when it need not be, or not hashed when it should, costs
/// a fetch that finds nothing and loses no shader write.
pub(super) fn rehash_runs() -> bool {
    crate::prod_default!("VICTORY_CARD_REHASH_RUNS")
}

/// Since the last frame-rate line, of our own passes over copies in the
/// card's memory: hash passes after ranges were sent up, the pieces they
/// hashed, and compare passes after the lists.
pub(super) static CARD_PASSES: [std::sync::atomic::AtomicU64; 3] = [const { std::sync::atomic::AtomicU64::new(0) }; 3];

/// One declared range of a copy in the card's memory, in a submission.
pub(super) struct CardRange {
    pub(super) shadow: std::sync::Arc<crate::shadow::Shadow>,
    /// As declared (title addresses), for the statistics.
    pub(super) declared: (usize, usize),
    pub(super) span: crate::shadow::CardSpan,
    /// Its first piece's dword in the compare's results.
    pub(super) at: u32,
    /// Whether the card compares it; else every piece is fetched.
    pub(super) compared: bool,
    /// Looked at by `crate::picked`, and not declared: what is found changed
    /// there was written through a view nobody declared. Not landed.
    pub(super) picked: bool,
}

impl CardPlan {
    /// `crate::picked` is told where what it looked at changed, by the
    /// compare's results.
    pub(super) fn picked_found(&self, differs: &[u32]) {
        for r in self.ranges.iter().filter(|r| r.picked) {
            let changed = (0..r.span.pieces).find(|p| differs.get((r.at + p) as usize).is_some_and(|&d| torn::flagged(d)));
            if let Some(p) = changed {
                crate::picked::found(&r.shadow, r.shadow.card_piece(&r.span, p).0);
            }
        }
    }
}

/// Whether `card_sync`, title lists, and `card_check` are coalesced into a
/// single `ExecuteCommandLists` call under Pure Enhanced Barriers
/// (`VICTORY_COALESCE_CARD_EXEC`, default on via `toggled!`).
///
/// Nsight Systems `nsys01` measured 63.2 `ExecuteCommandLists`/frame with 8 of
/// the top 12 GPU idle gaps (2.16–5.82 ms) and 3.40 ms/f of micro-gaps sitting
/// on split `card_sync` / `card_check` submission boundaries.
pub(super) fn coalesce_card_exec() -> bool {
    crate::toggled!("VICTORY_COALESCE_CARD_EXEC")
}

/// What a submission does for copies in the card's memory.
pub(super) struct CardPlan {
    pub(super) ranges: Vec<CardRange>,
    /// Optional deferred `card_sync` list prepended to `send_published`'s
    /// submission batch so `[card_sync, cross_copy, title_lists..., card_check]`
    /// run in a single `ExecuteCommandLists` under Pure Enhanced Barriers.
    pub(super) sync: Option<ID3D12CommandList>,
    /// Detached `cardmeter` batch for a non-deferred `card_sync` that already
    /// executed onto `self.queue` in `card_record`, awaiting the outer
    /// submission's `Signal` (`P1-01b`).
    pub(super) sync_meter: Option<crate::cardmeter::PendingSubmit>,
    /// Standalone WBI list sequence of `sync`, if `VICTORY_WBI_TRACE=1`.
    #[cfg(feature = "diagnostics")]
    pub(super) sync_wbi: u32,
    /// The compare, run after the submission's lists.
    pub(super) check: Option<ID3D12CommandList>,
    /// Whether `check` was recorded on a `D3D12_COMMAND_LIST_TYPE_COMPUTE`
    /// allocator/list (`VICTORY_ASYNC_COMPUTE=1`), so `card_done` returns it to
    /// `COMPUTE_PRELUDES` rather than the `DIRECT` `CARD_WORK.check` pool.
    pub(super) check_is_compute: bool,
    /// Standalone WBI list sequence of `check`, if `VICTORY_WBI_TRACE=1`.
    #[cfg(feature = "diagnostics")]
    pub(super) check_wbi: u32,
    /// The copies whose card side was brought up to date, alive until the
    /// submission has run.
    pub(super) _synced: Vec<std::sync::Arc<crate::shadow::Shadow>>,
    /// The lists of ours the plan recorded (whether the compare, the
    /// list), given back by `Host::card_done`.
    pub(super) lists: Vec<(bool, Prelude)>,
    /// With [`relay`]: the number of the send to copies in the card's memory
    /// that the submission ran behind ([`QUEUE_ORDER`]).
    pub(super) sent_as: u64,
    /// With [`upcheck`]: the look at what it sent up.
    pub(super) looks: Option<upcheck::Looks>,
    /// With [`send`]: the memory its sends come from.
    pub(super) sends: Option<send::Memory>,
    /// Per-shadow backups held until the GPU finishes a submission whose packed upload failed.
    pub(super) _fallback_uploads: Vec<ID3D12Resource>,
}

#[derive(PartialEq, Eq)]
pub(super) struct CheckBatchKey {
    pub(super) buf_gpu: u64,
    pub(super) before_gpu: u64,
    pub(super) skew: u32,
    pub(super) size: u32,
    pub(super) mode: u32,
}

pub(super) struct CheckEntry {
    pub(super) buf_gpu: u64,
    pub(super) before_gpu: u64,
    pub(super) span: crate::shadow::CardSpan,
    pub(super) hash_size: u32,
    pub(super) at: u32,
    pub(super) mode: u32,
}

// SAFETY: `ID3D12Resource` is free-threaded COM.
unsafe impl Send for CheckEntry {}

pub(super) struct CheckJob {
    pub(super) check: Prelude,
    pub(super) entries: Vec<CheckEntry>,
    pub(super) groups: Vec<(CheckBatchKey, Option<(u32, u32)>, Vec<usize>)>,
    /// Reserved start 8-byte slot in `shared.check_jobs` when dispatching all
    /// `entries` through 12-slot [`CARD_COMPARE_MULTI_SM6`].
    pub(super) multi_first_slot: Option<u32>,
    /// Deduplicated `(shadow.buffer, before_buffer)` pairs for targeted Enhanced
    /// buffer barriers (`None` when > 32 unique buffers -> scoped global fallback).
    pub(super) barrier_bufs: Option<(Vec<ID3D12Resource>, Vec<ID3D12Resource>)>,
    pub(super) at_start: u32,
    pub(super) at_end: u32,
    pub(super) range_count: usize,
    pub(super) is_compute: bool,
}

// SAFETY: `Prelude` and `CheckEntry` hold free-threaded COM objects uniquely owned by this job.
unsafe impl Send for CheckJob {}

pub(super) struct CheckDone {
    pub(super) recorded: windows::core::Result<ID3D12CommandList>,
    pub(super) check: Prelude,
    #[cfg(feature = "diagnostics")]
    pub(super) check_wbi: u32,
}

// SAFETY: D3D12 COM objects are free-threaded and uniquely owned.
unsafe impl Send for CheckDone {}

pub(super) fn record_check_job(job: CheckJob) -> CheckDone {
    let CheckJob {
        check,
        entries,
        groups,
        multi_first_slot,
        barrier_bufs,
        at_start,
        at_end,
        range_count,
        is_compute,
    } = job;
    let Some(shared) = CARD_SHARED.get() else {
        return CheckDone {
            recorded: Err(windows::core::Error::empty()),
            check,
            #[cfg(feature = "diagnostics")]
            check_wbi: 0,
        };
    };
    let (allocator, list) = &check;
    #[cfg(feature = "diagnostics")]
    let mut check_wbi = 0u32;
    // SAFETY: the list's last run finished (its submission was waited for, and
    // it came back after that); live buffers; `shared` is `OnceLock` read-only
    // and `check_jobs` slices are disjoint per in-flight plan.
    let recorded = unsafe {
        (|| -> windows::core::Result<ID3D12CommandList> {
            crate::cardmeter::cancel_list(list);
            allocator.Reset()?;
            list.Reset(allocator, None)?;
            #[cfg(feature = "diagnostics")]
            let wbi_tok = {
                let tok = wbi::begin_standalone(list, || {
                    format!("card_check ranges={range_count}")
                });
                check_wbi = tok.0;
                tok
            };
            #[cfg(not(feature = "diagnostics"))]
            let _ = range_count;
            let _marker = markers::scoped_list(list, "Xfer:CardCheck");
            let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Check);
            // Synchronize prior shading/copy writes to `shadow.buffer`, `before`,
            // and `shared.differs_vram` into `card_check`'s compute dispatches.
            // Prefer per-buffer Enhanced barriers so unrelated graphics/compute
            // pipelines and caches stay hot; fall back to a stage/access-scoped
            // Enhanced global barrier if > 32 unique shadows, or legacy global UAV
            // only if Enhanced Barriers are unavailable.
            let enhanced_list7 = if host().is_some_and(place::enhanced_barriers) && place::narrow_access() {
                list.cast::<ID3D12GraphicsCommandList7>().ok()
            } else {
                None
            };
            if let Some(ref list7) = enhanced_list7 {
                let src_shading = if is_compute {
                    D3D12_BARRIER_SYNC_COMPUTE_SHADING
                } else {
                    D3D12_BARRIER_SYNC_ALL_SHADING
                };
                if let Some((ref shadow_bufs, ref before_bufs)) = barrier_bufs {
                    let mut bars: Vec<D3D12_BUFFER_BARRIER> =
                        Vec::with_capacity(shadow_bufs.len() + before_bufs.len() + 1);
                    for buf in shadow_bufs {
                        bars.push(D3D12_BUFFER_BARRIER {
                            SyncBefore: src_shading | D3D12_BARRIER_SYNC_COPY,
                            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            // D3D12 forbids combining `UNORDERED_ACCESS | COPY_DEST` on one buffer barrier.
                            AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                            AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                            // SAFETY: non-owning borrow inside `ManuallyDrop`; `shadow_bufs`
                            // owns `buf` across this `Barrier` call.
                            pResource: std::mem::transmute_copy(buf),
                            Offset: 0,
                            Size: u64::MAX,
                        });
                    }
                    for buf in before_bufs {
                        bars.push(D3D12_BUFFER_BARRIER {
                            SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                            AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                            // SAFETY: non-owning borrow inside `ManuallyDrop`; `before_bufs`
                            // owns `buf` across this `Barrier` call.
                            pResource: std::mem::transmute_copy(buf),
                            Offset: 0,
                            Size: u64::MAX,
                        });
                    }
                    bars.push(D3D12_BUFFER_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING | D3D12_BARRIER_SYNC_COPY,
                        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        // D3D12 forbids combining `UNORDERED_ACCESS | COPY_SOURCE` on one buffer barrier.
                        AccessBefore: D3D12_BARRIER_ACCESS_COMMON,
                        AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        // SAFETY: non-owning borrow inside `ManuallyDrop`; `shared` is `'static`.
                        pResource: std::mem::transmute_copy(&shared.differs_vram),
                        Offset: 0,
                        Size: u64::MAX,
                    });
                    crate::barstat::enhanced(0, bars.len(), 0);
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: bars.len() as u32,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: bars.as_ptr(),
                        },
                    }]);
                } else {
                    let g = [D3D12_GLOBAL_BARRIER {
                        SyncBefore: src_shading | D3D12_BARRIER_SYNC_COPY,
                        SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS | D3D12_BARRIER_ACCESS_COPY_DEST,
                        AccessAfter: D3D12_BARRIER_ACCESS_SHADER_RESOURCE | D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                    }];
                    crate::barstat::enhanced(1, 0, 0);
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_GLOBAL,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pGlobalBarriers: g.as_ptr(),
                        },
                    }]);
                }
            } else {
                let barrier = D3D12_RESOURCE_BARRIER {
                    Type: D3D12_RESOURCE_BARRIER_TYPE_UAV,
                    Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                    Anonymous: D3D12_RESOURCE_BARRIER_0 {
                        UAV: std::mem::ManuallyDrop::new(D3D12_RESOURCE_UAV_BARRIER::default()),
                    },
                };
                crate::barstat::rb(list, &[barrier]);
            }
            let differs_gpu = shared.differs_vram.GetGPUVirtualAddress();
            let jobs_gpu = shared.check_jobs.0.GetGPUVirtualAddress();
            if let (Some((m_root, m_pso)), Some(mut cur_slot)) = (shared.multi.as_ref(), multi_first_slot) {
                let mut by_buf: Vec<(u64, u64, Vec<usize>)> = Vec::new();
                for (idx, e) in entries.iter().enumerate() {
                    if let Some((_, _, idxs)) = by_buf
                        .iter_mut()
                        .find(|(b, h, _)| *b == e.buf_gpu && *h == e.before_gpu)
                    {
                        idxs.push(idx);
                    } else {
                        by_buf.push((e.buf_gpu, e.before_gpu, vec![idx]));
                    }
                }
                list.SetComputeRootSignature(m_root);
                list.SetPipelineState(m_pso);
                list.SetComputeRootShaderResourceView(1, jobs_gpu);
                list.SetComputeRootUnorderedAccessView(2, differs_gpu);
                for chunk in by_buf.chunks(CARD_MULTI_SLOTS) {
                    let (pad_buf, pad_before) = (chunk[0].0, chunk[0].1);
                    for s in 0..CARD_MULTI_SLOTS {
                        let (buf_gpu, before_gpu) = chunk
                            .get(s)
                            .map_or((pad_buf, pad_before), |&(b, h, _)| (b, h));
                        list.SetComputeRootShaderResourceView(3 + s as u32, buf_gpu);
                        list.SetComputeRootUnorderedAccessView(15 + s as u32, before_gpu);
                    }
                    let start_slot = cur_slot;
                    let mut out = (shared.check_jobs.1 as *mut [u32; 2])
                        .add(start_slot as usize)
                        .cast::<[u32; 4]>();
                    let mut chunk_pieces = 0u32;
                    for (s, (_, _, idxs)) in chunk.iter().enumerate() {
                        for &idx in idxs {
                            let e = &entries[idx];
                            debug_assert!(e.span.skew < (1 << 24));
                            let meta = (s as u32) | ((e.mode & 3) << 4) | (e.span.skew << 8);
                            for p in 0..e.span.pieces {
                                out.write([e.span.first + p, (e.at + p) * 4, e.hash_size, meta]);
                                out = out.add(1);
                                chunk_pieces += 1;
                            }
                        }
                    }
                    if chunk_pieces > 0 {
                        let dispatches = card_multi_pass(list, start_slot, chunk_pieces);
                        CARD_PASSES[2].fetch_add(dispatches, Ordering::Relaxed);
                        cur_slot += chunk_pieces * 2;
                    }
                }
            } else {
                let mut bound_batch: Option<bool> = None;
                let mut last_bound = (0u64, 0u64);
                for (key, batch_pieces, indices) in groups {
                    if let Some((total_pieces, first_job)) = batch_pieces {
                        if bound_batch != Some(true) {
                            list.SetComputeRootSignature(&shared.batch_root);
                            list.SetPipelineState(&shared.batch_pso);
                            list.SetComputeRootShaderResourceView(2, jobs_gpu);
                            list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                            bound_batch = Some(true);
                            last_bound = (0, 0);
                        }
                        if last_bound != (key.buf_gpu, key.before_gpu) {
                            list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                            list.SetComputeRootUnorderedAccessView(3, key.before_gpu);
                            last_bound = (key.buf_gpu, key.before_gpu);
                        }
                        let mut out = (shared.check_jobs.1 as *mut [u32; 2]).add(first_job as usize);
                        for idx in indices {
                            let e = &entries[idx];
                            for p in 0..e.span.pieces {
                                out.write([e.span.first + p, (e.at + p) * 4]);
                                out = out.add(1);
                            }
                        }
                        let dispatches = card_batch_pass(list, key.skew, key.size, first_job, total_pieces, key.mode);
                        CARD_PASSES[2].fetch_add(dispatches, Ordering::Relaxed);
                    } else {
                        if bound_batch != Some(false) {
                            list.SetComputeRootSignature(&shared.root);
                            list.SetPipelineState(&shared.pso);
                            list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                            bound_batch = Some(false);
                            last_bound = (0, 0);
                        }
                        if last_bound != (key.buf_gpu, key.before_gpu) {
                            list.SetComputeRootShaderResourceView(1, key.buf_gpu);
                            list.SetComputeRootUnorderedAccessView(2, key.before_gpu);
                            last_bound = (key.buf_gpu, key.before_gpu);
                        }
                        for idx in indices {
                            let e = &entries[idx];
                            card_pass(list, &e.span, key.size, e.at, key.mode);
                            CARD_PASSES[2].fetch_add(1, Ordering::Relaxed);
                        }
                    }
                }
            }
            if at_end > at_start {
                let byte_off = u64::from(at_start) * 4;
                let byte_len = u64::from(at_end - at_start) * 4;
                if let Some(ref list7) = enhanced_list7 {
                    let b = [D3D12_BUFFER_BARRIER {
                        SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                        SyncAfter: D3D12_BARRIER_SYNC_COPY,
                        AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                        AccessAfter: D3D12_BARRIER_ACCESS_COPY_SOURCE,
                        // SAFETY: non-owning borrow inside `ManuallyDrop`; `shared` is `'static`.
                        pResource: std::mem::transmute_copy(&shared.differs_vram),
                        Offset: 0,
                        Size: u64::MAX,
                    }];
                    crate::barstat::enhanced(0, 1, 0);
                    list7.Barrier(&[D3D12_BARRIER_GROUP {
                        Type: D3D12_BARRIER_TYPE_BUFFER,
                        NumBarriers: 1,
                        Anonymous: D3D12_BARRIER_GROUP_0 {
                            pBufferBarriers: b.as_ptr(),
                        },
                    }]);
                    list.CopyBufferRegion(&shared.differs.0, byte_off, &shared.differs_vram, byte_off, byte_len);
                } else {
                    crate::barstat::rb(list, &[transition(
                        &shared.differs_vram,
                        D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                    )]);
                    list.CopyBufferRegion(&shared.differs.0, byte_off, &shared.differs_vram, byte_off, byte_len);
                    crate::barstat::rb(list, &[transition(
                        &shared.differs_vram,
                        D3D12_RESOURCE_STATE_COPY_SOURCE,
                        D3D12_RESOURCE_STATE_COMMON,
                    )]);
                }
            }
            crate::cardmeter::end(list, timed);
            #[cfg(feature = "diagnostics")]
            wbi::end_standalone(list, wbi_tok, "card_check");
            list.Close()?;
            list.cast()
        })()
    };
    CheckDone {
        recorded,
        check,
        #[cfg(feature = "diagnostics")]
        check_wbi,
    }
}

pub(super) struct CheckWorkerState {
    pub(super) asked: u64,
    pub(super) done: u64,
    pub(super) job: Option<CheckJob>,
    pub(super) result: Option<CheckDone>,
}

pub(super) static CHECK_WORKER: (Mutex<CheckWorkerState>, std::sync::Condvar) = (
    Mutex::new(CheckWorkerState {
        asked: 0,
        done: 0,
        job: None,
        result: None,
    }),
    std::sync::Condvar::new(),
);

pub(super) struct RecordingCheck(Option<u64>);

impl RecordingCheck {
    pub(super) fn finish(mut self) -> Option<CheckDone> {
        let mine = self.0.take()?;
        let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
        while st.done < mine {
            st = CHECK_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
        }
        st.result.take()
    }
}

impl Drop for RecordingCheck {
    fn drop(&mut self) {
        if let Some(mine) = self.0.take() {
            let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
            while st.done < mine {
                st = CHECK_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
            }
            let _ = st.result.take();
        }
    }
}

pub(super) enum CheckFlight {
    Async(RecordingCheck),
    Inline(Box<CheckDone>),
}

impl CheckFlight {
    pub(super) fn finish(self) -> Option<CheckDone> {
        match self {
            CheckFlight::Async(r) => r.finish(),
            CheckFlight::Inline(d) => Some(*d),
        }
    }
}

pub(super) fn begin_record_check(job: CheckJob) -> CheckFlight {
    static STARTED: std::sync::Once = std::sync::Once::new();
    static THREAD: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
    STARTED.call_once(|| {
        let made = std::thread::Builder::new()
            .name("victory-check".into())
            .spawn(|| {
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    crate::cores::keep_helper_on_fast_cores("victory-check");
                    let mut priority = crate::cores::Priority::new();
                    let mut seen = 0u64;
                    loop {
                        let job = {
                            let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                            while st.asked == seen {
                                st = CHECK_WORKER.1.wait(st).unwrap_or_else(|e| e.into_inner());
                            }
                            seen = st.asked;
                            st.job.take()
                        };
                        priority.keep();
                        let result = job.map(record_check_job);
                        let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
                        st.result = result;
                        st.done = seen;
                        CHECK_WORKER.1.notify_all();
                    }
                }));
                if ended.is_err() {
                    fail(format_args!("the thread that records card checks panicked (victory-check)"));
                }
            })
            .is_ok();
        THREAD.store(made, Ordering::Release);
    });
    if !THREAD.load(Ordering::Acquire) {
        return CheckFlight::Inline(Box::new(record_check_job(job)));
    }
    let mine = {
        let mut st = CHECK_WORKER.0.lock().unwrap_or_else(|e| e.into_inner());
        st.job = Some(job);
        st.result = None;
        st.asked += 1;
        let m = st.asked;
        CHECK_WORKER.1.notify_one();
        m
    };
    CheckFlight::Async(RecordingCheck(Some(mine)))
}

pub(super) struct PreparedCheck {
    pub(super) ranges: Vec<CardRange>,
    pub(super) flight: Option<CheckFlight>,
    pub(super) out_counted: bool,
}

impl Host {
    /// Prepares the post-submission `card_check` compare ranges, reserves
    /// `differs` / `check_jobs` slots under a single `CARD_WORK` lock, and
    /// launches `victory-check` to record the compare command list in parallel
    /// with `send::take` and `card_sync`.
    pub(super) fn prepare_card_check(
        &self,
        declared: &[Declared],
        looked: &[crate::picked::Range],
        synced: &[(std::sync::Arc<crate::shadow::Shadow>, std::sync::Arc<Vec<(usize, usize)>>)],
        flown: bool,
        is_compute: bool,
    ) -> Option<PreparedCheck> {
        use std::sync::Arc;
        let shared = CARD_SHARED.get()?;
        let mut prepared_ranges: Vec<(Arc<crate::shadow::Shadow>, usize, usize, crate::shadow::CardSpan, bool, bool)> = Vec::new();
        for (shadow, ranges) in declared {
            let mut sorted = ranges.clone();
            sorted.sort_unstable();
            let mut spans: Vec<(usize, usize)> = Vec::new();
            for (from, to) in sorted {
                match spans.last_mut() {
                    Some(last) if from <= last.1 => last.1 = last.1.max(to),
                    _ => spans.push((from, to)),
                }
            }
            let twin = shadow.card_has_before();
            for (from, to) in spans {
                let Some(span) = shadow.card_span(from, to) else {
                    continue;
                };
                prepared_ranges.push((shadow.clone(), from, to, span, twin, false));
            }
        }
        let _ = synced;
        for (shadow, from, len) in looked {
            let twin = shadow.card_has_before();
            if twin && let Some(span) = shadow.card_span(*from, from + len) {
                prepared_ranges.push((shadow.clone(), *from, from + len, span, true, true));
            }
        }
        let jobs_cap = (shared.check_jobs.2 / 8) as u32;
        let mut ranges: Vec<CardRange> = Vec::with_capacity(prepared_ranges.len());
        let mut entries: Vec<CheckEntry> = Vec::new();
        let mut groups: Vec<(CheckBatchKey, Option<(u32, u32)>, Vec<usize>)> = Vec::new();
        let mut multi_first_slot: Option<u32> = None;
        let mut seen_shadow_ptrs: Vec<usize> = Vec::new();
        let mut barrier_shadows: Vec<ID3D12Resource> = Vec::new();
        let mut barrier_befores: Vec<ID3D12Resource> = Vec::new();
        let mut barrier_overflow = false;
        let check_setup = {
            let mut work = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
            let work = work.as_mut()?;
            let at_start = work.taken;
            let mut at = at_start;
            let mut any_compared = false;
            for (shadow, from, to, span, twin, picked_range) in prepared_ranges {
                let fits = u64::from(at + span.pieces) * 4 <= shared.differs.2;
                if picked_range && !fits {
                    continue;
                }
                let compared = twin && fits;
                if compared && span.pieces > 0
                    && let Some(before_gpu) = shadow.card_before_gpu()
                {
                    if !barrier_overflow {
                        let raw = shadow.buffer.as_raw() as usize;
                        if !seen_shadow_ptrs.contains(&raw) {
                            if seen_shadow_ptrs.len() >= 32 {
                                barrier_overflow = true;
                                barrier_shadows.clear();
                                barrier_befores.clear();
                            } else if let Some(before_buf) = shadow.card_before_buffer() {
                                seen_shadow_ptrs.push(raw);
                                barrier_shadows.push(shadow.buffer.clone());
                                barrier_befores.push(before_buf.clone());
                            } else {
                                barrier_overflow = true;
                                barrier_shadows.clear();
                                barrier_befores.clear();
                            }
                        }
                    }
                    let hash_size = shadow.card_hash_size() as u32;
                    let mode = if flown && !picked_range { 2 } else { 1 };
                    entries.push(CheckEntry {
                        buf_gpu: shadow.buffer_gpu(),
                        before_gpu,
                        span,
                        hash_size,
                        at,
                        mode,
                    });
                }
                ranges.push(CardRange {
                    shadow,
                    declared: (from, to),
                    span,
                    at,
                    compared,
                    picked: picked_range,
                });
                if compared {
                    at += span.pieces;
                    any_compared = true;
                }
            }
            work.taken = at;
            work.out += 1;
            if any_compared {
                let mut raw_groups: Vec<(CheckBatchKey, u64, Vec<usize>)> = Vec::new();
                let mut total_pieces_all = 0u64;
                for (idx, e) in entries.iter().enumerate() {
                    total_pieces_all += u64::from(e.span.pieces);
                    let key = CheckBatchKey {
                        buf_gpu: e.buf_gpu,
                        before_gpu: e.before_gpu,
                        skew: e.span.skew,
                        size: e.hash_size,
                        mode: e.mode,
                    };
                    if let Some((_, pieces, indices)) = raw_groups.iter_mut().find(|(k, _, _)| *k == key) {
                        *pieces += u64::from(e.span.pieces);
                        indices.push(idx);
                    } else {
                        raw_groups.push((key, u64::from(e.span.pieces), vec![idx]));
                    }
                }
                let try_multi = should_use_multi_check(
                    shared.multi.is_some(),
                    card_compare_multi(),
                    raw_groups.len(),
                    entries.len(),
                    total_pieces_all,
                );
                if try_multi
                    && let Some(need_slots) = u32::try_from(total_pieces_all).ok().and_then(|t| t.checked_mul(2))
                    && need_slots <= jobs_cap.saturating_sub(work.check_jobs_taken)
                {
                    multi_first_slot = Some(work.check_jobs_taken);
                    work.check_jobs_taken += need_slots;
                } else {
                    groups.reserve(raw_groups.len());
                    for (key, total_pieces_u64, indices) in raw_groups {
                        let reserved = (indices.len() > 1)
                            .then(|| u32::try_from(total_pieces_u64).ok())
                            .flatten()
                            .and_then(|t| {
                                if t <= jobs_cap.saturating_sub(work.check_jobs_taken) {
                                    let first = work.check_jobs_taken;
                                    work.check_jobs_taken += t;
                                    Some((t, first))
                                } else {
                                    None
                                }
                            });
                        groups.push((key, reserved, indices));
                    }
                }
            }
            any_compared.then(|| (if is_compute { None } else { work.check.pop() }, at_start, at))
        };
        let barrier_bufs = (!barrier_overflow && !barrier_shadows.is_empty())
            .then_some((barrier_shadows, barrier_befores));
        let flight = check_setup.map(|(cached_check, at_start, at_end)| {
            let Some(check) = cached_check.or_else(|| {
                if is_compute {
                    self.take_compute_prelude()
                } else {
                    self.make_prelude()
                }
            }) else {
                fail(format_args!("no host list for the compare of host copies in the card's memory"));
            };
            begin_record_check(CheckJob {
                check,
                entries,
                groups,
                multi_first_slot,
                barrier_bufs,
                at_start,
                at_end,
                range_count: ranges.len(),
                is_compute,
            })
        });
        Some(PreparedCheck {
            ranges,
            flight,
            out_counted: true,
        })
    }

    /// Before a submission's lists: what changed on the CPU sides of copies in
    /// the card's memory goes up to them (submitted ahead of the lists), and a
    /// list is made to compare what the shaders may write with their bytes
    /// from before, which the caller puts on the queue after the submission's
    /// lists. `None` if there is nothing to do.
    ///
    /// `flown`: the submission is sent ahead with [`relay`]. Its compare
    /// then stores the hashes it makes (see [`flagged_pieces`] and
    /// `relay`).
    /// `picked`: ranges that may be written too, and ranges to look at
    /// (`crate::picked`).
    pub(super) fn card_before(
        &self,
        declared: &[Declared],
        picked: &crate::picked::Ranges,
        flown: bool,
        is_compute: bool,
    ) -> Option<CardPlan> {
        #[cfg(feature = "diagnostics")]
        wbi::probe(&self.device, "card_before_enter");
        // With the relay: the order of the queue is held from here until
        // what is taken is on the queue, and the taking is numbered.
        let mut order = relay().then(|| QUEUE_ORDER.lock().unwrap_or_else(|e| e.into_inner()));
        let take = self.card_take(declared, picked, order.as_deref_mut(), Some(flown), false, None, is_compute)?;
        #[cfg(feature = "diagnostics")]
        wbi::probe_detail(&self.device, "card_take_after", || {
            format!("dirty={} decl={} own={}", take.dirty.len(), take.declared.len(), take.own.is_some())
        });
        self.card_record(take, order, flown, is_compute, None)
    }

    /// [`Host::card_before`]'s first half: what changed on the copies' CPU
    /// sides is taken, numbered with `order` (the order of the queue, which
    /// the caller holds), with its bytes as they are now ([`send`]); copies
    /// declared for the first time get the buffers of their hashes.
    /// When `early_check` is `Some(flown)`, `victory-check` begins recording
    /// `card_check` before `send::take` so check recording overlaps upload copy.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn card_take(
        &self,
        declared: &[Declared],
        picked: &crate::picked::Ranges,
        order: Option<&mut u64>,
        early_check: Option<bool>,
        defer_send_take: bool,
        placed_for_take: Option<&mut Vec<(std::sync::Arc<crate::shadow::Shadow>, usize, Vec<u8>)>>,
        is_compute: bool,
    ) -> Option<CardTake> {
        use std::sync::Arc;
        if !crate::shadow::cards() {
            return None;
        }
        // The ranges this submission's shaders may write, per copy.
        let declared: Vec<Declared> = declared.iter().filter(|(shadow, _)| shadow.carded()).cloned().collect();
        let declared = if crate::picked::lands() { crate::picked::with(declared, &picked.written) } else { declared };
        // (Of a copy with a declared range here, that says it.)
        let looked: Vec<crate::picked::Range> =
            picked.looked.iter().filter(|l| !declared.iter().any(|(s, _)| Arc::ptr_eq(s, &l.0))).cloned().collect();
        let sent_as = match order {
            Some(order) => {
                *order += 1;
                *order
            }
            None => 0,
        };
        let gathering = crate::timeline::span("copies in the card's memory: what changed");
        let mut dirty = crate::shadow::card_dirty(sent_as);
        gathering.end();
        if declared.is_empty() && dirty.is_empty() && looked.is_empty() {
            return None;
        }
        // (Not under CARD_WORK's lock, which the thread that sends holds while
        // it records: the work is made once, before any copy is the card's.)
        if !self.card_ready() {
            return None;
        }
        // A copy whose shader writes are declared for the first time gets
        // its bytes from before, whole.
        let mut whole: Vec<Arc<crate::shadow::Shadow>> = Vec::new();
        for shadow in declared.iter().map(|d| &d.0).chain(looked.iter().map(|l| &l.0)) {
            if shadow.card_make_before(|size| {
                let before = self.uav_buffer_local(crate::shadow::card_hash_bytes(size))?;
                name(&before, || "title buffer on the card, hashes of its pieces".into());
                Some(before)
            }) {
                whole.push(shadow.clone());
                if !dirty.iter().any(|(s, _)| Arc::ptr_eq(s, shadow)) {
                    dirty.push((shadow.clone(), Arc::new(Vec::new())));
                }
            }
        }
        // Launch post-submission `card_check` recording on `victory-check`
        // before `send::take` so check command-list recording overlaps the
        // parallel BAR/upload copy and `card_sync` recording.
        let prepared_check =
            early_check.and_then(|flown| self.prepare_card_check(&declared, &looked, &dirty, flown, is_compute));
        let (own, pending_send_take) = if defer_send_take && !dirty.is_empty() && async_send_take() {
            let placed = placed_for_take.map(std::mem::take).unwrap_or_default();
            (None, Some(start_async_send_take(dirty.clone(), placed)))
        } else {
            // The bytes as they are now, whatever later submissions put there.
            let taking = crate::timeline::span("copies in the card's memory: taken");
            let prof = crate::watch::prof_refresh();
            let t_stake = prof.then(std::time::Instant::now);
            let own = send::take(self, &dirty);
            if let Some(t) = t_stake {
                SUBMIT_PROF[3].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            taking.end();
            (own, None)
        };
        Some(CardTake {
            declared,
            looked,
            sent_as,
            dirty,
            whole,
            own,
            prepared_check,
            pending_send_take,
        })
    }

    /// Whether `card_sync` will be deferred into `h.lists[0]` instead of
    /// executing eagerly on `self.queue` (requires Enhanced Barriers + narrow
    /// access + `coalesce_card_exec` and no diagnostics `wbi_sync_list` force).
    pub(super) fn can_defer_card_sync(&self) -> bool {
        #[cfg(feature = "diagnostics")]
        let force_sync_exec = wbi_sync_list();
        #[cfg(not(feature = "diagnostics"))]
        let force_sync_exec = false;
        !force_sync_exec && coalesce_card_exec() && self.enhanced_barriers() && place::narrow_access()
    }

    /// [`Host::card_before`]'s second half: the list that sends what was
    /// taken goes to the queue (`order`, if held, is let go once it is
    /// there), and the compare of the declared ranges is recorded.
    /// When `fused_cross` is `Some`, its `cross_copy` commands are recorded
    /// directly onto the tail of `card_sync`'s open command list (`W3-C1`).
    pub(super) fn card_record(
        &self,
        take: CardTake,
        order: Option<std::sync::MutexGuard<'_, u64>>,
        flown: bool,
        is_compute: bool,
        mut fused_cross: Option<super::flight::PooledCrossJob>,
    ) -> Option<CardPlan> {
        use std::sync::Arc;
        let CardTake {
            declared,
            looked,
            sent_as,
            dirty,
            whole,
            own,
            prepared_check,
            pending_send_take: _,
        } = take;
        let shared = CARD_SHARED.get()?;
        let prepared = match prepared_check {
            Some(p) => p,
            None => self.prepare_card_check(&declared, &looked, &dirty, flown, is_compute)?,
        };
        let mut used: Vec<(bool, Prelude)> = Vec::new();
        let mut looks = None;
        // Whether this plan is counted out yet (`take_card_jobs`).
        let mut out_counted = prepared.out_counted;
        let mut fallback_uploads = Vec::new();
        let mut deferred_sync: Option<ID3D12CommandList> = None;
        let mut non_deferred_sync_meter: Option<crate::cardmeter::PendingSubmit> = None;
        #[cfg(feature = "diagnostics")]
        let mut deferred_sync_wbi: u32 = 0;
        let defer_sync = order.is_none() && self.can_defer_card_sync();
        if !dirty.is_empty() {
            let sync = CARD_WORK
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .as_mut()
                .and_then(|w| w.sync.pop())
                .or_else(|| self.make_prelude());
            let Some(sync) = sync else {
                fail(format_args!("no host list to bring host copies in the card's memory up to date"));
            };
            let _recording = crate::timeline::span("copies in the card's memory: the list");
            let (allocator, list) = &sync;
            // SAFETY: the list's last run finished (it ran ahead of a
            // submission that was waited for, and came back after that);
            // live buffers, and the ranges lie in them.
            let mut step = "allocator.Reset";
            let recorded = unsafe {
                (|| -> windows::core::Result<()> {
                    crate::cardmeter::cancel_list(list);
                    allocator.Reset()?;
                    step = "list.Reset";
                    list.Reset(allocator, None)?;
                    #[cfg(feature = "diagnostics")]
                    wbi::probe(&self.device, "card_record_after_reset");
                    #[cfg(feature = "diagnostics")]
                    let wbi_tok = wbi::begin_standalone(list, || {
                        format!("card_sync dirty={} own={}", dirty.len(), own.is_some())
                    });
                    let _marker = markers::scoped_list(list, "Xfer:CardSyncUp");
                    let timed = crate::cardmeter::begin(list, crate::cardmeter::Kind::Sync);
                    if upcheck::on() {
                        looks = upcheck::record(self, list, &dirty);
                    }
                    // Every copy first, then one barrier call, then every
                    // pass: a wait between each copy and its pass had the
                    // card do them one after the other.
                    let mut sent = Vec::new();
                    let enhanced_list7 = self
                        .enhanced_barriers()
                        .then(|| list.cast::<ID3D12GraphicsCommandList7>().ok())
                        .flatten();
                    let mut sent_eb: Vec<D3D12_BUFFER_BARRIER> = Vec::new();
                    let mut transitioned = Vec::new();
                    if let Some(own) = &own {
                        own.record(self, list, &dirty, |shadow| looks.as_ref().is_some_and(|l| l.hold(shadow)));
                    }
                    #[cfg(feature = "diagnostics")]
                    wbi::probe(&self.device, "card_record_after_own");
                    for (shadow, ranges) in &dirty {
                        let Some((staging, before, _)) = shadow.card_sides() else {
                            continue;
                        };
                        if own.is_none() && !ranges.is_empty() {
                            if let Some(staging) = staging {
                                for &(a, b) in ranges.iter() {
                                    list.CopyBufferRegion(&shadow.buffer, a as u64, staging, a as u64, (b - a) as u64);
                                }
                            } else {
                                let upload = self.snapshot_shadow_ranges(list, shadow, ranges);
                                fallback_uploads.push(upload);
                            }
                        }
                        let bytes: u64 = ranges.iter().map(|&(a, b)| (b - a) as u64).sum();
                        crate::shadow::CARD_STATS[0].fetch_add(bytes, Ordering::Relaxed);
                        crate::shadow::CARD_STATS[1].fetch_add(ranges.len() as u64, Ordering::Relaxed);
                        #[cfg(feature = "diagnostics")]
                        traffic::moved(traffic::UP, shadow.span(), ranges.iter().copied());
                        if own.is_none() && !ranges.is_empty() {
                            let raw = shadow.buffer.as_raw();
                            if enhanced_list7.is_some() {
                                if !transitioned.contains(&raw) {
                                    transitioned.push(raw);
                                    let sync_after = if place::narrow_access() {
                                        place::BUF_SYNC_ALL
                                    } else {
                                        D3D12_BARRIER_SYNC_ALL
                                    };
                                    sent_eb.push(D3D12_BUFFER_BARRIER {
                                        SyncBefore: D3D12_BARRIER_SYNC_COPY,
                                        SyncAfter: sync_after,
                                        AccessBefore: D3D12_BARRIER_ACCESS_COPY_DEST,
                                        AccessAfter: D3D12_BARRIER_ACCESS_COMMON,
                                        // SAFETY: non-owning borrow; `dirty` keeps `shadow.buffer` live through `Barrier`.
                                        pResource: std::mem::transmute_copy(&shadow.buffer),
                                        Offset: 0,
                                        Size: u64::MAX,
                                    });
                                }
                            } else if before.is_some() && !transitioned.contains(&raw) {
                                transitioned.push(raw);
                                sent.push(transition(
                                    &shadow.buffer,
                                    D3D12_RESOURCE_STATE_COPY_DEST,
                                    D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE,
                                ));
                            }
                        }
                    }
                    if let Some(list7) = &enhanced_list7 {
                        if !sent_eb.is_empty() {
                            let group = D3D12_BARRIER_GROUP {
                                Type: D3D12_BARRIER_TYPE_BUFFER,
                                NumBarriers: sent_eb.len() as u32,
                                Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: sent_eb.as_ptr() },
                            };
                            list7.Barrier(&[group]);
                            crate::barstat::enhanced(0, sent_eb.len(), 0);
                            sent_eb.clear();
                        }
                    } else if !sent.is_empty() {
                        crate::barstat::rb(list, &sent);
                    }
                    let mut post_hash_eb: Vec<D3D12_BUFFER_BARRIER> = Vec::new();
                    let differs_gpu = shared.differs_vram.GetGPUVirtualAddress();
                    let jobs_gpu = shared.jobs.0.GetGPUVirtualAddress();
                    let jobs_cap = (shared.jobs.2 / 8) as u32;
                    let mut sync_items: Vec<(u64, u64, u32, Vec<crate::shadow::CardSpan>, u64)> = Vec::new();
                    let mut sync_total_pieces = 0u64;
                    for (shadow, ranges) in &dirty {
                        let (Some(before_gpu), size) = (shadow.card_before_gpu(), shadow.card_hash_size()) else {
                            continue;
                        };
                        // No twin (it cost the card the copy's size again,
                        // 399 MB in run 75): `before` holds a 128-bit hash
                        // of each 64 KiB piece. The pieces just sent up are
                        // hashed again, all of them the first time; the
                        // compare after the lists hashes the declared
                        // pieces and flags those whose hash is another.
                        let joins = rehash_runs() || own.is_some();
                        let is_whole = whole.iter().any(|s| Arc::ptr_eq(s, shadow));
                        let runs: Vec<crate::shadow::CardSpan> = if is_whole {
                            vec![shadow.card_run(0, usize::MAX)]
                        } else if joins {
                            // (The same pieces in fewer passes, `rehash_runs`: a
                            // bitset of the pieces the ranges touch.)
                            shadow.card_piece_runs(ranges)
                        } else {
                            ranges.iter().map(|&(a, b)| shadow.card_run(a, b)).collect()
                        };
                        if runs.is_empty() {
                            continue;
                        }
                        let total_pieces_u64: u64 = runs.iter().map(|r| u64::from(r.pieces)).sum();
                        if total_pieces_u64 == 0 {
                            continue;
                        }
                        CARD_PASSES[1].fetch_add(total_pieces_u64, Ordering::Relaxed);
                        sync_total_pieces += total_pieces_u64;
                        sync_items.push((shadow.buffer_gpu(), before_gpu, size as u32, runs, total_pieces_u64));
                        if enhanced_list7.is_some() {
                            // Read-only `SHADER_RESOURCE -> COMMON` WAR barrier:
                            // zero dirty cache lines to flush, keeps `shadow.buffer`
                            // accessible for subsequent draws/copies (unlike
                            // `NO_ACCESS`, which triggers D3D12 id=1332).
                            let war_sync = if place::narrow_access() {
                                place::BUF_SYNC_WRITERS
                            } else {
                                D3D12_BARRIER_SYNC_ALL
                            };
                            let (war_ab, war_aa) = (
                                D3D12_BARRIER_ACCESS_SHADER_RESOURCE,
                                D3D12_BARRIER_ACCESS_COMMON,
                            );
                            post_hash_eb.push(D3D12_BUFFER_BARRIER {
                                SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                SyncAfter: war_sync,
                                AccessBefore: war_ab,
                                AccessAfter: war_aa,
                                // SAFETY: non-owning borrow; `dirty` keeps `shadow.buffer` live through `Barrier`.
                                pResource: std::mem::transmute_copy(&shadow.buffer),
                                Offset: 0,
                                Size: u64::MAX,
                            });
                            if let Some((_, Some(before), _)) = shadow.card_sides() {
                                post_hash_eb.push(D3D12_BUFFER_BARRIER {
                                    SyncBefore: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    SyncAfter: D3D12_BARRIER_SYNC_COMPUTE_SHADING,
                                    AccessBefore: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                    AccessAfter: D3D12_BARRIER_ACCESS_UNORDERED_ACCESS,
                                    // SAFETY: non-owning borrow; `dirty` keeps `shadow` (and `before`) live through `Barrier`.
                                    pResource: std::mem::transmute_copy(before),
                                    Offset: 0,
                                    Size: u64::MAX,
                                });
                            }
                        }
                    }
                    let sync_total_runs: usize = sync_items.iter().map(|item| item.3.len()).sum();
                    let multi_slot = should_use_multi_sync(
                        shared.multi.is_some(),
                        card_compare_multi(),
                        sync_items.len(),
                        sync_total_runs,
                        sync_total_pieces,
                    )
                    .then(|| {
                        let need = u32::try_from(sync_total_pieces).ok()?.checked_mul(2)?;
                        take_card_jobs(need, jobs_cap, &mut out_counted)
                    })
                    .flatten();
                    if let (Some((m_root, m_pso)), Some(mut cur_slot)) = (shared.multi.as_ref(), multi_slot) {
                        list.SetComputeRootSignature(m_root);
                        list.SetPipelineState(m_pso);
                        list.SetComputeRootShaderResourceView(1, jobs_gpu);
                        list.SetComputeRootUnorderedAccessView(2, differs_gpu);
                        for chunk in sync_items.chunks(CARD_MULTI_SLOTS) {
                            let (pad_buf, pad_before) = (chunk[0].0, chunk[0].1);
                            for s in 0..CARD_MULTI_SLOTS {
                                let (buf_gpu, before_gpu) = chunk
                                    .get(s)
                                    .map_or((pad_buf, pad_before), |item| (item.0, item.1));
                                list.SetComputeRootShaderResourceView(3 + s as u32, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(15 + s as u32, before_gpu);
                            }
                            let start_slot = cur_slot;
                            let mut out = (shared.jobs.1 as *mut [u32; 2])
                                .add(start_slot as usize)
                                .cast::<[u32; 4]>();
                            let mut chunk_pieces = 0u32;
                            for (s, item) in chunk.iter().enumerate() {
                                let size = item.2;
                                for run in &item.3 {
                                    debug_assert!(run.skew < (1 << 24));
                                    let meta = (s as u32) | (run.skew << 8);
                                    for p in 0..run.pieces {
                                        out.write([run.first + p, 0, size, meta]);
                                        out = out.add(1);
                                        chunk_pieces += 1;
                                    }
                                }
                            }
                            if chunk_pieces > 0 {
                                let dispatches = card_multi_pass(list, start_slot, chunk_pieces);
                                CARD_PASSES[0].fetch_add(dispatches, Ordering::Relaxed);
                                cur_slot += chunk_pieces * 2;
                            }
                        }
                    } else {
                        let mut bound_batch: Option<bool> = None;
                        for (buf_gpu, before_gpu, size, runs, total_pieces_u64) in sync_items {
                            let batch_pieces = (runs.len() > 1)
                                .then(|| u32::try_from(total_pieces_u64).ok())
                                .flatten()
                                .and_then(|t| Some((t, take_card_jobs(t, jobs_cap, &mut out_counted)?)));
                            if let Some((total_pieces, first_job)) = batch_pieces {
                                if bound_batch != Some(true) {
                                    list.SetComputeRootSignature(&shared.batch_root);
                                    list.SetPipelineState(&shared.batch_pso);
                                    list.SetComputeRootShaderResourceView(2, jobs_gpu);
                                    list.SetComputeRootUnorderedAccessView(4, differs_gpu);
                                    bound_batch = Some(true);
                                }
                                list.SetComputeRootShaderResourceView(1, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(3, before_gpu);
                                let mut out = (shared.jobs.1 as *mut [u32; 2]).add(first_job as usize);
                                for run in &runs {
                                    for p in 0..run.pieces {
                                        out.write([run.first + p, 0]);
                                        out = out.add(1);
                                    }
                                }
                                let dispatches = card_batch_pass(list, runs[0].skew, size, first_job, total_pieces, 0);
                                CARD_PASSES[0].fetch_add(dispatches, Ordering::Relaxed);
                            } else {
                                if bound_batch != Some(false) {
                                    list.SetComputeRootSignature(&shared.root);
                                    list.SetPipelineState(&shared.pso);
                                    list.SetComputeRootUnorderedAccessView(3, differs_gpu);
                                    bound_batch = Some(false);
                                }
                                list.SetComputeRootShaderResourceView(1, buf_gpu);
                                list.SetComputeRootUnorderedAccessView(2, before_gpu);
                                CARD_PASSES[0].fetch_add(runs.len() as u64, Ordering::Relaxed);
                                for run in runs {
                                    card_pass(list, &run, size, 0, 0);
                                }
                            }
                        }
                    }
                    if let Some(list7) = &enhanced_list7
                        && !post_hash_eb.is_empty()
                    {
                        let group = D3D12_BARRIER_GROUP {
                            Type: D3D12_BARRIER_TYPE_BUFFER,
                            NumBarriers: post_hash_eb.len() as u32,
                            Anonymous: D3D12_BARRIER_GROUP_0 { pBufferBarriers: post_hash_eb.as_ptr() },
                        };
                        list7.Barrier(&[group]);
                        crate::barstat::enhanced(0, post_hash_eb.len(), 0);
                        post_hash_eb.clear();
                    }
                    if let Some(cross_job) = fused_cross.take() {
                        step = "cross::record_on_open_list";
                        super::cross::record_on_open_list(
                            self,
                            list,
                            &cross_job.ops,
                            cross_job.uploads,
                            cross_job.slot,
                        )?;
                    }
                    crate::cardmeter::end(list, timed);
                    #[cfg(feature = "diagnostics")]
                    wbi::end_standalone(list, wbi_tok, "card_sync");
                    step = "list.Close";
                    list.Close()?;
                    #[cfg(feature = "diagnostics")]
                    wbi::probe_detail(&self.device, "card_record_after_close", || {
                        let own_bytes = own.as_ref().map_or(0, send::Own::used_bytes);
                        format!("dirty={} own_bytes={own_bytes}", dirty.len())
                    });
                    step = "list.cast";
                    let sync_cl: ID3D12CommandList = list.cast()?;
                    if defer_sync {
                        deferred_sync = Some(sync_cl);
                        #[cfg(feature = "diagnostics")]
                        {
                            deferred_sync_wbi = wbi_tok.0;
                        }
                    } else {
                        #[cfg(feature = "diagnostics")]
                        let sync_exec = {
                            wbi::check_removed(&self.device, "before_card_sync");
                            wbi::note_exec(0, wbi_tok.0, "card_sync".to_owned())
                        };
                        let sync_batch = crate::cardmeter::prepare_submit_graphics(
                            crate::cardmeter::QueueKind::Direct,
                            list,
                        );
                        crate::residency::execute_command_lists(&self.queue, &[Some(sync_cl)]);
                        non_deferred_sync_meter = Some(sync_batch);
                        #[cfg(feature = "diagnostics")]
                        wbi::check_sync_point(&self.device, &self.queue, "card_sync", Some(sync_exec));
                    }
                    Ok(())
                })()
            };
            if let Err(e) = recorded {
                // SAFETY: querying device removal reason on error path only.
                let removed = unsafe { self.device.GetDeviceRemovedReason() };
                fail(format_args!(
                    "host copies in the card's memory could not be brought up to date at {step} (dirty={} own={} removed={removed:?}: {e})",
                    dirty.len(),
                    own.is_some()
                ));
            }
            used.push((false, sync));
        }
        drop(order);
        let mut plan = CardPlan {
            ranges: prepared.ranges,
            sync: deferred_sync,
            sync_meter: non_deferred_sync_meter,
            #[cfg(feature = "diagnostics")]
            sync_wbi: deferred_sync_wbi,
            check: None,
            check_is_compute: is_compute,
            #[cfg(feature = "diagnostics")]
            check_wbi: 0,
            _synced: dirty.into_iter().map(|(shadow, _)| shadow).collect(),
            lists: used,
            sent_as,
            looks,
            sends: own.map(send::Own::memory),
            _fallback_uploads: fallback_uploads,
        };
        if let Some(flight) = prepared.flight {
            let Some(done) = flight.finish() else {
                fail(format_args!("the compare worker produced no result"));
            };
            match done.recorded {
                Ok(list) => {
                    plan.check = Some(list);
                    #[cfg(feature = "diagnostics")]
                    {
                        plan.check_wbi = done.check_wbi;
                    }
                }
                Err(e) => fail(format_args!("the compare of host copies in the card's memory could not be recorded ({e})")),
            }
            plan.lists.push((true, done.check));
        }
        Some(plan)
    }

    /// Fallback when the packed upload cannot be allocated. Snapshot only the dirty
    /// bytes, so later CPU writes cannot change the source of an in-flight copy.
    ///
    /// # Safety
    /// The list is open, ranges are nonempty and within both buffers, and the
    /// caller keeps the destination and the returned upload alive through retirement.
    #[cfg(test)]
    pub(super) unsafe fn snapshot_private_ranges(&self, list: &ID3D12GraphicsCommandList, destination: &ID3D12Resource,
        source: crate::shadow::CpuMapping<'_>, ranges: &[(usize, usize)]) -> ID3D12Resource {
        let bytes = ranges.iter().map(|&(a, b)| b - a).sum::<usize>();
        let (upload, mapped) = self.upload_buffer(bytes as u64).unwrap_or_else(|| {
            fail(format_args!("could not snapshot {bytes} dirty bytes from a private CPU mirror"))
        });
        let mut offset = 0;
        for &(a, b) in ranges {
            // SAFETY: the ranges are inside the mirror and the new mapping fits their sum.
            unsafe {
                std::ptr::copy_nonoverlapping(source.as_ptr().add(a), mapped.add(offset), b - a);
                list.CopyBufferRegion(destination, a as u64, &upload, offset as u64, (b - a) as u64);
            }
            offset += b - a;
        }
        upload
    }

    /// Snapshots dirty `ranges` from a shadow's CPU mirror into a fresh upload
    /// buffer using chunked sub-window mappings so large mirrors stay in cache.
    ///
    /// # Safety
    /// The list is open, ranges are nonempty and within the shadow, and the
    /// caller keeps the shadow and the returned upload alive through retirement.
    pub(super) unsafe fn snapshot_shadow_ranges(&self, list: &ID3D12GraphicsCommandList,
        shadow: &crate::shadow::Shadow, ranges: &[(usize, usize)]) -> ID3D12Resource {
        let bytes = ranges.iter().map(|&(a, b)| b - a).sum::<usize>();
        let (upload, mapped) = self.upload_buffer(bytes as u64).unwrap_or_else(|| {
            fail(format_args!("could not snapshot {bytes} dirty bytes from a private CPU mirror"))
        });
        let mut mapping: Option<crate::shadow::CpuMapping<'_>> = None;
        let mut offset = 0;
        for &(a, b) in ranges {
            if !mapping.as_ref().is_some_and(|m| m.covers(a, b - a)) {
                mapping = Some(shadow.card_data_range(a, b - a));
            }
            // SAFETY: the ranges are inside the mirror and the new mapping fits their sum.
            unsafe {
                std::ptr::copy_nonoverlapping(mapping.as_ref().unwrap().ptr_at(a), mapped.add(offset), b - a);
                list.CopyBufferRegion(&shadow.buffer, a as u64, &upload, offset as u64, (b - a) as u64);
            }
            offset += b - a;
        }
        upload
    }

    /// With [`relay`]: whether the compare's result area is half taken by
    /// plans in the air. It starts from the beginning only when no plan is
    /// out, so the caller lets the flights land first.
    pub(super) fn card_results_low(&self) -> bool {
        let Some(shared) = CARD_SHARED.get() else {
            return false;
        };
        CARD_WORK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .is_some_and(|work| u64::from(work.taken) * 8 > shared.differs.2)
    }

    /// The plan's submission has run and its results were read
    /// ([`Host::card_back`]): its lists are free for the next plan. Called
    /// when nothing of ours is on the card, so the compare's results start
    /// from the beginning again.
    pub(super) fn card_done(&self, plan: CardPlan) {
        if let Some(looks) = plan.looks {
            looks.read();
        }
        if let Some(memory) = plan.sends {
            send::give_back(memory);
        }
        let mut work_guard = CARD_WORK.lock().unwrap_or_else(|e| e.into_inner());
        let Some(work) = work_guard.as_mut() else {
            return;
        };
        for (check, list) in plan.lists {
            crate::cardmeter::cancel_list(&list.1);
            if check {
                if plan.check_is_compute {
                    let mut pool = COMPUTE_PRELUDES.lock().unwrap_or_else(|e| e.into_inner());
                    if pool.len() < 64 {
                        pool.push(list);
                    }
                } else {
                    work.check.push(list);
                }
            } else {
                work.sync.push(list);
            }
        }
        work.out = work.out.saturating_sub(1);
        // With the relay other plans may be on the card, their results
        // not read yet: the area starts again only when none is out.
        if !relay() || work.out == 0 {
            work.taken = 0;
            work.jobs_taken = 0;
            work.check_jobs_taken = 0;
        }
    }
}

/// Pure gate deciding whether `card_check` routes a submission into the
/// single-dispatch `CARD_COMPARE_MULTI_SM6` pass. Collapses both multi-shadow
/// (`raw_groups >= 2`) and single-shadow multi-span (`entries >= 2`) checks
/// into 1 dispatch instead of multiple per-span dispatches.
fn should_use_multi_check(
    multi_available: bool,
    multi_enabled: bool,
    raw_groups_len: usize,
    entries_len: usize,
    total_pieces: u64,
) -> bool {
    multi_available && multi_enabled && (raw_groups_len >= 2 || entries_len >= 2) && total_pieces > 0
}

/// Pure gate deciding whether `card_sync` routes a submission into the
/// single-dispatch `CARD_COMPARE_MULTI_SM6` pass. Collapses both multi-shadow
/// (`sync_items >= 2`) and single-shadow multi-run (`total_runs >= 2`) rehashes.
fn should_use_multi_sync(
    multi_available: bool,
    multi_enabled: bool,
    sync_items_len: usize,
    sync_total_runs: usize,
    sync_total_pieces: u64,
) -> bool {
    multi_available && multi_enabled && (sync_items_len >= 2 || sync_total_runs >= 2) && sync_total_pieces > 0
}

#[cfg(test)]
#[path = "../../tests/unit/host/check.rs"]
mod tests;
