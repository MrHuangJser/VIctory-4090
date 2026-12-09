//! Pure presentation, filtering, search, bilingual metadata (zh/en), and
//! batch-preset helpers for the Launcher's Tab 5 all-88 hidden graphics
//! settings browser and inspector.

use victory_core::launcher_config::UiLanguage;
use victory_game::settings::ini::IniFile;
use victory_game::settings::{
    ApplyWhen, Category, FieldKind, GfxPreset, GfxSetting, SETTINGS, legacy_alias_for,
    preset_value_for,
};

/// Filter mode for the 88-setting list in Tab 5.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(super) enum GfxFilter {
    #[default]
    All,
    ModifiedOnly,
    Category(Category),
}

/// Ordered list of all filter choices shown in the Tab 5 Category ComboBox.
pub(super) const FILTER_OPTIONS: [GfxFilter; 11] = [
    GfxFilter::All,
    GfxFilter::ModifiedOnly,
    GfxFilter::Category(Category::Shadows),
    GfxFilter::Category(Category::LightingGi),
    GfxFilter::Category(Category::RayTracing),
    GfxFilter::Category(Category::Volumetrics),
    GfxFilter::Category(Category::Water),
    GfxFilter::Category(Category::TexturesLod),
    GfxFilter::Category(Category::WorldDetail),
    GfxFilter::Category(Category::PostFxDisplay),
    GfxFilter::Category(Category::Experimental),
];

/// Display order rank of each category when viewing "All Categories (88)".
const fn category_rank(cat: Category) -> usize {
    match cat {
        Category::Shadows => 0,
        Category::LightingGi => 1,
        Category::RayTracing => 2,
        Category::Volumetrics => 3,
        Category::Water => 4,
        Category::TexturesLod => 5,
        Category::WorldDetail => 6,
        Category::PostFxDisplay => 7,
        Category::Experimental => 8,
    }
}

pub(super) const fn category_label(cat: Category, lang: UiLanguage) -> &'static str {
    if lang.is_en() {
        match cat {
            Category::Shadows => "Shadows",
            Category::LightingGi => "Lighting & GI",
            Category::RayTracing => "Ray Tracing & BVH",
            Category::Volumetrics => "Volumetrics",
            Category::Water => "Water & Reflections",
            Category::TexturesLod => "Textures & LOD Distance",
            Category::WorldDetail => "World, Foliage & Vehicles",
            Category::PostFxDisplay => "PostFX & Display",
            Category::Experimental => "Advanced / Experimental",
        }
    } else {
        match cat {
            Category::Shadows => "阴影与软阴影",
            Category::LightingGi => "光照与全局光照 (GI)",
            Category::RayTracing => "光线追踪与 BVH",
            Category::Volumetrics => "体积雾与体积光",
            Category::Water => "水体渲染与模拟",
            Category::TexturesLod => "贴图与 LOD 距离",
            Category::WorldDetail => "植被、毛发与世界细节",
            Category::PostFxDisplay => "后期、抗锯齿与显示",
            Category::Experimental => "高级 / 实验性选项",
        }
    }
}

/// Builds the localized ComboBox label for each [`FILTER_OPTIONS`] entry,
/// including live item counts.
pub(super) fn filter_option_label(filter: GfxFilter, ini: &IniFile, lang: UiLanguage) -> String {
    match filter {
        GfxFilter::All => {
            if lang.is_en() {
                format!("All Categories ({})", SETTINGS.len())
            } else {
                format!("全部分类 ({} 项)", SETTINGS.len())
            }
        }
        GfxFilter::ModifiedOnly => {
            let n = ini.non_default_count();
            if lang.is_en() {
                format!("Customized Only ({n})")
            } else {
                format!("仅显示已自定义 ({n} 项)")
            }
        }
        GfxFilter::Category(cat) => {
            let count = SETTINGS.iter().filter(|s| s.category == cat).count();
            let name = category_label(cat, lang);
            if lang.is_en() {
                format!("{name} ({count})")
            } else {
                format!("{name} ({count} 项)")
            }
        }
    }
}

/// Chinese display names and descriptions for all 88 entries in [`SETTINGS`].
pub(super) const GFX_ZH_META: &[(&str, &str, &str)] = &[
    // [picture]
    (
        "scaling_mode",
        "游戏原生渲染比例",
        "游戏自身时域超分的渲染分辨率比例；启用 DLSS / FSR 时由超分模式接管。",
    ),
    (
        "taa",
        "游戏原生时域抗锯齿 (TAA)",
        "游戏自带 TAA 开关与等级（0 关，1-2 开）。开启 DLSS 时保持 default 即可。",
    ),
    (
        "motion_blur",
        "动态模糊开关",
        "控制游戏镜头与物体的动态模糊效果（off 关闭，on 开启）。",
    ),
    (
        "motion_blur_limit",
        "动态模糊最大长度",
        "限制动态模糊拖影的最大像素长度（主机默认值约 16）。",
    ),
    (
        "motion_blur_scale",
        "动态模糊强度倍率",
        "动态模糊长度的缩放系数（主机默认值为 1）。",
    ),
    (
        "gamma",
        "画面 Gamma 校正",
        "输出画面伽马档位（实际伽马 = 值 × 0.0533 + 1.6；默认 15 约等于 2.4）。",
    ),
    (
        "sync_interval",
        "垂直同步间隔",
        "每帧等待的显示器刷新周期数（仅在游戏帧率上限为 0 时起作用）。",
    ),
    // [untested]
    (
        "desired_fps",
        "期望目标帧率",
        "游戏在帧率上限之外保留的辅助目标帧率字段（30 / 40 / 60）。",
    ),
    (
        "directional_shadow_quality",
        "太阳阴影质量",
        "方向光（太阳）级联阴影贴图的分辨率与过滤质量。",
    ),
    (
        "global_illumination_quality",
        "全局光照 (GI) 质量",
        "漫反射间接光与光线追踪全局光照（RTGI）的采样精度与质量（注意：ultra 档会导致海面反光发青绿及橱窗 2 帧黑闪，最高推荐 high）。",
    ),
    (
        "graphics_quality_preset",
        "引擎全局画质预设号",
        "游戏内部记录的全局画质预设索引（0-3）。",
    ),
    (
        "lighting_quality",
        "直接光照质量",
        "场景主光源与局部光照着色阶段的计算质量。",
    ),
    (
        "local_shadow_quality",
        "局部光源阴影质量",
        "路灯、车灯、室内点光源/聚光灯阴影图集分辨率与质量。",
    ),
    (
        "mirror_quality",
        "镜面反射质量",
        "后视镜及平面镜面反射渲染的精度与细节等级。",
    ),
    (
        "particle_quality",
        "粒子特效质量",
        "烟雾、火花、爆炸等粒子系统的着色与光照细节质量。",
    ),
    (
        "reflection_quality",
        "环境与光追反射质量",
        "表面光追反射与环境立方体贴图反射的分辨率和质量。",
    ),
    (
        "subsurface_scatter_quality",
        "次表面散射 (SSS) 质量",
        "角色皮肤、植被等半透明材质的次表面散射效果质量。",
    ),
    (
        "tessellation",
        "全局曲面细分质量",
        "基于 Mesh/Compute 管线的表面几何曲面细分精细度。",
    ),
    (
        "texture_quality",
        "全局贴图质量",
        "通用贴图质量等级（low / medium / high / ultra）。",
    ),
    (
        "volumetrics_quality",
        "体积雾与体积光质量",
        "大气雾效、云层及丁达尔光束的整体质量等级（Series X 原厂默认 custom=4，按分项控制）。",
    ),
    (
        "water_quality",
        "水体综合着色质量",
        "水面折射、焦散与综合着色的质量等级（Series X 原厂默认 custom=4，按分项控制）。",
    ),
    (
        "async_compute_enabled",
        "异步计算队列开关",
        "允许引擎向异步计算队列派发任务（可能影响提交同步，建议默认）。",
    ),
    (
        "alpha_transmission",
        "薄表面透光质量",
        "树叶、布料等薄材质的逆光透射光照质量。",
    ),
    (
        "bvh_quality",
        "光追 BVH 结构质量",
        "光线追踪加速结构（BLAS/TLAS）的几何精细度与构建范围。",
    ),
    (
        "damage_models_enabled",
        "载具与物体损伤变形",
        "控制车辆与场景物件的物理损伤形变模型开关。",
    ),
    (
        "decal_quality",
        "表面贴花质量",
        "弹孔、胎印、污渍等表面贴花的渲染质量与密度。",
    ),
    (
        "decoration_texture_shift",
        "装饰贴图降采样位移",
        "【反向参数】2 的幂次降分辨率位移：0 = 原生最高清 Ultra，3 = 1/8 分辨率！",
    ),
    (
        "deepsurface_quality",
        "可形变地表质量",
        "沙地、泥地、积雪等可留痕形变地表的细分与质量。",
    ),
    (
        "directional_screen_space_shadow_quality",
        "太阳屏幕空间接触阴影",
        "太阳光屏幕空间精细阴影（遇 N 卡块状太阳阴影可与 rt_directional_shadows=low 同设为 0）。",
    ),
    (
        "fur_display_quality",
        "毛皮渲染质量",
        "动物与衣物毛皮层/毛发的渲染精细度。",
    ),
    (
        "grass_lod",
        "草地与地面植被距离",
        "草地及近地植被渲染细节的距离缩放倍率（0.25 - 4）。",
    ),
    (
        "hair_gpu_memory_budget",
        "发丝 GPU 显存预算",
        "分配给发丝系统的 GPU 显存预算档位。",
    ),
    (
        "hair_simulation_quality",
        "发丝物理模拟质量",
        "角色头发动态物理模拟的迭代精度。",
    ),
    (
        "object_detail_distance",
        "物体几何细节距离",
        "场景建筑与道具模型 LOD 切换的距离缩放倍率（Larp 旧名：lod_scale）。",
    ),
    (
        "texture_distance_all",
        "贴图细节距离 · 全局",
        "全局贴图高清晰度 mip 保持距离倍率（Larp 旧名：tex_lod_scale_global）。",
    ),
    (
        "texture_distance_high_mat",
        "贴图距离 · 高精材质",
        "高细节材质贴图的清晰距离倍率（Larp 旧名：tex_lod_scale_mat_high）。",
    ),
    (
        "texture_distance_medium_mat",
        "贴图距离 · 中精材质",
        "中等细节材质贴图的清晰距离倍率（Larp 旧名：tex_lod_scale_mat_med）。",
    ),
    (
        "texture_distance_low_mat",
        "贴图距离 · 低精材质",
        "基础材质贴图的清晰距离倍率（Larp 旧名：tex_lod_scale_mat_low）。",
    ),
    (
        "texture_distance_buildings",
        "贴图距离 · 建筑物",
        "建筑物外立面贴图的清晰距离倍率（Larp 旧名：tex_lod_scale_buildings）。",
    ),
    (
        "texture_distance_objects",
        "贴图距离 · 场景道具",
        "街景物件与道具贴图的清晰距离倍率（Larp 旧名：tex_lod_scale_objects）。",
    ),
    (
        "texture_distance_hd_models",
        "贴图距离 · 高清模型 (HD)",
        "近景高清模型贴图的清晰距离倍率（Larp 旧名：tex_lod_scale_hd）。",
    ),
    (
        "texture_distance_lone_hd",
        "贴图距离 · 独立高清模型",
        "无父级 LOD 的独立高清模型贴图距离倍率（Larp 旧名：tex_lod_scale_orphan_hd）。",
    ),
    (
        "texture_distance_distant",
        "贴图距离 · 远景模型 (LOD)",
        "中远景 LOD 模型贴图的清晰距离倍率（Larp 旧名：tex_lod_scale_lod）。",
    ),
    (
        "texture_distance_far_1",
        "贴图距离 · 超远景 1 级",
        "SLOD1 远景地标贴图距离倍率（Larp 旧名：tex_lod_scale_slod1）。",
    ),
    (
        "texture_distance_far_2",
        "贴图距离 · 超远景 2 级",
        "SLOD2 远景地标贴图距离倍率（Larp 旧名：tex_lod_scale_slod2）。",
    ),
    (
        "texture_distance_far_3",
        "贴图距离 · 超远景 3 级",
        "SLOD3 远景地标贴图距离倍率（Larp 旧名：tex_lod_scale_slod3）。",
    ),
    (
        "texture_distance_far_4",
        "贴图距离 · 超远景 4 级",
        "SLOD4 最远视距贴图距离倍率（Larp 旧名：tex_lod_scale_slod4）。",
    ),
    (
        "small_cull_threshold",
        "小物体剔除阈值",
        "【反向参数】小于该屏幕尺寸的细小物体将被剔除：0 = 全部绘制 Ultra，4 = 激进剔除！",
    ),
    (
        "texture_upgrades_a_frame",
        "每帧贴图流式升级上限",
        "流式加载器每帧最多升级高清 mip 的贴图数量（Larp 旧名：max_tex_upgrades_per_frame）。",
    ),
    (
        "texture_streaming_quality",
        "贴图流式加载质量",
        "贴图流式系统的整体带宽与清晰度档位。",
    ),
    (
        "lens_flares_screen_res_div_exponent",
        "镜头光晕降分辨率指数",
        "【反向参数】屏幕分辨率除以 2^n：0 = 全分辨率 Ultra，4 = 1/16 分辨率！",
    ),
    (
        "people_texture_limit",
        "人物角色贴图上限",
        "行人/NPC 角色本体贴图最高质量上限（Larp 旧名：ped_max_texture_quality）。",
    ),
    (
        "people_props_texture_limit",
        "人物配饰贴图上限",
        "人物帽子、眼镜、饰品等配饰贴图上限（Larp 旧名：ped_prop_max_texture_quality）。",
    ),
    (
        "pom_quality",
        "视差遮挡贴图 (POM) 质量",
        "砖墙、路面等凹凸表面视差遮挡贴图的步进精度。",
    ),
    (
        "rt_directional_shadows",
        "光追太阳阴影质量",
        "硬件/软件光线追踪方向光太阳阴影的质量等级。",
    ),
    (
        "rt_local_shadows",
        "光追局部光阴影质量",
        "光线追踪局部光源（街灯/车灯等）阴影的质量等级。",
    ),
    (
        "rt_lod_light_shadows",
        "光追远景光源阴影",
        "开启或关闭远景 LOD 光源的光线追踪阴影。",
    ),
    (
        "rt_dynamic_shadows",
        "光追动态物体阴影",
        "开启或关闭移动中动态物体的光线追踪阴影。",
    ),
    (
        "shadow_alpha_shadow_quality",
        "半透明/镂空阴影质量",
        "铁丝网、树叶等 Alpha 镂空表面的投射阴影质量。",
    ),
    (
        "shadow_alpha_tinted_shadows",
        "彩色透光阴影开关",
        "开启或关闭穿过彩色玻璃等半透明材质的染色阴影。",
    ),
    (
        "shadow_grass_shadows",
        "草地阴影质量",
        "地面草丛投射与接收阴影的精细度。",
    ),
    (
        "shadow_long_shadows",
        "黄昏/清晨长阴影",
        "在太阳低角度时段启用超长投影效果。",
    ),
    (
        "shadow_particle_shadows",
        "粒子阴影开关",
        "允许烟雾等粒子特效投射或接收场景阴影。",
    ),
    (
        "shadow_soft_shadows",
        "柔和阴影过滤质量",
        "控制阴影边缘半影柔化滤波的质量（影响 RT 预算）。",
    ),
    (
        "sharpen_intensity",
        "高级锐化强度",
        "高级图形块内的二次画面锐化强度参数（0 - 2）。",
    ),
    (
        "ssro_sample_count",
        "屏幕空间反射/遮蔽采样数",
        "SSRO（屏幕空间反射与环境光遮蔽）的每像素采样次数（1 / 2 / 4 / 8）。",
    ),
    (
        "transfer_queues_enabled",
        "专用传输队列开关",
        "允许游戏使用独立 Copy/Transfer 队列搬运资源（建议保持默认）。",
    ),
    (
        "tree_quality",
        "树木植被质量",
        "树木枝叶与几何模型的细节质量等级。",
    ),
    (
        "tree_tessellation_enabled",
        "树木曲面细分开关",
        "开启树干与树枝的动态曲面细分效果。",
    ),
    (
        "imposter_quality",
        "远景公告板 (Imposter) 质量",
        "超远距离树木与建筑平面替身贴图的质量等级。",
    ),
    (
        "vehicle_lod_bias",
        "载具细节偏移 (LOD Bias)",
        "车辆模型细节切换距离偏移（-1 更省性能，+1 更远保持高精度）。",
    ),
    (
        "vehicle_texture_limit",
        "载具贴图最高质量上限",
        "车辆车身与内饰贴图的最高清晰度上限（Larp 旧名：vehicle_max_texture_quality）。",
    ),
    (
        "vehicle_hd_count",
        "同时高精度载具数量",
        "场景中允许同时保持最高几何细节的车辆数量上限（0 - 8）。",
    ),
    (
        "volumetrics_lighting_quality",
        "体积光照散射质量",
        "体积雾三维散射光照网格的分辨率与精度。",
    ),
    (
        "volumetrics_raymarch_resolution_unclamped",
        "体积全分辨率步进",
        "解除体积光线步进分辨率上限（⚠ 警告：与 Ultra 组合开启会触发全屏巨型几何体拉伸与角色发黑异常，建议保持关闭）。",
    ),
    (
        "water_lighting_quality",
        "水体光照质量",
        "水面折射、散射与水下光衰减的着色质量。",
    ),
    (
        "water_reflection_res_x",
        "水体平面反射宽度",
        "水面反射渲染目标的水平像素宽度（256 - 2048）。",
    ),
    (
        "water_reflection_res_y",
        "水体平面反射高度",
        "水面反射渲染目标的垂直像素高度（128 - 1024）。",
    ),
    (
        "water_reflection_ssr",
        "水体屏幕空间反射 (SSR)",
        "在水面开启屏幕空间精细反射效果。",
    ),
    (
        "water_simulation_quality",
        "水体流体模拟质量",
        "浅水与交互涟漪流体网格的模拟质量。",
    ),
    (
        "water_surface_wave_sim_quality",
        "海面波浪模拟质量",
        "大面积水域与海洋表面波浪模拟的精细度。",
    ),
    (
        "water_tessellation_quality",
        "水面曲面细分质量",
        "水面几何波浪的网格细分精度。",
    ),
    (
        "weapon_texture_limit",
        "武器贴图最高质量上限",
        "枪械与武器模型贴图的最高质量上限（Larp 旧名：weapon_max_texture_quality）。",
    ),
    (
        "world_height_shadow_quality",
        "大世界高度图阴影质量",
        "远景地形与大尺度建筑高度图阴影的精度等级（0 - 3）。",
    ),
    (
        "map_msaa",
        "地图多重采样抗锯齿 (MSAA)",
        "【实验性】为暂停大地图/雷达启用 MSAA（宿主机部分合成路径假定单采样，建议默认）。",
    ),
    (
        "vrs_enabled",
        "可变速率着色 (VRS)",
        "游戏侧 VRS 开关（⚠ 警告：虽宿主机 VRS 为 stub，但游戏侧开启会触发多帧树木剔除消失闪烁，请保持默认关闭）。",
    ),
    (
        "timecycle_quality",
        "昼夜天色系统质量",
        "时间循环（Timecycle）大气与色调插值的计算质量。",
    ),
    (
        "texture_level_bias",
        "手动贴图 Mip 偏移",
        "手动调节贴图锐度（负值更锐利如 -0.5，正值更柔和；Larp 旧名：manual_mip_bias）。",
    ),
];

pub(super) fn setting_zh_meta(key: &str) -> Option<(&'static str, &'static str)> {
    GFX_ZH_META
        .iter()
        .find(|(k, _, _)| k.eq_ignore_ascii_case(key))
        .map(|&(_, label, about)| (label, about))
}

pub(super) fn setting_label(def: &GfxSetting, lang: UiLanguage) -> &'static str {
    if lang.is_en() {
        def.label
    } else {
        setting_zh_meta(def.key).map_or(def.label, |(l, _)| l)
    }
}

pub(super) fn setting_about(def: &GfxSetting, lang: UiLanguage) -> &'static str {
    if lang.is_en() {
        def.about
    } else {
        setting_zh_meta(def.key).map_or(def.about, |(_, a)| a)
    }
}

/// Returns the current choice index in `[0..=def.choices.len()]` (`0` = `default`).
pub(super) fn current_choice_index(def: &GfxSetting, ini: &IniFile) -> usize {
    let Some(raw) = ini.get(def.key) else {
        return 0;
    };
    match def.parse_value(raw) {
        Some(Some(idx)) => idx + 1,
        _ => 0,
    }
}

/// Returns the current value text (`"default"` or canonical choice text).
pub(super) fn current_value_text(def: &GfxSetting, ini: &IniFile) -> &'static str {
    let idx = current_choice_index(def, ini);
    if idx == 0 {
        "default"
    } else {
        def.choices.get(idx - 1).map_or("default", |c| c.text)
    }
}

/// Filters all 88 [`SETTINGS`] by category/modified filter and case-insensitive
/// search query (matching canonical key, legacy Larp alias, zh/en label, and
/// zh/en description), grouped in [`Category::ALL`] display order.
pub(super) fn filter_indices(
    filter: GfxFilter,
    query: &str,
    ini: &IniFile,
) -> Vec<usize> {
    let q = query.trim().to_ascii_lowercase();
    let mut out: Vec<usize> = SETTINGS
        .iter()
        .enumerate()
        .filter(|(_, def)| match filter {
            GfxFilter::All => true,
            GfxFilter::ModifiedOnly => current_choice_index(def, ini) > 0,
            GfxFilter::Category(cat) => def.category == cat,
        })
        .filter(|(_, def)| {
            if q.is_empty() {
                return true;
            }
            if def.key.to_ascii_lowercase().contains(&q)
                || def.label.to_ascii_lowercase().contains(&q)
                || def.about.to_ascii_lowercase().contains(&q)
            {
                return true;
            }
            if let Some(alias) = legacy_alias_for(def.key)
                && alias.to_ascii_lowercase().contains(&q)
            {
                return true;
            }
            if let Some((zh_l, zh_a)) = setting_zh_meta(def.key)
                && (zh_l.to_lowercase().contains(&q) || zh_a.to_lowercase().contains(&q))
            {
                return true;
            }
            false
        })
        .map(|(i, _)| i)
        .collect();
    out.sort_by_key(|&i| (category_rank(SETTINGS[i].category), i));
    out
}

/// Formats one row of the 88-setting ListBox with modified bullet, display
/// label, current value, and key name.
pub(super) fn format_list_row(idx: usize, ini: &IniFile, lang: UiLanguage) -> String {
    let def = &SETTINGS[idx];
    let val = current_value_text(def, ini);
    let modified = val != "default";
    let bullet = if modified { "●" } else { "○" };
    let inv = if def.inverted { "!" } else { "" };
    let label = setting_label(def, lang);
    format!("{bullet} {label}  =  {val}{inv}   [{}]", def.key)
}

/// Formats technical metadata (canonical key, optional Larp legacy alias, block
/// offset, and field type) for the right-hand Inspector card.
pub(super) fn format_meta_line(def: &GfxSetting) -> String {
    let kind_s = match def.kind {
        FieldKind::Bool => "Bool",
        FieldKind::U32 => "U32",
        FieldKind::I32 => "I32",
        FieldKind::F32 => "F32",
    };
    match legacy_alias_for(def.key) {
        Some(old) => format!(
            "{}  (+{:#x} {kind_s})\r\nLarp alias: {old}",
            def.key, def.offset
        ),
        None => format!("{}  (+{:#x} {kind_s})", def.key, def.offset),
    }
}

/// Formats the category, apply timing (`Now`/`Reset`), and inverted-semantics
/// badge for the right-hand Inspector card.
pub(super) fn format_timing_line(def: &GfxSetting, lang: UiLanguage) -> String {
    let cat = category_label(def.category, lang);
    let timing = match (def.when, lang.is_en()) {
        (ApplyWhen::Now, true) => "Boot + F6 Live (Now)",
        (ApplyWhen::Now, false) => "启动生效 + F6 实时热重载",
        (ApplyWhen::Reset, true) => "Boot / Restart (Reset)",
        (ApplyWhen::Reset, false) => "启动生效（Reset，热重载需实验开关）",
    };
    let mut out = if lang.is_en() {
        format!("Category: {cat}\r\nApply: {timing}")
    } else {
        format!("分类：{cat}\r\n生效：{timing}")
    };
    if def.inverted {
        if lang.is_en() {
            out.push_str("\r\n⚠ INVERTED: 0 = highest quality (Ultra)!");
        } else {
            out.push_str("\r\n⚠ 反向参数：0 才是最高画质 Ultra！");
        }
    }
    out
}

/// Builds the ComboBox choice list (`default` + every allowed value) for `def`.
pub(super) fn choice_labels(def: &GfxSetting, lang: UiLanguage) -> Vec<String> {
    let mut out = Vec::with_capacity(def.choices.len() + 1);
    out.push(if lang.is_en() {
        "default (stock title value)".to_owned()
    } else {
        "default（原生主机默认）".to_owned()
    });
    for ch in def.choices {
        if def.inverted && ch.text == "0" {
            out.push(if lang.is_en() {
                "0 (Highest / Ultra)".to_owned()
            } else {
                "0（最高画质 Ultra）".to_owned()
            });
        } else {
            out.push(ch.text.to_owned());
        }
    }
    out
}

/// Batch-applies `preset` ONLY to the setting indices currently visible in the
/// filtered list (e.g. a single category or search result). Uses curated
/// inverted-safe preset tables so inverted fields never get max numbers.
/// Returns the number of settings written.
pub(super) fn apply_preset_to_indices(
    ini: &mut IniFile,
    indices: &[usize],
    preset: GfxPreset,
) -> usize {
    let mut count = 0usize;
    for &idx in indices {
        let Some(def) = SETTINGS.get(idx) else {
            continue;
        };
        match preset {
            GfxPreset::Default => {
                ini.set(def.key, "default", def.section);
                count += 1;
            }
            _ => {
                if let Some(val) = preset_value_for(preset, def.key) {
                    ini.set(def.key, val, def.section);
                    count += 1;
                }
            }
        }
    }
    count
}
