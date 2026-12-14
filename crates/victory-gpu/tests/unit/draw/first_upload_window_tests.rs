use super::{first_upload_spend, first_upload_window_limits_with};

#[test]
fn small_first_uploads_share_the_window_by_their_own_bytes() {
    let cap = 128 << 20;
    let mut window = (7, 0, 0);
    assert!(first_upload_spend(&mut window, 7, 12 << 10, cap, u32::MAX));
    assert!(first_upload_spend(&mut window, 7, 217 << 10, cap, u32::MAX));
    let spent = (12 + 217) << 10;
    assert_eq!(window, (7, spent, 2));
    assert!(first_upload_spend(&mut window, 7, 64 << 20, cap, u32::MAX));
    let spent = spent + (64 << 20);
    assert_eq!(window.1, spent);
    assert!(!first_upload_spend(&mut window, 7, 64 << 20, cap, u32::MAX));
    assert_eq!(window.1, spent, "a refused upload must not spend again");
    assert_eq!(window.2, 3, "a refused upload must not consume count");
    assert!(first_upload_spend(&mut window, 8, 64 << 20, cap, u32::MAX));
}

#[test]
fn a_ceiling_sized_window_admits_a_backlog() {
    let cap = 956 << 20;
    let mut window = (7, 0, 0);
    let each = 217 << 10;
    for _ in 0..4000 {
        assert!(first_upload_spend(&mut window, 7, each, cap, u32::MAX));
    }
    let spent = window.1;
    assert_eq!(spent, 4000 * each);
    assert!(!first_upload_spend(&mut window, 7, cap - spent + 1, cap, u32::MAX));
}

#[test]
fn a_refused_window_opener_starves_no_smaller_face() {
    let cap = 128 << 20;
    let mut window = (7, 0, 0);
    // The window's first request is past the cap: refused, nothing spent.
    assert!(!first_upload_spend(&mut window, 7, 256 << 20, cap, 512));
    assert_eq!(window, (7, 0, 0));
    // The smaller faces of the same window still go.
    assert!(first_upload_spend(&mut window, 7, 12 << 10, cap, 512));
    assert_eq!(window, (7, 12 << 10, 1));
}

#[test]
fn placed_buffer_is_excluded_from_texture_check() {
    let mut buf = [0u32; 14];
    buf[0] = 1; // D3D12_RESOURCE_DIMENSION_BUFFER
    let mut tex2d = [0u32; 14];
    tex2d[0] = 3; // D3D12_RESOURCE_DIMENSION_TEXTURE2D
    assert_eq!(crate::resource::placed_bytes(&buf), None);
    assert_ne!(buf[0], tex2d[0]);
}

#[test]
fn acute_physical_pressure_caps_implicit_first_upload_window_to_32_mib() {
    let mem = Some([22u64 << 30, 14 << 30, 16 << 30, 500 << 20]);
    let reserve = 1 << 20;
    let (normal, normal_cnt) = first_upload_window_limits_with(None, mem, reserve, false);
    assert!(normal > (32 << 20), "healthy RAM should keep full headroom ({normal})");
    assert_eq!(normal_cnt, u32::MAX);
    let (acute, acute_cnt) = first_upload_window_limits_with(None, mem, reserve, true);
    assert_eq!(acute, 32 << 20, "acute physical pressure must cap implicit window to 32 MiB");
    assert_eq!(acute_cnt, 512);
    // Explicit user override is still respected.
    assert_eq!(
        first_upload_window_limits_with(Some(128 << 20), mem, reserve, true),
        (128 << 20, u32::MAX)
    );
}

#[test]
fn w13_first_upload_window_caps_on_86pct_vram_or_1800mib_shared_and_enforces_512_count() {
    let budget = 22u64 << 30;
    let reserve = 1 << 20;
    // Healthy: 84% local + 1500 MiB shared -> full headroom, unlimited count.
    let (healthy_b, healthy_c) =
        first_upload_window_limits_with(None, Some([budget, budget / 100 * 84, 16 << 30, 1500 << 20]), reserve, false);
    assert!(healthy_b > (24 << 20), "healthy VRAM must keep full headroom ({healthy_b})");
    assert_eq!(healthy_c, u32::MAX);

    // 86% local VRAM pressure -> capped to <= 24 MiB and 512 count.
    let (vram86_b, vram86_c) =
        first_upload_window_limits_with(None, Some([budget, budget / 100 * 86, 16 << 30, 500 << 20]), reserve, false);
    assert!(vram86_b <= (24 << 20), "86% VRAM must cap bytes to <= 24 MiB ({vram86_b})");
    assert_eq!(vram86_c, 512);

    // Shared spill >= 1800 MiB even when local is 84% -> capped to <= 24 MiB and 512 count.
    let (spill_b, spill_c) =
        first_upload_window_limits_with(None, Some([budget, budget / 100 * 84, 16 << 30, 1800 << 20]), reserve, false);
    assert!(spill_b <= (24 << 20), "1800 MiB shared spill must cap bytes to <= 24 MiB ({spill_b})");
    assert_eq!(spill_c, 512);

    // 512 count cap stops tiny-texture floods even when total bytes << 24 MiB.
    let mut win = (10, 0, 0);
    for _ in 0..512 {
        assert!(first_upload_spend(&mut win, 10, 4096, 24 << 20, 512));
    }
    assert_eq!(win, (10, 512 * 4096, 512));
    assert!(!first_upload_spend(&mut win, 10, 4096, 24 << 20, 512));
    assert_eq!(win.2, 512);

    // Explicit override still wins even under 86% VRAM + 1800 MiB shared spill.
    assert_eq!(
        first_upload_window_limits_with(Some(128 << 20), Some([budget, budget / 100 * 86, 16 << 30, 1800 << 20]), reserve, false),
        (128 << 20, u32::MAX)
    );
}
