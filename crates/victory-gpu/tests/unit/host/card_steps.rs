use super::*;

fn place(from: usize, src: usize, len: usize, level: u32, slot: bool) -> Place {
    Place { from, src, len, level, slot, at: 0 }
}

/// Every place's bytes lie in a span of its host copy and level, as far
/// from the span's start in the buffer as in title memory; spans do not
/// meet; slots are on 256 bytes.
fn laid_out_right(places: &[Place], spans: &[Span]) {
    for p in places {
        assert!(!p.slot || p.at.is_multiple_of(256), "{p:?}");
        spans
            .iter()
            .find(|s| {
                places[s.first].from == p.from
                    && s.level == p.level
                    && s.src <= p.src
                    && p.src + p.len <= s.src + s.len
                    && s.at + (p.src - s.src) as u64 == p.at
            })
            .unwrap_or_else(|| panic!("no span holds {p:?}: {spans:?}"));
    }
    let mut by_at: Vec<(u64, u64)> = spans.iter().map(|s| (s.at, s.at + s.len as u64)).collect();
    by_at.sort_unstable();
    assert!(by_at.windows(2).all(|w| w[0].1 <= w[1].0), "{by_at:?}");
}

/// The fills of one frame's constant buffers, one after the other in the
/// title's ring: one copy instead of one each.
#[test]
fn places_next_to_each_other_are_one_copy() {
    let mut places: Vec<Place> =
        (0..40).map(|n| place(7, 0x1000 + n * 0x300, if n % 2 == 0 { 0x290 } else { 0x1e0 }, 0, true)).collect();
    let spans = lay_out(&mut places, 4096);
    assert_eq!(spans.len(), 1);
    laid_out_right(&places, &spans);
}

#[test]
fn push_coalesced_direct_merges_contiguous_runs_and_splits_non_contiguous() {
    let mut out: Vec<(usize, u64, usize, u64, u64)> = Vec::new();
    push_coalesced_direct(&mut out, 1, 0x100, 10, 0x0, 0x80, PartialEq::eq, PartialEq::eq);
    push_coalesced_direct(&mut out, 1, 0x180, 10, 0x80, 0x40, PartialEq::eq, PartialEq::eq);
    // Gap in src offset: does not merge.
    push_coalesced_direct(&mut out, 1, 0x200, 10, 0xc0, 0x40, PartialEq::eq, PartialEq::eq);
    // Different dst buffer: does not merge.
    push_coalesced_direct(&mut out, 1, 0x240, 11, 0x100, 0x40, PartialEq::eq, PartialEq::eq);
    assert_eq!(
        out,
        vec![
            (1, 0x100, 10, 0x0, 0xc0),
            (1, 0x200, 10, 0xc0, 0x40),
            (1, 0x240, 11, 0x100, 0x40),
        ]
    );
}

/// Gaps over the limit, other host copies and other levels are copies of
/// their own.
#[test]
fn far_places_other_copies_and_levels_are_apart() {
    let mut places = vec![
        place(7, 0x1000, 0x100, 0, true),
        place(7, 0x1100, 0x100, 0, true),
        place(7, 0x1200 + 8192, 0x100, 0, true),
        place(9, 0x1300, 0x100, 0, true),
        place(7, 0x1400, 0x100, 1, false),
    ];
    let spans = lay_out(&mut places, 4096);
    assert_eq!(spans.len(), 4);
    laid_out_right(&places, &spans);
}

/// A slot place not on 256 bytes in title memory gets a copy of its own
/// on 256 bytes here; other places off 256 bytes keep their offset.
#[test]
fn slots_stay_on_256_bytes() {
    let mut places = vec![
        place(7, 0x1000, 0x100, 0, true),
        place(7, 0x1110, 0x40, 0, true),
        place(7, 0x1150, 0x40, 0, false),
        place(7, 0x1200, 0x100, 0, true),
    ];
    let spans = lay_out(&mut places, 4096);
    laid_out_right(&places, &spans);
    assert_eq!(places[1].at % 256, 0);
    assert_eq!(places[2].at % 256, 0x50);
    assert!(spans.len() <= 3, "{spans:?}");
}

/// No joining: every place its own copy on 256 bytes, as before.
#[test]
fn no_gap_is_a_copy_for_each_place() {
    let mut places: Vec<Place> = (0..5).rev().map(|n| place(7, 0x1010 + n * 0x100, 0x80, 0, n % 2 == 0)).collect();
    let spans = lay_out(&mut places, 0);
    assert_eq!(spans.len(), 5);
    assert!(places.iter().enumerate().all(|(i, p)| p.at == i as u64 * 256));
    laid_out_right(&places, &spans);
}

/// Places that overlap or repeat share the bytes.
#[test]
fn overlapping_places_share_bytes() {
    let mut places = vec![place(7, 0x2000, 0x200, 0, true), place(7, 0x2100, 0x200, 0, false), place(7, 0x2000, 0x40, 0, true)];
    let spans = lay_out(&mut places, 4096);
    assert_eq!(spans.len(), 1);
    assert_eq!(spans[0].len, 0x300);
    laid_out_right(&places, &spans);
}

#[test]
fn largest_join_gap_does_not_wrap() {
    let mut places = vec![place(7, 0x1000, 0x100, 0, true), place(7, 0x4000, 0x100, 0, true)];
    let spans = lay_out(&mut places, usize::MAX);
    assert_eq!(spans.len(), 1);
    laid_out_right(&places, &spans);
}

fn copy(dst: usize, src: usize, len: usize, asked: bool) -> Does {
    Does::Copy { dst, src, len, asked }
}

fn fill(src: usize, len: usize, asked: bool) -> Does {
    Does::Fill { src, len, asked, to: true, slot: true }
}

fn stuck(src: usize, len: usize) -> Does {
    Does::Fill { src, len, asked: false, to: false, slot: false }
}

/// [`plan_with`] without fills served by copies at their place.
fn plan(does: &[Does], stage: u32, by_order: bool, behind: &mut Option<(usize, usize)>) -> Result<Vec<(usize, u32)>, &'static str> {
    plan_with(does, stage, by_order, false, behind, &mut Vec::new())
}

/// What is done on the card, as (place, level), in stage 2.
fn planned(does: &[Does]) -> Vec<(usize, u32)> {
    plan(does, 2, true, &mut None).unwrap()
}

/// Only what is asked for is taken, all of it, and a step that stands
/// in none of their ways stays where it is.
#[test]
fn steps_apart_from_one_another_are_taken() {
    let does = [
        copy(1000, 5000, 100, false),
        fill(2000, 64, true),
        Does::Refresh { shadow: 1, from: 0, to: 9000 },
        copy(3000, 6000, 100, true),
        fill(1000, 64, false),
        Does::Read { from: 3100, to: 4000, asked: false },
        stuck(3100, 5),
    ];
    assert_eq!(planned(&does), [(1, 0), (3, 0)]);
    // Two fills of the same bytes.
    assert_eq!(plan(&[fill(0, 64, true), fill(32, 64, true)], 1, true, &mut None), Ok(vec![(0, 0), (1, 0)]));
    assert_eq!(plan(&[fill(0, 64, false)], 1, true, &mut None), Ok(vec![]));
    // Ends that touch are apart.
    let does = [
        copy(1000, 5000, 100, true),
        copy(900, 9000, 100, false),
        copy(1100, 9000, 5, false),
        copy(4900, 9000, 100, false),
    ];
    assert_eq!(planned(&does), [(0, 0)]);
}

/// What depends on a taken step, or it on it, is taken too, on the level
/// the order of the steps asks for.
#[test]
fn steps_that_depend_on_one_another_are_taken_in_order() {
    let taken = copy(1000, 5000, 100, true);
    // Reads what it writes, behind and ahead of it.
    assert_eq!(planned(&[taken, fill(1099, 64, false)]), [(0, 0), (1, 1)]);
    assert_eq!(planned(&[fill(1099, 64, false), taken]), [(0, 0), (1, 1)]);
    assert_eq!(planned(&[taken, copy(7000, 1050, 10, false)]), [(0, 0), (1, 1)]);
    // Writes what it reads, and what it writes.
    assert_eq!(planned(&[copy(5099, 9000, 1, false), taken]), [(0, 0), (1, 1)]);
    assert_eq!(planned(&[taken, copy(5099, 9000, 1, false)]), [(0, 0), (1, 1)]);
    assert_eq!(planned(&[taken, copy(999, 9000, 2, false)]), [(0, 0), (1, 1)]);
    // The same list twice.
    assert_eq!(planned(&[taken, taken]), [(0, 0), (1, 1)]);
    // A chain, with steps apart from it in between, and two fills of one
    // copy on one level.
    let does = [
        copy(8000, 7000, 50, false),
        taken,
        copy(2000, 1010, 20, false),
        fill(90_000, 10, false),
        fill(2000, 20, false),
        fill(2010, 20, true),
        copy(1000, 2005, 5, false),
        fill(1000, 100, false),
    ];
    assert_eq!(planned(&does), [(1, 0), (2, 1), (4, 2), (5, 2), (6, 2), (7, 3)]);
    // A fill is in nobody's way.
    assert_eq!(planned(&[taken, fill(5000, 100, false)]), [(0, 0)]);
    // A copy ahead that a taken one only shares its source with.
    assert_eq!(planned(&[copy(7000, 5000, 10, false), taken]), [(1, 0)]);
}

/// A copy at its place in a list is in the way of what reads or writes its
/// bytes behind it, not of what did ahead of it.
#[test]
fn copies_at_their_place_stand_in_the_way_of_what_is_behind_them() {
    let placed = Does::Placed { dst: 2000, src: 3000, len: 64 };
    let behind = |does: &[Does]| {
        let mut found = None;
        let refused = plan(does, 2, true, &mut found);
        assert!(refused.is_ok() || found.is_some() && refused == Err(BEHIND_PLACED));
        assert_eq!(plan(does, 2, false, &mut None).is_err(), does.len() > 1 && !matches!(does, [_, Does::Fill { src: 5000, .. }]));
        found
    };
    assert_eq!(behind(&[fill(2032, 64, true), placed]), None);
    assert_eq!(behind(&[placed, fill(2032, 64, true)]), Some((0, 1)));
    assert_eq!(behind(&[placed, fill(5000, 64, true)]), None);
    assert_eq!(behind(&[fill(2000, 8, true), placed, fill(2000, 8, true)]), Some((1, 2)));
    // One that writes what it copies from, and one that writes over it.
    assert_eq!(behind(&[copy(3000, 5000, 8, true), placed]), None);
    assert_eq!(behind(&[placed, copy(3000, 5000, 8, true)]), Some((0, 1)));
    assert_eq!(behind(&[copy(2060, 5000, 8, true), placed]), None);
    assert_eq!(behind(&[placed, copy(2060, 5000, 8, true)]), Some((0, 1)));
}

/// With `VICTORY_PLACED_FILLS`: (what is done in front, fills served by a
/// copy at its place), or why not.
fn serving(does: &[Does]) -> Result<(Vec<(usize, u32)>, Vec<(usize, usize)>), &'static str> {
    let mut served = Vec::new();
    plan_with(does, 2, true, true, &mut None, &mut served).map(|chosen| (chosen, served))
}

/// A fill behind a copy at its place that reads only what the copy writes
/// is given the copy's bytes and stands in nobody's way; anything else
/// behind the copy that touches its bytes refuses as before.
#[test]
fn fills_behind_a_copy_at_its_place_are_shown_its_bytes() {
    let placed = Does::Placed { dst: 2000, src: 3000, len: 64 };
    // Inside it, at its ends, and twice.
    assert_eq!(serving(&[placed, fill(2032, 32, true)]), Ok((vec![], vec![(1, 0)])));
    assert_eq!(serving(&[placed, fill(2000, 64, true), fill(2000, 8, true)]), Ok((vec![], vec![(1, 0), (2, 0)])));
    // Beside it, the others are still done in front; ahead of it, it
    // reads what was there before.
    assert_eq!(serving(&[placed, fill(2000, 8, true), fill(5000, 8, true)]), Ok((vec![(2, 0)], vec![(1, 0)])));
    assert_eq!(serving(&[fill(2000, 8, true), placed]), Ok((vec![(0, 0)], vec![])));
    // Without the switch, refused as before.
    assert_eq!(plan(&[placed, fill(2032, 32, true)], 2, true, &mut None), Err(BEHIND_PLACED));
    // Past its end: part of it is not the copy's.
    assert_eq!(serving(&[placed, fill(2032, 64, true)]), Err(BEHIND_PLACED));
    // A later copy at its place over part of it decides, and does not
    // hold all of it.
    let over = Does::Placed { dst: 2040, src: 4000, len: 8 };
    assert_eq!(serving(&[placed, over, fill(2000, 64, true)]), Err(BEHIND_PLACED));
    assert_eq!(serving(&[placed, over, fill(2040, 8, true)]), Ok((vec![], vec![(2, 1)])));
    // Something behind it reads its bytes on the CPU: title memory, where
    // they are only once the flights have landed.
    assert_eq!(serving(&[placed, fill(2000, 8, true), Does::Read { from: 2010, to: 2012, asked: false }]), Err(BEHIND_PLACED));
    assert_eq!(serving(&[placed, fill(2000, 8, true), fill(2050, 4, false)]), Err(BEHIND_PLACED));
    assert_eq!(serving(&[placed, fill(2000, 8, true), Does::Placed { dst: 6000, src: 2010, len: 8 }]), Err(BEHIND_PLACED));
    // A copy behind it in its way still refuses.
    assert_eq!(serving(&[placed, fill(2000, 8, true), copy(2000, 5000, 8, true)]), Err(BEHIND_PLACED));
}

/// Whatever the steps, done level by level (in a level every read
/// before every write) they read and leave what they read and leave one
/// after the other, the CPU's steps ahead of all of them.
#[test]
fn levels_do_what_the_order_does() {
    let mut seed = 12345u32;
    let mut random = move |n: u32| {
        seed = seed.wrapping_mul(1_103_515_245).wrapping_add(12345);
        (seed >> 16) % n
    };
    let (mut done, mut refused) = (0, 0);
    for _ in 0..4000 {
        let does: Vec<Does> = (0..2 + random(9))
            .map(|_| {
                let (at, other, len) = (random(60) as usize, random(60) as usize, 1 + random(8) as usize);
                let asked = random(4) == 0;
                match random(8) {
                    0..4 => copy(at, other, len, asked),
                    4..6 => fill(at, len, asked),
                    6 => stuck(at, len),
                    _ => Does::Read { from: at, to: at + len, asked: false },
                }
            })
            .collect();
        let Ok(chosen) = plan(&does, 2, true, &mut None) else {
            refused += 1;
            continue;
        };
        done += 1;
        let start: Vec<u32> = (0..80).collect();
        // One after the other: what each reads, and what is left.
        let mut memory = start.clone();
        let mut wanted = Vec::new();
        for d in &does {
            let (from, to) = match *d {
                Does::Read { from, to, .. } => (from, to),
                _ => reads_writes(d).unwrap().0,
            };
            wanted.push(memory[from..to].to_vec());
            if let Does::Copy { dst, src, len, .. } = *d {
                memory.copy_within(src..src + len, dst);
            }
        }
        // The CPU's, then the card's.
        let mut cpu = start.clone();
        let taken = |i: usize| chosen.iter().any(|c| c.0 == i);
        for (i, d) in does.iter().enumerate().filter(|&(i, _)| !taken(i)) {
            let (from, to) = match *d {
                Does::Read { from, to, .. } => (from, to),
                _ => reads_writes(d).unwrap().0,
            };
            assert_eq!(cpu[from..to], wanted[i][..], "step {i} of {does:?}");
            if let Does::Copy { dst, src, len, .. } = *d {
                cpu.copy_within(src..src + len, dst);
            }
        }
        let mut card = cpu.clone();
        for level in 0..=chosen.iter().map(|c| c.1).max().unwrap_or(0) {
            let of: Vec<usize> = chosen.iter().filter(|c| c.1 == level).map(|c| c.0).collect();
            let before = card.clone();
            for i in of {
                let ((from, to), (dst, _)) = reads_writes(&does[i]).unwrap();
                assert_eq!(before[from..to], wanted[i][..], "step {i} of {does:?}: {chosen:?}");
                if matches!(does[i], Does::Copy { .. }) {
                    card[dst..dst + to - from].copy_from_slice(&before[from..to]);
                }
            }
        }
        assert_eq!(card, memory, "{does:?}: {chosen:?}");
    }
    assert!(done > 500 && refused > 100, "{done} {refused}");
}

#[test]
fn steps_in_the_way_are_refused() {
    let taken = copy(1000, 5000, 100, true);
    assert!(plan(&[taken, Does::Run], 2, true, &mut None).is_err());
    // A texture that itself waits for flights; a fill that cannot be
    // taken but waits.
    assert!(plan(&[taken, Does::Read { from: 1, to: 2, asked: true }], 2, true, &mut None).is_err());
    assert!(plan(&[Does::Fill { src: 1, len: 1, asked: true, to: false, slot: false }], 2, true, &mut None).is_err());
    // Reads on the CPU of what it writes: behind it, not ahead of it.
    for read in [Does::Read { from: 900, to: 1001, asked: false }, stuck(1050, 3)] {
        assert!(plan(&[taken, read], 2, true, &mut None).is_err(), "{read:?} behind");
        assert_eq!(planned(&[read, taken]), [(1, 0)], "{read:?} ahead");
    }
    // Also of what is taken along.
    assert!(plan(&[taken, copy(3000, 1000, 10, false), stuck(3005, 1)], 2, true, &mut None).is_err());
    // Into itself, and copies without stage 2.
    assert!(plan(&[copy(1000, 1050, 100, true)], 2, true, &mut None).is_err());
    assert!(plan(&[taken], 1, true, &mut None).is_err());
    assert!(plan(&[fill(1000, 4, true), copy(1000, 5000, 100, false)], 1, true, &mut None).is_err());
}

#[test]
fn a_refresh_of_another_host_copy_is_seen() {
    let does = [Does::Refresh { shadow: 7, from: 100, to: 200 }];
    assert!(!elsewhere(&does, 7, 100, 200));
    assert!(elsewhere(&does, 8, 199, 300));
    assert!(!elsewhere(&does, 8, 200, 300));
}

/// A value written behind a flight, or a read-back, is in no host copy
/// before it lands.
#[test]
fn what_no_host_copy_holds_is_refused() {
    let writers = [Writer { shadow: None, from: 100, to: 108, copy: false }];
    assert!(holder(&writers, 104, 120).is_err());
}

/// A flight's `texture_back_ranges` reach title memory only when `texback::land`
/// runs at landing: `writers` records `Writer { shadow: None }` for them so
/// `holder` refuses to serve stale `Shadow` bytes over `[from, to)`.
#[test]
fn flight_texture_back_ranges_refuse_stale_shadow_holder() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    const LEN: usize = 64 << 10;
    // SAFETY: private committed test pages kept alive for the registered Shadow.
    let start = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT, PAGE_READWRITE) } as usize;
    assert_ne!(start, 0);
    crate::shadow::register(start, start as u64, LEN as u64);
    let shadow = crate::shadow::find(start as u64, 64).expect("registered shadow");
    // Without an in-flight texture readback, the registered Shadow holds `[start + 256, start + 320)`.
    assert!(holder(&[], start + 256, start + 320).is_ok());

    let items = [Late::Run(Flight {
        number: 1,
        fence: 1,
        compute_fence: 0,
        lists: Vec::new(),
        order: Vec::new(),
        card: None,
        back: vec![(shadow.clone(), vec![(start, start + 4096)])],
        own: None,
        cross: None,
        mid_cross: Vec::new(),
        preludes: None,
        noncarded_reads: std::sync::Arc::new(Vec::new()),
        back_copy_ranges: Vec::new(),
        texture_back_ranges: vec![(start + 256, start + 512)],
    })];
    let active = writers(&items);
    assert!(
        active.iter().any(|w| w.shadow.is_none() && (w.from, w.to) == (start + 256, start + 512) && !w.copy),
        "writers must record Writer {{ shadow: None }} for flight.texture_back_ranges"
    );
    // Overlapping the pending texture readback refuses the stale Shadow copy.
    assert_eq!(holder(&active, start + 300, start + 364).err(), Some("a read-back or a value behind a flight is written there"));
    // Non-overlapping bytes in the same Shadow remain accessible.
    assert!(holder(&active, start + 1024, start + 1088).is_ok());
}

/// Reads are all before writes, between two buffers and within one, and
/// the buffers are usable in the lists that follow in the same call.
#[test]
fn the_card_copies_what_is_recorded() {
    let Some(host) = host() else {
        return; // no host GPU
    };
    let (a, a_data) = host.shared_buffer(1 << 16).unwrap();
    let (b, b_data) = host.shared_buffer(1 << 16).unwrap();
    // SAFETY: mappings of 64 KiB.
    let (a_bytes, b_bytes) =
        unsafe { (std::slice::from_raw_parts_mut(a_data, 1 << 16), std::slice::from_raw_parts_mut(b_data, 1 << 16)) };
    for (i, (x, y)) in a_bytes.iter_mut().zip(b_bytes.iter_mut()).enumerate() {
        (*x, *y) = (i as u8 ^ (i >> 8) as u8, 0xee);
    }
    let was = a_bytes.to_vec();
    let own = host.own_list().unwrap();
    // Within `a` (there and back), from `a` to `b`, and a read alone.
    record(
        true,
        &own.list.list,
        &own.between,
        &[(&a, 33, 0, 100), (&a, 2000, 256, 100), (&a, 5001, 512, 7), (&a, 9, 1024, 4)],
        &[(&a, 2000, 0, 100), (&a, 33, 256, 100), (&b, 77, 512, 7)],
    );
    // A level behind it, of what it wrote.
    record(false, &own.list.list, &own.between, &[(&b, 77, 2048, 7)], &[(&b, 1077, 2048, 7)]);
    own.list.close();
    // A list behind it that uses the buffers in other ways.
    let next = host.new_list().unwrap();
    let (out, out_data) = host.shared_buffer(1 << 16).unwrap();
    // SAFETY: an open list; live buffers.
    unsafe {
        next.list.CopyBufferRegion(&out, 0, &own.between, 1024, 4);
        next.list.CopyBufferRegion(&b, 4096, &a, 33, 100);
    }
    next.close();
    host.execute(&[&own.list, &next]);
    // With the debug layer (`VICTORY_D3D12_DEBUG=1`, diagnostics).
    assert_eq!(host.log_messages(), None);
    assert_eq!(a_bytes[2000..2100], was[33..133]);
    assert_eq!(a_bytes[33..133], was[2000..2100]);
    assert_eq!(b_bytes[77..84], was[5001..5008]);
    assert_eq!(b_bytes[1077..1084], was[5001..5008]);
    assert_eq!(b_bytes[4096..4196], was[2000..2100]);
    // SAFETY: a mapping of 64 KiB.
    assert_eq!(unsafe { std::slice::from_raw_parts(out_data, 4) }, &was[9..13]);
    assert!(b_bytes[..77].iter().all(|&x| x == 0xee));
    a_bytes[2000..2100].copy_from_slice(&was[2000..2100]);
    a_bytes[33..133].copy_from_slice(&was[33..133]);
    assert_eq!(a_bytes, &was[..]);
    // As the landing does: its next use records anew.
    POOL.lock().unwrap().push(own);
    let own = host.own_list().unwrap();
    own.list.close();
}

/// The whole way, in a process of its own with the relay on:
/// `VICTORY_RELAY=2 VICTORY_CARD_STEPS=2 cargo test -p victory-gpu --lib
/// card_steps -- --ignored --test-threads=1`. A flight's list writes
/// part of what the next submission's copy reads, the title wrote the
/// rest; the copy is done on the card behind the flight, and a second
/// one reads what the first wrote. Title memory ends as on the CPU.
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_CARD_STEPS=2 and a process of its own"]
fn a_copy_behind_a_flight_reads_what_the_flight_wrote() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    const LEN: usize = 4 << 20;
    // Without it (`TEST_UNWATCHED=1`) the title's bytes cannot be put in
    // under a flight's writes: the flights that declared them are waited
    // for.
    let write_watch = if std::env::var_os("TEST_UNWATCHED").is_some() { 0 } else { 0x20_0000 };
    let Some(host) = host() else {
        return;
    };
    assert!(relay_exact() && stage() == 2, "set VICTORY_RELAY=2 VICTORY_CARD_STEPS=2");
    // Two title buffers: in the first a copy within it, from it into the
    // second, and back.
    let (title, start) = {
        // SAFETY: memory of our own, never freed.
        let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT | write_watch, PAGE_READWRITE) }.cast::<u8>();
        assert!(!base.is_null());
        // SAFETY: `LEN` bytes just committed.
        (unsafe { std::slice::from_raw_parts_mut(base, LEN) }, base as usize)
    };
    const HALF: usize = LEN / 2;
    crate::shadow::register(0x1111, start as u64, HALF as u64);
    crate::shadow::register(0x2222, (start + HALF) as u64, HALF as u64);
    let first = crate::shadow::find(start as u64, 64).unwrap();
    let (slow_from, slow_to) = (host.uav_buffer(64 << 20).unwrap(), host.uav_buffer(64 << 20).unwrap());
    let before = DONE[1].load(Ordering::Relaxed);
    let mut lists = Vec::new();
    for round in 0..8usize {
        // The title writes; then a "shader" of a flight writes 300 bytes
        // of what the copy reads, behind some work.
        let seed = |i: usize| (i * 7 + round * 13 + i / 251) as u8;
        for (i, b) in title[4000..6000].iter_mut().enumerate() {
            *b = seed(i);
        }
        let (upload, data) = host.upload_buffer(4096).unwrap();
        for i in 0..300 {
            // SAFETY: inside the mapping.
            unsafe { data.add(i).write(0x80 | (round * 31 + i) as u8) };
        }
        let a = host.new_list().unwrap();
        first.refresh(&a, start as u64, HALF as u64);
        first.gpu_writes(&a, start as u64, HALF as u64);
        // SAFETY: an open list; live buffers.
        unsafe {
            for _ in 0..24 {
                a.list.CopyBufferRegion(&slow_to, 0, &slow_from, 0, 64 << 20);
            }
            a.list.CopyBufferRegion(&first.buffer, 4500, &upload, 0, 300);
            crate::barstat::rb(&a.list, &[transition(&first.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
        }
        a.close();
        host.execute_own(&a);
        // With the flight in the air, beside what it writes.
        for (i, b) in title[5300..5400].iter_mut().enumerate() {
            *b = seed(1300 + i) ^ 0x5c;
        }
        // Thousands of runs of bytes of its own.
        for b in title[1_700_000..1_708_000].iter_mut().step_by(2) {
            *b = 1 + round as u8;
        }
        // Into the second buffer, and within the first.
        let b = host.new_list().unwrap();
        b.defer_copy((start + HALF + 100) as *mut u8, (start + 4001) as *const u8, 1500);
        b.defer_copy((start + 900_001) as *mut u8, (start + 4400) as *const u8, 777);
        b.defer_copy((start + HALF + 10_000) as *mut u8, (start + 1_700_000) as *const u8, 8000);
        // What depends on them: a copy of the first copy, upload memory
        // filled from that, and the first one's bytes copied over.
        b.defer_copy((start + 1_500_000) as *mut u8, (start + HALF + 600) as *const u8, 700);
        let (staging, staged) = b.upload(host, 4096).unwrap();
        b.defer_fill_buffer(&staging, staged, (start + 1_500_100) as *const u8, 500);
        b.defer_copy((start + HALF + 300) as *mut u8, (start + 8000) as *const u8, 64);
        b.close();
        host.execute_own(&b);
        // What the first wrote, read by the next submission.
        let c = host.new_list().unwrap();
        c.defer_copy((start + 1_200_000) as *mut u8, (start + HALF + 100) as *const u8, 1500);
        c.close();
        let number = host.execute_own(&c).flight_number;
        settle_now(WHY_SYNC);
        assert!(FINISHED.load(Ordering::Acquire) >= number);
        let wanted: Vec<u8> = (0..2000)
            .map(|i| match i {
                500..800 => 0x80 | (round * 31 + i - 500) as u8,
                1300..1400 => seed(i) ^ 0x5c,
                _ => seed(i),
            })
            .collect();
        assert!(title[4000..6000] == wanted[..], "what the flight wrote, round {round}");
        // (The copy over the first one's bytes came last.)
        let mut over = wanted[1..1501].to_vec();
        over[200..264].fill(0);
        assert!(title[HALF + 100..HALF + 1600] == over[..], "the copy to the other buffer, round {round}");
        assert!(title[1_500_000..1_500_700] == wanted[501..1201], "the copy behind a copy, round {round}");
        // SAFETY: the mapping, which the flight wrote and has landed.
        let staged = unsafe { std::slice::from_raw_parts(staged, 500) };
        assert!(staged == &wanted[601..1101], "the fill behind it, round {round}");
        assert!(title[900_001..900_778] == wanted[400..1177], "the copy within the buffer, round {round}");
        assert!(title[1_200_000..1_201_500] == over[..], "the copy of the copy, round {round}");
        assert!(title[HALF..HALF + 100].iter().all(|&x| x == 0));
        assert!(title[HALF + 1600..HALF + 10_000].iter().all(|&x| x == 0));
        assert!(title[HALF + 18_000..].iter().all(|&x| x == 0));
        let runs = &title[HALF + 10_000..HALF + 18_000];
        assert!(runs.chunks(2).all(|b| b == [1 + round as u8, 0]), "the runs, round {round}");
        a.keep(&upload);
        lists.extend([a, b, c]);
    }
    assert_eq!(host.log_messages(), None);
    let done = DONE[1].load(Ordering::Relaxed) - before;
    eprintln!("{done} of 48 copies were done on the card, {} submissions waited", DONE[3].load(Ordering::Relaxed));
    eprintln!("settles for title memory under shader writes: {}", LATE_STATS[WHY_STALE].load(Ordering::Relaxed));
    assert!(done >= 20, "only {done} copies were done on the card");
}

const ROOT_CBV_SHADER: &str = r#"
#define RS "CBV(b0), CBV(b1), CBV(b2), UAV(u0)"
cbuffer A : register(b0) { uint4 a0; uint4 a1; };
cbuffer B : register(b1) { uint4 b0; uint4 b1; };
cbuffer C : register(b2) { uint4 c0; uint4 c1; };
RWByteAddressBuffer out_buf : register(u0);
[RootSignature(RS)]
[numthreads(1, 1, 1)]
void main() {
out_buf.Store4(0, a0);
out_buf.Store4(16, a1);
out_buf.Store4(32, b0);
out_buf.Store4(48, b1);
out_buf.Store4(64, c0);
out_buf.Store4(80, c1);
}
"#;

fn root_cbv_pipeline(host: &Host) -> (ID3D12RootSignature, ID3D12PipelineState) {
    let code = compile(ROOT_CBV_SHADER, windows::core::s!("main"), windows::core::s!("cs_5_1")).unwrap();
    // SAFETY: valid compiled bytecode with embedded root signature.
    unsafe {
        let root: ID3D12RootSignature = host.device.CreateRootSignature(0, &code).unwrap();
        let pso: ID3D12PipelineState = host
            .device
            .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                pRootSignature: std::mem::transmute_copy(&root),
                CS: D3D12_SHADER_BYTECODE {
                    pShaderBytecode: code.as_ptr().cast(),
                    BytecodeLength: code.len(),
                },
                ..Default::default()
            })
            .unwrap();
        (root, pso)
    }
}

/// Unaligned root constant buffers in `shared_scratch` (two overlapping an
/// in-flight UAV buffer at `+0x10` and `+0x50` across one or two levels,
/// plus a CPU-filled slot in the middle of the same chunk) are accepted by
/// `plan` with zero refusals, copied into their exact 256-byte-aligned
/// offsets without clobbering adjacent bytes, and read back through
/// `SetComputeRootConstantBufferView` on the host GPU.
#[test]
fn shared_scratch_root_constants_plan_and_record_on_gpu() {
    let Some(host) = host() else {
        return;
    };
    let (root, pso) = root_cbv_pipeline(host);
    let uav_title = vec![0x11u8; 4096];
    let mut cpu_title = vec![0x22u8; 4096];
    for i in 0..0x20usize {
        cpu_title[0x30 + i] = 0x40 + i as u8;
    }
    let (uav_base, cpu_base) = (uav_title.as_ptr() as usize, cpu_title.as_ptr() as usize);

    let list = host.new_list().unwrap();
    let src0 = (uav_base + 0x10) as *const u8;
    let src_cpu = (cpu_base + 0x30) as *const u8;
    let src1 = (uav_base + 0x50) as *const u8;

    let gpu0 = list.fill_scratch_shared((src0 as usize, 0x20), src0, 0x20).unwrap();
    let gpu0_dup = list.fill_scratch(src0, 0x20).unwrap();
    assert_eq!(gpu0_dup, gpu0, "duplicate fill_scratch must reuse the first slot");
    let gpu_cpu = list.fill_scratch_shared((src_cpu as usize, 0x20), src_cpu, 0x20).unwrap();
    let gpu1 = list.fill_scratch_shared((src1 as usize, 0x20), src1, 0x20).unwrap();

    assert_eq!(gpu0 % 256, 0);
    assert_eq!(gpu_cpu, gpu0 + 256);
    assert_eq!(gpu1, gpu0 + 512);
    assert_eq!(list.scratch_kept(), SCRATCH_FIRST);

    // Plan check: stage 1 takes the two UAV-overlapping fills (0 and 2)
    // with 0 refusals and leaves the middle CPU-filled slot (1) on CPU.
    let written = [(uav_base, uav_base + uav_title.len())];
    let (does, steps) = does_of(&written, &[&list]);
    assert_eq!(does.len(), 3);
    assert_eq!(plan(&does, 1, true, &mut None), Ok(vec![(0, 0), (2, 0)]));
    // A buffer fill (`slot: false`) behind a `Placed` copy must report `BEHIND_PLACED`
    // under `VICTORY_PLACED_FILLS` so `cut_for` can split multi-list submissions.
    assert_eq!(
        serving(&[Does::Placed { dst: uav_base, src: uav_base + 0x400, len: 0x100 }, does[0]]),
        Err(BEHIND_PLACED)
    );

    let Some(FillTo::Buffer(chunk0, 0)) = fill_to(&[&list], steps[0]) else {
        panic!("expected FillTo::Buffer(_, 0)");
    };
    let Some(FillTo::Buffer(chunk_cpu, 256)) = fill_to(&[&list], steps[1]) else {
        panic!("expected FillTo::Buffer(_, 256)");
    };
    let Some(FillTo::Buffer(chunk1, 512)) = fill_to(&[&list], steps[2]) else {
        panic!("expected FillTo::Buffer(_, 512)");
    };
    assert_eq!(chunk0.as_raw(), chunk_cpu.as_raw());
    assert_eq!(chunk0.as_raw(), chunk1.as_raw());

    // Verify the middle step's CPU destination is `chunk_ptr + 256`,
    // populate it directly (avoiding `ReadProcessMemory` / `watch` global
    // state in the shared unit-test process; the isolated child-process
    // test below exercises full `run_deferred` + `card_steps` end-to-end),
    // and poison all surrounding bytes of the `shared_scratch` chunk.
    let chunk_ptr = list.shared_scratch.lock().unwrap().chunks[0].0.data as *mut u8;
    assert!(matches!(
        list.deferred().copies[1],
        Step::Fill(dst, src, 0x20, Some(FillTo::SharedChunk(0, 256)))
            if dst == chunk_ptr as usize + 256 && src == cpu_base + 0x30
    ));
    list.deferred().copies.clear();
    // SAFETY: `chunk_ptr` maps `SCRATCH_FIRST` bytes of the shared chunk.
    let chunk_slice = unsafe { std::slice::from_raw_parts_mut(chunk_ptr, 1024) };
    chunk_slice.fill(0xa5);
    chunk_slice[256..256 + 0x20].copy_from_slice(&cpu_title[0x30..0x50]);

    // Simulated Shadow buffer written by an earlier GPU pass, then read at
    // +0x10 (level 0) and +0x50 (level 1, after an intra-buffer GPU copy)
    // into the same shared_scratch chunk.
    let (uav_buf, uav_data) = host.shared_buffer(4096).unwrap();
    // SAFETY: 4096-byte mapping.
    let uav_bytes = unsafe { std::slice::from_raw_parts_mut(uav_data, 4096) };
    for (i, b) in uav_bytes.iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(3) ^ 0x11;
    }
    let writer = host.new_list().unwrap();
    let (patch, patch_data) = host.upload_buffer(256).unwrap();
    for i in 0..0x20usize {
        // SAFETY: inside 256-byte mapping.
        unsafe {
            patch_data.add(i).write(0x80 + i as u8);
            patch_data.add(0x40 + i).write(0xc0 + i as u8);
        }
    }
    // SAFETY: open list, live buffers.
    unsafe {
        writer.list.CopyBufferRegion(&uav_buf, 0x10, &patch, 0, 0x20);
        writer.list.CopyBufferRegion(&uav_buf, 0x200, &patch, 0x40, 0x20);
        writer
            .list
            .ResourceBarrier(&[transition(&uav_buf, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
    }
    writer.close();

    let own = host.own_list().unwrap();
    // Level 0: fill slot 0 (`+0`) from `+0x10`, and copy `+0x200 -> +0x50` in `uav_buf`.
    record(
        true,
        &own.list.list,
        &own.between,
        &[(&uav_buf, 0x10, 0, 0x20), (&uav_buf, 0x200, 256, 0x20)],
        &[(&chunk0, 0, 0, 0x20), (&uav_buf, 0x50, 256, 0x20)],
    );
    // Level 1: fill slot 2 (`+512`) in the SAME shared_scratch chunk from `+0x50`.
    record(false, &own.list.list, &own.between, &[(&uav_buf, 0x50, 512, 0x20)], &[(&chunk1, 512, 512, 0x20)]);
    own.list.close();

    let (out_buf, out_data) = host.shared_buffer(256).unwrap();
    // SAFETY: open list, live root signature, PSO, and 256B-aligned buffers.
    unsafe {
        std::ptr::write_bytes(out_data, 0, 256);
        list.list.SetComputeRootSignature(&root);
        list.list.SetPipelineState(&pso);
        list.list.SetComputeRootConstantBufferView(0, gpu0);
        list.list.SetComputeRootConstantBufferView(1, gpu_cpu);
        list.list.SetComputeRootConstantBufferView(2, gpu1);
        list.list.SetComputeRootUnorderedAccessView(3, out_buf.GetGPUVirtualAddress());
        list.list.Dispatch(1, 1, 1);
    }
    list.close();
    host.execute(&[&writer, &own.list, &list]);
    assert_eq!(host.log_messages(), None);

    // SAFETY: GPU execution finished (`host.execute` waits).
    let got = unsafe { std::slice::from_raw_parts(out_data.cast_const(), 96) };
    let want0: Vec<u8> = (0..0x20u8).map(|i| 0x80 + i).collect();
    let want_cpu: Vec<u8> = (0..0x20u8).map(|i| 0x40 + i).collect();
    let want1: Vec<u8> = (0..0x20u8).map(|i| 0xc0 + i).collect();
    assert_eq!(&got[0..32], &want0[..], "b0 from +0x10");
    assert_eq!(&got[32..64], &want_cpu[..], "b1 CPU-filled slot in same chunk");
    assert_eq!(&got[64..96], &want1[..], "b2 from +0x50 at level 1");
    assert!(chunk_slice[0x20..256].iter().all(|&x| x == 0xa5), "padding after slot 0 clobbered");
    assert!(chunk_slice[256 + 0x20..512].iter().all(|&x| x == 0xa5), "padding after CPU slot clobbered");
    assert!(chunk_slice[512 + 0x20..768].iter().all(|&x| x == 0xa5), "padding after slot 2 clobbered");

    // Pooling & oversized allocation checks on `shared_scratch`.
    let raw_chunk = chunk0.as_raw();
    drop((chunk0, chunk_cpu, chunk1));
    POOL.lock().unwrap().push(own);
    list.reset();
    let list2 = host.new_list().unwrap();
    let _ = list2.fill_scratch_shared((src0 as usize, 0x20), src0, 0x20).unwrap();
    let reused_raw = list2.shared_scratch.lock().unwrap().chunks[0].0.buffer.as_raw();
    assert_eq!(reused_raw, raw_chunk, "SPARE_SHARED must recycle reset shared_scratch chunks");
    let (big_buf, big_gpu, big_at, _) = list2.scratch_alloc_from(&list2.shared_scratch, SCRATCH_CHUNK + 256, true).unwrap();
    let big_buf = big_buf.unwrap();
    assert_eq!(big_at, 0);
    assert_eq!(big_gpu % 256, 0);
    // SAFETY: live oversized buffer.
    assert_eq!(unsafe { big_buf.GetGPUVirtualAddress() }, big_gpu);
    list2.close();
    list2.reset();
    trim_spare_chunks();
}

/// End-to-end submission benchmark & verification on the host GPU: compares
/// `VICTORY_SCRATCH_SHARED=1` (`card_steps` zero-wait GPU handoff) against
/// `VICTORY_SCRATCH_SHARED=0` (upload `scratch`, forcing a flight settle)
/// under `VICTORY_RELAY=2 VICTORY_CARD_STEPS=2`.
#[test]
fn shared_scratch_eliminates_flight_settle_end_to_end() {
    use windows_sys::Win32::System::Memory::{MEM_COMMIT, MEM_RESERVE, PAGE_READWRITE, VirtualAlloc};
    const ENV_MODE: &str = "VICTORY_SCRATCH_E2E_CHILD";
    let Ok(mode) = std::env::var(ENV_MODE) else {
        let Some(_) = host() else {
            return;
        };
        let exe = std::env::current_exe().unwrap();
        for (mode, shared) in [("upload", "0"), ("shared", "1")] {
            let out = std::process::Command::new(&exe)
                .args([
                    "--exact",
                    "host::card_steps::tests::shared_scratch_eliminates_flight_settle_end_to_end",
                    "--nocapture",
                ])
                .env(ENV_MODE, mode)
                .env("VICTORY_RELAY", "2")
                .env("VICTORY_CARD_STEPS", "2")
                .env("VICTORY_SCRATCH_SHARED", shared)
                .output()
                .unwrap();
            let stderr = String::from_utf8_lossy(&out.stderr);
            let stdout = String::from_utf8_lossy(&out.stdout);
            eprint!("{stderr}");
            assert!(out.status.success(), "child ({mode}) failed:\nstdout:\n{stdout}\nstderr:\n{stderr}");
        }
        return;
    };

    let Some(host) = host() else {
        return;
    };
    assert!(relay_exact() && stage() == 2);
    let shared_on = mode == "shared";
    assert_eq!(scratch_shared(), shared_on);

    const LEN: usize = 4 << 20;
    const HALF: usize = LEN / 2;
    const ROUNDS: usize = 8;
    let (title, start) = {
        // SAFETY: private test allocation, kept for child process lifetime.
        let base = unsafe { VirtualAlloc(std::ptr::null(), LEN, MEM_RESERVE | MEM_COMMIT | 0x20_0000, PAGE_READWRITE) }.cast::<u8>();
        assert!(!base.is_null());
        // SAFETY: `LEN` committed bytes.
        (unsafe { std::slice::from_raw_parts_mut(base, LEN) }, base as usize)
    };
    crate::shadow::register(0x3333, start as u64, HALF as u64);
    crate::shadow::register(0x4444, (start + HALF) as u64, HALF as u64);
    let uav_shadow = crate::shadow::find(start as u64, 64).unwrap();
    let (root, pso) = root_cbv_pipeline(host);
    let (slow_from, slow_to) = (host.uav_buffer(64 << 20).unwrap(), host.uav_buffer(64 << 20).unwrap());

    let fills_before = DONE[0].load(Ordering::Relaxed);
    let refused_before = DONE[3].load(Ordering::Relaxed);
    let read_wait_before = LATE_WAITED[WHY_READ].load(Ordering::Relaxed);
    let mut submit_us = Vec::with_capacity(ROUNDS);
    let mut kept = Vec::new();

    for round in 0..ROUNDS {
        for i in 0..0x100usize {
            title[i] = (round * 17 + i * 5 + 3) as u8;
        }
        let (patch, patch_data) = host.upload_buffer(256).unwrap();
        for i in 0..0x10usize {
            // SAFETY: within 256-byte upload buffer.
            unsafe {
                patch_data.add(i).write(0xa0 ^ (round * 29 + i) as u8);
                patch_data.add(0x40 + i).write(0xd0 ^ (round * 37 + i) as u8);
            }
        }
        let flight = host.new_list().unwrap();
        uav_shadow.refresh(&flight, start as u64, HALF as u64);
        uav_shadow.gpu_writes(&flight, start as u64, HALF as u64);
        // SAFETY: open list, live buffers.
        unsafe {
            for _ in 0..24 {
                flight.list.CopyBufferRegion(&slow_to, 0, &slow_from, 0, 64 << 20);
            }
            flight.list.CopyBufferRegion(&uav_shadow.buffer, 0x18, &patch, 0, 0x10);
            flight.list.CopyBufferRegion(&uav_shadow.buffer, 0x50, &patch, 0x40, 0x10);
            flight.list.ResourceBarrier(&[transition(
                &uav_shadow.buffer,
                D3D12_RESOURCE_STATE_COPY_DEST,
                D3D12_RESOURCE_STATE_COMMON,
            )]);
        }
        flight.keep(&patch);
        flight.close();

        // Build `pass` before submitting `flight` so first-round D3D12
        // scratch allocation does not let a fast GPU finish `flight`
        // before `execute_own(&pass)` checks in-flight writes.
        for i in 0..0x20usize {
            title[HALF + 0x30 + i] = 0x60 ^ (round * 11 + i) as u8;
        }
        let (out_buf, out_data) = host.shared_buffer(256).unwrap();
        let pass = host.new_list().unwrap();
        let gpu0 = pass.fill_scratch((start + 0x10) as *const u8, 0x20).unwrap();
        let gpu_cpu = pass.fill_scratch((start + HALF + 0x30) as *const u8, 0x20).unwrap();
        let gpu1 = pass.fill_scratch((start + 0x50) as *const u8, 0x20).unwrap();
        // SAFETY: open list, live buffers and pipeline.
        unsafe {
            std::ptr::write_bytes(out_data, 0, 256);
            pass.list.SetComputeRootSignature(&root);
            pass.list.SetPipelineState(&pso);
            pass.list.SetComputeRootConstantBufferView(0, gpu0);
            pass.list.SetComputeRootConstantBufferView(1, gpu_cpu);
            pass.list.SetComputeRootConstantBufferView(2, gpu1);
            pass.list.SetComputeRootUnorderedAccessView(3, out_buf.GetGPUVirtualAddress());
            pass.list.Dispatch(1, 1, 1);
        }
        pass.keep(&out_buf);
        pass.close();

        host.execute_own(&flight);
        let t0 = std::time::Instant::now();
        let num = host.execute_own(&pass).flight_number;
        submit_us.push(t0.elapsed().as_micros() as u64);

        settle_now(WHY_SYNC);
        assert!(FINISHED.load(Ordering::Acquire) >= num);
        // SAFETY: flight and pass have landed.
        let got = unsafe { std::slice::from_raw_parts(out_data.cast_const(), 96) };
        let want0: Vec<u8> = (0..0x20usize)
            .map(|i| {
                if (0x08..0x18).contains(&i) {
                    0xa0 ^ (round * 29 + (i - 0x08)) as u8
                } else {
                    (round * 17 + (0x10 + i) * 5 + 3) as u8
                }
            })
            .collect();
        let want_cpu: Vec<u8> = (0..0x20usize).map(|i| 0x60 ^ (round * 11 + i) as u8).collect();
        let want1: Vec<u8> = (0..0x20usize)
            .map(|i| {
                if i < 0x10 {
                    0xd0 ^ (round * 37 + i) as u8
                } else {
                    (round * 17 + (0x50 + i) * 5 + 3) as u8
                }
            })
            .collect();
        assert_eq!(&got[0..32], &want0[..], "round {round} b0 (+0x10)");
        assert_eq!(&got[32..64], &want_cpu[..], "round {round} b1 (CPU slot)");
        assert_eq!(&got[64..96], &want1[..], "round {round} b2 (+0x50)");
        kept.extend([flight, pass]);
    }

    assert_eq!(host.log_messages(), None);
    let fills_done = DONE[0].load(Ordering::Relaxed) - fills_before;
    let refused = DONE[3].load(Ordering::Relaxed) - refused_before;
    let read_wait_us = LATE_WAITED[WHY_READ].load(Ordering::Relaxed) - read_wait_before;
    submit_us.sort_unstable();
    let median_us = submit_us[ROUNDS / 2];
    let total_us: u64 = submit_us.iter().sum();
    eprintln!(
        "[RTX bench mode={mode}] rounds={ROUNDS} median_submit={median_us} us total_submit={total_us} us \
         card_fills={fills_done} refused={refused} read_wait={read_wait_us} us samples_us={submit_us:?}"
    );
    if shared_on {
        assert_eq!(refused, 0, "expected 0 refusals with VICTORY_SCRATCH_SHARED=1");
        assert_eq!(fills_done, (ROUNDS * 2) as u64, "expected 2 GPU fills per round");
        assert_eq!(read_wait_us, 0, "expected 0 us WHY_READ wait with VICTORY_SCRATCH_SHARED=1");
    } else {
        assert_eq!(refused, ROUNDS as u64, "expected 1 refusal per round with VICTORY_SCRATCH_SHARED=0");
        assert_eq!(fills_done, 0);
    }
}

#[test]
fn pure_enhanced_card_steps_barriers_stay_buffer_scoped_without_no_access() {
    let (sb, sa, ab, aa) = between_post_reads_barrier();
    assert_eq!(sb, D3D12_BARRIER_SYNC_COPY);
    assert_eq!(sa, D3D12_BARRIER_SYNC(D3D12_BARRIER_SYNC_COPY.0 | D3D12_BARRIER_SYNC_ALL_SHADING.0));
    assert_eq!(ab, D3D12_BARRIER_ACCESS_COPY_DEST);
    assert_eq!(
        aa,
        D3D12_BARRIER_ACCESS(D3D12_BARRIER_ACCESS_COPY_SOURCE.0 | D3D12_BARRIER_ACCESS_CONSTANT_BUFFER.0),
    );
    assert_ne!(sa, D3D12_BARRIER_SYNC_ALL);

    // Source that is also a destination transitions COPY_SOURCE -> COPY_DEST within SYNC_COPY.
    let (sb, sa, ab, aa) = source_post_reads_barrier(true);
    assert_eq!(
        (sb, sa, ab, aa),
        (
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_SYNC_COPY,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COPY_DEST,
        ),
    );
    // Read-only source emits lightweight WAR sync (BUF_SYNC_WRITERS / COMMON, never NO_ACCESS).
    let (sb, sa, ab, aa) = source_post_reads_barrier(false);
    assert_eq!(
        (sb, sa, ab, aa),
        (
            D3D12_BARRIER_SYNC_COPY,
            place::BUF_SYNC_WRITERS,
            D3D12_BARRIER_ACCESS_COPY_SOURCE,
            D3D12_BARRIER_ACCESS_COMMON,
        ),
    );
    assert_ne!(aa, D3D12_BARRIER_ACCESS_NO_ACCESS);

    // Destination flushes COPY_DEST -> BUF_SYNC_ALL / COMMON without stalling ROP/RTV/DSV.
    let (sb, sa, ab, aa) = dest_done_barrier();
    assert_eq!(
        (sb, sa, ab, aa),
        (
            D3D12_BARRIER_SYNC_COPY,
            place::BUF_SYNC_ALL,
            D3D12_BARRIER_ACCESS_COPY_DEST,
            D3D12_BARRIER_ACCESS_COMMON,
        ),
    );
    assert_ne!(sa, D3D12_BARRIER_SYNC_ALL);
}

#[test]
fn push_coalesced_direct_lazy_skips_clones_on_merge() {
    use std::cell::Cell;
    let src_clones = Cell::new(0usize);
    let dst_clones = Cell::new(0usize);
    let mut eager: Vec<(u32, u64, u32, u64, u64)> = Vec::new();
    let mut lazy: Vec<(u32, u64, u32, u64, u64)> = Vec::new();
    for i in 0..4_000u64 {
        let group = i / 20;
        let in_group = i % 20;
        let src_off = group * 8192 + in_group * 256;
        let dst_off = group * 8192 + in_group * 256;
        let s = (group % 3) as u32;
        let d = (group % 5) as u32;
        push_coalesced_direct(&mut eager, s, src_off, d, dst_off, 256, |a, b| a == b, |a, b| a == b);
        push_coalesced_direct_lazy(
            &mut lazy,
            &s,
            src_off,
            u64::MAX,
            &d,
            dst_off,
            256,
            |a, b| a == b,
            |a, b| a == b,
            |x| {
                src_clones.set(src_clones.get() + 1);
                *x
            },
            |x| {
                dst_clones.set(dst_clones.get() + 1);
                *x
            },
        );
    }
    assert_eq!(lazy, eager);
    assert_eq!(lazy.len(), 200);
    assert_eq!(src_clones.get(), 200, "must clone src only once per coalesced run");
    assert_eq!(dst_clones.get(), 200, "must clone dst only once per coalesced run");
}

/// Wave 1 pre-screen (`#[ignore = "perf-screen"]`): compares eager COM/Arc
/// cloning (`push_coalesced_direct`) vs zero-clone coalescing
/// (`push_coalesced_direct_lazy`) across 4,000 contiguous `FillTo::Buffer`
/// fills (200 coalesced runs) with real `Arc<Shadow>` + COM `ID3D12Resource`.
#[test]
#[ignore = "perf-screen"]
fn perf_screen_take_fills_only_coalesce() {
    let Some(h) = crate::host::host() else {
        println!("perf_screen_take_fills_only_coalesce: skipped (no host GPU)");
        return;
    };
    let Some(src_buf) = h.uav_buffer(4 << 20) else {
        return;
    };
    let Some(dst_buf) = h.uav_buffer(4 << 20) else {
        return;
    };
    let src_shadow = crate::shadow::Shadow::test_backed(src_buf, 0x2000_0000, 4 << 20);
    const FILLS: usize = 4_000;
    const SAMPLES: usize = 30;

    let run_eager = || -> (u64, Vec<(usize, u64, usize, u64, u64)>) {
        let mut out: Vec<(Arc<Shadow>, u64, ID3D12Resource, u64, u64)> = Vec::with_capacity(256);
        let t0 = std::time::Instant::now();
        for i in 0..FILLS {
            let group = i / 20;
            let in_group = i % 20;
            let src_off = (group * 8192 + in_group * 256) as u64;
            let dst_off = (group * 8192 + in_group * 256) as u64;
            push_coalesced_direct(
                &mut out,
                src_shadow.clone(),
                src_off,
                dst_buf.clone(),
                dst_off,
                256,
                |a, b| a.buffer.as_raw() == b.buffer.as_raw(),
                |a, b| a.as_raw() == b.as_raw(),
            );
        }
        let ns = t0.elapsed().as_nanos() as u64;
        std::hint::black_box(&out);
        let sig = out
            .iter()
            .map(|(s, so, d, do_, l)| (s.buffer.as_raw() as usize, *so, d.as_raw() as usize, *do_, *l))
            .collect();
        (ns, sig)
    };

    let run_lazy = || -> (u64, Vec<(usize, u64, usize, u64, u64)>) {
        let mut out: Vec<(Arc<Shadow>, u64, ID3D12Resource, u64, u64)> = Vec::with_capacity(256);
        let t0 = std::time::Instant::now();
        for i in 0..FILLS {
            let group = i / 20;
            let in_group = i % 20;
            let src_off = (group * 8192 + in_group * 256) as u64;
            let dst_off = (group * 8192 + in_group * 256) as u64;
            push_coalesced_direct_lazy(
                &mut out,
                &src_shadow,
                src_off,
                src_shadow.width(),
                &dst_buf,
                dst_off,
                256,
                |a, b| a.buffer.as_raw() == b.buffer.as_raw(),
                |a, b| a.as_raw() == b.as_raw(),
                Arc::clone,
                Clone::clone,
            );
        }
        let ns = t0.elapsed().as_nanos() as u64;
        std::hint::black_box(&out);
        let sig = out
            .iter()
            .map(|(s, so, d, do_, l)| (s.buffer.as_raw() as usize, *so, d.as_raw() as usize, *do_, *l))
            .collect();
        (ns, sig)
    };

    // Exact equivalence check before timing.
    let (_, sig_e) = run_eager();
    let (_, sig_l) = run_lazy();
    assert_eq!(sig_e, sig_l);
    assert_eq!(sig_l.len(), FILLS / 20);
    assert_eq!(sig_l[0].4, 20 * 256);

    for _ in 0..5 {
        let _ = run_eager();
        let _ = run_lazy();
    }
    let mut eager_s = Vec::with_capacity(SAMPLES);
    let mut lazy_s = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        eager_s.push(run_eager().0);
        lazy_s.push(run_lazy().0);
    }
    eager_s.sort_unstable();
    lazy_s.sort_unstable();
    let e_med = eager_s[SAMPLES / 2] as f64 / 1e3;
    let e_p95 = eager_s[(SAMPLES * 95) / 100] as f64 / 1e3;
    let l_med = lazy_s[SAMPLES / 2] as f64 / 1e3;
    let l_p95 = lazy_s[(SAMPLES * 95) / 100] as f64 / 1e3;
    let l_iqr = (lazy_s[(SAMPLES * 3) / 4] - lazy_s[SAMPLES / 4]) as f64 / 1e3;
    let pct = (1.0 - l_med / e_med) * 100.0;
    println!(
        "perf_screen_take_fills_only_coalesce ({FILLS} fills -> 200 runs): eager med={e_med:.1}us (p95={e_p95:.1}) -> lazy med={l_med:.1}us (p95={l_p95:.1}, iqr={l_iqr:.1}) ({pct:+.1}%)"
    );
}

#[test]
fn push_coalesced_direct_lazy_bridges_256b_cbv_padding_within_bounds() {
    let mut out: Vec<(u32, u64, u32, u64, u64)> = Vec::new();
    // 3 consecutive non-256B-multiple CBVs (192B, 144B, 160B) bumped on 256B boundaries
    // in both src and dst -> merge into 1 single copy [0..672) (width = 1024).
    for &(off, len) in &[(0u64, 192u64), (256, 144), (512, 160)] {
        push_coalesced_direct_lazy(
            &mut out,
            &1u32,
            off,
            1024,
            &2u32,
            off,
            len,
            |a, b| a == b,
            |a, b| a == b,
            |x| *x,
            |x| *x,
        );
    }
    assert_eq!(out, vec![(1, 0, 2, 0, 672)]);

    // A gap of >= 256 bytes (e.g. skipped slot at 1024) MUST NOT merge.
    push_coalesced_direct_lazy(
        &mut out,
        &1u32,
        1024,
        2048,
        &2u32,
        1024,
        128,
        |a, b| a == b,
        |a, b| a == b,
        |x| *x,
        |x| *x,
    );
    assert_eq!(out.len(), 2);

    // An out-of-bounds src_width MUST NOT bridge.
    push_coalesced_direct_lazy(
        &mut out,
        &1u32,
        1280,
        1300, // 1280 + 128 = 1408 > 1300
        &2u32,
        1280,
        128,
        |a, b| a == b,
        |a, b| a == b,
        |x| *x,
        |x| *x,
    );
    assert_eq!(out.len(), 3);
}

/// Wave 5B pre-screen (`#[ignore = "perf-screen"]`): models 1,000 non-256B-multiple
/// root CBV fills (192B each, 256B-aligned in `src` & `dst`) comparing strict
/// contiguous coalescing (0 merges -> 1,000 `CopyBufferRegion`s) vs 256B CBV
/// padding coalescing (20 groups -> 20 `CopyBufferRegion`s, -98% copies).
#[test]
#[ignore = "perf-screen"]
fn perf_screen_cbv_gap_coalesce() {
    let Some(h) = crate::host::host() else {
        println!("perf_screen_cbv_gap_coalesce: skipped (no host GPU)");
        return;
    };
    let Some(src_buf) = h.uav_buffer(4 << 20) else {
        return;
    };
    let Some(dst_buf) = h.uav_buffer(4 << 20) else {
        return;
    };
    let src_shadow = crate::shadow::Shadow::test_backed(src_buf, 0x3000_0000, 4 << 20);
    const FILLS: usize = 1_000;
    const SAMPLES: usize = 30;

    let run_strict = || -> (u64, usize) {
        let mut out: Vec<(Arc<Shadow>, u64, ID3D12Resource, u64, u64)> = Vec::with_capacity(FILLS);
        let t0 = std::time::Instant::now();
        for i in 0..FILLS {
            let group = i / 50;
            let in_group = i % 50;
            let off = (group * 16384 + in_group * 256) as u64;
            push_coalesced_direct(
                &mut out,
                src_shadow.clone(),
                off,
                dst_buf.clone(),
                off,
                192,
                |a, b| a.buffer.as_raw() == b.buffer.as_raw(),
                |a, b| a.as_raw() == b.as_raw(),
            );
        }
        let ns = t0.elapsed().as_nanos() as u64;
        std::hint::black_box(&out);
        (ns, out.len())
    };

    let run_gap = || -> (u64, usize) {
        let mut out: Vec<(Arc<Shadow>, u64, ID3D12Resource, u64, u64)> = Vec::with_capacity(64);
        let t0 = std::time::Instant::now();
        for i in 0..FILLS {
            let group = i / 50;
            let in_group = i % 50;
            let off = (group * 16384 + in_group * 256) as u64;
            push_coalesced_direct_lazy(
                &mut out,
                &src_shadow,
                off,
                src_shadow.width(),
                &dst_buf,
                off,
                192,
                |a, b| a.buffer.as_raw() == b.buffer.as_raw(),
                |a, b| a.as_raw() == b.as_raw(),
                Arc::clone,
                Clone::clone,
            );
        }
        let ns = t0.elapsed().as_nanos() as u64;
        std::hint::black_box(&out);
        (ns, out.len())
    };

    let (_, n_strict) = run_strict();
    let (_, n_gap) = run_gap();
    assert_eq!(n_strict, FILLS);
    assert_eq!(n_gap, FILLS / 50);

    for _ in 0..5 {
        let _ = run_strict();
        let _ = run_gap();
    }
    let mut s_base = Vec::with_capacity(SAMPLES);
    let mut s_opt = Vec::with_capacity(SAMPLES);
    for _ in 0..SAMPLES {
        s_base.push(run_strict().0);
        s_opt.push(run_gap().0);
    }
    s_base.sort_unstable();
    s_opt.sort_unstable();
    let b_med = s_base[SAMPLES / 2] as f64 / 1e3;
    let b_p95 = s_base[(SAMPLES * 95) / 100] as f64 / 1e3;
    let o_med = s_opt[SAMPLES / 2] as f64 / 1e3;
    let o_p95 = s_opt[(SAMPLES * 95) / 100] as f64 / 1e3;
    let o_iqr = (s_opt[(SAMPLES * 3) / 4] - s_opt[SAMPLES / 4]) as f64 / 1e3;
    let pct = (1.0 - o_med / b_med) * 100.0;
    println!(
        "perf_screen_cbv_gap_coalesce ({FILLS} 192B CBVs: {n_strict} -> {n_gap} CopyBufferRegions): strict med={b_med:.1}us (p95={b_p95:.1}) -> 256B-gap med={o_med:.1}us (p95={o_p95:.1}, iqr={o_iqr:.1}) ({pct:+.1}%)"
    );
}

#[test]
fn w14_fill_to_shared_chunk_resolves_in_bounds_and_rejects_oob() {
    let chunks = [10u64, 20, 30];
    assert_eq!(resolve_fill_chunk(&chunks, 0), Some(&10));
    assert_eq!(resolve_fill_chunk(&chunks, 2), Some(&30));
    assert_eq!(resolve_fill_chunk(&chunks, 3), None);
    assert_eq!(resolve_fill_chunk(&chunks, u32::MAX), None);
}
