use super::*;

#[test]
fn card_const_cache_lookup_and_overlapping_write_invalidation() {
    let mut cache = CardConstCache::default();
    cache.insert(0x1000, 128, 256, false, 0xA000);
    cache.insert(0x1000, 128, 256, true, 0xA100);
    cache.insert(0x2000, 64, 256, false, 0xB000);
    cache.insert(0x3000, 256, 256, false, 0xC000);

    // Exact match distinguishes CBV (`for_srv=false`) from SRV (`for_srv=true`).
    assert_eq!(cache.lookup(0x1000, 128, false), Some(0xA000));
    assert_eq!(cache.lookup(0x1000, 128, true), Some(0xA100));
    assert_eq!(cache.lookup(0x2000, 64, false), Some(0xB000));
    assert_eq!(cache.lookup(0x2000, 128, false), None);

    // Non-overlapping write immediately before and after [0x1000..0x1080) preserves all entries.
    assert_eq!(cache.invalidate_range(0x0F80, 0x80), 0);
    assert_eq!(cache.invalidate_range(0x1080, 0x100), 0);
    assert_eq!(cache.len(), 4);

    // Partial overlap with [0x1000..0x1080) invalidates both CBV and SRV entries there,
    // leaving 0x2000 and 0x3000 intact (`v0.7.3`).
    assert_eq!(cache.invalidate_range(0x1040, 0x100), 2);
    assert_eq!(cache.lookup(0x1000, 128, false), None);
    assert_eq!(cache.lookup(0x1000, 128, true), None);
    assert_eq!(cache.lookup(0x2000, 64, false), Some(0xB000));
    assert_eq!(cache.lookup(0x3000, 256, false), Some(0xC000));

    // Wide write spanning 0x1F00..0x3001 invalidates both 0x2000 and 0x3000.
    assert_eq!(cache.invalidate_range(0x1F00, 0x1101), 2);
    assert_eq!(cache.len(), 0);
}
