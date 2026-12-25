use super::*;

#[test]
fn fedscatter_coalesces_adjacent_unpadded_spans_only() {
    let spans = [
        // Two contiguous unpadded spans on the same (src, dst) -> merge into one 512B copy.
        ScatterSpan { src_key: 1, src_offset: 0, dst_key: 10, dst_offset: 0, len: 256, padded: 256 },
        ScatterSpan { src_key: 1, src_offset: 256, dst_key: 10, dst_offset: 256, len: 256, padded: 256 },
        // Padded span (len < padded) must NOT merge so tail zero-fill is preserved.
        ScatterSpan { src_key: 1, src_offset: 512, dst_key: 10, dst_offset: 512, len: 128, padded: 256 },
        // Different source stays separate.
        ScatterSpan { src_key: 2, src_offset: 0, dst_key: 10, dst_offset: 768, len: 256, padded: 256 },
        // Zero-length span is dropped.
        ScatterSpan { src_key: 2, src_offset: 256, dst_key: 10, dst_offset: 1024, len: 0, padded: 256 },
    ];
    let merged = coalesce_spans(&spans);
    assert_eq!(merged.len(), 3);
    assert_eq!(
        merged[0],
        ScatterSpan { src_key: 1, src_offset: 0, dst_key: 10, dst_offset: 0, len: 512, padded: 512 }
    );
    assert_eq!(
        merged[1],
        ScatterSpan { src_key: 1, src_offset: 512, dst_key: 10, dst_offset: 512, len: 128, padded: 256 }
    );
    assert_eq!(
        merged[2],
        ScatterSpan { src_key: 2, src_offset: 0, dst_key: 10, dst_offset: 768, len: 256, padded: 256 }
    );
}
