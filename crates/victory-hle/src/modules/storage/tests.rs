use super::*;
use crate::modules::xgameruntime::method;

#[test]
fn the_storage_table_has_room_after_its_last_method() {
    crate::modules::xgameruntime::assert_room(&super::VTABLE, 9);
}

#[test]
fn serves_a_drive_over_the_title_folder_and_its_quota() {
    type Size = extern "system" fn(This, *mut usize) -> HRESULT;
    type Get = extern "system" fn(This, usize, *mut u8, *mut usize) -> HRESULT;
    type Space = extern "system" fn(This, *mut SpaceInfo) -> HRESULT;
    type Prompt = extern "system" fn(This, u64, *mut AsyncBlock) -> HRESULT;
    type Result = extern "system" fn(This, *mut AsyncBlock) -> HRESULT;
    let this: This = &OBJECT;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("save.dat"), [0u8; 100]).unwrap();
    runtime::set_title(runtime::Title {
        id: 1,
        storage: dir.path().to_owned(),
        storage_bytes: 1000,
        ..Default::default()
    });

    // The path is a drive root, never the host folder.
    let mut size = 0;
    assert_eq!(method::<Size>(&OBJECT, 0x18)(this, &mut size), S_OK);
    assert_eq!(size, 4, "X:\\ and its NUL");
    let (mut buffer, mut used) = ([0u8; 4], 0);
    let get = method::<Get>(&OBJECT, 0x20);
    assert_eq!(get(this, 4, buffer.as_mut_ptr(), &mut used), S_OK);
    assert_eq!(get(this, 3, buffer.as_mut_ptr(), &mut used), E_FAIL);
    let drive = std::str::from_utf8(&buffer[..3]).unwrap();
    assert!(drive.ends_with(":\\"), "{drive}");
    // Title file calls on it reach the folder.
    let path = format!("{drive}save.dat\0");
    let mut attributes = [0u8; 36];
    let get_attributes = super::super::files::GetFileAttributesExW;
    let wide: Vec<u16> = path.encode_utf16().collect();
    assert_ne!(
        get_attributes(wide.as_ptr(), 0, attributes.as_mut_ptr().cast()),
        0
    );

    let mut info = SpaceInfo {
        available_free: 0,
        total_free: 0,
        used: 0,
        total: 0,
    };
    assert_eq!(method::<Space>(&OBJECT, 0x28)(this, &mut info), S_OK);
    assert_eq!((info.used, info.total_free, info.total), (100, 900, 1000));

    let prompt = method::<Prompt>(&OBJECT, 0x30);
    let result = method::<Result>(&OBJECT, 0x38);
    for (bytes, expect) in [
        (info.available_free, S_OK),
        (info.available_free + 1, E_ABORT),
    ] {
        let mut block = AsyncBlock {
            queue: std::ptr::null(),
            context: std::ptr::null_mut(),
            callback: None,
            internal: [0; 4],
        };
        assert_eq!(prompt(this, bytes, &mut block), S_OK);
        assert_eq!(xasync::XAsyncGetStatus(&mut block, true), expect);
        assert_eq!(result(this, &mut block), expect, "{bytes} bytes");
    }
}

#[test]
fn prompt_declines_when_the_host_disk_has_less_space_than_the_quota() {
    let space = SpaceInfo {
        available_free: 100,
        total_free: 900,
        used: 100,
        total: 1000,
    };
    assert_eq!(prompt_status(100, space), S_OK);
    assert_eq!(prompt_status(101, space), E_ABORT);
}

#[cfg(windows)]
#[test]
fn storage_usage_does_not_follow_directory_symlinks() {
    use std::os::windows::fs::symlink_dir;

    let root = tempfile::tempdir().unwrap();
    let nested = root.path().join("nested");
    std::fs::create_dir(&nested).unwrap();
    std::fs::write(nested.join("save.dat"), [0u8; 100]).unwrap();
    if let Err(error) = symlink_dir(root.path(), nested.join("loop")) {
        let no_symlink_privilege = error.kind() == std::io::ErrorKind::PermissionDenied
            || error.raw_os_error() == Some(1314);
        if no_symlink_privilege {
            eprintln!("skipping symlink traversal test: {error}");
            return;
        }
        panic!("creating directory symlink failed: {error}");
    }

    assert_eq!(used_bytes(root.path()), 100);
}
