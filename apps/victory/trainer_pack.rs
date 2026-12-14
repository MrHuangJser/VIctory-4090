//! Maintainer-only input, not a runtime search path. Only a reviewed v13
//! closure can be compiled in. No directory enumeration, user's storage,
//! proxy DLLs or build-machine paths survive in the generated source.
//! https://doc.rust-lang.org/cargo/reference/build-scripts.html#change-detection

use std::fmt::Write;
use std::fs;
use std::path::{Path, PathBuf};

const APPROVED: &str = "42993795c860a18489bf5ad433b399e551843177c43bf42e5f2b8c34acae2c3c";
// The public artifact contains the original menu, but no title-specific
// profiles. Pin this separate closure too, rather than accepting any subset.
const PUBLIC: &str = "475b1c6c0803b880d3862be9f84fdfc56989e4b204c51f092568f583103e6532";
const FILES: &[&str] = &[
    "licenses/Luau.txt",
    "licenses/NOTICE.txt",
    "licenses/OFL.txt",
    "licenses/VISE.txt",
    "licenses/VIctory.txt",
    "plugins/vise-luau.asi",
    "profiles/1.0.2.1.json",
    "profiles/natives.1.0.2.1.json",
    "scripts/lib/math_helpers.luau",
    "scripts/lib/trainer_camera.luau",
    "scripts/lib/trainer_canvas.luau",
    "scripts/lib/trainer_cjk_alpha.luau",
    "scripts/lib/trainer_i18n.luau",
    "scripts/lib/trainer_player.luau",
    "scripts/lib/trainer_teleport.luau",
    "scripts/lib/trainer_vehicle.luau",
    "scripts/lib/trainer_world.luau",
    "scripts/lib/vehicle_helpers.luau",
    "scripts/lib/vise_helpers.luau",
    "scripts/lib/world_helpers.luau",
    "scripts/victory_trainer_menu.luau",
    "vise.ini",
    "vise_core.dll",
];

fn outside(path: &Path) -> PathBuf {
    let path = path.canonicalize().unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    assert!(
        !path.ancestors().any(|dir| dir.join(".victory-root").exists()),
        "trainer release inputs and CARGO_TARGET_DIR must be outside the repository"
    );
    path
}

// This is deliberately not a Luau parser. The reviewed input above has
// literal translated labels, one selectable entry per line. Reject drift
// rather than shipping a catalogue that disagrees with the actual menu.
fn catalogue(menu: &str, translations: &str) -> Vec<Vec<(String, String)>> {
    let rows = menu.split_once("local function build_tab_rows").unwrap().1
        .split_once("local function selectable_indices").unwrap().0;
    let mut tabs: Vec<Vec<_>> = Vec::new();
    for line in rows.lines().map(str::trim) {
        if line.starts_with("if tab_idx == ") || line.starts_with("elseif tab_idx == ") || line == "else" && tabs.len() == 5 {
            tabs.push(Vec::new());
        }
        if !line.starts_with("{ kind = ") || line.contains("kind = \"header\"") {
            continue;
        }
        let key = line.split_once("label = T(\"").unwrap().1.split('"').next().unwrap();
        let prefix = format!("{key} = {{ zh = \"");
        let pair = translations.lines().find_map(|l| l.trim().strip_prefix(&prefix)).unwrap();
        let (zh, en) = pair.split_once("\", en = \"").unwrap();
        tabs.last_mut().unwrap().push((zh.to_owned(), en.split('"').next().unwrap().to_owned()));
    }
    assert_eq!(tabs.iter().map(Vec::len).collect::<Vec<_>>(), [11, 10, 10, 10, 6, 3]);
    tabs
}

pub fn generate() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=trainer_pack.rs");
    println!("cargo:rerun-if-env-changed=VICTORY_TRAINER_PACK");
    println!("cargo:rerun-if-env-changed=VICTORY_TRAINER_PUBLIC");
    let public = std::env::var_os("VICTORY_TRAINER_PUBLIC").is_some_and(|v| v == "1");
    let out = PathBuf::from(std::env::var_os("OUT_DIR").expect("Cargo OUT_DIR"));
    let manifest = out.join("trainer_files.rs");
    let Some(input) = std::env::var_os("VICTORY_TRAINER_PACK").filter(|s| !s.is_empty()) else {
        // CI and source-only builds never download, discover or run a plugin.
        assert!(!public, "a public release needs the reviewed menu");
        fs::write(manifest, "const FILES: &[(&str, &[u8])] = &[];\npub(crate) const TABS: &[&[(&str, &str)]] = &[];\npub(crate) const ON_DEMAND: bool = false;\nconst DIGEST: &str = \"\";\n").unwrap();
        return;
    };
    assert_eq!(std::env::var("TARGET").as_deref(), Ok("x86_64-pc-windows-msvc"));
    let input = outside(Path::new(&input));
    let out = outside(&out);
    let mut hash = blake3::Hasher::new();
    let mut files = Vec::new();
    for &name in FILES {
        if public && name.starts_with("profiles/") {
            continue;
        }
        let path = input.join(name);
        assert!(outside(&path).starts_with(&input), "trainer input escaped its root");
        println!("cargo:rerun-if-changed={}", path.display());
        let data = fs::read(path).unwrap();
        hash.update(name.as_bytes()).update(&[0]).update(&(data.len() as u64).to_le_bytes()).update(&data);
        files.push((name, data));
    }
    let digest = if public { PUBLIC } else { APPROVED };
    assert_eq!(hash.finalize().to_hex().as_str(), digest, "unapproved trainer pack; refusing to build");
    let source = |key| {
        let (_, bytes) = files.iter().find(|(name, _)| *name == key).unwrap();
        std::str::from_utf8(bytes).unwrap()
    };
    let tabs = catalogue(source("scripts/victory_trainer_menu.luau"), source("scripts/lib/trainer_i18n.luau"));
    let mut code = String::from("const FILES: &[(&str, &[u8])] = &[\n");
    for (i, (name, data)) in files.into_iter().enumerate() {
        let part = format!("trainer-{i}.part");
        fs::write(out.join(&part), data).unwrap();
        writeln!(code, "    ({name:?}, include_bytes!({part:?})),").unwrap();
    }
    code.push_str("];\npub(crate) const TABS: &[&[(&str, &str)]] = &[\n");
    for tab in tabs {
        writeln!(code, "    &{tab:?},").unwrap();
    }
    code.push_str("];\n");
    writeln!(code, "pub(crate) const ON_DEMAND: bool = {public};").unwrap();
    writeln!(code, "const DIGEST: &str = {digest:?};").unwrap();
    fs::write(manifest, code).unwrap();
}
