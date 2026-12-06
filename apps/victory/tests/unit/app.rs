use super::{Cli, Command};
use clap::Parser;

const SHADER_COMMANDS: &[&[&str]] = &[
    &["translate", "synthetic-input"],
    &["translate", "synthetic-input", "--warm", "synthetic-hashes"],
    &["shaders", "synthetic-input"],
];

fn parse_shader_jobs(args: &[&str], job_args: &[&str]) -> Result<Option<usize>, clap::Error> {
    let cli = Cli::try_parse_from(
        std::iter::once("victory")
            .chain(args.iter().copied())
            .chain(job_args.iter().copied()),
    )?;
    match cli.command {
        Command::Translate { jobs, .. } | Command::Shaders { jobs, .. } => {
            Ok(jobs.map(usize::from))
        }
        _ => unreachable!("expected a shader command"),
    }
}

#[test]
fn shader_jobs_reject_zero() {
    let mut accepted = Vec::new();
    for args in SHADER_COMMANDS {
        match parse_shader_jobs(args, &["--jobs", "0"]) {
            Ok(jobs) => accepted.push((args, jobs)),
            Err(error) => {
                assert_eq!(error.exit_code(), 2, "{args:?}: {error}");
                assert!(error.to_string().contains("--jobs"), "{error}");
            }
        }
    }
    assert!(accepted.is_empty(), "accepted --jobs 0: {accepted:?}");
}

#[test]
fn shader_jobs_reject_negative_and_overflow() {
    let overflow = format!("{}0", usize::MAX);
    for args in SHADER_COMMANDS {
        for job_args in [&["--jobs=-1"][..], &["--jobs", &overflow]] {
            let error = parse_shader_jobs(args, job_args).expect_err("invalid worker count");
            assert_eq!(error.exit_code(), 2, "{args:?} {job_args:?}: {error}");
            assert!(error.to_string().contains("--jobs"), "{error}");
        }
        assert!(parse_shader_jobs(args, &["--jobs", "-1"]).is_err());
    }
}

#[test]
fn shader_jobs_preserve_positive_values_and_defaults() {
    let maximum = usize::MAX.to_string();
    for args in SHADER_COMMANDS {
        assert_eq!(parse_shader_jobs(args, &[]).unwrap(), None, "{args:?}");
        for (value, expected) in [("1", 1), ("4", 4), (maximum.as_str(), usize::MAX)] {
            assert_eq!(
                parse_shader_jobs(args, &["--jobs", value]).unwrap(),
                Some(expected),
                "{args:?}"
            );
        }
    }
}

use std::path::Path;

#[test]
fn config_policy_reports_all_violations() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    let paths = [root.join("cache"), root.join("data")];
    let mut lines = Vec::new();
    let error = super::report_policy_violations(&paths, |line| {
        lines.push(line.to_owned());
    })
    .unwrap_err();

    assert_eq!(lines.len(), 2);
    assert!(lines
        .iter()
        .all(|line| line.starts_with("POLICY VIOLATION: ")));
    assert!(error.to_string().contains('2'));
}

#[test]
fn config_policy_accepts_outside_paths() {
    let outside = std::env::temp_dir().join("victory-config-policy-outside");
    let mut lines = Vec::new();
    super::report_policy_violations([&outside], |line| lines.push(line.to_owned())).unwrap();
    assert!(lines.is_empty());
}

/// Real Windows is not Wine, so the Direct3D 12 check still runs here.
#[test]
fn windows_is_not_wine() {
    assert!(!super::on_wine());
}

/// A D3D12Core.dll's VS_FIXEDFILEINFO: signature, structure version, then
/// the file version's high and low words (1.620.2.0 here).
fn core_bytes(major: u32, minor: u32) -> Vec<u8> {
    let mut b = vec![0u8; 40];
    for w in [0xFEEF_04BD_u32, 0x0001_0000, (major << 16) | minor, 2 << 16] {
        b.extend_from_slice(&w.to_le_bytes());
    }
    b.extend_from_slice(&[0u8; 16]);
    b
}

#[test]
fn agility_versions_are_read_from_the_file() {
    assert_eq!(super::agility_version(&core_bytes(1, 620)), Some(620));
    assert_eq!(super::agility_version(&core_bytes(1, 614)), Some(614));
    // Windows' own D3D12Core.dll (10.0.x) and files without the structure are not one.
    assert_eq!(super::agility_version(&core_bytes(10, 0)), None);
    assert_eq!(super::agility_version(&[0u8; 64]), None);
    assert_eq!(super::agility_version(&core_bytes(1, 620)[..48]), None);
}

#[cfg(windows)]
#[test]
fn windows_own_runtime_tells_its_version() {
    let system = std::env::var_os("SystemRoot").map(std::path::PathBuf::from).unwrap();
    if let Ok(dll) = std::fs::read(system.join("System32").join("D3D12Core.dll")) {
        let v = super::exported_sdk_version(&dll).expect("System32's D3D12Core.dll exports D3D12SDKVersion");
        // Older Windows runtimes may export versions below 4.
        assert_eq!(super::os_runtime(), v.min(614));
    }
    assert_eq!(super::exported_sdk_version(&[0u8; 64]), None);
    assert_eq!(super::exported_sdk_version(b"MZ"), None);
}

/// A copy of Windows' own Direct3D 12 beside the program is set aside for
/// System32's (#1035); a `d3d12.dll` there that is not Windows' (vkd3d-proton
/// under Wine, a wrapper), other DLLs and other notifications are left to the
/// delay-load helper, as before.
#[cfg(windows)]
#[test]
fn a_copy_of_windows_own_direct3d_12_is_set_aside_for_system32s() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleFileNameW(module: *mut std::ffi::c_void, name: *mut u16, size: u32) -> u32;
    }
    let pre = super::DLI_NOTE_PRE_LOAD_LIBRARY;
    assert!(super::loads_system32s(pre, b"D3D12.dll", true) && super::loads_system32s(pre, b"d3d12.dll", true));
    assert!(!super::loads_system32s(pre, b"d3d12.dll", false), "nothing beside it, or not Windows' own");
    assert!(!super::loads_system32s(pre, b"dxgi.dll", true) && !super::loads_system32s(pre, b"D3D12Core.dll", true));
    assert!(!super::loads_system32s(0, b"d3d12.dll", true), "dliStartProcessing is not a load");

    // Windows' own file reads as one; a version resource of its numbering
    // without Microsoft's name, Microsoft's name in another numbering, and
    // no version resource do not.
    let system = std::path::PathBuf::from(std::env::var_os("SystemRoot").unwrap()).join("System32");
    let own = std::fs::read(system.join("d3d12.dll")).unwrap();
    assert_eq!(super::windows_d3d12_version(&own).map(|v| v[0]), Some(10));
    let fixed = |v: [u32; 4]| -> Vec<u8> {
        let mut b = vec![0u8; 40];
        for w in [0xFEEF_04BD_u32, 0x0001_0000, (v[0] << 16) | v[1], (v[2] << 16) | v[3]] {
            b.extend_from_slice(&w.to_le_bytes());
        }
        b.extend_from_slice(&[0u8; 16]);
        b
    };
    let company: Vec<u8> = "Microsoft Corporation".encode_utf16().flat_map(u16::to_le_bytes).collect();
    let windows_10_2004 = [fixed([10, 0, 19041, 423]), company.clone()].concat();
    assert_eq!(super::windows_d3d12_version(&windows_10_2004), Some([10, 0, 19041, 423]));
    assert_eq!(super::windows_d3d12_version(&fixed([10, 0, 19041, 423])), None);
    assert_eq!(super::windows_d3d12_version(&[fixed([2, 13, 0, 0]), company].concat()), None);
    assert_eq!(super::windows_d3d12_version(b"not a dll"), None);

    // and what the hook then loads is System32's
    let module = super::system32_d3d12();
    assert!(!module.is_null());
    let mut buf = [0u16; 1024];
    // SAFETY: a loaded module, its file name into a buffer of the given size.
    let len = unsafe { GetModuleFileNameW(module, buf.as_mut_ptr(), buf.len() as u32) } as usize;
    let path = String::from_utf16_lossy(&buf[..len]).to_ascii_lowercase();
    assert_eq!(path, system.join("d3d12.dll").to_string_lossy().to_ascii_lowercase());
}

#[cfg(windows)]
#[test]
fn preload_prefers_used_pipelines_once_a_list_exists() {
    assert!(!super::preload_used(false, false, false));
    assert!(super::preload_used(false, false, true));
    assert!(super::preload_used(true, false, false));
    assert!(!super::preload_used(false, true, true));
    assert!(!super::preload_used(true, true, true));
}

#[cfg(windows)]
#[test]
fn preload_used_and_all_are_mutually_exclusive() {
    use clap::Parser;

    assert!(super::Cli::try_parse_from(["victory", "preload", "--used", "--all"]).is_err());
}
