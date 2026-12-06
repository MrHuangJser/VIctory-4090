use super::*;

#[test]
fn private_upload_fallback_snapshots_only_dirty_bytes() {
    let Some(host) = host() else { return };
    let (dest, mapped) = host.shared_buffer(16).expect("test destination");
    let mut source = [0u8, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15];
    let mut keep = None;
    // SAFETY: the destination is mapped for 16 bytes and has no GPU users yet.
    unsafe { std::ptr::write_bytes(mapped, 0xcc, 16) };
    run(host, |list| {
        // SAFETY: these ranges fit both buffers; keep holds the upload through the fence.
        keep = Some(unsafe { host.snapshot_private_ranges(list, &dest, crate::shadow::CpuMapping::from_test_slice(&mut source), &[(2, 5), (9, 13)]) });
        source.fill(0xff);
    }).expect("GPU copy completed");
    // SAFETY: the fence in run completed and the mapping is still live.
    let actual = unsafe { std::slice::from_raw_parts(mapped, 16) };
    assert_eq!(actual, &[0xcc, 0xcc, 2, 3, 4, 0xcc, 0xcc, 0xcc, 0xcc, 9, 10, 11, 12, 0xcc, 0xcc, 0xcc]);
}

#[test]
fn notes_are_cut_to_whole_words() {
    // Bytes 5..18 of a copy: the words at 8 and 12.
    let (was, new): (Vec<u8>, Vec<u8>) = ((5..18).collect(), (105..118).collect());
    note(u64::MAX, 5, &was, &new);
    let noted = NOTED.lock().unwrap_or_else(|e| e.into_inner()).remove(&u64::MAX).expect("noted");
    let [t] = &noted[..] else { panic!("one piece") };
    assert_eq!((t.at, &t.was[..], &t.new[..]), (8, &was[3..11], &new[3..11]));
}

#[test]
fn what_is_known_of_a_copy_that_is_gone_is_let_go() {
    // (A map of its own: `KNOWN` is the process's.)
    let mut known = BTreeMap::new();
    for copy in [3u64, 5, 8] {
        let of: &mut Known = known.entry(copy).or_default();
        of.declared.push((0, 64));
        of.fetched.insert(0, copy);
    }
    // 5 is gone; 13 lives and nothing is known of it.
    forget_gone(&mut known, [8, 3, 13]);
    assert_eq!(known.keys().copied().collect::<Vec<_>>(), [3, 8]);
    for (copy, of) in &known {
        assert_eq!((&of.declared[..], of.fetched.get(&0)), (&[(0, 64)][..], Some(copy)));
    }
    forget_gone(&mut known, []);
    assert!(known.is_empty());
}

/// The tests below want processes of their own with the relay on: each
/// `VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 VICTORY_UPCOPY_CHECK=1 cargo
/// test -p victory-gpu --lib upcheck -- --ignored --test-threads=1
/// <name>`.
const LEN: usize = 4 << 20;

/// Title memory of our own (write-watched, or a view of a section, which
/// is guarded), and the card copy of the title buffer it is.
fn title(resource: usize, view: bool) -> (&'static mut [u8], usize, std::sync::Arc<Shadow>) {
    let all = title_of(resource, view, LEN);
    assert!(all.2.carded(), "the copy is in the card's memory");
    all
}

fn title_of(resource: usize, view: bool, len: usize) -> (&'static mut [u8], usize, std::sync::Arc<Shadow>) {
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_WRITE, MEM_COMMIT, MEM_RESERVE, MapViewOfFile, PAGE_READWRITE, VirtualAlloc,
    };
    const WRITE_WATCH: u32 = 0x20_0000;
    // SAFETY: memory of our own, never freed.
    let base = unsafe {
        if view {
            let section = CreateFileMappingW(-1isize as _, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null());
            assert!(!section.is_null());
            MapViewOfFile(section, FILE_MAP_WRITE, 0, 0, len).Value.cast::<u8>()
        } else {
            VirtualAlloc(std::ptr::null(), len, MEM_RESERVE | MEM_COMMIT | WRITE_WATCH, PAGE_READWRITE).cast::<u8>()
        }
    };
    assert!(!base.is_null());
    crate::shadow::register(resource, base as u64, len as u64);
    let shadow = crate::shadow::find(base as u64, 64).expect("a copy");
    assert!(super::super::relay_exact() && super::super::relay_copy(), "set VICTORY_RELAY=2 VICTORY_RELAY_COPY=1");
    // SAFETY: `len` bytes just committed.
    (unsafe { std::slice::from_raw_parts_mut(base, len) }, base as usize, shadow)
}

/// Work for the card that takes some milliseconds.
struct Slow(ID3D12Resource, ID3D12Resource);

impl Slow {
    fn new(host: &Host) -> Slow {
        Slow(host.uav_buffer(64 << 20).unwrap(), host.uav_buffer(64 << 20).unwrap())
    }

    fn record(&self, list: &HostList, times: usize) {
        // SAFETY: an open list; live buffers.
        unsafe {
            for _ in 0..times {
                list.list.CopyBufferRegion(&self.1, 0, &self.0, 0, 64 << 20);
                crate::barstat::rb(&list.list, &[
                    transition(&self.1, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON),
                ]);
            }
        }
    }
}

/// A shader's stand-in: `bytes` go to offset `at` of the copy.
fn write(host: &Host, list: &HostList, shadow: &Shadow, at: usize, bytes: &[u8]) {
    let (upload, data) = host.upload_buffer(bytes.len() as u64).unwrap();
    // SAFETY: the mapping; an open list and live buffers.
    unsafe {
        std::ptr::copy_nonoverlapping(bytes.as_ptr(), data, bytes.len());
        list.list.CopyBufferRegion(&shadow.buffer, at as u64, &upload, 0, bytes.len() as u64);
        crate::barstat::rb(&list.list, &[transition(&shadow.buffer, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_COMMON)]);
    }
    list.keep(&upload);
}

/// What the card's side holds, nothing being in the air.
fn card(host: &Host, shadow: &Shadow) -> Vec<u8> {
    let (held, data) = host.shared_buffer(LEN as u64).unwrap();
    // SAFETY: an open list; live buffers.
    run(host, |list| unsafe { list.CopyBufferRegion(&held, 0, &shadow.buffer, 0, LEN as u64) }).unwrap();
    // SAFETY: the mapping; the copy has run.
    unsafe { std::slice::from_raw_parts(data, LEN) }.to_vec()
}

/// (e) of the list in `Host::relay_card_back`'s fetch: a flight's result
/// is fetched while the next flight is at the same bytes, which ends with
/// what it found. Without `VICTORY_FETCH_CHECK` title memory keeps what
/// was in between, and the next refresh of the 64 KiB sends it up.
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn a_result_caught_in_between_is_put_right() {
    let Some(host) = host() else {
        return;
    };
    let (title, start, shadow) = title(0x3333, false);
    let slow = Slow::new(host);
    let (mut wrong, mut undone) = (0, 0);
    let mut lists = Vec::new();
    const ROUNDS: usize = 12;
    for round in 0..ROUNDS {
        let result: Vec<u8> = (0..256).map(|i| (round * 17 + i + 1) as u8).collect();
        let between = vec![0u8; 256];
        let a = host.new_list().unwrap();
        shadow.refresh(&a, start as u64, LEN as u64);
        shadow.gpu_writes(&a, start as u64, LEN as u64);
        write(host, &a, &shadow, 1024, &result);
        a.close();
        let b = host.new_list().unwrap();
        shadow.gpu_writes(&b, start as u64, LEN as u64);
        write(host, &b, &shadow, 1024, &between);
        slow.record(&b, 60);
        write(host, &b, &shadow, 1024, &result);
        b.close();
        host.execute_own(&a);
        host.execute_own(&b);
        settle_now(WHY_SYNC);
        wrong += usize::from(title[1024..1280] != result[..]);
        // The title writes beside it: the refresh takes the 64 KiB.
        title[4096] = round as u8 + 1;
        let c = host.new_list().unwrap();
        shadow.refresh(&c, start as u64, LEN as u64);
        c.close();
        host.execute_own(&c);
        settle_now(WHY_SYNC);
        let holds = card(host, &shadow);
        assert_eq!(holds[4096], round as u8 + 1, "the title's write is on the card");
        undone += usize::from(holds[1024..1280] != result[..]);
        lists.extend([a, b, c]);
    }
    eprintln!(
        "{wrong} of {ROUNDS} results wrong in title memory, {undone} undone on the card; pieces checked, suspect, put right: {:?}",
        super::torn::STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect::<Vec<_>>()
    );
    assert_eq!(look(host), Some(0));
    assert_eq!((wrong, undone), (0, 0), "without VICTORY_FETCH_CHECK=1 most are wrong");
}

/// What nobody declared: a shader writes a piece through a view that was
/// not known. The title writes another byte of the piece: it goes up
/// whole, with title memory's older bytes, and the check says so.
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 VICTORY_UPCOPY_CHECK=1 and a process of its own"]
fn the_check_finds_an_undeclared_write_undone() {
    let Some(host) = host() else {
        return;
    };
    assert!(on(), "set VICTORY_UPCOPY_CHECK=1");
    let (title, start, shadow) = title(0x4444, false);
    let a = host.new_list().unwrap();
    shadow.refresh(&a, start as u64, LEN as u64);
    shadow.gpu_writes(&a, start as u64, 1 << 16);
    write(host, &a, &shadow, (5 << 16) + 512, &[0x77; 64]);
    a.close();
    host.execute_own(&a);
    settle_now(WHY_SYNC);
    assert_eq!(card(host, &shadow)[(5 << 16) + 512], 0x77);
    assert!(title[(5 << 16) + 512] == 0, "it never comes back");
    assert_eq!(look(host), Some(16), "the look at rest finds it");
    title[(5 << 16) + 9000] = 1;
    let b = host.new_list().unwrap();
    shadow.refresh(&b, start as u64, LEN as u64);
    b.close();
    host.execute_own(&b);
    settle_now(WHY_SYNC);
    let undone = card(host, &shadow)[(5 << 16) + 512] == 0;
    let stale = STALE.lock().unwrap_or_else(|e| e.into_inner());
    let found = stale.get(&shadow.span()).map_or(0, |s| s.words);
    eprintln!("undone on the card: {undone}; the check found {found} words");
    assert_eq!((undone, found), (true, 16));
}

/// A shader that writes through views it picks: its buffer is found when
/// it comes to it in turn, and what it writes from then on is landed.
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 VICTORY_PICKED_WRITES=1 VICTORY_PICKED_MB=1 and a process of its own"]
fn writes_through_picked_views_come_back() {
    let Some(host) = host() else {
        return;
    };
    assert!(crate::picked::on(), "set VICTORY_PICKED_WRITES=1");
    let (title, start, shadow) = title(0x6666, true);
    crate::picked::shown(vec![(shadow.clone(), start as u64, (start + LEN) as u64)], true);
    let at = (37 << 16) + 512;
    let mut lists = Vec::new();
    let mut back = Vec::new();
    for round in 0..12u8 {
        // Turns go by frames.
        crate::frame::test_advance();
        title[(37 << 16) + 9000] = round + 1;
        let list = host.new_list().unwrap();
        shadow.refresh(&list, start as u64, LEN as u64);
        crate::picked::runs_in(&list);
        write(host, &list, &shadow, at, &[0x40 + round; 64]);
        list.close();
        host.execute_own(&list);
        settle_now(WHY_SYNC);
        back.push(title[at..at + 64] == [0x40 + round; 64]);
        // The title's own write beside it is on the card, and the
        // shader's stays, once its buffer is known.
        let next = host.new_list().unwrap();
        shadow.refresh(&next, start as u64, LEN as u64);
        next.close();
        host.execute_own(&next);
        settle_now(WHY_SYNC);
        if *back.last().unwrap() {
            let holds = card(host, &shadow);
            assert_eq!((holds[(37 << 16) + 9000], holds[at]), (round + 1, 0x40 + round));
            assert_eq!(look(host), Some(0));
        }
        lists.extend([list, next]);
    }
    eprintln!("came back, by round: {back:?}");
    let first = back.iter().position(|b| *b).expect("it is found");
    assert!(first <= 6 && back[first..].iter().all(|b| *b), "{back:?}");
}

/// The title copies another value to the same bytes in each of three
/// submissions, and each has a draw (a copy here) that reads them. The
/// card is busy meanwhile, so all three are prepared before the first
/// runs: each must read its own.
fn each_reads_its_own(len: usize, resource: usize, carded: bool) {
    let Some(host) = host() else {
        return;
    };
    let (title, start, shadow) = title_of(resource, true, len);
    assert_eq!(shadow.carded(), carded, "where the copy is");
    let slow = Slow::new(host);
    let (out, out_data) = host.shared_buffer(1 << 16).unwrap();
    let mut lists = Vec::new();
    const AT: usize = 8192;
    // All there once.
    let all = host.new_list().unwrap();
    shadow.refresh(&all, start as u64, len as u64);
    all.close();
    host.execute_own(&all);
    settle_now(WHY_SYNC);
    lists.push(all);
    let mut wrong = Vec::new();
    for round in 0..6u8 {
        for v in 0..3u8 {
            title[65_536 + usize::from(v) * 256..][..256].fill(round * 16 + v + 1);
        }
        let busy = host.new_list().unwrap();
        slow.record(&busy, 40);
        busy.close();
        host.execute_own(&busy);
        lists.push(busy);
        for v in 0..3usize {
            let list = host.new_list().unwrap();
            list.defer_copy((start + AT) as *mut u8, (start + 65_536 + v * 256) as *const u8, 256);
            shadow.refresh(&list, (start + AT) as u64, 256);
            // SAFETY: an open list; live buffers.
            unsafe {
                list.list.CopyBufferRegion(&out, (v * 256) as u64, &shadow.buffer, AT as u64, 256);
            }
            list.close();
            host.execute_own(&list);
            lists.push(list);
        }
        settle_now(WHY_SYNC);
        // SAFETY: a mapping of 64 KiB; the copies into it have run.
        let read = unsafe { std::slice::from_raw_parts(out_data, 768) };
        for v in 0..3u8 {
            let got = read[usize::from(v) * 256];
            if got != round * 16 + v + 1 {
                wrong.push((round, v, got - round * 16));
            }
        }
    }
    eprintln!("read another submission's value (round, submission, whose + 1): {wrong:?}");
    let stale = STALE.lock().unwrap_or_else(|e| e.into_inner());
    let found = stale.get(&shadow.span()).map_or(0, |s| s.words);
    eprintln!("the check at sends found {found} words");
    assert!(wrong.is_empty());
    assert_eq!(found, 0);
    // With the debug layer (`VICTORY_D3D12_DEBUG=1`, diagnostics).
    assert_eq!(host.log_messages(), None);
}

#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn each_submission_reads_its_own_copy_on_the_card() {
    each_reads_its_own(LEN, 0x7777, true);
}

#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn each_submission_reads_its_own_copy_in_pc_memory() {
    each_reads_its_own(256 << 10, 0x8888, false);
}

/// What a draw of `list` reads at `at`: comes to `out`.
fn read_out(list: &HostList, shadow: &std::sync::Arc<Shadow>, at: usize, n: usize, out: (&ID3D12Resource, u64)) {
    shadow.refresh(list, shadow.span().0 + at as u64, n as u64);
    // SAFETY: an open list; live buffers.
    unsafe {
        list.list.CopyBufferRegion(out.0, out.1, &shadow.buffer, at as u64, n as u64);
        crate::barstat::rb(&list.list, &[transition(&shadow.buffer, D3D12_RESOURCE_STATE_COPY_SOURCE, D3D12_RESOURCE_STATE_COMMON)]);
    }
}

/// Copies, shader writes and reads in random order, within lists and
/// across submissions in the air, the title's CPU writing sources in
/// between: every read sees what stands before it, and in the end title
/// memory and the copies hold the last of everything.
fn in_order(resource: usize, sizes: [usize; 3]) {
    let Some(host) = host() else {
        return;
    };
    let buffers: Vec<_> = sizes.iter().enumerate().map(|(i, &n)| title_of(resource + i, i == 0, n)).collect();
    let slow = Slow::new(host);
    let (out, out_data) = host.shared_buffer(1 << 20).unwrap();
    let mut seed = 0x9e37_79b9_7f4a_7c15u64 ^ resource as u64;
    let mut next = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as usize % n
    };
    // Of each buffer: the first 4 KiB are the title's own (sources), the
    // next 12 are written by copies and shaders.
    const OWN: usize = 4096;
    const ALL: usize = 16384;
    // (Of the third only the first 4 KiB: shaders never write it.)
    let mut model = [vec![0u8; ALL], vec![0u8; ALL], vec![0u8; ALL]];
    let mut titles: Vec<&'static mut [u8]> = Vec::new();
    let mut made = Vec::new();
    for (title, start, shadow) in buffers {
        titles.push(title);
        made.push((start, shadow));
    }
    let mut lists = Vec::new();
    for (start, shadow) in &made {
        let all = host.new_list().unwrap();
        shadow.refresh(&all, *start as u64, ALL as u64);
        all.close();
        host.execute_own(&all);
        lists.push(all);
    }
    settle_now(WHY_SYNC);
    for round in 0..150 {
        // (offset in `out`, what was expected, where from)
        let mut expected: Vec<(usize, Vec<u8>, String)> = Vec::new();
        let mut told = String::new();
        for submission in 0..1 + next(5) {
            for _ in 0..next(6) {
                let (b, at) = (next(3), next(OWN / 64) * 64);
                let value = next(255) as u8 + 1;
                // (A copy with one side is what submissions in the air
                // read: the title's CPU waits for them, as it does.)
                if !made[b].1.carded() {
                    settle_now(WHY_SYNC);
                }
                titles[b][at..at + 64].fill(value);
                model[b][at..at + 64].fill(value);
            }
            let list = host.new_list().unwrap();
            if next(3) == 0 {
                slow.record(&list, 4 + next(12));
            }
            for op in 0..1 + next(10) {
                let word = |next: &mut dyn FnMut(usize) -> usize| OWN + next((ALL - OWN - 256) / 4) * 4;
                match next(5) {
                    0 | 1 => {
                        let (d, s) = (next(2), next(3));
                        let n = 4 * (1 + next(64));
                        let to = word(&mut next);
                        let from = if s == 2 || next(2) == 0 { next((OWN - 256) / 4) * 4 } else { word(&mut next) };
                        if d == s && from < to + n && to < from + n {
                            continue;
                        }
                        assert!(list.place_copy(made[d].0 + to, made[s].0 + from, n), "done in the list");
                        let bytes = model[s][from..from + n].to_vec();
                        model[d][to..to + n].copy_from_slice(&bytes);
                        told += &format!("\n  s{submission} op{op}: copy {d}+{to:#x} <- {s}+{from:#x} {n:#x}");
                    }
                    2 => {
                        let (b, at, n) = (next(2), word(&mut next), 4 * (1 + next(32)));
                        let value = next(255) as u8 + 1;
                        let (start, shadow) = &made[b];
                        shadow.refresh(&list, (*start + at) as u64, n as u64);
                        shadow.gpu_writes(&list, (*start + at) as u64, n as u64);
                        write(host, &list, shadow, at, &vec![value; n]);
                        model[b][at..at + n].fill(value);
                        told += &format!("\n  s{submission} op{op}: shader {b}+{at:#x} {n:#x} = {value:#x}");
                    }
                    _ => {
                        let (b, n) = (next(2), 256);
                        let at = if next(4) == 0 { next((OWN - 256) / 4) * 4 } else { word(&mut next) };
                        let place = expected.len() * 256;
                        read_out(&list, &made[b].1, at, n, (&out, place as u64));
                        expected.push((place, model[b][at..at + n].to_vec(), format!("s{submission} op{op}: read {b}+{at:#x}")));
                    }
                }
            }
            list.close();
            host.execute_own(&list);
            lists.push(list);
        }
        settle_now(WHY_SYNC);
        for (at, bytes, what) in expected {
            // SAFETY: inside the mapping; the copies into it have run.
            let got = unsafe { std::slice::from_raw_parts(out_data.add(at), bytes.len()) };
            if let Some(k) = (0..bytes.len()).find(|&k| got[k] != bytes[k]) {
                panic!("round {round}, {what}: at +{k:#x} {:#x}, not {:#x}{told}", got[k], bytes[k]);
            }
        }
        for (b, title) in titles.iter().enumerate() {
            if let Some(k) = (0..ALL).find(|&k| title[k] != model[b][k]) {
                panic!("round {round}: title memory {b}+{k:#x} is {:#x}, not {:#x}{told}", title[k], model[b][k]);
            }
        }
        // Brought up to date by the next, the copies hold it too.
        let list = host.new_list().unwrap();
        for (b, (_, shadow)) in made.iter().enumerate() {
            read_out(&list, shadow, 0, ALL, (&out, (b * ALL) as u64));
        }
        list.close();
        host.execute_own(&list);
        lists.push(list);
        settle_now(WHY_SYNC);
        for (b, model) in model.iter().enumerate() {
            // SAFETY: as above.
            let got = unsafe { std::slice::from_raw_parts(out_data.add(b * ALL), ALL) };
            if let Some(k) = (0..ALL).find(|&k| got[k] != model[k]) {
                panic!("round {round}: the copy {b}+{k:#x} is {:#x}, not {:#x}{told}", got[k], model[k]);
            }
        }
        if on() {
            assert_eq!(look(host), Some(0), "round {round}");
        }
    }
    eprintln!(
        "copies at their place, bytes, out of host copies, into textures: {:?}",
        super::place::STATS.iter().map(|s| s.load(Ordering::Relaxed)).collect::<Vec<_>>()
    );
}

/// Two buffers with two sides.
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn copies_stand_where_the_list_has_them_on_the_card() {
    in_order(0x9100, [LEN, LEN, LEN]);
}

/// One in the card's memory, one in the PC's (one side without
/// `VICTORY_CARD_ALL`).
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn copies_stand_where_the_list_has_them_mixed() {
    in_order(0x9200, [LEN, 256 << 10, 256 << 10]);
}

#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn copies_stand_where_the_list_has_them_in_pc_memory() {
    in_order(0x9300, [256 << 10, 256 << 10, LEN]);
}

/// As the title records it: copy, draw, copy, draw in one list; a source
/// a shader writes first; a counter copied to zero and counted up.
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn copy_draw_copy_draw() {
    let Some(host) = host() else {
        return;
    };
    let (title, start, shadow) = title_of(0x9400, true, LEN);
    let (out, out_data) = host.shared_buffer(1 << 16).unwrap();
    let all = host.new_list().unwrap();
    shadow.refresh(&all, start as u64, LEN as u64);
    all.close();
    host.execute_own(&all);
    settle_now(WHY_SYNC);
    title[0..64].fill(1);
    title[64..128].fill(2);
    title[128..192].fill(0);
    let list = host.new_list().unwrap();
    const D: usize = 0x10000;
    const S: usize = 0x20000;
    assert!(list.place_copy(start + D, start, 64));
    read_out(&list, &shadow, D, 64, (&out, 0));
    assert!(list.place_copy(start + D, start + 64, 64));
    read_out(&list, &shadow, D, 64, (&out, 64));
    // A shader writes S, and it is copied on.
    shadow.gpu_writes(&list, (start + S) as u64, 64);
    write(host, &list, &shadow, S, &[7; 64]);
    assert!(list.place_copy(start + D + 64, start + S, 64));
    read_out(&list, &shadow, D + 64, 64, (&out, 128));
    // Zero, counted up, taken away.
    assert!(list.place_copy(start + D + 128, start + 128, 64));
    shadow.gpu_writes(&list, (start + D + 128) as u64, 64);
    write(host, &list, &shadow, D + 128, &[5; 64]);
    assert!(list.place_copy(start + D + 192, start + D + 128, 64));
    read_out(&list, &shadow, D + 192, 64, (&out, 192));
    // What a copy into a texture takes of S here.
    let between = list.place_source(start + S, 64).expect("shaders write it");
    shadow.gpu_writes(&list, (start + S) as u64, 64);
    write(host, &list, &shadow, S, &[9; 64]);
    // SAFETY: an open list; live buffers.
    unsafe { list.list.CopyBufferRegion(&out, 256, &between, 0, 64) };
    assert!(list.place_source(start + (1 << 20), 64).is_some(), "the buffer is written");
    // And zero for the next frame.
    assert!(list.place_copy(start + D + 128, start + 128, 64));
    list.close();
    host.execute_own(&list);
    settle_now(WHY_SYNC);
    // SAFETY: the mapping; the copies into it have run.
    let read = unsafe { std::slice::from_raw_parts(out_data, 320) };
    assert_eq!(read[256], 7, "what a texture takes");
    assert_eq!([read[0], read[64], read[128], read[192]], [1, 2, 7, 5], "what the draws read");
    assert_eq!(
        [title[D], title[D + 64], title[D + 128], title[D + 192], title[S]],
        [2, 7, 0, 5, 9],
        "title memory"
    );
    let holds = card(host, &shadow);
    assert_eq!([holds[D], holds[D + 64], holds[D + 128], holds[D + 192], holds[S]], [2, 7, 0, 5, 9], "the card");
    assert_eq!(look(host), Some(0));
    // With the debug layer.
    if let Some(said) = host.log_messages() {
        eprintln!("{said}");
    }
}

/// Declared writes beside the title's own, in the same 64 KiB pieces and
/// dword by dword, flights landing while later ones are in the air: in
/// the end title memory and the card hold what each wrote last. (A byte
/// is written by flights or by the title, not both at a time.)
#[test]
#[ignore = "wants VICTORY_RELAY=2 VICTORY_RELAY_COPY=1 and a process of its own"]
fn declared_writes_beside_the_titles_own_stay() {
    let Some(host) = host() else {
        return;
    };
    for view in [false, true] {
        beside(host, 0x5555 + usize::from(view), view);
    }
}

fn beside(host: &Host, resource: usize, view: bool) {
    let (title, start, shadow) = title(resource, view);
    let slow = Slow::new(host);
    // A small generator: the runs are the same each time.
    let mut seed = 0x1234_5678_9abc_def1u64;
    let mut next = move |n: usize| {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        (seed >> 11) as usize % n
    };
    // What memory should hold: pieces 0..8 are used, words of them by
    // turns the title's (even) and the shaders' (odd).
    const USED: usize = 8 << 16;
    let mut model = vec![0u8; USED];
    let mut lists = Vec::new();
    for round in 0..800usize {
        // The title writes some of its words, flights in the air or not.
        for _ in 0..next(24) {
            let at = next(USED / 8) * 8;
            let value = ((round as u32) << 8 | next(256) as u32).to_le_bytes();
            title[at..at + 4].copy_from_slice(&value);
            model[at..at + 4].copy_from_slice(&value);
        }
        // A submission: reads all or a part, writes a declared part.
        let list = host.new_list().unwrap();
        let (from, to) = match next(4) {
            0 => (0, LEN),
            1 => {
                let a = next(8) << 16;
                (a, a + (1 << 16))
            }
            _ => {
                let a = next(USED - 4096) & !255;
                (a, a + 256 * (1 + next(16)))
            }
        };
        shadow.refresh(&list, (start + from) as u64, (to - from) as u64);
        if next(5) > 0 {
            shadow.gpu_writes(&list, (start + from) as u64, (to - from) as u64);
            if next(3) == 0 {
                slow.record(&list, 1 + next(3));
            }
            for _ in 0..1 + next(6) {
                let words = (to.min(USED) - from) / 8;
                let at = from + next(words) * 8 + 4;
                // Now and then something in between first.
                if next(4) == 0 {
                    write(host, &list, &shadow, at, &[0xEE; 4]);
                    slow.record(&list, 1);
                }
                let value = if next(3) == 0 { [7, 7, 7, 7] } else { (0x8000_0000 | (round as u32) << 8 | next(256) as u32).to_le_bytes() };
                write(host, &list, &shadow, at, &value);
                model[at..at + 4].copy_from_slice(&value);
            }
        }
        list.close();
        host.execute_own(&list);
        lists.push(list);
        if round % 40 == 39 {
            // Everything refreshed, landed and looked at.
            let all = host.new_list().unwrap();
            shadow.refresh(&all, start as u64, LEN as u64);
            all.close();
            host.execute_own(&all);
            settle_now(WHY_SYNC);
            let all = host.new_list().unwrap();
            shadow.refresh(&all, start as u64, LEN as u64);
            all.close();
            host.execute_own(&all);
            settle_now(WHY_SYNC);
            lists.push(all);
            assert_eq!(look(host), Some(0), "round {round}: the card's side is the CPU's side");
            let holds = card(host, &shadow);
            let wrong = |held: &[u8]| (0..USED / 4).filter(|w| held[w * 4..w * 4 + 4] != model[w * 4..w * 4 + 4]).collect::<Vec<_>>();
            let (on_card, in_title) = (wrong(&holds), wrong(title));
            assert!(
                on_card.is_empty() && in_title.is_empty(),
                "round {round}: words {on_card:x?} on the card and {in_title:x?} in title memory are not what was written last"
            );
            assert_eq!(host.log_messages(), None);
        }
    }
}
