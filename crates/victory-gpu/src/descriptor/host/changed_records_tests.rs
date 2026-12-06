use super::changed_records;

#[test]
fn changed_records_are_those_that_differ_one_by_one() {
    for (step, count) in [(32usize, 128usize), (32, 2048), (16, 77), (32, 5), (32, 17)] {
        let mut seed = 7u64;
        let mut random = move || {
            seed = seed.wrapping_mul(0x5851_F42D_4C95_7F2D).wrapping_add(0x1405_7B7E_F767_814F);
            (seed >> 33) as usize
        };
        let mut last: Vec<u8> = (0..step * count).map(|_| random() as u8).collect();
        let mut now = last.clone();
        let mut differ = Vec::new();
        for slot in 0..count {
            if random() % 9 == 0 {
                now[slot * step + random() % step] ^= 1 + (random() % 255) as u8;
                differ.push(1000 + slot as u32);
            }
        }
        let mut out = Vec::new();
        changed_records(&mut last, &now, step, 1000, &mut out);
        assert_eq!(out, differ);
        assert_eq!(last, now);
        out.clear();
        changed_records(&mut last, &now, step, 1000, &mut out);
        assert!(out.is_empty());
    }
}
