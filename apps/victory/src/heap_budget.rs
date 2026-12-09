//! Room for a full-size scene in the supported Series X retail image (the
//! game, 1.0.2.1). With the scene drawn at the output's 3840x2160
//! (`VICTORY_DLSS_MODE=dlaa`, or `VICTORY_NATIVE_4K=1`) the title stops a
//! few seconds in at its out-of-memory break (+0x2219650): two of its memory
//! budgets are sized for the console's 2560x1440 scene, and both are
//! constants of the image, so telling the title of more memory changes
//! nothing. The two switches below make them bigger before the image is
//! mapped. Every place is checked against the stock image first: another
//! build is refused, not patched. Series S has budgets of its own (the
//! first table, the other immediate) and is left alone.
//!
//! 1. The render-target heap (`VICTORY_RT_HEAP_MB=<MB>`). The title makes
//!    nine heaps at start from one of two tables of sizes in its read-only
//!    data (+0x6186250: 0x50 bytes each, a total and then nine sizes; the
//!    second is the Series X's, 13,312 MB in all). Heap 2 of it (2,199 MB) is
//!    where the scene's render targets go (+0x1e1d4bd: committed at once,
//!    then handed to the allocator at +0x71c2808). A 3840x2160 scene has
//!    2.25 times the pixels and does not fit: the break is reached from
//!    +0x4fac3c0, which found no room for 2 MB or 32 MB. Heap 2 is made the
//!    size asked and the total raised by as much. On an RTX 5090: 6,000 MB
//!    still ran out, 8,000 MB runs, 12,000 MB upset the title's allocator.
//!
//! 2. The scene pool (`VICTORY_SCENE_POOL_MB=<MB>`). A second pool of
//!    64 KiB units (+0x1d488a0: 0x2c60 units, 710 MB, on Series X; reserved
//!    there and checked at +0x2473e83, whose `int3` at +0x2473e88 stopped a
//!    full-size start asking 1,357 MB of it once heap 2 had room). Its
//!    array of one 8-byte entry per unit lies in the title's data, sized
//!    for the stock count (+0x75eaee0): more units ran past it, over a
//!    lookup table's count at +0x760b030, which the next lookup read 60 MB
//!    past the image (an access violation at +0x5524010). So the array
//!    goes to a new zeroed section of its own, big enough, and the four
//!    places that take its address are pointed there, before the count is
//!    raised. 1,600 MB runs.

use anyhow::{Context, Result, ensure};
use victory_loader::PreparedImage;

use super::native_1440p::{RETAIL_BUILD, same};

/// The Series S's table: its total, then nine heap sizes.
const SERIES_S_TABLE: u32 = 0x0618_6250;
/// Heap 2's size in the Series S table.
const SERIES_S_RT_HEAP: u32 = SERIES_S_TABLE + 8 + 2 * 8;
const STOCK_SERIES_S_RT_HEAP: u64 = 0x4FD0_0000;

/// The Series X's table: its total, then nine heap sizes.
const SERIES_X_TABLE: u32 = 0x0618_6250 + 0x50;
/// Heap 2's size in it.
const RT_HEAP: u32 = SERIES_X_TABLE + 8 + 2 * 8;
const STOCK_TOTAL: u64 = 13_312 << 20;
const STOCK_RT_HEAP: u64 = 2_199 << 20;

/// Maximum safe write-combined render-target heap size (`3,840 MiB` = `0xF000_0000`).
///
/// The title's external heap allocator (`xmem_extheap_ctor`) stores byte offsets
/// and lengths in 32-bit `u32` integers, so any size `>= 4,096 MiB` wraps modulo
/// 4 GiB inside the allocator (e.g. `6,000 MiB` wraps to `1,904 MiB`, smaller
/// than stock `2,199 MiB`, while `8,000 MiB` wraps to `3,904 MiB` and wastes
/// 4 GiB of virtual address space). Clamping to `3,840 MiB` gives maximum usable
/// room on 2 MiB pages with zero `u32` wraparound; paired with `wcdemand`,
/// unused pages remain uncommitted.
pub(super) const SAFE_MAX_RT_HEAP_MB: u64 = 3_840;
pub(super) const SAFE_MAX_RT_HEAP_BYTES: u64 = SAFE_MAX_RT_HEAP_MB << 20;

/// Expanded scene/alias pool size (`2,048 MiB` = `0x8000` 64 KiB units) used
/// automatically when hidden high/ultra graphics settings are active.
pub(super) const AUTO_SCENE_POOL_UNITS: u32 = 0x8000;

/// Parses and clamps a `VICTORY_RT_HEAP_MB` specification against the stock
/// heap floor and `xmem_extheap_ctor`'s 32-bit `< 4 GiB` ceiling.
/// Returns `Some((bytes, clamped_from_mb))`.
pub(super) fn parse_rt_heap_mb(spec: &str, series_s: bool) -> Option<(u64, Option<u64>)> {
    let mb: u64 = spec.trim().parse().ok()?;
    let stock_bytes = if series_s { STOCK_SERIES_S_RT_HEAP } else { STOCK_RT_HEAP };
    if mb > 24 * 1024 {
        return None;
    }
    if mb >= 4096 {
        return Some((SAFE_MAX_RT_HEAP_BYTES, Some(mb)));
    }
    let bytes = mb.checked_mul(1 << 20)?;
    (bytes > stock_bytes).then_some((bytes, None))
}

/// Pure check for whether both `VICTORY_RT_HEAP_MB` and `VICTORY_SCENE_POOL_MB`
/// are set high enough to expand the Series X 4K budgets without printing.
pub(super) fn has_explicit_series_x_budget() -> bool {
    let rt_ok = std::env::var("VICTORY_RT_HEAP_MB")
        .ok()
        .and_then(|s| parse_rt_heap_mb(&s, false))
        .is_some();
    rt_ok && scene_pool_asked(false).is_some()
}

/// The size asked for (`VICTORY_RT_HEAP_MB`), clamped to [`SAFE_MAX_RT_HEAP_BYTES`]
/// so `xmem_extheap_ctor` never truncates a `>= 4 GiB` heap size in 32 bits.
pub(super) fn rt_heap_asked(series_s: bool) -> Option<u64> {
    let spec = std::env::var("VICTORY_RT_HEAP_MB").ok()?;
    let (bytes, clamped) = parse_rt_heap_mb(&spec, series_s)?;
    if let Some(raw_mb) = clamped {
        println!(
            "memory         VICTORY_RT_HEAP_MB={raw_mb} exceeds the title allocator's 32-bit limit (<4096 MB); clamped to {} MB",
            SAFE_MAX_RT_HEAP_MB
        );
    }
    Some(bytes)
}

/// Patches `image` for the active console model (`series_s`): heap 2 becomes
/// `bytes` long and that table's total grows by the same delta.
pub(super) fn prepare_rt_heap_for(image: &mut PreparedImage, bytes: u64, series_s: bool) -> Result<()> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the render-target heap is only known for the retail build {RETAIL_BUILD}"
    );
    let (table_rva, heap_rva, expected_heap, expected_total) = if series_s {
        (SERIES_S_TABLE, SERIES_S_RT_HEAP, STOCK_SERIES_S_RT_HEAP, None)
    } else {
        (SERIES_X_TABLE, RT_HEAP, STOCK_RT_HEAP, Some(STOCK_TOTAL))
    };
    let total = u64::from_le_bytes(*field::<8>(image, table_rva)?);
    let heap = u64::from_le_bytes(*field::<8>(image, heap_rva)?);
    ensure!(
        heap == expected_heap && expected_total.is_none_or(|t| total == t),
        "the console heap table is not the stock one (total {total:#x}, heap 2 {heap:#x})"
    );
    ensure!(bytes > heap, "the render-target heap asked for is not bigger than the stock one");
    *field::<8>(image, heap_rva)? = bytes.to_le_bytes();
    *field::<8>(image, table_rva)? = (total + (bytes - heap)).to_le_bytes();
    Ok(())
}

/// Patches `image`: Series X heap 2 is `bytes` long and the total grows by as much.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn prepare_rt_heap(image: &mut PreparedImage, bytes: u64) -> Result<()> {
    prepare_rt_heap_for(image, bytes, false)
}

/// The two loads of the pool's unit count (`mov eax, <Series S>; mov esi,
/// <Series X>`, 10 bytes): bytes `1..5` hold Series S (`0x1290`), bytes
/// `6..10` hold Series X (`0x2C60`).
const SCENE_POOL_UNITS: u32 = 0x01d4_88ac;
const STOCK_SCENE_POOL: &str = "24ee573f2d52472e3a964bcf583618cb9f02f00ec4d9d98735fdab6bd3034a88";
const STOCK_UNITS_S: u32 = 0x1290;
const STOCK_UNITS: u32 = 0x2c60;

/// `VICTORY_SCENE_POOL_MB=<MB>`: the pool's size, as its count of 64 KiB
/// units (more than stock, less than 4,096 MB).
pub(super) fn scene_pool_asked(series_s: bool) -> Option<u32> {
    let mb: u32 = std::env::var("VICTORY_SCENE_POOL_MB").ok()?.trim().parse().ok()?;
    let units = mb.checked_mul(16)?;
    let floor = if series_s { STOCK_UNITS_S } else { STOCK_UNITS };
    (units > floor && units <= 0xffff).then_some(units)
}

/// Patches `image`: the selected console's scene pool becomes `units` of
/// 64 KiB, and its per-unit array lies in a section of its own, whose RVA is returned.
pub(super) fn prepare_scene_pool_for(image: &mut PreparedImage, units: u32, series_s: bool) -> Result<u32> {
    ensure!(
        image.original_hash.to_hex().as_str() == RETAIL_BUILD,
        "the scene pool is only known for the retail build {RETAIL_BUILD}"
    );
    let floor = if series_s { STOCK_UNITS_S } else { STOCK_UNITS };
    ensure!(units > floor && units <= 0xffff, "the scene pool asked for is not bigger than the stock one");
    ensure!(same(&field::<10>(image, SCENE_POOL_UNITS)?[..], STOCK_SCENE_POOL), "unexpected scene pool unit counts");
    let array = relocate_unit_array(image, units)?;
    let span = if series_s { 1..5 } else { 6..10 };
    field::<10>(image, SCENE_POOL_UNITS)?[span].copy_from_slice(&units.to_le_bytes());
    Ok(array)
}

/// Patches `image`: the Series X's scene pool is `units` of 64 KiB, and its
/// per-unit array lies in a section of its own, whose RVA is returned.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn prepare_scene_pool(image: &mut PreparedImage, units: u32) -> Result<u32> {
    prepare_scene_pool_for(image, units, false)
}

/// The only four places that take the per-unit array's address, each a
/// 7-byte `lea reg, [rip+disp]` (its RVA and the stock bytes' hash): the
/// pool's allocation and check (three) and its reservation, which fills the
/// array. Nothing else in the code addresses the array or inside it (every
/// RIP-relative displacement of `.text` into its range was looked at).
const UNIT_ARRAY_LEAS: [(u32, &str); 4] = [
    (0x0247_3fa1, "b7518a48bc0007deaa9966263959502315c9561f0fbc5ef8bb2623f6f104ab2a"),
    (0x0247_4079, "16882fd85dc4b9c44488bb550045230deb00eadcb0221819e2a1b67b845321bb"),
    (0x0247_40ec, "4a927d3bf20744b6f3eb7094de6a6ac4fb05b379da6857c8e201b614de915c4a"),
    (0x05eb_278d, "91f9b4974217482cdbfa4505b428080afa2e8b1fb49d5e8b22983da0ef30bdf8"),
];

/// Points the four `lea`s at a new uninitialised section of `units` entries
/// and returns its RVA. Everything is checked before anything is written.
fn relocate_unit_array(image: &mut PreparedImage, units: u32) -> Result<u32> {
    for &(rva, stock) in &UNIT_ARRAY_LEAS {
        ensure!(same(&field::<7>(image, rva)?[..], stock), "the scene pool's array is not taken where the stock image takes it (+{rva:#x})");
    }
    let section = add_section(image, b".vicpool", units as usize * 8 + 0x1000)?;
    for &(rva, _) in &UNIT_ARRAY_LEAS {
        let disp = i32::try_from(i64::from(section) - (i64::from(rva) + 7)).context("the new array is out of reach")?;
        field::<7>(image, rva)?[3..7].copy_from_slice(&disp.to_le_bytes());
    }
    Ok(section)
}

/// Appends an uninitialised read-write section of at least `size` bytes
/// after the image's last one and returns its RVA. The Windows loader maps
/// it zeroed. Refused unless the headers have an empty slot for it and the
/// last section ends at the image's size.
fn add_section(image: &mut PreparedImage, name: &[u8; 8], size: usize) -> Result<u32> {
    const UNINITIALISED_READ_WRITE: u32 = 0xc000_0080;
    let b = &mut image.bytes;
    let u16_at = |b: &[u8], o: usize| b.get(o..o + 2).map(|v| u16::from_le_bytes([v[0], v[1]]));
    let u32_at = |b: &[u8], o: usize| b.get(o..o + 4).map(|v| u32::from_le_bytes([v[0], v[1], v[2], v[3]]));
    let short = "incomplete image headers";
    let pe = u32_at(b, 0x3c).context(short)? as usize;
    ensure!(b.get(pe..pe + 4) == Some(b"PE\0\0".as_slice()), "no PE header");
    let file = pe + 4;
    let count = usize::from(u16_at(b, file + 2).context(short)?);
    let optional = file + 20;
    ensure!(u16_at(b, optional) == Some(0x20b), "not a PE32+ image");
    let align = u32_at(b, optional + 32).context(short)?;
    ensure!(align.is_power_of_two(), "unexpected section alignment");
    let size_of_image_at = optional + 56;
    let headers = u32_at(b, optional + 60).context(short)? as usize;
    let table = optional + usize::from(u16_at(b, file + 16).context(short)?);
    let slot = table + count * 40;
    ensure!(slot + 40 <= headers && headers <= b.len(), "no room in the headers for another section");
    ensure!(b[slot..slot + 40].iter().all(|&x| x == 0), "the next section header slot is not empty");
    // Each section's virtual address plus its virtual size.
    let end = (0..count)
        .filter_map(|i| u32_at(b, table + i * 40 + 12)?.checked_add(u32_at(b, table + i * 40 + 8)?))
        .max()
        .context("no sections")?;
    let rva = end.checked_next_multiple_of(align).context("image too big")?;
    ensure!(Some(rva) == u32_at(b, size_of_image_at), "the last section does not end at the image's size");
    let virtual_size = u32::try_from(size).ok().and_then(|s| s.checked_next_multiple_of(align)).context("section too big")?;
    let new_size = rva.checked_add(virtual_size).context("image too big")?;
    b[slot..slot + 8].copy_from_slice(name);
    b[slot + 8..slot + 12].copy_from_slice(&virtual_size.to_le_bytes());
    b[slot + 12..slot + 16].copy_from_slice(&rva.to_le_bytes());
    // (No raw data: its size and pointer stay zero.)
    b[slot + 36..slot + 40].copy_from_slice(&UNINITIALISED_READ_WRITE.to_le_bytes());
    b[file + 2..file + 4].copy_from_slice(&u16::try_from(count + 1).context("too many sections")?.to_le_bytes());
    b[size_of_image_at..size_of_image_at + 4].copy_from_slice(&new_size.to_le_bytes());
    image.info.size_of_image = new_size;
    Ok(rva)
}

fn field<const N: usize>(image: &mut PreparedImage, rva: u32) -> Result<&mut [u8; N]> {
    let offset = image.info.rva_to_file_offset(rva).context("memory budget field missing")? as usize;
    image
        .bytes
        .get_mut(offset..offset + N)
        .context("incomplete memory budget field")?
        .try_into()
        .context("invalid memory budget field length")
}

#[cfg(test)]
#[path = "../tests/unit/heap_budget.rs"]
mod tests;
