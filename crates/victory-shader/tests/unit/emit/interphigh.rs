use super::{InterpHigh, interp_high_half, parse, scan, summary, with_mode};
use crate::native::HwStage;

#[test]
fn the_switch_parses_with_live_default() {
    assert_eq!(parse(None).0, InterpHigh::Live);
    assert_eq!(parse(Some("")).0, InterpHigh::Live);
    assert_eq!(parse(Some("on")).0, InterpHigh::Live);
    assert_eq!(parse(Some("0")).0, InterpHigh::Off);
    assert_eq!(parse(Some("off")).0, InterpHigh::Off);
    assert_eq!(parse(Some(" Report ")).0, InterpHigh::Report);
    assert_eq!(parse(Some("1")).0, InterpHigh::Live);
    let (mode, unknown) = parse(Some("yes"));
    assert_eq!(mode, InterpHigh::Off);
    assert_eq!(unknown.as_deref(), Some("yes"));
}

#[test]
fn with_mode_restores_override_on_return_and_unwind() {
    let base = interp_high_half();
    with_mode(InterpHigh::Off, || {
        assert_eq!(interp_high_half(), InterpHigh::Off);
        let panicked = std::panic::catch_unwind(|| {
            with_mode(InterpHigh::Report, || {
                assert_eq!(interp_high_half(), InterpHigh::Report);
                panic!("simulated interp unwind");
            });
        });
        assert!(panicked.is_err());
        assert_eq!(interp_high_half(), InterpHigh::Off);
    });
    assert_eq!(interp_high_half(), base);
}

#[test]
fn scan_counts_p2_f16_high_half_and_modifiers() {
    // VOP3 v_interp_p2_f16 (op 0x35a) writing v2 high half (op_sel[3] = bit 14),
    // clamp = bit 15, omod = 1 (word1 bits 28:27), src0 = attr0.x high (256):
    // word0: 0xD400_0000 | (0x35a << 16) | (1 << 15) | (1 << 14) | 2
    // word1: (1 << 27) | (258 << 18) | (257 << 9) | 256
    let words: [u32; 3] = [
        0xD400_0000 | (0x35a << 16) | (1 << 15) | (1 << 14) | 2,
        (1 << 27) | (258 << 18) | (257 << 9) | 256,
        0xBF81_0000, // s_endpgm
    ];
    let code: Vec<u8> = words.iter().flat_map(|w| w.to_le_bytes()).collect();
    let p = crate::ir::build(&code, false, 4).unwrap();
    with_mode(InterpHigh::Live, || {
        scan(0x1234_5678_9abc_def0, HwStage::Ps, &p);
        let line = summary().expect("summary must be Some in Live mode");
        assert!(line.contains("VICTORY_INTERP_HIGH_HALF=1"), "got: {line}");
        assert!(line.contains("op_sel[3] high half"), "got: {line}");
    });
}
