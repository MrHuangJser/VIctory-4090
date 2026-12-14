//! Editing a quality option is a read/modify/write of the title-specific
//! settings.ini, not a change to the global preset. Keep the original text as
//! a write guard: opening an external editor is not permission to lose edits.

use super::*;
use std::fs;

pub(super) struct Graphics {
    pub ini: IniFile,
    pub path: Option<PathBuf>,
    pub error: Option<String>,
    pub group: Option<Category>,
    pub query: String,
    pub filter: usize,
    pub only: bool,
    pub detail: Option<usize>,
    pub offset: usize,
    original: Option<String>,
    history: Vec<(IniFile, Option<String>)>,
}

fn read(path: &Path) -> Result<Option<String>> {
    victory_core::ensure_outside_repo(path)?;
    if !path.try_exists()? {
        return Ok(None);
    }
    ensure!(fs::metadata(path)?.len() <= 4 * 1024 * 1024, "INI exceeds 4 MiB");
    Ok(Some(fs::read_to_string(path).context("reading settings.ini")?))
}

pub(super) fn path_for(cfg: &LauncherConfig) -> Result<PathBuf> {
    let explicit = cfg
        .custom_env
        .iter()
        .rev()
        .find(|item| item.enabled && item.key.trim().eq_ignore_ascii_case("VICTORY_GFX_SETTINGS"));
    if let Some(item) = explicit.filter(|item| !item.value.trim().is_empty()) {
        let path = std::path::absolute(&item.value)?;
        victory_core::ensure_outside_repo(&path)?;
        return Ok(path);
    }
    let data = cfg.effective_data_dir()?;
    victory_core::ensure_outside_repo(&data)?;
    if let Some(dir) = Path::new(cfg.game_exe.trim()).parent()
        && let Ok(text) = fs::read_to_string(dir.join("MicrosoftGame.config"))
    {
        let title = victory_hle::runtime::Title::from_manifest(&text);
        if title.id != 0 {
            return Ok(data.join(format!("{:08X}", title.id)).join("settings.ini"));
        }
    }
    let mut found = None;
    if data.is_dir() {
        for entry in fs::read_dir(&data)? {
            let p = entry?.path();
            if p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.len() == 8 && n.bytes().all(|c| c.is_ascii_hexdigit()))
                && (p.join("settings.ini").is_file() || p.join("storage").is_dir())
            {
                ensure!(found.is_none(), "Multiple profiles: choose a game or set VICTORY_GFX_SETTINGS");
                found = Some(p.join("settings.ini"));
            }
        }
    }
    Ok(found.unwrap_or_else(|| data.join("00000000").join("settings.ini")))
}

impl Graphics {
    pub fn new(cfg: &LauncherConfig) -> Self {
        let mut this = Self {
            ini: IniFile::default_template(),
            path: None,
            error: None,
            group: Some(Category::Shadows),
            query: String::new(),
            filter: 0,
            only: false,
            detail: None,
            offset: 0,
            original: None,
            history: Vec::new(),
        };
        if let Err(error) = this.load(cfg) {
            this.error = Some(format!("{error:#}"));
        }
        this
    }

    fn load(&mut self, cfg: &LauncherConfig) -> Result<()> {
        let path = path_for(cfg)?;
        self.original = read(&path)?;
        if let Some(text) = &self.original {
            self.ini = IniFile::parse(text);
        }
        self.path = Some(path);
        Ok(())
    }

    pub fn matches(&self) -> Vec<usize> {
        let filter = if !self.query.trim().is_empty() {
            GfxFilter::All
        } else {
            self.group.map_or(GfxFilter::All, GfxFilter::Category)
        };
        let mut list = gfx_ui::filter_indices(filter, &self.query, &self.ini);
        list.retain(|&i| {
            let r = &SETTINGS[i];
            if self.only && gfx_ui::current_choice_index(r, &self.ini) == 0 {
                return false;
            }
            match self.filter {
                1 => r.when == ApplyWhen::Now,
                2 => r.when == ApplyWhen::Reset,
                3 => r.inverted,
                _ => true,
            }
        });
        list
    }

    pub fn reset_view(&mut self, group: Option<Category>) {
        self.group = group;
        self.query.clear();
        self.only = false;
        self.filter = 0;
        self.offset = 0;
        self.detail = None;
    }

    pub fn can_undo(&self) -> bool {
        !self.history.is_empty()
    }

    pub fn write(&mut self, next: IniFile) -> Result<()> {
        let path = self.path.as_deref().context("INI unavailable; check the data directory")?;
        ensure!(
            read(path)? == self.original,
            "settings.ini changed on disk. 请先重新读取 / Reload before editing"
        );
        let text = next.to_text();
        if self.original.as_deref() != Some(text.as_str()) {
            next.save(path)?;
            self.original = Some(text);
        }
        self.ini = next;
        Ok(())
    }

    pub fn commit(&mut self, next: IniFile) -> Result<()> {
        self.commit_with_preset(next, None)
    }

    pub fn commit_with_preset(&mut self, next: IniFile, previous: Option<String>) -> Result<()> {
        let old = self.ini.clone();
        self.write(next)?;
        if self.history.len() == 16 {
            self.history.remove(0);
        }
        self.history.push((old, previous));
        let last_page = (self.matches().len().saturating_sub(1) / 10) * 10;
        self.offset = self.offset.min(last_page);
        Ok(())
    }

    pub fn undo(&mut self) -> Result<Option<String>> {
        let (previous, preset) = self.history.last().context("Nothing to undo")?.clone();
        self.write(previous)?;
        self.history.pop();
        self.offset = 0;
        Ok(preset)
    }

    pub fn set(&mut self, idx: usize, value: usize) -> Result<()> {
        let def = &SETTINGS[idx];
        let raw = if value == 0 {
            "default"
        } else {
            def.choices.get(value - 1).context("invalid graphics choice")?.text
        };
        let mut next = self.ini.clone();
        next.set(def.key, raw, def.section);
        self.commit(next)
    }

    pub fn import(&self, file: &Path) -> Result<(IniFile, usize, usize, usize)> {
        let text = read(file)?.context("file not found")?;
        let source = IniFile::parse(&text);
        let mut next = self.ini.clone();
        let (imported, omitted, unknown) = next.import_from(&source);
        Ok((next, imported, omitted.len(), unknown.len() + source.stray_lines().count()))
    }

    pub fn value(&self, i: usize, preset: GfxPreset, lang: UiLanguage) -> String {
        let r = &SETTINGS[i];
        let value = gfx_ui::current_value_text(r, &self.ini);
        if value != "default" {
            return local_value(value, lang).to_owned();
        }
        let Some(tier) = victory_game::settings::preset_value_for(preset, r.key) else {
            return tr(lang, "默认", "Default").to_owned();
        };
        format!("{} · {}", tr(lang, "预设", "Auto"), local_value(tier, lang))
    }
}

pub(super) fn local_value(v: &str, l: UiLanguage) -> &str {
    match v {
        "low" => tr(l, "低", "Low"),
        "medium" => tr(l, "中", "Medium"),
        "high" => tr(l, "高", "High"),
        "ultra" => tr(l, "极致", "Ultra"),
        "off" => tr(l, "关闭", "Off"),
        "on" => tr(l, "开启", "On"),
        "custom" => tr(l, "自定义", "Custom"),
        _ => v,
    }
}

#[cfg(test)]
#[path = "../../tests/unit/launcher/graphics.rs"]
mod tests;
