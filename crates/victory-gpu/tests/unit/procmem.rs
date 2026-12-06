use super::*;

fn region(base: usize, size: u64, kind: Kind) -> Region {
    Region { base, size, kind }
}

#[test]
fn regions_are_sorted_by_owner() {
    let title = |at: usize| (0x1000..0x9000).contains(&at);
    let c = tally(
        [
            region(0x1000, 10, Kind::Private),
            region(0x2000, 20, Kind::Mapped),
            region(0x10000, 30, Kind::Private),
            region(0x20000, 40, Kind::Mapped),
            region(0x30000, 50, Kind::Image),
            region(0x4000, 60, Kind::Image),
        ],
        title,
    );
    assert_eq!(c.private, [10, 30]);
    assert_eq!(c.mapped, [20, 40]);
    assert_eq!(c.image, 110, "an image is an image wherever it lies");
    assert_eq!(c.regions, 6);
}

#[test]
fn the_largest_regions_at_host_addresses_are_named_in_order() {
    let c = tally((0..10).map(|i| region(0x10_0000 + i * 0x1000, (i as u64 % 5) * 7 + 1, Kind::Private)), |_| false);
    let sizes: Vec<u64> = c.biggest.iter().map(|b| b.1).collect();
    assert_eq!(sizes.len(), BIGGEST);
    assert!(sizes.windows(2).all(|w| w[0] >= w[1]), "{sizes:?}");
    assert_eq!(sizes[0], 29);
    let inside = tally([region(0x10, 1 << 30, Kind::Private)], |_| true);
    assert!(inside.biggest.is_empty(), "the title's own are not asked about");
}

#[test]
fn a_walk_of_this_process_finds_what_it_holds() {
    let big = vec![1u8; 64 << 20];
    let c = tally(committed_regions(), |_| false);
    assert!(c.private[1] >= 64 << 20, "{} MB private", c.private[1] >> 20);
    assert!(c.image > 0);
    assert!(c.regions > 10);
    drop(big);
}
