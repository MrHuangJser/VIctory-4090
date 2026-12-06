use super::format_biggest_groups;
use std::collections::HashMap;

/// One allocation of `kind`, `whole` bytes wide, holding `committed`
/// bytes of which `in_memory` are in the PC's memory: `by_allocation`,
/// `whole` and `present_by_base` as `log_memory_map` builds them.
type World = (
    HashMap<usize, (usize, u64)>,
    HashMap<usize, usize>,
    HashMap<usize, u64>,
);

fn add(
    world: &mut World,
    base: usize,
    (kind, whole, committed, in_memory): (usize, usize, u64, u64),
) {
    world.0.insert(base, (kind, committed));
    world.1.insert(base, whole);
    world.2.insert(base, in_memory);
}

/// The card's own blocks: `DEFAULT`, 64 MB whole and committed, and
/// nothing of them in the PC's memory.
#[test]
fn vram_blocks_show_nothing_in_memory() {
    let mut world = World::default();
    add(&mut world, 0x1000, (5, 64 << 20, 64 << 20, 0));
    let (total, biggest) = format_biggest_groups(&world.0, &world.1, &world.2, 20);
    assert_eq!(total, 1);
    assert_eq!(biggest.join("; "), "1 of 64.00 MB write-combined: 64 MB (0 MB in memory)");
}

/// A group made of card memory and of a staging buffer in RAM says how
/// much of it is really here.
#[test]
fn a_group_says_what_of_it_is_in_memory() {
    let mut world = World::default();
    add(&mut world, 0x1000, (5, 64 << 20, 64 << 20, 0));
    add(&mut world, 0x2000, (5, 64 << 20, 64 << 20, 64 << 20));
    let (total, biggest) = format_biggest_groups(&world.0, &world.1, &world.2, 20);
    assert_eq!(total, 1);
    assert_eq!(biggest.join("; "), "2 of 64.00 MB write-combined: 128 MB (64 MB in memory)");
}

/// A 32 MB arena with holes, groups of the other private kind, and the
/// order and the limit the line prints them in.
#[test]
fn biggest_are_first_and_equal_sizes_keep_the_same_order() {
    let mut world = World::default();
    // An arena the driver keeps with 4 MB of it uncommitted.
    add(&mut world, 0x3000, (5, 32 << 20, 28 << 20, 28 << 20));
    // Other private allocations: the same 32 MB, and a bigger one.
    add(&mut world, 0x4000, (6, 32 << 20, 20 << 20, 20 << 20));
    add(&mut world, 0x5000, (6, 1 << 30, 40 << 20, 40 << 20));
    // A staging block made and not written yet.
    add(&mut world, 0x6000, (5, 64 << 20, 20 << 20, 0));
    let (total, biggest) = format_biggest_groups(&world.0, &world.1, &world.2, 2);
    assert_eq!(total, 4);
    assert_eq!(
        biggest.join("; "),
        "1 of 1024.00 MB: 40 MB (40 MB in memory); \
         1 of 32.00 MB write-combined: 28 MB (28 MB in memory)"
    );
    // Equal committed bytes: the write-combined kind comes first, then
    // the sizes, so the same walk prints the same line.
    let (_, all) = format_biggest_groups(&world.0, &world.1, &world.2, 20);
    assert_eq!(
        all.join("; "),
        "1 of 1024.00 MB: 40 MB (40 MB in memory); \
         1 of 32.00 MB write-combined: 28 MB (28 MB in memory); \
         1 of 64.00 MB write-combined: 20 MB (0 MB in memory); \
         1 of 32.00 MB: 20 MB (20 MB in memory)"
    );
}
