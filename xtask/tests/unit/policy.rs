use super::check;

/// Enforces the policy wherever tests run, even in clones without the hook.
#[test]
fn repository_passes_policy() {
    super::run(&crate::workspace_root(), false).unwrap();
}

#[test]
fn accepts_source() {
    assert!(check("crates/x/src/lib.rs", b"fn main() {}\n").is_empty());
    assert!(check(".gitignore", b"/target/\n").is_empty());
    assert!(check(".githooks/pre-commit", b"#!/bin/sh\n").is_empty());
    assert!(check("bindings.ini", b"MoveUp = W\n").is_empty());
}

#[test]
fn accepts_only_the_root_bindings_template_with_content_checks() {
    assert!(check("bindings.ini", b"MoveUp = W\n").is_empty());
    assert!(!check("other/bindings.ini", b"MoveUp = W\n").is_empty());
    assert!(!check("bindings.ini", b"MZ\x90\0").is_empty());
}

#[test]
fn accepts_only_allowlisted_launcher_doc_pngs_with_png_magic_and_size_checks() {
    let png = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";
    assert!(check("examples/launcher-tab1-zh.png", png).is_empty());
    assert!(check("examples/launcher-tab4-en.png", png).is_empty());
    // Unlisted PNGs anywhere (even inside examples/) stay rejected.
    assert!(!check("examples/other.png", png).is_empty());
    assert!(!check("docs/screenshot.png", png).is_empty());
    // Allowlisted path with non-PNG or forbidden magic stays rejected.
    assert!(!check("examples/launcher-tab1-zh.png", b"MZ\x90\0").is_empty());
    assert!(!check("examples/launcher-tab1-zh.png", b"not a png").is_empty());
    // Oversized PNG stays rejected.
    let mut huge = png.to_vec();
    huge.resize(1024 * 1024 + 1, 0);
    assert!(!check("examples/launcher-tab1-zh.png", &huge).is_empty());
}

#[test]
fn rejects_game_like_files() {
    assert!(!check("bindings.ini", b"MZ\x90\0").is_empty());
    assert!(!check("assets/bindings.ini", b"MoveUp = W\n").is_empty());
    assert!(!check("assets/tex.dds", b"DDS \x7c\0\0\0").is_empty());
    assert!(
        !check("notes.txt", b"MZ\x90\0").is_empty(),
        "magic wins over extension"
    );
    assert!(
        !check("data.bin", b"hello").is_empty(),
        "extension not allowed"
    );
    assert!(
        !check("a.rs", &vec![b'a'; 600 * 1024]).is_empty(),
        "too big"
    );
}

#[test]
fn rejects_data_smuggled_into_text() {
    let blob = format!("const DATA: &str = \"{}\";", "A1".repeat(400));
    assert!(!check("src/blob.rs", blob.as_bytes()).is_empty());
}

/// Synthetic bytes, never game data.
fn synthetic(n: u32) -> impl Iterator<Item = u32> {
    (0..n).map(|i| (i * 37 + 11) % 256)
}

#[test]
fn rejects_data_smuggled_as_an_escaped_byte_string() {
    // 4096 bytes as one unbroken `\xNN` hex run, the shape a byte-string
    // literal of copied data takes.
    let esc: String = synthetic(4096).map(|b| format!("\\x{b:02x}")).collect();
    let src = format!("pub const DATA: &[u8] = b\"{esc}\";\n");
    assert!(
        !check("src/data.rs", src.as_bytes()).is_empty(),
        "{} bytes of \\x-escaped hex passed",
        src.len()
    );
}

#[test]
fn rejects_data_smuggled_as_a_hex_byte_array() {
    // `xxd -i` style: 4096 bytes as hex literals.
    let lits: Vec<String> = synthetic(4096).map(|b| format!("0x{b:02x}")).collect();
    let src = format!("pub const DATA: [u8; 4096] = [{}];\n", lits.join(", "));
    assert!(
        !check("src/data.rs", src.as_bytes()).is_empty(),
        "{} bytes of hex array passed",
        src.len()
    );
    // A short constant table, like the 16-entry ones in the tree, stays legal.
    let table: Vec<String> = synthetic(16).map(|w| format!("0x{w:08x}_u32")).collect();
    let src = format!(
        "const T: [u32; 16] = [\n    {},\n];\n",
        table.join(",\n    ")
    );
    assert!(check("src/table.rs", src.as_bytes()).is_empty());
}
