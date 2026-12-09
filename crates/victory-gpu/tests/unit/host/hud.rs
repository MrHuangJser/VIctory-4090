use super::*;

#[test]
fn hud_items_round_trip_csv() {
    let items = HudItems::parse_csv("fps,features,res,gpu,mem,cpu");
    assert_eq!(items, HudItems::default());
    assert_eq!(items.to_csv(), "fps,features,res,gpu,mem,cpu");
    let subset = HudItems::parse_csv("fps,cpu");
    assert!(subset.fps && subset.cpu_cores && !subset.gpu && !subset.memory);
}

#[test]
fn per_core_delta_computes_exact_busy_percent() {
    let before = [(100, 200), (50, 100), (0, 500)];
    let now = [(150, 300), (50, 200), (500, 1000)];
    // core 0: dt=100, idle=50 -> 50%; core 1: dt=100, idle=0 -> 100%; core 2: dt=500, idle=500 -> 0%
    assert_eq!(core_loads_delta(&before, &now), vec![50, 100, 0]);
}

#[test]
fn preview_renders_both_cpu_modes_and_scales_cleanly() {
    let snap = preview_snapshot([2560, 1440], "quality", "k", 2, "dlss", "hwrt", 24);
    for mode in [HudCpuMode::LogicalBars, HudCpuMode::PhysicalGrid] {
        let cfg = HudConfig {
            enabled: true,
            position: HudPosition::TopLeft,
            cpu_mode: mode,
            items: HudItems::default(),
        };
        let (w, h, bgra) = render_preview_bgra(&cfg, &snap);
        assert_eq!(w, CARD_W);
        assert!(h > 120);
        assert_eq!(bgra.len(), (w as usize) * (h as usize) * 4);
        // Every pixel has opaque alpha.
        assert!(bgra.chunks_exact(4).all(|p| p[3] == 0xFF));
    }
}

#[test]
fn encode_pixel_supports_all_common_swap_chain_formats() {
    let formats = [
        DXGI_FORMAT_R8G8B8A8_UNORM,
        DXGI_FORMAT_B8G8R8A8_UNORM,
        DXGI_FORMAT_R10G10B10A2_UNORM,
        DXGI_FORMAT_R16G16B16A16_FLOAT,
    ];
    for fmt in formats {
        let bpp = pixel_bytes(fmt).expect("supported format");
        let mut out = [0u8; 8];
        encode_pixel(fmt, COL_GREEN, &mut out[..bpp]);
        assert!(out[..bpp].iter().any(|&b| b != 0));
    }
}

#[test]
fn toggle_visible_flips_state_atomically() {
    let initial = visible();
    assert_eq!(toggle_visible(), !initial);
    assert_eq!(visible(), !initial);
    assert_eq!(toggle_visible(), initial);
    assert_eq!(visible(), initial);
}

#[test]
fn hud_scale_is_compact_at_4k_and_honors_override() {
    assert_eq!(hud_scale_for(2160, None), 2);
    assert_eq!(hud_scale_for(1440, None), 2);
    assert_eq!(hud_scale_for(1080, None), 1);
    assert_eq!(hud_scale_for(2160, Some(1)), 1);
    assert_eq!(hud_scale_for(1080, Some(3)), 3);
    assert_eq!(hud_scale_for(2160, Some(9)), 4);
}

#[test]
fn mini_hud_renders_32_cores_real_ram_and_cpu_time_within_compact_bounds() {
    let snap = preview_snapshot([3840, 2160], "dlaa", "k", 2, "dlss", "hwrt", 32);
    assert!(snap.ram_resident_gb > 0.0 && snap.ram_resident_gb <= snap.ram_total_gb);
    assert!(snap.ram_sys_used_gb >= snap.ram_resident_gb);
    assert!(snap.ram_commit_limit_gb >= snap.ram_total_gb);
    assert!(snap.cpu_ms > 0.0);
    assert!(snap.gpu_gap_ms >= 0.0);
    assert!(snap.xfer_up_ms > 0.0);
    assert!(snap.xfer_back_ms > 0.0);
    assert!(snap.xfer_card_ms > 0.0);

    // 32 logical cores (16 columns x 2 rows) must keep cell_w >= 13 so all 2-digit
    // percentages stay legible while staying compact (220 px wide, <= 225 px tall).
    const { assert!(CARD_W == 220) };
    const { assert!(INNER_W / 16 >= 13) };

    for mode in [HudCpuMode::LogicalBars, HudCpuMode::PhysicalGrid] {
        let cfg = HudConfig {
            enabled: true,
            position: HudPosition::TopLeft,
            cpu_mode: mode,
            items: HudItems::default(),
        };
        let (lw, lh) = card_logical_size(&cfg, snap.cpu_cores.len());
        assert_eq!(lw, 220);
        if mode == HudCpuMode::LogicalBars {
            assert!(lh <= 225, "expected compact logical height <= 225, got {lh}");
        }
        let (sw, sh, rgb) = render_hud_rgb(&cfg, &snap, hud_scale_for(2160, None));
        assert_eq!(sw, 440);
        assert_eq!(sh, lh * 2);
        assert_eq!(rgb.len(), (sw as usize) * (sh as usize));
        // Non-uniform render: text/bars must paint beyond plain background + border.
        assert!(rgb.contains(&COL_CYAN));
        assert!(rgb.contains(&COL_GREEN));
    }
}
