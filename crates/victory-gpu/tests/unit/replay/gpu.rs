use super::*;

#[test]
fn pictures() {
    assert_eq!(rgb(1, 1, 4, 28, &[1, 2, 3, 4]).unwrap(), [1, 2, 3]);
    assert_eq!(rgb(1, 1, 4, 87, &[1, 2, 3, 4]).unwrap(), [3, 2, 1]);
    let v = (1023u32 | 512 << 10).to_le_bytes();
    assert_eq!(rgb(1, 1, 4, 24, &v).unwrap(), [255, 128, 0]);
    // 1.0, 0.5 and -1.0 as halves.
    assert_eq!(
        rgb(1, 1, 8, 10, &[0, 0x3c, 0, 0x38, 0, 0xbc, 0, 0]).unwrap(),
        [255, 127, 0]
    );
    assert!(rgb(1, 1, 4, 41, &[0; 4]).is_none());
    assert!(rgb(2, 2, 8, 28, &[0; 12]).is_none(), "too few rows");
    assert_eq!(psnr(&[1, 2], &[1, 2]), f64::INFINITY);
    assert!((psnr(&[0; 4], &[255; 4])).abs() < 1e-9);
}

#[test]
fn states_of_subresources() {
    assert_eq!(planes(44), 2);
    let mut d = from_desc(&buffer_desc(10, D3D12_RESOURCE_FLAG_NONE));
    assert_eq!(subresources(&d), 1);
    assert_eq!(from_desc(&to_desc(&d)), d);
    (d.dimension, d.depth, d.mips, d.format) = (3, 6, 4, 19);
    assert_eq!(subresources(&d), 48);
    d.dimension = 4;
    assert_eq!(subresources(&d), 8);
}
