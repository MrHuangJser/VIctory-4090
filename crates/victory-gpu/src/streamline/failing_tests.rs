use super::{Mode, OUT_OF_VRAM, abi, dlss_failing, evaluated, fsr_needs_dlss, most_generated, past_budget, state_read};

#[test]
fn an_upscaling_with_the_card_past_its_budget_is_recorded() {
    // #788: 39 for each of 6,985 upscalings in a row.
    assert_eq!(abi::result_name(OUT_OF_VRAM), "warning: out of VRAM");
    assert_eq!(evaluated(0), Some(false));
    assert_eq!(evaluated(OUT_OF_VRAM), Some(true));
    // Errors: NGX failed, missing input parameter, invalid parameter.
    for code in [15, 20, 25] {
        assert_eq!(evaluated(code), None, "{}", abi::result_name(code));
    }
    assert_eq!(past_budget(0, 15.0), "");
    assert_eq!(past_budget(15, 15.0), "; 1.00 of them with the card's memory past its budget");
}

/// Frame generation's state read with the card past its memory budget
/// (39) is read like an ok one: the frames the card makes are not cut to
/// one, and the frames shown are counted. #856: an RTX 5060 8 GB got 39 with
/// `generate_max=5` and `presented=2` in every sampled call, and 3X became
/// 2X with no generated frame counted.
#[test]
fn frame_generation_state_read_past_the_budget_counts() {
    assert!(state_read(0));
    assert!(state_read(OUT_OF_VRAM));
    for code in [15, 20, 25] {
        assert!(!state_read(code), "{}", abi::result_name(code));
    }
    assert_eq!(most_generated(0, 5), 5);
    assert_eq!(most_generated(OUT_OF_VRAM, 5), 5);
    assert_eq!(most_generated(15, 5), 1);
    assert_eq!(most_generated(0, 0), 1);
}

#[test]
fn dlss_is_given_up_only_when_nearly_every_upscaling_fails() {
    // #449: 599 failed of about 600.
    assert!(dlss_failing(599, 600));
    assert!(dlss_failing(90, 100));
    // Too few to tell yet, or a few refusals among working upscalings.
    assert!(!dlss_failing(89, 89));
    assert!(!dlss_failing(120, 1000));
    assert!(!dlss_failing(500, 600));
}

#[test]
fn fsr_framegen_needs_dlss_upscaling_not_dlaa() {
    // #663: DLAA is anti-aliasing at scale 1.0, not upscaling, so FSR 3
    // frame generation must stay off even though DLSS itself loaded.
    assert!(fsr_needs_dlss(true, Mode::Dlaa, true));
    assert!(fsr_needs_dlss(true, Mode::Dlaa, false));
    // Real upscaling modes with DLSS loaded are fine.
    assert!(!fsr_needs_dlss(true, Mode::Quality, true));
    // Without the request, or with DLSS truly absent, the old rule holds.
    assert!(!fsr_needs_dlss(false, Mode::Dlaa, true));
    assert!(fsr_needs_dlss(true, Mode::Quality, false));
}
