//! Comment-preserving INI parser and writer for the title's hidden graphics
//! settings (`<data>/<TitleId>/settings.ini`).
//!
//! Compatible with Larp's `settings.ini` format: handles UTF-8 BOMs, `;` and
//! `#` comments (both full-line and inline), `[picture]` / `[untested]`
//! sections, and automatic canonicalisation of Larp's 21 legacy key aliases.

use std::path::Path;

use super::{ApplyWhen, GfxPreset, GfxSetting, IniSection, SETTINGS, canonical_key, find_setting};

/// One parsed `key = value` line from a settings INI file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IniEntry<'a> {
    pub line: usize,
    pub key: &'a str,
    pub value: &'a str,
}

/// Comment-preserving representation of `settings.ini`.
#[derive(Debug, Clone)]
pub struct IniFile {
    lines: Vec<String>,
}

fn parse_entry_line(line: &str) -> Option<(&str, &str)> {
    let trimmed = line.trim();
    if trimmed.is_empty() || trimmed.starts_with([';', '#', '[']) {
        return None;
    }
    let (key, value) = trimmed.split_once('=')?;
    let value = value.split([';', '#']).next().unwrap_or("");
    Some((key.trim(), value.trim()))
}

fn inline_comment(line: &str) -> Option<&str> {
    let (_, value) = line.split_once('=')?;
    let at = value.find([';', '#'])?;
    Some(value[at..].trim_end())
}

impl IniFile {
    /// Parses INI text, stripping any leading UTF-8 BOM and rewriting legacy
    /// Larp key aliases to their canonical names while preserving comments.
    pub fn parse(text: &str) -> Self {
        let lines = text
            .trim_start_matches('\u{FEFF}')
            .lines()
            .map(|line| {
                if let Some((raw_key, _)) = parse_entry_line(line) {
                    let canon = canonical_key(raw_key);
                    if canon != raw_key {
                        return line.replacen(raw_key, canon, 1);
                    }
                }
                line.to_owned()
            })
            .collect();
        Self { lines }
    }

    /// Generates a fully documented default `settings.ini` with every option
    /// set to `default` (leaving the title's stock values untouched).
    pub fn default_template() -> Self {
        Self::parse(&default_text())
    }

    /// Iterates over malformed non-empty, non-comment, non-section lines
    /// (1-based line numbers).
    pub fn stray_lines(&self) -> impl Iterator<Item = usize> + '_ {
        self.lines.iter().enumerate().filter_map(|(i, line)| {
            let t = line.trim();
            let valid_structural = t.is_empty()
                || t.starts_with([';', '#'])
                || (t.starts_with('[') && t.ends_with(']'));
            (!valid_structural && parse_entry_line(line).is_none()).then_some(i + 1)
        })
    }

    /// Iterates over all `key = value` entries in file order.
    pub fn entries(&self) -> impl Iterator<Item = IniEntry<'_>> {
        self.lines.iter().enumerate().filter_map(|(i, line)| {
            parse_entry_line(line).map(|(key, value)| IniEntry {
                line: i + 1,
                key,
                value,
            })
        })
    }

    /// Returns the last value written for `key` (resolving legacy aliases), or `None`.
    pub fn get(&self, key: &str) -> Option<&str> {
        let target = canonical_key(key);
        let mut found = None;
        for e in self.entries() {
            if canonical_key(e.key).eq_ignore_ascii_case(target) {
                found = Some(e.value);
            }
        }
        found
    }

    /// Updates `key = value` in place on the key's last occurrence (keeping any
    /// inline comment), or appends it to its section if missing.
    pub fn set(&mut self, key: &str, value: &str, section: IniSection) {
        let canon = canonical_key(key);
        let new_line = format!("{canon} = {value}");
        if let Some(i) = self
            .lines
            .iter()
            .rposition(|l| parse_entry_line(l).is_some_and(|(k, _)| canonical_key(k).eq_ignore_ascii_case(canon)))
        {
            self.lines[i] = match inline_comment(&self.lines[i]) {
                Some(comment) => format!("{new_line} {comment}"),
                None => new_line,
            };
            return;
        }
        let header = format!("[{}]", section.as_str());
        match self.lines.iter().position(|l| l.trim().eq_ignore_ascii_case(&header)) {
            Some(start) => {
                let end = self.lines[start + 1..]
                    .iter()
                    .position(|l| l.trim().starts_with('['))
                    .map_or(self.lines.len(), |n| start + 1 + n);
                let after = (start + 1..end)
                    .rev()
                    .find(|&idx| parse_entry_line(&self.lines[idx]).is_some())
                    .unwrap_or(start);
                self.lines.insert(after + 1, new_line);
            }
            None => {
                if !self.lines.is_empty() && !self.lines.last().is_some_and(String::is_empty) {
                    self.lines.push(String::new());
                }
                self.lines.push(header);
                self.lines.push(new_line);
            }
        }
    }

    /// Resets every known setting in this file to `default`.
    pub fn reset_all_to_default(&mut self) {
        for s in SETTINGS {
            self.set(s.key, "default", s.section);
        }
    }

    /// Applies `preset` to this file: resets all known fields to `default` and
    /// writes every override defined by `preset`.
    pub fn apply_preset(&mut self, preset: GfxPreset) {
        self.reset_all_to_default();
        for &(key, val) in preset.overrides() {
            if let Some((_, def)) = find_setting(key) {
                self.set(def.key, val, def.section);
            }
        }
    }

    /// Imports every recognised hidden graphics setting from `source` (such as
    /// a Larp `settings.ini` or `settings.log`) into this file, returning
    /// `(imported_count, ignored_launcher_keys, unknown_keys)`.
    pub fn import_from(&mut self, source: &IniFile) -> (usize, Vec<String>, Vec<String>) {
        let mut imported = 0usize;
        let mut launcher_ignored = Vec::new();
        let mut unknown = Vec::new();
        for e in source.entries() {
            if let Some((_, def)) = find_setting(e.key) {
                if def.parse_value(e.value).is_some() {
                    let normalized = if e.value.eq_ignore_ascii_case("default") {
                        "default"
                    } else if let Some(Some(idx)) = def.parse_value(e.value) {
                        def.choices[idx].text
                    } else {
                        "default"
                    };
                    self.set(def.key, normalized, def.section);
                    imported += 1;
                } else {
                    unknown.push(format!("{}={}", e.key, e.value));
                }
            } else if super::is_launcher_managed(e.key) {
                if !launcher_ignored.iter().any(|k: &String| k.eq_ignore_ascii_case(e.key)) {
                    launcher_ignored.push(e.key.to_owned());
                }
            } else if !unknown.iter().any(|k: &String| k.eq_ignore_ascii_case(e.key)) {
                unknown.push(e.key.to_owned());
            }
        }
        (imported, launcher_ignored, unknown)
    }

    /// Counts how many known settings in this file are set to a valid
    /// non-`default` value.
    pub fn non_default_count(&self) -> usize {
        let mut picks = vec![false; SETTINGS.len()];
        for e in self.entries() {
            if let Some((idx, def)) = find_setting(e.key)
                && let Some(parsed) = def.parse_value(e.value)
            {
                picks[idx] = parsed.is_some();
            }
        }
        picks.into_iter().filter(|&b| b).count()
    }

    /// Serialises the file with LF line endings.
    pub fn to_text(&self) -> String {
        let mut out = self.lines.join("\n");
        out.push('\n');
        out
    }

    /// Saves atomically to `path` after enforcing Rule #1 (`ensure_outside_repo`).
    pub fn save(&self, path: &Path) -> std::io::Result<()> {
        victory_core::ensure_outside_repo(path)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::PermissionDenied, e.to_string()))?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent)?;
        }
        let tmp = path.with_extension("ini.new");
        std::fs::write(&tmp, self.to_text())?;
        if let Err(err) = std::fs::rename(&tmp, path) {
            // Windows `MoveFile` may fail if destination exists on older filesystems; fall back to direct write.
            let _ = std::fs::remove_file(&tmp);
            std::fs::write(path, self.to_text()).map_err(|_| err)?;
        }
        Ok(())
    }
}

/// Formats the allowed choices of `setting` for comments and diagnostics.
pub fn format_values(setting: &GfxSetting) -> String {
    let ints: Vec<Option<i64>> = setting
        .choices
        .iter()
        .map(|c| c.text.parse::<i64>().ok().filter(|&n| n as f64 == c.value))
        .collect();
    let consecutive = ints.len() > 4
        && ints.iter().all(Option::is_some)
        && ints
            .windows(2)
            .all(|w| w[1].unwrap_or(0) == w[0].unwrap_or(0) + 1);
    if consecutive {
        return format!(
            "default, {} to {}",
            setting.choices[0].text,
            setting.choices[setting.choices.len() - 1].text
        );
    }
    let mut out = String::from("default");
    for c in setting.choices {
        out.push_str(", ");
        out.push_str(c.text);
    }
    out
}

/// Generates the full default `settings.ini` text with inline documentation.
pub fn default_text() -> String {
    let mut out = String::from(
        "; VIctory hidden engine graphics settings for this title.\n\
         ; Compatible with Larp's settings.ini format (both current and legacy key names work).\n\
         ;\n\
         ; `default` leaves the console build's stock value untouched.\n\
         ; Output resolution, FPS cap, DLSS, Frame Generation, and Ray Tracing mode remain\n\
         ; configured in the VIctory GUI Launcher (victory-launcher.toml) or CLI switches.\n\
         ; Press F6 in-game to hot-reload immediate (`Now`) changes from this file.\n\
         ; NOTE: `decoration_texture_shift`, `lens_flares_screen_res_div_exponent`, and\n\
         ; `small_cull_threshold` are INVERTED (0 = highest quality / Ultra).\n",
    );
    for section in [IniSection::Picture, IniSection::Untested] {
        out.push('\n');
        match section {
            IniSection::Picture => {
                out.push_str("; Verified renderer/picture settings.\n");
            }
            IniSection::Untested => {
                out.push_str(
                    "; Hidden engine quality & advanced graphics settings.\n\
                     ; Quality levels: low, medium, high, ultra.\n",
                );
            }
        }
        out.push_str(&format!("[{}]\n", section.as_str()));
        for s in SETTINGS.iter().filter(|s| s.section == section) {
            out.push('\n');
            out.push_str(&format!("; {}. {}\n", s.label, s.about));
            let when = match s.when {
                ApplyWhen::Now => "Takes effect at boot and on F6 hot-reload.",
                ApplyWhen::Reset => {
                    "Takes effect at boot (or on F6 hot-reload when VICTORY_GFX_LIVE_RESET=1)."
                }
            };
            out.push_str(&format!("; Values: {}. {when}\n", format_values(s)));
            out.push_str(&format!("{} = default\n", s.key));
        }
    }
    out
}
