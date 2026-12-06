use super::*;
use std::mem::{offset_of, size_of};

/// The offsets `sl.api/sl.cpp` asserts (they may only grow at the end).
#[test]
fn offsets_match_the_sdk_asserts() {
    assert_eq!(size_of::<BaseStructure>(), 32);
    assert_eq!(offset_of!(Preferences, render_api), 136);
    assert_eq!(offset_of!(ResourceTag, extent), 48);
    assert_eq!(offset_of!(Resource, internal_flags), 104);
    assert_eq!(offset_of!(Resource, reserved), 106);
    assert_eq!(offset_of!(Constants, motion_vectors_jittered), 450);
    assert_eq!(offset_of!(FeatureVersion, version_ngx), 44);
    assert_eq!(offset_of!(FeatureRequirements, vk_num_optical_flow_queues_required), 176);
    assert_eq!(offset_of!(AdapterInfo, vk_physical_device), 48);
}

/// Fields the SDK does not assert, laid out as the headers' C++ would.
#[test]
fn feature_structures_lay_out_as_the_headers() {
    assert_eq!(offset_of!(Constants, jitter_offset), 352);
    assert_eq!(offset_of!(Constants, camera_near), 424);
    assert_eq!(offset_of!(Constants, depth_inverted), 444);
    assert_eq!(offset_of!(Constants, min_relative_linear_depth_object_separation), 452);
    assert_eq!(size_of::<Constants>(), 456);
    assert_eq!(size_of::<ViewportHandle>(), 40);
    assert_eq!(offset_of!(DlssOptions, color_buffers_hdr), 56);
    assert_eq!(offset_of!(DlssOptions, dlaa_preset), 60);
    assert_eq!(offset_of!(DlssOptions, use_auto_exposure), 84);
    assert_eq!(size_of::<DlssOptions>(), 88);
    assert_eq!(offset_of!(DlssOptimalSettings, render_height_max), 56);
    assert_eq!(offset_of!(DlssgOptions, on_error_callback), 96);
    assert_eq!(offset_of!(DlssgOptions, queue_parallelism_mode), 108);
    assert_eq!(offset_of!(DlssgOptions, dynamic_target_frame_rate), 116);
    assert_eq!(size_of::<DlssgOptions>(), 120);
    assert_eq!(offset_of!(DlssgState, num_frames_actually_presented), 48);
    assert_eq!(offset_of!(DlssgState, inputs_processing_completion_fence), 64);
    assert_eq!(offset_of!(DlssgState, is_dynamic_mfg_supported), 80);
    assert_eq!(offset_of!(ReflexOptions, virtual_key), 42);
    assert_eq!(size_of::<ReflexOptions>(), 48);
    assert_eq!(size_of::<Resource>(), 112);
    assert_eq!(size_of::<ResourceTag>(), 64);
}

#[test]
fn the_sdk_version_is_2_14_16() {
    assert_eq!(SDK_VERSION >> 48, 2);
    assert_eq!((SDK_VERSION >> 32) & 0xffff, 14);
    assert_eq!((SDK_VERSION >> 16) & 0xffff, 16);
    assert_eq!(SDK_VERSION & 0xffff, 0xfedc);
    assert_eq!(result_name(RESULT_OK), "ok");
    assert_eq!(result_name(RESULT_DRIVER_OUT_OF_DATE), "driver out of date");
    assert_eq!(result_name(RESULT_OS_OUT_OF_DATE), "OS out of date");
    assert_eq!(result_name(RESULT_OS_DISABLED_HWS), "OS hardware scheduling disabled");
    assert_eq!(result_name(RESULT_NO_SUPPORTED_ADAPTER_FOUND), "no supported adapter found");
    assert_eq!(result_name(RESULT_ADAPTER_NOT_SUPPORTED), "adapter not supported");
    assert_eq!(result_name(26), "missing constants");
    assert_eq!(result_name(RESULT_FEATURE_NOT_SUPPORTED), "feature not supported");
    assert_eq!(result_name(RESULT_WARN_OUT_OF_VRAM), "warning: out of VRAM");
    assert_eq!(result_name(-1), "unknown result");
}
