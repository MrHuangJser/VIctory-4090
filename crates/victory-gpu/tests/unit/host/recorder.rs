use super::{
    NV12_PACK_HLSL, RecordCodec, ffmpeg_args_nvenc, intro_gate_ready, nv12_dimensions,
    nv12_pixel_to_rgb, resolve_output_path, staging_formats, write_ppm_thumbnail_nv12,
};
use windows::Win32::Graphics::Dxgi::Common::*;

#[test]
fn recorder_and_frame_log_refuse_other_checkouts_too() {
    let home = tempfile::tempdir().unwrap();
    let repo = home.path().join("another");
    std::fs::create_dir(&repo).unwrap();
    std::fs::write(repo.join(".victory-root"), "test").unwrap();
    assert!(super::is_inside_repo(&repo.join("frames/out.csv")));
    assert!(super::is_inside_repo(&repo.join("capture.mp4")));
    assert!(!super::is_inside_repo(&home.path().join("capture.mp4")));
    assert!(super::is_inside_repo(std::path::Path::new(env!("CARGO_MANIFEST_DIR"))));
}

#[test]
fn nv12_dimensions_aligns_and_sizes_1440p() {
    assert_eq!(nv12_dimensions(2560, 1440), Some((2560, 1440, 2560 * 1440 * 3 / 2)));
    assert_eq!(nv12_dimensions(1923, 1081), Some((1920, 1080, 1920 * 1080 * 3 / 2)));
    assert_eq!(nv12_dimensions(12, 16), None);
}

#[test]
fn staging_formats_preserves_gamma_for_srgb_and_flags_fp16() {
    assert_eq!(
        staging_formats(DXGI_FORMAT_R8G8B8A8_UNORM_SRGB),
        (DXGI_FORMAT_R8G8B8A8_TYPELESS, DXGI_FORMAT_R8G8B8A8_UNORM, 0)
    );
    assert_eq!(
        staging_formats(DXGI_FORMAT_B8G8R8A8_UNORM_SRGB),
        (DXGI_FORMAT_B8G8R8A8_TYPELESS, DXGI_FORMAT_B8G8R8A8_UNORM, 0)
    );
    assert_eq!(
        staging_formats(DXGI_FORMAT_R16G16B16A16_FLOAT),
        (DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_FORMAT_R16G16B16A16_FLOAT, 1)
    );
    assert_eq!(
        staging_formats(DXGI_FORMAT_R10G10B10A2_UNORM),
        (DXGI_FORMAT_R10G10B10A2_UNORM, DXGI_FORMAT_R10G10B10A2_UNORM, 0)
    );
}

#[test]
fn nv12_bt709_roundtrip_primaries_and_grays() {
    // Pure black (Y=16, U=128, V=128) -> (0, 0, 0).
    assert_eq!(nv12_pixel_to_rgb(16, 128, 128), [0, 0, 0]);
    // Pure white (Y=235, U=128, V=128) -> (255, 255, 255).
    assert_eq!(nv12_pixel_to_rgb(235, 128, 128), [255, 255, 255]);
    // Mid-gray (Y=126, U=128, V=128) -> ~128.
    let mid = nv12_pixel_to_rgb(126, 128, 128);
    assert!(mid.iter().all(|&c| (126..=130).contains(&c)), "mid={mid:?}");
}

#[test]
fn nv12_pack_hlsl_compiles_with_fxc() {
    let code = crate::host::compile(
        NV12_PACK_HLSL,
        windows::core::s!("main"),
        windows::core::s!("cs_5_1"),
    )
    .expect("NV12 pack HLSL must compile cleanly under cs_5_1");
    assert!(!code.is_empty());
}

#[test]
fn ffmpeg_args_default_to_hevc_nv12_and_support_h264() {
    assert_eq!(RecordCodec::parse(None), RecordCodec::Hevc);
    assert_eq!(RecordCodec::parse(Some("h264")), RecordCodec::H264);

    let hevc = ffmpeg_args_nvenc(RecordCodec::Hevc, "2560x1440", "60", "22", "out.mp4");
    assert!(hevc.windows(2).any(|w| w == ["-pix_fmt", "nv12"]));
    assert!(hevc.windows(2).any(|w| w == ["-c:v", "hevc_nvenc"]));
    assert!(hevc.windows(2).any(|w| w == ["-bf", "0"]));
    assert!(hevc.windows(2).any(|w| w == ["-tag:v", "hvc1"]));

    let h264 = ffmpeg_args_nvenc(RecordCodec::H264, "2560x1440", "60", "20", "out.mp4");
    assert!(h264.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
    assert!(h264.windows(2).any(|w| w == ["-bf", "0"]));

    let hevc_lossless = ffmpeg_args_nvenc(RecordCodec::Hevc, "2560x1440", "60", "0", "out.mp4");
    assert!(hevc_lossless.windows(2).any(|w| w == ["-tune", "lossless"]));
    assert!(hevc_lossless.windows(2).any(|w| w == ["-rc", "constqp"]));
    assert!(hevc_lossless.windows(2).any(|w| w == ["-qp", "0"]));
    assert!(!hevc_lossless.iter().any(|a| a == "-maxrate"));

    let h264_lossless = ffmpeg_args_nvenc(RecordCodec::H264, "2560x1440", "60", "0", "out.mp4");
    assert!(h264_lossless.windows(2).any(|w| w == ["-c:v", "h264_nvenc"]));
    assert!(h264_lossless.windows(2).any(|w| w == ["-tune", "lossless"]));
}

#[test]
fn ppm_thumbnail_from_nv12_writes_valid_p6() {
    let w = 8usize;
    let h = 4usize;
    let mut nv12 = vec![0u8; w * h * 3 / 2];
    nv12[..w * h].fill(235);
    nv12[w * h..].fill(128);
    let dir = tempfile::tempdir().expect("tempdir");
    let path = dir.path().join("thumb.ppm");
    write_ppm_thumbnail_nv12(&nv12, w, h, 4, 2, &path).expect("write ppm");
    let data = std::fs::read(&path).expect("read ppm");
    assert!(data.starts_with(b"P6\n4 2\n255\n"));
    let body = &data[b"P6\n4 2\n255\n".len()..];
    assert_eq!(body.len(), 4 * 2 * 3);
    assert!(body.iter().all(|&b| b == 255));
}

#[test]
fn resolve_output_path_keeps_mp4_and_generates_timestamp_for_directory() {
    let explicit = resolve_output_path(r"D:\captures\clip.mp4");
    assert_eq!(explicit, std::path::PathBuf::from(r"D:\captures\clip.mp4"));

    let dir = tempfile::tempdir().expect("tempdir");
    let generated = resolve_output_path(&dir.path().to_string_lossy());
    assert_eq!(generated.parent(), Some(dir.path()));
    let name = generated.file_name().unwrap().to_str().unwrap();
    assert!(name.starts_with("victory-rec-") && name.ends_with(".mp4"), "got {name}");
}

#[test]
fn intro_gate_skips_low_draw_intro_and_latches_on_first_3d_frame() {
    let mut started = false;
    let mut prev = 0u64;
    // Boot / Bink video / static loading splash frames have very few draws.
    assert_eq!(intro_gate_ready(true, &mut started, &mut prev, 4), (false, 4));
    assert_eq!(intro_gate_ready(true, &mut started, &mut prev, 18), (false, 14));
    assert!(!started);
    // First 3D world frame crosses threshold and latches permanently.
    assert_eq!(intro_gate_ready(true, &mut started, &mut prev, 618), (true, 600));
    assert!(started);
    // Later dark transitions / fades with 0 draws keep recording seamlessly.
    assert_eq!(intro_gate_ready(true, &mut started, &mut prev, 620), (true, 2));

    // When `skip_intro == false`, recording starts immediately from frame 1.
    let mut started_off = false;
    let mut prev_off = 0u64;
    assert_eq!(intro_gate_ready(false, &mut started_off, &mut prev_off, 1), (true, 1));
}
