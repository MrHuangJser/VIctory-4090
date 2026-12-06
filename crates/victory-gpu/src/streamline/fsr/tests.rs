use super::*;

#[test]
fn unset_view_scale_uses_the_fidelityfx_default() {
    assert_eq!(view_scale(0.0), 1.0);
    assert_eq!(view_scale(0.01), 0.01);
}

#[test]
fn layouts_match_the_headers() {
    // x64 sizes of the C structures (FidelityFX SDK 2.x headers).
    assert_eq!(size_of::<Header>(), 16);
    assert_eq!(size_of::<ResourceDescription>(), 32);
    assert_eq!(size_of::<Resource>(), 48);
    assert_eq!(size_of::<CreateFrameGeneration>(), 40);
    assert_eq!(size_of::<CreateSwapChainForHwnd>(), 64);
    assert_eq!(std::mem::offset_of!(ConfigureFrameGeneration, hudless_color), 64);
    assert_eq!(std::mem::offset_of!(ConfigureFrameGeneration, generation_rect), 120);
    assert_eq!(std::mem::offset_of!(ConfigureFrameGeneration, frame_id), 136);
    assert_eq!(size_of::<ConfigureFrameGeneration>(), 144);
    assert_eq!(std::mem::offset_of!(PrepareV2, command_list), 32);
    assert_eq!(std::mem::offset_of!(PrepareV2, frame_time_delta), 64);
    assert_eq!(std::mem::offset_of!(PrepareV2, camera_near), 72);
    assert_eq!(std::mem::offset_of!(PrepareV2, depth), 88);
    assert_eq!(std::mem::offset_of!(PrepareV2, camera_position), 184);
    assert_eq!(size_of::<PrepareV2>(), 232);
}

fn facts(dlss: bool, dlss_fg_supported: bool, fsr_loaded: bool, _series_s: bool) -> super::super::Facts {
    super::super::Facts {
        adapter: "NVIDIA GeForce RTX 3080".into(),
        no_dlss: if dlss { None } else { Some(super::super::NoDlss::Card) },
        no_dlss_fg: if dlss_fg_supported { None } else { Some(super::super::NoDlssFg::Card) },
        dlss_fg_asked: true,
        dlss_fg_supported,
        mfg_loaded: false,
        fsr_asked: true,
        fsr_loaded,
        fsr_needs_dlss: !dlss,
    }
}

/// The start's notice: what runs and why, in lines the picture's box and font show.
#[test]
fn the_notice_says_what_the_card_does() {
    use super::super::{NoDlss, NoDlssFg, abi, dlssg_generated_frames, notice_of};
    let shown = |lines: &[String]| {
        for l in lines {
            assert!(l.len() <= 52, "{l}");
            assert!(l.bytes().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || b" .,:()/->+!?_=*".contains(&c)), "{l}");
        }
    };
    let lines = |f, dlss_live, fsr_live| {
        let l = notice_of(&f, dlss_live, fsr_live).into_iter().map(|l| l.to_ascii_uppercase()).collect::<Vec<_>>();
        shown(&l);
        l.join("|")
    };
    // RTX 40/50: DLSS frame generation.
    let mut rtx40 = facts(true, true, true, false);
    rtx40.adapter = "NVIDIA GeForce RTX 4070".into();
    let rtx40 = lines(rtx40, true, false);
    assert!(rtx40.contains("FRAME GEN: DLSS, SUPPORTED") && !rtx40.contains("MOD"), "{rtx40}");
    // A supported card can still be rejected for an OS or driver requirement (for
    // example, HAGS being disabled); do not misreport that as incompatible hardware.
    let mut rtx40_unavailable = facts(true, false, false, false);
    rtx40_unavailable.adapter = "NVIDIA GeForce RTX 4080".into();
    let rtx40_unavailable = lines(rtx40_unavailable, false, false);
    assert!(
        rtx40_unavailable.contains("UNAVAILABLE (CHECK HAGS AND LOG)")
            && !rtx40_unavailable.contains("NOT ON THIS CARD"),
        "{rtx40_unavailable}"
    );
    // RTX 40/50 with Windows HAGS disabled (Streamline code 4): blame HAGS, not the card.
    let mut hags_off = facts(true, false, false, false);
    hags_off.adapter = "NVIDIA GeForce RTX 4070 Ti".into();
    hags_off.no_dlss_fg = Some(NoDlssFg::from_code(Some(abi::RESULT_OS_DISABLED_HWS)));
    let hags_off = lines(hags_off, false, false);
    assert!(hags_off.contains("HAGS") && hags_off.contains("DISPLAY > GRAPHICS") && !hags_off.contains("NOT ON THIS CARD"), "{hags_off}");
    // Outdated NVIDIA driver (code 2): tell the user to update, not "not on this card".
    let mut old_drv = facts(true, false, false, false);
    old_drv.adapter = "NVIDIA GeForce RTX 5070 Ti".into();
    old_drv.no_dlss_fg = Some(NoDlssFg::from_code(Some(abi::RESULT_DRIVER_OUT_OF_DATE)));
    let old_drv = lines(old_drv, false, false);
    assert!(old_drv.contains("DRIVER IS OUT OF DATE") && !old_drv.contains("NOT ON THIS CARD"), "{old_drv}");
    // Outdated Windows version (code 3): say OS is out of date.
    let mut old_os = facts(true, false, false, false);
    old_os.no_dlss_fg = Some(NoDlssFg::from_code(Some(abi::RESULT_OS_OUT_OF_DATE)));
    let old_os = lines(old_os, false, false);
    assert!(old_os.contains("WINDOWS VERSION IS OUT OF DATE") && !old_os.contains("NOT ON THIS CARD"), "{old_os}");
    // Missing submission line or unexpected Streamline error: do not blame the card.
    let mut no_line = facts(true, false, false, false);
    no_line.no_dlss_fg = Some(NoDlssFg::NeedsSubmissionLine);
    let no_line = lines(no_line, false, false);
    assert!(no_line.contains("VICTORY_THIN=1") && !no_line.contains("NOT ON THIS CARD"), "{no_line}");
    let mut other_err = facts(true, false, false, false);
    other_err.no_dlss_fg = Some(NoDlssFg::from_code(Some(31)));
    let other_err = lines(other_err, false, false);
    assert!(other_err.contains("SEE THE LOG") && !other_err.contains("NOT ON THIS CARD"), "{other_err}");
    // RTX 20/30 with DLSS frame generation running: a mod unlocked it (MFG Unlocker).
    let unlocked = lines(facts(true, true, true, false), true, false);
    assert!(unlocked.contains("UNLOCKED BY A MOD") && !unlocked.contains("SUPPORTED HERE"), "{unlocked}");
    // RTX 20/30 on Series X with DLSS: FSR 3 instead, 2X.
    let rtx30 = lines(facts(true, false, true, false), false, true);
    assert!(rtx30.contains("NOT ON THIS CARD") && rtx30.contains("FSR 3") && rtx30.contains("2X"));
    // No DLSS at all, either console: FSR 3 stays off, as the title stops without DLSS.
    for series_s in [false, true] {
        let amd = lines(facts(false, false, false, series_s), false, false);
        assert!(amd.contains("HAS NO DLSS") && amd.contains("NEEDS DLSS"), "{amd}");
    }
    // DLSS refused due to outdated driver or OS: say so instead of blaming the card.
    let mut dlss_old_drv = facts(false, false, false, false);
    dlss_old_drv.no_dlss = Some(NoDlss::from_code(Some(abi::RESULT_DRIVER_OUT_OF_DATE)));
    let dlss_old_drv = lines(dlss_old_drv, false, false);
    assert!(dlss_old_drv.contains("DRIVER IS TOO OLD") && !dlss_old_drv.contains("HAS NO DLSS"), "{dlss_old_drv}");
    let mut dlss_old_os = facts(false, false, false, false);
    dlss_old_os.no_dlss = Some(NoDlss::from_code(Some(abi::RESULT_OS_OUT_OF_DATE)));
    let dlss_old_os = lines(dlss_old_os, false, false);
    assert!(dlss_old_os.contains("WINDOWS VERSION IS TOO OLD") && !dlss_old_os.contains("HAS NO DLSS"), "{dlss_old_os}");
    // A card with DLSS, only turned off: say so, not "this card".
    let mut off = facts(false, true, false, false);
    off.no_dlss = Some(NoDlss::TurnedOff);
    let off = lines(off, false, false);
    assert!(off.contains("DLSS UPSCALING IS OFF") && !off.contains("THIS CARD"), "{off}");
    let mut missing = facts(false, false, false, false);
    missing.no_dlss = Some(NoDlss::FilesMissing);
    missing.no_dlss_fg = Some(NoDlssFg::FilesMissing);
    let missing = lines(missing, false, false);
    assert!(missing.contains("FILES NOT FOUND") && !missing.contains("THIS CARD"), "{missing}");
    // Nothing asked: nothing said.
    let mut quiet = facts(true, true, true, false);
    (quiet.dlss_fg_asked, quiet.fsr_asked) = (false, false);
    assert!(notice_of(&quiet, false, false).is_empty());

    // DLSS-G frame count selection: turning off always sends 1 (even with 3x-6x selected
    // on an RTX 40), and turning on clamps 3x-6x to the card's reported max.
    for wanted in [0, 2, 3, 4, 5, 6] {
        let mut queried = false;
        let got = dlssg_generated_frames(false, wanted, || {
            queried = true;
            1
        });
        assert_eq!(got, (1, None), "off with wanted={wanted}");
        assert!(!queried, "turning off must not query get_state");
    }
    assert_eq!(dlssg_generated_frames(true, 2, || panic!("2x does not need get_state")), (1, None));
    assert_eq!(dlssg_generated_frames(true, 4, || 1), (1, Some(3)));
    assert_eq!(dlssg_generated_frames(true, 6, || 1), (1, Some(5)));
    assert_eq!(dlssg_generated_frames(true, 4, || 3), (3, None));
    assert_eq!(dlssg_generated_frames(true, 6, || 3), (3, Some(5)));
    assert_eq!(dlssg_generated_frames(true, 3, || 0), (1, Some(2)));
}

#[test]
fn states_and_formats() {
    assert_eq!(ffx_state(0), STATE_COMMON);
    assert_eq!(ffx_state(0x8), STATE_UNORDERED_ACCESS);
    assert_eq!(ffx_state(0xC0), STATE_COMPUTE_READ | STATE_PIXEL_READ);
    assert_eq!(ffx_state(0x20), STATE_DEPTH_ATTACHMENT);
    assert_eq!(surface_format(DXGI_FORMAT_R8G8B8A8_UNORM), 10);
    assert_eq!(surface_format(DXGI_FORMAT_R10G10B10A2_UNORM), 17);
    assert_eq!(surface_format(DXGI_FORMAT_R32_TYPELESS), 37);
}
