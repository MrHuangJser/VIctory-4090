use super::movie_alpha_plane_format;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_A8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R8_UINT};

#[test]
fn only_binks_alpha_plane_extends_the_gate() {
    assert!(movie_alpha_plane_format(DXGI_FORMAT_A8_UNORM));
    assert!(!movie_alpha_plane_format(DXGI_FORMAT_R8_UNORM));
    assert!(!movie_alpha_plane_format(DXGI_FORMAT_R8_UINT));
}
