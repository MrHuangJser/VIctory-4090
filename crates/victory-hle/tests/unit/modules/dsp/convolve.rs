use super::*;

#[test]
fn matches_a_direct_convolution_across_blocks() {
    let ir: Vec<f32> = (0..2500).map(|i| ((i * 37 % 101) as f32 - 50.0) / 400.0 * (-(i as f32) / 900.0).exp()).collect();
    let mut c = Convolver::new(&layout(&ir)).unwrap();
    let input: Vec<f32> = (0..B * 5).map(|i| ((i * 13 % 29) as f32 - 14.0) / 20.0).collect();
    let mut got = vec![0f32; B * 5];
    for (i, o) in input.chunks(B).zip(got.chunks_mut(B)) {
        c.process(i, o, 1.0);
    }
    for n in 0..B * 5 {
        let want: f32 = (0..=n).filter(|&m| n - m < ir.len()).map(|m| input[m] * ir[n - m]).sum();
        assert!((got[n] - want).abs() < 2e-3, "sample {n}: {} vs {want}", got[n]);
    }
}

#[test]
fn a_silent_ring_gives_silence() {
    let mut c = Convolver::new(&layout(&[1.0, 0.5])).unwrap();
    let mut out = vec![1f32; B];
    for _ in 0..4 {
        c.process(&[0.0; B], &mut out, 1.0);
    }
    assert!(out.iter().all(|&v| v == 0.0));
}
