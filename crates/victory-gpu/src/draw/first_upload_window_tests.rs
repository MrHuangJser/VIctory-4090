use super::first_upload_spend;

#[test]
fn small_first_uploads_share_the_window_by_their_own_bytes() {
    let cap = 128 << 20;
    let mut window = (7, 0);
    assert!(first_upload_spend(&mut window, 7, 12 << 10, cap));
    assert!(first_upload_spend(&mut window, 7, 217 << 10, cap));
    let spent = (12 + 217) << 10;
    assert_eq!(window, (7, spent));
    assert!(first_upload_spend(&mut window, 7, 64 << 20, cap));
    let spent = spent + (64 << 20);
    assert_eq!(window.1, spent);
    assert!(!first_upload_spend(&mut window, 7, 64 << 20, cap));
    assert_eq!(window.1, spent, "a refused upload must not spend again");
    assert!(first_upload_spend(&mut window, 8, 64 << 20, cap));
}

#[test]
fn a_ceiling_sized_window_admits_a_backlog() {
    let cap = 956 << 20;
    let mut window = (7, 0);
    let each = 217 << 10;
    for _ in 0..4000 {
        assert!(first_upload_spend(&mut window, 7, each, cap));
    }
    let spent = window.1;
    assert_eq!(spent, 4000 * each);
    assert!(!first_upload_spend(&mut window, 7, cap - spent + 1, cap));
}

#[test]
fn a_refused_window_opener_starves_no_smaller_face() {
    let cap = 128 << 20;
    let mut window = (7, 0);
    // The window's first request is past the cap: refused, nothing spent.
    assert!(!first_upload_spend(&mut window, 7, 256 << 20, cap));
    assert_eq!(window, (7, 0));
    // The smaller faces of the same window still go.
    assert!(first_upload_spend(&mut window, 7, 12 << 10, cap));
    assert_eq!(window.1, 12 << 10);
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
