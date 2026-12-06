use super::{dlss_framegen_card, rtx_model};

/// A card's model number is read past signs in its name that the
/// notice's font leaves out, so an RTX 5080 named with one is still
/// a card of the 50 series (#1028).
#[test]
fn a_card_name_reads_as_its_model_past_marks() {
    for (name, model) in [
        ("NVIDIA GeForce RTX 5080", Some(5080)),
        ("NVIDIA GeForce RTX\u{2122} 5080", Some(5080)),
        ("NVIDIA GeForce RTX \u{200b}5080", Some(5080)),
        ("NVIDIA GeForce RTX\u{a0}5090 Laptop GPU", Some(5090)),
        ("NVIDIA GeForce RTX(TM) 4070 SUPER", Some(4070)),
        ("NVIDIA GeForce RTX\u{ae} 3080 Ti", Some(3080)),
        ("NVIDIA GeForce RTX5060", Some(5060)),
        ("NVIDIA RTX A4000", None),
        ("NVIDIA GeForce GTX 1080", None),
        ("AMD Radeon RX 7900 XTX", None),
        ("", None),
    ] {
        assert_eq!(rtx_model(name), model, "{name:?}");
    }
    assert!(dlss_framegen_card("NVIDIA GeForce RTX\u{2122} 5080"));
    assert!(dlss_framegen_card("NVIDIA GeForce RTX \u{200b}5080"));
    assert!(dlss_framegen_card("NVIDIA GeForce RTX 4060 Laptop GPU"));
    assert!(!dlss_framegen_card("NVIDIA GeForce RTX\u{2122} 3080"));
    assert!(!dlss_framegen_card("Quadro RTX 4000"));
    assert!(!dlss_framegen_card("NVIDIA RTX A6000"));
    assert!(dlss_framegen_card("NVIDIA RTX 2000 Ada Generation"));
    assert!(dlss_framegen_card("NVIDIA RTX PRO 4000 Blackwell SFF Edition"));
}
