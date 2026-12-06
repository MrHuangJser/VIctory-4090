//! Static enforcement of the workspace test-organization standard
//! (`docs/testing-layout.md`): `src/` stays 100% production code, and every
//! white-box unit test lives in `<crate>/tests/unit/` mirroring `src/`.
//!
//! Checked automatically by `cargo xtask policy` (pre-commit hook & CI).

/// Checks a single repository-relative forward-slash `path` and its UTF-8 `content`.
/// Enforces `<crate>/tests/unit/` purity and forbids `tests/unit/main.rs` (which
/// Cargo would auto-discover as a standalone integration test binary).
pub fn check(path: &str, content: &[u8]) -> Vec<String> {
    if path.ends_with("/tests/unit/main.rs") || path == "tests/unit/main.rs" {
        return vec![
            "tests/unit/main.rs is auto-discovered by Cargo as an integration binary: name it `tests/unit/app.rs` (docs/testing-layout.md)"
                .to_owned(),
        ];
    }
    let Some(rel_src) = src_subpath(path) else {
        return Vec::new();
    };
    let mut problems = Vec::new();

    // Rule 1: No test-named files or directories inside `src/`.
    let parts: Vec<&str> = rel_src.split('/').collect();
    if let Some((&file, dirs)) = parts.split_last() {
        if file == "tests.rs" || file.ends_with("_tests.rs") {
            problems.push(
                "test file inside src/: move white-box unit tests under <crate>/tests/unit/ (docs/testing-layout.md)"
                    .to_owned(),
            );
        }
        if dirs.iter().any(|&d| d == "tests" || d.ends_with("_tests")) {
            problems.push(
                "test directory inside src/: move white-box unit tests under <crate>/tests/unit/ (docs/testing-layout.md)"
                    .to_owned(),
            );
        }
    }

    if !rel_src.ends_with(".rs") {
        return problems;
    }
    let Ok(text) = std::str::from_utf8(content) else {
        return problems;
    };
    let code = strip_comments_and_strings(text);

    // Rule 2: No `#[test]` attributes anywhere in `src/`.
    if has_test_attr(&code) {
        problems.push(
            "inline #[test] inside src/: move unit tests under <crate>/tests/unit/ and link via `#[cfg(test)] #[path = \"...\"] mod tests;` (docs/testing-layout.md)"
                .to_owned(),
        );
    }

    // Rule 3 & 4: Check every pure-test `#[cfg(...)]` module item in `src/`.
    check_test_modules(&code, text, &mut problems);

    problems
}

/// Returns the path segment after `/src/` for workspace crate source trees.
fn src_subpath(path: &str) -> Option<&str> {
    if let Some(rest) = path.strip_prefix("xtask/src/") {
        return Some(rest);
    }
    for prefix in ["crates/", "apps/"] {
        if let Some(after) = path.strip_prefix(prefix)
            && let Some((_, rel)) = after.split_once("/src/")
        {
            return Some(rel);
        }
    }
    None
}

/// Replaces Rust comments (`//`, nested `/* ... */`) and string/char literals
/// with spaces so lexical scans only inspect real Rust tokens while preserving
/// byte offsets into `src`.
fn strip_comments_and_strings(src: &str) -> String {
    let bytes = src.as_bytes();
    let n = bytes.len();
    let mut out = vec![b' '; n];
    let mut i = 0;
    while i < n {
        let b = bytes[i];
        // Preserve newlines for readable line-oriented scanning.
        if b == b'\n' {
            out[i] = b'\n';
            i += 1;
            continue;
        }
        // Line comment
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'/' {
            i += 2;
            while i < n && bytes[i] != b'\n' {
                i += 1;
            }
            continue;
        }
        // Nested block comment
        if b == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
            let mut depth = 1usize;
            i += 2;
            while i < n && depth > 0 {
                if bytes[i] == b'\n' {
                    out[i] = b'\n';
                    i += 1;
                } else if bytes[i] == b'/' && i + 1 < n && bytes[i + 1] == b'*' {
                    depth += 1;
                    i += 2;
                } else if bytes[i] == b'*' && i + 1 < n && bytes[i + 1] == b'/' {
                    depth -= 1;
                    i += 2;
                } else {
                    i += 1;
                }
            }
            continue;
        }
        // Raw string: `r#"..."#`, `br#"..."#`, `cr#"..."#`
        if matches!(b, b'r' | b'b' | b'c') && (i == 0 || !is_ident_byte(bytes[i - 1])) {
            let mut j = i;
            if matches!(b, b'b' | b'c') && j + 1 < n && bytes[j + 1] == b'r' {
                j += 1;
            }
            if bytes[j] == b'r' {
                let mut k = j + 1;
                while k < n && bytes[k] == b'#' {
                    k += 1;
                }
                if k < n && bytes[k] == b'"' {
                    let hashes = k - (j + 1);
                    i = k + 1;
                    while i < n {
                        if bytes[i] == b'\n' {
                            out[i] = b'\n';
                            i += 1;
                        } else if bytes[i] == b'"'
                            && i + 1 + hashes <= n
                            && bytes[i + 1..i + 1 + hashes].iter().all(|&h| h == b'#')
                        {
                            i += 1 + hashes;
                            break;
                        } else {
                            i += 1;
                        }
                    }
                    continue;
                }
            }
        }
        // Normal / byte / C string literal
        if b == b'"'
            || (matches!(b, b'b' | b'c')
                && i + 1 < n
                && bytes[i + 1] == b'"'
                && (i == 0 || !is_ident_byte(bytes[i - 1])))
        {
            i = if b == b'"' { i + 1 } else { i + 2 };
            while i < n {
                if bytes[i] == b'\\' {
                    i = (i + 2).min(n);
                } else if bytes[i] == b'"' {
                    i += 1;
                    break;
                } else {
                    if bytes[i] == b'\n' {
                        out[i] = b'\n';
                    }
                    i += 1;
                }
            }
            continue;
        }
        // Char literal (distinguished from `'lifetime`)
        if b == b'\''
            || (b == b'b'
                && i + 1 < n
                && bytes[i + 1] == b'\''
                && (i == 0 || !is_ident_byte(bytes[i - 1])))
        {
            let start = if b == b'b' { i + 1 } else { i };
            if start + 2 < n && bytes[start + 1] == b'\\' {
                let mut k = start + 2;
                while k < n && bytes[k] != b'\'' && bytes[k] != b'\n' {
                    k += 1;
                }
                if k < n && bytes[k] == b'\'' {
                    i = k + 1;
                    continue;
                }
            } else if start + 2 < n && bytes[start + 2] == b'\'' && bytes[start + 1] != b'\n' {
                i = start + 3;
                continue;
            }
        }
        out[i] = b;
        i += 1;
    }
    // SAFETY: we only replaced ASCII comment/string bytes with ASCII spaces
    // (never splitting multi-byte UTF-8 sequences in identifiers/code).
    String::from_utf8(out).unwrap_or_default()
}

fn is_ident_byte(b: u8) -> bool {
    b.is_ascii_alphanumeric() || b == b'_'
}

fn has_test_attr(code: &str) -> bool {
    let bytes = code.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'#'
            && i + 1 < bytes.len()
            && bytes[i + 1] == b'['
            && let Some(close) = find_attr_end(bytes, i + 1)
        {
            let inner: String = code[i + 2..close].chars().filter(|c| !c.is_whitespace()).collect();
            if matches!(
                inner.as_str(),
                "test" | "core::prelude::v1::test" | "std::prelude::v1::test"
            ) {
                return true;
            }
            i = close + 1;
            continue;
        }
        i += 1;
    }
    false
}

fn find_attr_end(bytes: &[u8], open_bracket: usize) -> Option<usize> {
    let mut depth = 0usize;
    let mut i = open_bracket;
    while i < bytes.len() {
        match bytes[i] {
            b'[' => depth += 1,
            b']' => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// True when a `#[cfg(...)]` inner expression restricts compilation strictly to
/// `cfg(test)` (i.e. `test` or `all(... test ...)` without `any(... test ...)`).
fn is_pure_test_cfg_inner(inner: &str) -> bool {
    let compact: String = inner.chars().filter(|c| !c.is_whitespace()).collect();
    if compact == "test" {
        return true;
    }
    if compact.contains("any(") {
        // Conservative: treat `any(...test...)` as a shared prod/test item, not test-only.
        if let Some(at) = compact.find("any(")
            && let Some(end) = compact[at..].find(')')
            && has_word(&compact[at..at + end], "test")
        {
            return false;
        }
    }
    has_word(&compact, "test")
}

fn has_word(s: &str, word: &str) -> bool {
    let bytes = s.as_bytes();
    let wb = word.as_bytes();
    let mut i = 0;
    while i + wb.len() <= bytes.len() {
        if &bytes[i..i + wb.len()] == wb {
            let left_ok = i == 0 || !is_ident_byte(bytes[i - 1]);
            let right_ok = i + wb.len() == bytes.len() || !is_ident_byte(bytes[i + wb.len()]);
            if left_ok && right_ok {
                return true;
            }
        }
        i += 1;
    }
    false
}

fn check_test_modules(code: &str, original: &str, problems: &mut Vec<String>) {
    let bytes = code.as_bytes();
    let n = bytes.len();
    let mut i = 0;
    while i < n {
        // Look for an attribute block starting with `#[`
        if !(bytes[i] == b'#' && i + 1 < n && bytes[i + 1] == b'[') {
            i += 1;
            continue;
        }
        let block_start = i;
        let mut pure_test_cfg = false;
        let mut path_attr: Option<&str> = None;

        // Consume consecutive `#[...]` attributes.
        while i < n {
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i + 1 < n && bytes[i] == b'#' && bytes[i + 1] == b'[' {
                let Some(close) = find_attr_end(bytes, i + 1) else {
                    break;
                };
                let inner = code[i + 2..close].trim();
                if let Some(cfg_body) = inner.strip_prefix("cfg(").and_then(|s| s.strip_suffix(')'))
                    && is_pure_test_cfg_inner(cfg_body)
                {
                    pure_test_cfg = true;
                }
                if inner.starts_with("path") && inner.contains('=') {
                    // Read the original string literal from `original` using identical byte offsets.
                    let orig_inner = &original[i + 2..close];
                    if let Some(q1) = orig_inner.find('"')
                        && let Some(q2) = orig_inner[q1 + 1..].find('"')
                    {
                        path_attr = Some(&orig_inner[q1 + 1..q1 + 1 + q2]);
                    }
                }
                i = close + 1;
            } else {
                break;
            }
        }

        if !pure_test_cfg {
            if i == block_start {
                i += 1;
            }
            continue;
        }

        // Skip optional visibility (`pub`, `pub(crate)`, `pub(super)`, `pub(in ...)`)
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if code[i..].starts_with("pub") && (i + 3 == n || !is_ident_byte(bytes[i + 3])) {
            i += 3;
            while i < n && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < n && bytes[i] == b'(' {
                while i < n && bytes[i] != b')' {
                    i += 1;
                }
                if i < n {
                    i += 1;
                }
                while i < n && bytes[i].is_ascii_whitespace() {
                    i += 1;
                }
            }
        }

        // Check if this attribute block decorates `mod <ident>`
        if !(code[i..].starts_with("mod") && i + 3 < n && bytes[i + 3].is_ascii_whitespace()) {
            continue;
        }
        i += 3;
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let name_start = i;
        while i < n && is_ident_byte(bytes[i]) {
            i += 1;
        }
        let mod_name = &code[name_start..i];
        while i < n && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= n {
            break;
        }
        if bytes[i] == b'{' {
            problems.push(format!(
                "inline `#[cfg(test)] mod {mod_name} {{ ... }}` inside src/: move body under <crate>/tests/unit/ and link via `#[path = \"...\"]` (docs/testing-layout.md)"
            ));
        } else if bytes[i] == b';' {
            match path_attr {
                Some(p) if p.contains("tests/unit/") => {}
                Some(p) => problems.push(format!(
                    "test module `mod {mod_name}` points to `{p}` instead of `<crate>/tests/unit/...` (docs/testing-layout.md)"
                )),
                None => problems.push(format!(
                    "external test module `mod {mod_name};` inside src/ lacks `#[path = \"...tests/unit/...\"]` (docs/testing-layout.md)"
                )),
            }
        }
    }
}

#[cfg(test)]
#[path = "../tests/unit/test_layout.rs"]
mod tests;
