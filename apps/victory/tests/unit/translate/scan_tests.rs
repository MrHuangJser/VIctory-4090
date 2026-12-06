use super::may_hold_shaders;
use std::path::Path;

#[test]
fn skips_known_non_shader_assets_case_insensitively() {
    for extension in [
        "ttpf", "png", "jpg", "jpeg", "dds", "bik", "bk2", "wem", "bnk", "xml", "pri",
        "config", "alignmentchunk",
    ] {
        assert!(!may_hold_shaders(Path::new(&format!("asset.{extension}"))));
        assert!(!may_hold_shaders(Path::new(&format!(
            "asset.{}",
            extension.to_ascii_uppercase()
        ))));
    }
}

#[test]
fn keeps_unknown_and_extensionless_files() {
    for path in [
        "game_scarlett_master.exe",
        "chunk.bin",
        "shader.pack",
        "no-extension",
    ] {
        assert!(may_hold_shaders(Path::new(path)));
    }
}
