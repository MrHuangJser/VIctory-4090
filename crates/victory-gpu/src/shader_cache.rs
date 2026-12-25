//! Translated shaders kept on disk (decision 0003): under the configured
//! cache folder, keyed by the container's content and by the translator
//! (the BLAKE3 of its sources) and its settings, so a changed translator
//! never serves an old translation. Entries go through
//! `victory-pipeline`'s content-addressed cache, which writes them
//! atomically; an entry that does not read back is translated again.
//!
//! The entry is our own encoding of [`HostShader`]: a field added to it
//! must be added to `encode` and `decode` too (entries of older builds
//! are ignored anyway).

use std::path::PathBuf;
use std::sync::{Condvar, Mutex, OnceLock};
use std::sync::atomic::{AtomicU64, Ordering};

use victory_pipeline::{Cache, CacheKey, Converter};
use victory_shader::emit::{HostShader, StaticSampler, UserData};
use victory_shader::resource::RootIndexedView;
use victory_shader::{HwStage, RootType};

static CACHE: OnceLock<Cache> = OnceLock::new();
static HITS: AtomicU64 = AtomicU64::new(0);
static MISSES: AtomicU64 = AtomicU64::new(0);

/// Keeps translated shaders in `dir` from now on.
pub fn use_shader_cache(dir: PathBuf) {
    #[cfg(windows)]
    crate::pipeline::samplers::use_folder(dir.with_file_name("pipelines"));
    match Cache::open(dir) {
        Ok(cache) => {
            let _ = CACHE.set(cache);
        }
        Err(e) => tracing::warn!(error = %e, "no shader cache"),
    }
}

/// Shaders found in the cache and translated since the start.
pub(crate) fn counts() -> (u64, u64) {
    (HITS.load(Ordering::Relaxed), MISSES.load(Ordering::Relaxed))
}

/// The switches that pick the form of a translation, by name and value in its
/// key. Without them there, a run with `VICTORY_WAVE_WIDE=0` was served the
/// translations an earlier run of the same executable had cached with the
/// switch unset. Runs with `VICTORY_LOOPS_WAVE=0`, `VICTORY_LDS_FIRST_INIT=0`
/// (the water light's tests, #739), `VICTORY_LDS_INIT_HOIST=0`,
/// `VICTORY_HDR_CLAMP=0`, `VICTORY_SAMPLED_MARKS=1` or `VICTORY_DEFRAG=0` still
/// were. The other switches the translator reads are in the key another way or
/// change no translation: the tests check each of them.
const KEYED: [&str; 70] = [
    "VICTORY_WAVE_WIDE",
    "VICTORY_WATER_VOLUME_PORTALS",
    "VICTORY_WAVE_DEEP_SKIPS",
    "VICTORY_WAVE_OWN_BITS",
    "VICTORY_WAVE_LOCAL",
    "VICTORY_LDS_WRITE_ONLY_OK",
    "VICTORY_LDS_LAST_RESORT",
    "VICTORY_WAVE_WIDE_FALLBACK",
    "VICTORY_WAVE_WIDE_FALLBACK_SKIP",
    "VICTORY_F16_NEAREST",
    "VICTORY_FILTER_3D",
    "VICTORY_HELPER_OWN",
    "VICTORY_FIRSTLANE_OWN",
    "VICTORY_FIRST_HALF",
    "VICTORY_STRICT_JOINS",
    "VICTORY_UNIFORM_LOADS",
    "VICTORY_MESH_OUTPUT_STRICT",
    "VICTORY_BVH_FENCES",
    "VICTORY_BVH_BOUNDS",
    "VICTORY_BVH_MISS",
    "VICTORY_MEMORY_NEAR",
    "VICTORY_MESH_LINK",
    "VICTORY_QUAD_DIVERGENT",
    "VICTORY_THREAD_TICKET",
    "VICTORY_LDS_LOOP_ATOMICS",
    "VICTORY_LDS_BOUNDS",
    "VICTORY_LDS_BOUNDS_EXEMPT",
    "VICTORY_LDS_MESH_FREE",
    "VICTORY_RAW_HIGH",
    "VICTORY_LOOPS_WAVE",
    "VICTORY_LDS_FIRST_INIT",
    "VICTORY_LDS_INIT_HOIST",
    "VICTORY_HDR_CLAMP",
    "VICTORY_SAMPLED_MARKS",
    "VICTORY_DEFRAG",
    "VICTORY_DEFRAG_TALLY",
    "VICTORY_SAFE_SINGLE_WAVE",
    "VICTORY_CODE_TABLE_AFTER",
    "VICTORY_WAVE_FOLDED",
    "VICTORY_WAVE_FOLDED_ONLY",
    "VICTORY_WAVE_FOLDED_SKIP",
    "VICTORY_FOLD_HEAVY_BARRIERS",
    "VICTORY_ZERO_LDS_HALF_MEETS",
    "VICTORY_ALL_RESOURCES_BOUND",
    "VICTORY_WAVE_PAIR",
    "VICTORY_WAVE_PAIR_NOT",
    "VICTORY_MINMAX_NONZERO",
    "VICTORY_MED3_CLAMP",
    "VICTORY_MESH_EARLY_STORES",
    "VICTORY_BOUNDED_ROOT_BYTES",
    "VICTORY_BUNDLE_TABLE_SRVS",
    "VICTORY_EARLY_DEPTH_RECOVER",
    "VICTORY_INTERP_HIGH_HALF",
    "VICTORY_JOINED_TABLES",
    "VICTORY_LIGHTING_GATES",
    "VICTORY_LOOP_LIGHTING_GATES",
    "VICTORY_MESH_EXACT",
    "VICTORY_PIXEL_WAVE_SKIP",
    "VICTORY_PROMOTE_BINDINGS",
    "VICTORY_PROMOTE_CBVS",
    "VICTORY_PROMOTE_SAMPLERS",
    "VICTORY_PROMOTE_SRVS",
    "VICTORY_PROMOTE_TABLE_SRVS",
    "VICTORY_PROMOTE_TABLE_UAVS",
    "VICTORY_ROOT_BUDGET_GUARD",
    "VICTORY_SINK_REMAT",
    "VICTORY_STAGE_WEIGHTS",
    "VICTORY_UNIFIED_ABI_PLANNER",
    "VICTORY_WAVE_FAST_SKIP",
    "VICTORY_WAVE_UNIFORM_OPT",
];

/// What identifies a translation beside its container: the translator
/// (the BLAKE3 of its sources, `build.rs`), the settings it runs with, and
/// what it was told of the host. Not our executable: a rebuild of anything
/// else used to translate every shader again.
fn build() -> [u8; 32] {
    // The view heap's null slot differs by host GPU: a translation cached
    // without the clamp must not be served (`host_settings` below).
    crate::descriptor::host::probe_view_limit();
    static FIXED: OnceLock<Vec<u8>> = OnceLock::new();
    let fixed = FIXED.get_or_init(|| {
        let limit = victory_shader::emit::loop_limit();
        if limit != victory_shader::emit::DEFAULT_LOOP_LIMIT {
            tracing::warn!(
                limit,
                "VICTORY_SHADER_LOOP_LIMIT: translated loops stop sooner"
            );
        }
        let mut bytes = env!("VICTORY_TRANSLATOR").as_bytes().to_vec();
        bytes.extend_from_slice(&limit.to_le_bytes());
        // Which group barriers wait is part of the translation too.
        bytes.push(victory_shader::emit::group_sync());
        // So are the switches that pick the form of a translation ([`KEYED`]).
        for name in KEYED {
            bytes.extend_from_slice(name.as_bytes());
            append_setting_value(&mut bytes, std::env::var_os(name).as_deref());
        }
        // `VICTORY_BVH_MISS` is in that list by its value, but whether rays
        // miss every node is that and the title's builder being off
        // (`victory_shader::emit::bvh_miss`). `victory play` sets the switch
        // always and the menu's RAY TRACING sets the builder: under one key
        // a run with the builder was served the translations of the runs
        // without it, and a run without it those of a run with. Keyed only
        // where the switch is set: the caches of runs without it are what
        // they were.
        if std::env::var_os("VICTORY_BVH_MISS").is_some_and(|v| v == "1") {
            bytes.extend_from_slice(if victory_shader::emit::bvh_miss() { b"rays miss every node\0".as_slice() } else { b"rays walk: the builder runs\0" });
        }
        // So is whether pixel programs keep the console's early depth test
        // (`VICTORY_EARLY_DEPTH=1`): only while it is on, so that the
        // translations cached without it are still served without it.
        if victory_shader::emit::early_depth() {
            tracing::info!(
                "VICTORY_EARLY_DEPTH=1: pixel programs whose console code tests depth before them get the host's early depth-stencil test"
            );
            bytes.extend_from_slice(b"VICTORY_EARLY_DEPTH=1");
            bytes.push(0);
        }
        // And the NaN scrub (`VICTORY_NAN_SCRUB`), keyed semantically so unset
        // (default on in production) and explicit `=1` share the same key.
        if victory_shader::emit::nan_scrub() {
            bytes.extend_from_slice(b"VICTORY_NAN_SCRUB=1");
            bytes.push(0);
        }
        // And sampled-slot marks (`VICTORY_SAMPLED_MARKS=1`): shaders translated
        // with root UAV `u251` (`SLOT_SAMPLED`) must never be served when the
        // switch is off, or `draw` leaves the root UAV unbound and the GPU faults.
        if victory_shader::emit::sampled_marks_on() {
            bytes.extend_from_slice(b"VICTORY_SAMPLED_MARKS=1");
            bytes.push(0);
        }
        // Convergent pixel quad-swizzle widening (`VICTORY_QUAD_HELPER`, default on;
        // `=0` disables): unset and explicit `=1` share the same key.
        if victory_shader::emit::quad_helper_on() {
            bytes.extend_from_slice(b"VICTORY_QUAD_HELPER=1");
            bytes.push(0);
        }
        // And which clean-up passes ran over the translated code.
        bytes.extend_from_slice(&victory_shader::emit::shader_opt().to_le_bytes());
        // Ray-tracing node tests answering no hit (`VICTORY_BVH_NO_HIT=1`,
        // opt-in; off by default and never active with `VICTORY_BVH_BUILDER=1`).
        // Keyed only when active so default full-traversal caches stay valid.
        if victory_shader::emit::bvh_no_hit() {
            bytes.extend_from_slice(b"VICTORY_BVH_NO_HIT=1\0");
        }
        // Hardware RT (`VICTORY_HW_RT=1`, dakisback2 ecc49d5b): the title's
        // structure walks lifted to `RayQuery`. Keyed only when on, so the
        // translations cached without it keep their key.
        if victory_shader::emit::hw_rt() {
            bytes.extend_from_slice(b"VICTORY_HW_RT=1\0");
        }
        // Renderer port 5 (`VICTORY_PORT_CBV=1`): constant buffers read as raw
        // bytes. Only when on, so the translations cached without it keep
        // their key.
        if victory_shader::emit::constants_raw() {
            bytes.extend_from_slice(b"VICTORY_PORT_CBV=1");
        }
        // Heap CBV-as-raw-SRV (`VICTORY_HEAP_CBV_RAW=1`, opt-in when
        // `raw_views() == 0`): keyed semantically so unset and explicit `=0`
        // share the default key and `=1` produces a distinct key.
        if victory_shader::emit::heap_cbv_raw() {
            bytes.extend_from_slice(b"VICTORY_HEAP_CBV_RAW=1\0");
        }
        // Branchless `tbuffer_load_format_*` (`VICTORY_TBUF_BRANCHLESS`,
        // default on in production when `raw_views() == 0`): keyed semantically
        // so unset and explicit `=1` share the default key and `=0` is distinct.
        if victory_shader::emit::tbuf_branchless() {
            bytes.extend_from_slice(b"VICTORY_TBUF_BRANCHLESS=1\0");
        }
        // Single-pass branchless `emitIndices` (`VICTORY_MESH_SINGLE_EMIT`,
        // default on in production): keyed semantically so unset and `=1`
        // share the default key and `=0` is distinct.
        if victory_shader::emit::mesh_single_emit() {
            bytes.extend_from_slice(b"VICTORY_MESH_SINGLE_EMIT=1\0");
        }
        // IR-block dominating-spine handle/stride cache
        // (`VICTORY_SPINE_HANDLE_CACHE`, default on in production): keyed
        // semantically so unset and `=1` share the default key and `=0` is distinct.
        if victory_shader::emit::spine_handle_cache() {
            bytes.extend_from_slice(b"VICTORY_SPINE_HANDLE_CACHE=1\0");
        }
        // PC-HLSL fast-float mode (`VICTORY_FAST_FLOAT`): keyed only when
        // non-zero so strict-IEEE default caches keep their key.
        let ff = victory_shader::emit::fast_float();
        if ff != 0 {
            tracing::info!(
                mask = format_args!("{ff:#x}"),
                "VICTORY_FAST_FLOAT: fast-float DXIL emission active"
            );
            bytes.extend_from_slice(b"VICTORY_FAST_FLOAT=");
            bytes.extend_from_slice(&ff.to_le_bytes());
            bytes.push(0);
        }
        bytes
    });
    let mut hash = blake3::Hasher::new();
    hash.update(fixed);
    for value in victory_shader::emit::host_settings() {
        hash.update(&value.to_le_bytes());
    }
    hash.update(&u32::from(victory_shader::emit::host_nvidia()).to_le_bytes());
    *hash.finalize().as_bytes()
}

/// Unset can select a built-in policy while an explicitly empty value opts out.
/// Encode presence separately. Environment values cannot contain a NUL.
fn append_setting_value(bytes: &mut Vec<u8>, value: Option<&std::ffi::OsStr>) {
    bytes.push(b'=');
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        bytes.extend_from_slice(value.as_encoded_bytes());
    }
    bytes.push(0);
}

/// What tells one set of translations from another ([`build`]).
pub(crate) fn translation() -> [u8; 32] {
    build()
}

/// Puts the translation of `container` into the cache before any title asks
/// for it (`victory shaders`): whether it was there already, or why it does
/// not translate. The host is opened first, as a run does: what the card
/// can do decides the form of some programs.
pub fn precompile(container: &[u8]) -> Result<bool, String> {
    let _ = crate::host::host();
    let misses = MISSES.load(Ordering::Relaxed);
    host_shader(container)?;
    // (Counts other threads' misses too: the caller only adds them up.)
    Ok(MISSES.load(Ordering::Relaxed) == misses)
}

/// Translations the pipeline workers run at once, when
/// `VICTORY_TRANSLATE_JOBS` is set: `n`, or `auto` for the host's
/// processors less the title's (an Xbox Series title has 7 cores, 14
/// threads), at least one. Unset, the workers translate as many as they
/// are. The title's own threads never wait here: a draw that asks for a
/// shader first translates it at once.
const TITLE_THREADS: usize = 14;

struct Turns {
    limit: usize,
    busy: Mutex<usize>,
    free: Condvar,
}

struct Turn<'a>(&'a Turns);

impl Turns {
    fn new(limit: usize) -> Self {
        Self { limit: limit.max(1), busy: Mutex::new(0), free: Condvar::new() }
    }

    fn take(&self) -> Turn<'_> {
        let mut busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
        while *busy >= self.limit {
            busy = self.free.wait(busy).unwrap_or_else(|e| e.into_inner());
        }
        *busy += 1;
        Turn(self)
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        *self.0.busy.lock().unwrap_or_else(|e| e.into_inner()) -= 1;
        self.0.free.notify_one();
    }
}

/// A turn to translate when this is a pipeline worker (`pipeline::make`)
/// and `VICTORY_TRANSLATE_JOBS` asks for a limit.
fn worker_turn() -> Option<Turn<'static>> {
    static TURNS: OnceLock<Option<Turns>> = OnceLock::new();
    if !std::thread::current().name().is_some_and(|n| n.starts_with("victory-pipelines-")) {
        return None;
    }
    let turns = TURNS.get_or_init(|| {
        let asked = std::env::var("VICTORY_TRANSLATE_JOBS").ok()?;
        let processors = std::thread::available_parallelism().map_or(2, |n| n.get());
        let limit = match asked.trim() {
            "auto" => processors.saturating_sub(TITLE_THREADS),
            n => n.parse().ok()?,
        };
        tracing::info!(limit = limit.max(1), "translations at once on the pipeline workers");
        Some(Turns::new(limit))
    });
    turns.as_ref().map(Turns::take)
}

/// The translation of a console shader container, from the cache when
/// there is one.
pub(crate) fn host_shader(container: &[u8]) -> Result<HostShader, String> {
    shader_variant(container, None)
}

pub(crate) enum MeshLink<'a> {
    Pixel { masked: bool },
    Mesh(Option<&'a [u8]>),
}

pub(crate) fn linked_shader(container: &[u8], link: MeshLink<'_>) -> Result<HostShader, String> {
    shader_variant(container, Some(link))
}

/// The translation of a pixel shader container for draws under the
/// console's sample mask (`victory_shader::emit::with_pixel_mask`), cached
/// apart from its plain one.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn host_shader_masked(container: &[u8]) -> Result<HostShader, String> {
    shader_variant_ex(container, None, true, false)
}

/// Translates `container` with promoted table bindings disabled
/// (`victory_shader::emit::with_promote_cbvs_disabled`), cached under its own
/// salted key so guarded shaders (e.g. `sun_tile_lean_compute_guard` or
/// `VICTORY_LEAN_SHADERS`) never collide with promoted translations.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn host_shader_unpromoted(container: &[u8]) -> Result<HostShader, String> {
    shader_variant_ex(container, None, false, true)
}

/// Returns the on-disk cache path and VSH5 key-binding hash for
/// `(container, masked, unpromoted)` when the shader cache is initialized,
/// allowing `Shader::dxil_bytes()` to reload DXIL after
/// `Shader::release_dxil()` with `blake3(key || body)` verification.
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn cached_path_and_key(
    container: &[u8],
    masked: bool,
    unpromoted: bool,
) -> Option<(std::path::PathBuf, [u8; 32])> {
    let cache = CACHE.get()?;
    let build_key = variant_key_ex(build(), None, masked, unpromoted);
    let input = [&build_key[..], container].concat();
    let converter = Translate {
        translate: |_: &[u8]| Err(String::new()),
        produced: Mutex::new(None),
    };
    let key = CacheKey::new(&converter, &input);
    let entry_key = *blake3::hash(&input).as_bytes();
    Some((cache.path_for(&key), entry_key))
}

/// Reads and verifies a previously cached VSH5 entry directly from its on-disk
/// cache path using `key` (`blake3(key || body)`), returning the DXIL bytes on
/// success (typically `<0.05 ms` from the OS file cache).
#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn read_cached_shader(path: &std::path::Path, key: &[u8; 32]) -> Option<Vec<u8>> {
    let bytes = std::fs::read(path).ok()?;
    let shader = decode(&bytes, key)?;
    HITS.fetch_add(1, Ordering::Relaxed);
    Some(shader.dxil)
}

fn shader_variant(container: &[u8], link: Option<MeshLink<'_>>) -> Result<HostShader, String> {
    shader_variant_ex(container, link, false, false)
}

fn variant_masked(link: Option<&MeshLink<'_>>, masked: bool) -> bool {
    masked || matches!(link, Some(MeshLink::Pixel { masked: true }))
}

#[cfg(test)]
fn variant_key(base: [u8; 32], link: Option<&MeshLink<'_>>, masked: bool) -> [u8; 32] {
    variant_key_ex(base, link, masked, false)
}

fn variant_key_ex(
    base: [u8; 32],
    link: Option<&MeshLink<'_>>,
    masked: bool,
    unpromoted: bool,
) -> [u8; 32] {
    let masked = variant_masked(link, masked);
    let mut key = base;
    if let Some(link) = link {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        match link {
            MeshLink::Pixel { .. } => {
                hasher.update(b"linked pixel");
            }
            MeshLink::Mesh(pixel) => {
                hasher.update(b"linked mesh");
                if let Some(pixel) = pixel {
                    hasher.update(pixel);
                }
            }
        }
        key = *hasher.finalize().as_bytes();
    }
    if masked {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        hasher.update(b"pixel-mask");
        key = *hasher.finalize().as_bytes();
    }
    if unpromoted {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&key);
        hasher.update(b"unpromoted");
        key = *hasher.finalize().as_bytes();
    }
    key
}

fn shader_variant_ex(
    container: &[u8],
    link: Option<MeshLink<'_>>,
    masked: bool,
    unpromoted: bool,
) -> Result<HostShader, String> {
    let masked = variant_masked(link.as_ref(), masked);
    use victory_shader::emit;
    // (The container's name as run logs give it, for the settings that name programs.)
    let translate = |c: &[u8]| {
        let _turn = worker_turn();
        let hash = blake3::hash(c).to_hex();
        let run = || match &link {
            None => emit::translate(c),
            Some(MeshLink::Pixel { .. }) => emit::link_pixel(c),
            Some(MeshLink::Mesh(pixel)) => emit::link_mesh(c, *pixel),
        };
        let run_masked = || if masked { emit::with_pixel_mask(run) } else { run() };
        emit::with_program(&hash[..16], || {
            let out = if unpromoted {
                emit::with_promote_cbvs_disabled(run_masked)
            } else {
                run_masked()
            };
            // (The programs still held to their header's LDS size, to find the face ones
            // missing from the exempt list.)
            #[cfg(feature = "diagnostics")]
            if emit::lds_clamped() > 0 {
                tracing::info!(
                    shader = %&hash[..16],
                    accesses = emit::lds_clamped(),
                    mesh = emit::lds_clamped_mesh(),
                    "LDS bounds kept"
                );
            }
            out
        })
        .map_err(|e| e.to_string())
    };
    let key = variant_key_ex(build(), link.as_ref(), masked, unpromoted);
    let shader = match CACHE.get() {
        Some(cache) => cached(cache, &key, container, translate),
        None => translate(container),
    }?;
    // Its static samplers into the list every process makes them from.
    #[cfg(windows)]
    crate::pipeline::samplers::know(&shader.static_samplers);
    Ok(shader)
}

/// The cache entry's converter: the build and the container in, the
/// encoded translation out, retaining the shader for the caller.
struct Translate<F> {
    translate: F,
    produced: Mutex<Option<HostShader>>,
}

impl<F: Fn(&[u8]) -> Result<HostShader, String> + Send + Sync> Converter for Translate<F> {
    fn id(&self) -> &'static str {
        "shader.dxil"
    }
    fn version(&self) -> u32 {
        // The build fingerprint in the input does the versioning.
        1
    }
    fn convert(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let shader = (self.translate)(&input[32..]).map_err(anyhow::Error::msg)?;
        let entry_key = *blake3::hash(input).as_bytes();
        let encoded = encode(&shader, &entry_key);
        *self.produced.lock().unwrap_or_else(|e| e.into_inner()) = Some(shader);
        Ok(encoded)
    }
}

fn cached(
    cache: &Cache,
    build: &[u8; 32],
    container: &[u8],
    translate: impl Fn(&[u8]) -> Result<HostShader, String> + Send + Sync,
) -> Result<HostShader, String> {
    let input = [&build[..], container].concat();
    let entry_key = *blake3::hash(&input).as_bytes();
    let mut converter = Translate {
        translate,
        produced: Mutex::new(None),
    };
    let key = CacheKey::new(&converter, &input);
    let path = cache.path_for(&key);
    if let Some(shader) = std::fs::read(&path)
        .ok()
        .and_then(|bytes| decode(&bytes, &entry_key))
    {
        if !victory_shader::emit::sampled_marks_on() && shader.root_uavs.contains(&victory_shader::emit::SLOT_SAMPLED) {
            tracing::debug!(
                path = %path.display(),
                "shader cache entry carries SLOT_SAMPLED while VICTORY_SAMPLED_MARKS=0; translating again"
            );
            let _ = std::fs::remove_file(&path);
        } else {
            HITS.fetch_add(1, Ordering::Relaxed);
            tracing::debug!(path = %path.display(), "shader from the cache");
            return Ok(shader);
        }
    }

    let published = cache.convert_and_store(&key, &converter, &input);
    if let Some(shader) = converter.produced.get_mut().unwrap_or_else(|e| e.into_inner()).take() {
        MISSES.fetch_add(1, Ordering::Relaxed);
        match published {
            Ok(()) => tracing::debug!(path = %path.display(), "shader translated and cached"),
            Err(error) => tracing::debug!(path = %path.display(), %error, "shader translated, cache write failed"),
        }
        return Ok(shader);
    }
    Err(format!("{:#}", published.expect_err("successful conversion retains its shader")))
}

const MAGIC: &[u8; 4] = b"VSH5";
const HEADER_LEN: usize = 36; // 4-byte MAGIC + 32-byte blake3(key || body)

fn entry_mac(key: &[u8; 32], body: &[u8]) -> [u8; 32] {
    let mut h = blake3::Hasher::new();
    h.update(key);
    h.update(body);
    *h.finalize().as_bytes()
}
const STAGES: [HwStage; 8] = [
    HwStage::Ls,
    HwStage::Hs,
    HwStage::Es,
    HwStage::Gs,
    HwStage::Vs,
    HwStage::Ps,
    HwStage::Ms,
    HwStage::Cs,
];

fn root_code(r: RootType) -> u32 {
    match r {
        RootType::Constants => 0,
        RootType::Descriptor => 1,
        RootType::Table => 2,
        RootType::ImmediateSampler => 3,
        RootType::ResourceHeap => 4,
        RootType::SamplerHeap => 5,
        RootType::Other(x) => 6 + x,
    }
}

fn root_type(code: u32) -> RootType {
    match code {
        0 => RootType::Constants,
        1 => RootType::Descriptor,
        2 => RootType::Table,
        3 => RootType::ImmediateSampler,
        4 => RootType::ResourceHeap,
        5 => RootType::SamplerHeap,
        x => RootType::Other(x - 6),
    }
}

/// Exact VSH5 serialized size: header (MAGIC + 32-byte key-bound MAC), fixed
/// words, byte payloads and records including all 8 promoted-binding fields.
fn encoded_len(s: &HostShader) -> usize {
    HEADER_LEN
        + 40
        + s.dxil.len()
        + 16 * s.user_data.len()
        + 16 * s.samplers.len()
        + 40 * s.static_samplers.len()
        + s.root_cbvs.len()
        + s.root_srvs.len()
        + s.root_uavs.len()
        + 20 * s.root_indexed_views.len()
        + 12 * s.tlas_srvs.len()
        + 32
        + 12 * s.promoted_cbvs.len()
        + 16 * s.promoted_srvs.len()
        + 16 * s.promoted_table_srvs.len()
        + 16 * s.promoted_samplers.len()
        + 16 * s.promoted_table_uavs.len()
}

/// Little-endian words and length-prefixed lists, bound to `key` via
/// `blake3(key || body)`.
fn encode(s: &HostShader, key: &[u8; 32]) -> Vec<u8> {
    // Allocate once; avoid growing and copying a potentially large DXIL
    // payload when its metadata is appended.
    let mut out = Vec::with_capacity(encoded_len(s));
    out.extend_from_slice(MAGIC);
    out.extend_from_slice(&[0u8; 32]);
    let word = |out: &mut Vec<u8>, v: u32| out.extend(v.to_le_bytes());
    let stage = STAGES.iter().position(|&x| x == s.stage).unwrap_or(0) as u32;
    word(&mut out, stage);
    word(&mut out, s.dxil.len() as u32);
    out.extend(&s.dxil);
    word(&mut out, s.user_data.len() as u32);
    for u in &s.user_data {
        for v in [u.index, u32::from(u.slot), root_code(u.root), u.dword] {
            word(&mut out, v);
        }
    }
    word(&mut out, s.samplers.len() as u32);
    for sampler in &s.samplers {
        for &v in sampler {
            word(&mut out, v);
        }
    }
    word(&mut out, s.static_samplers.len() as u32);
    for t in &s.static_samplers {
        let [u, v, w] = t.address;
        let words = [
            t.filter,
            u,
            v,
            w,
            t.mip_lod_bias.to_bits(),
            t.max_anisotropy,
            t.comparison,
            t.border,
            t.min_lod.to_bits(),
            t.max_lod.to_bits(),
        ];
        for v in words {
            word(&mut out, v);
        }
    }
    for slots in [&s.root_cbvs, &s.root_srvs, &s.root_uavs] {
        word(&mut out, slots.len() as u32);
        out.extend(slots);
    }
    word(&mut out, s.root_indexed_views.len() as u32);
    for view in &s.root_indexed_views {
        for value in [
            u32::from(view.table_slot),
            u32::from(view.constant_slot),
            view.constant_dword,
            view.byte_offset,
            u32::from(view.shift),
        ] {
            word(&mut out, value);
        }
    }
    // Hardware-RT TLAS bindings (`VICTORY_HW_RT=1`; none without it).
    word(&mut out, s.tlas_srvs.len() as u32);
    for &(tlas_slot, table_slot, dword) in &s.tlas_srvs {
        word(&mut out, u32::from(tlas_slot));
        word(&mut out, u32::from(table_slot));
        word(&mut out, dword);
    }
    // Promoted static table bindings (`VICTORY_PROMOTE_BINDINGS=1`).
    word(&mut out, s.promoted_cbvs.len() as u32);
    for &(b_reg, table_slot, entry_index) in &s.promoted_cbvs {
        word(&mut out, u32::from(b_reg));
        word(&mut out, u32::from(table_slot));
        word(&mut out, entry_index);
    }
    word(&mut out, s.promoted_srvs.len() as u32);
    for &(t_reg, table_slot, entry_index, max_bytes) in &s.promoted_srvs {
        word(&mut out, u32::from(t_reg));
        word(&mut out, u32::from(table_slot));
        word(&mut out, entry_index);
        word(&mut out, max_bytes);
    }
    word(&mut out, s.promoted_table_srvs.len() as u32);
    for &(t_reg, table_slot, entry_index, dxil_shape) in &s.promoted_table_srvs {
        word(&mut out, u32::from(t_reg));
        word(&mut out, u32::from(table_slot));
        word(&mut out, entry_index);
        word(&mut out, u32::from(dxil_shape));
    }
    word(&mut out, u32::from(s.promoted_bundle));
    word(&mut out, s.promoted_samplers.len() as u32);
    for &(first_s_reg, table_slot, first_entry, count) in &s.promoted_samplers {
        word(&mut out, u32::from(first_s_reg));
        word(&mut out, u32::from(table_slot));
        word(&mut out, first_entry);
        word(&mut out, u32::from(count));
    }
    word(&mut out, s.promoted_table_uavs.len() as u32);
    for &(u_reg, table_slot, entry_index, dxil_shape) in &s.promoted_table_uavs {
        word(&mut out, u32::from(u_reg));
        word(&mut out, u32::from(table_slot));
        word(&mut out, entry_index);
        word(&mut out, u32::from(dxil_shape));
    }
    word(&mut out, u32::from(s.raw_uav_shift_base));
    word(&mut out, u32::from(s.packed_shifts));
    let mac = entry_mac(key, &out[HEADER_LEN..]);
    out[4..HEADER_LEN].copy_from_slice(&mac);
    out
}

fn decode(bytes: &[u8], key: &[u8; 32]) -> Option<HostShader> {
    struct Reader<'a>(&'a [u8]);
    impl<'a> Reader<'a> {
        fn take(&mut self, n: usize) -> Option<&'a [u8]> {
            let (head, rest) = self.0.split_at_checked(n)?;
            self.0 = rest;
            Some(head)
        }
        fn word(&mut self) -> Option<u32> {
            Some(u32::from_le_bytes(self.take(4)?.try_into().ok()?))
        }
        // Reject impossible record counts before allocation or iteration.
        // Division avoids overflow even when a corrupt count is u32::MAX.
        fn count(&mut self, stride: usize) -> Option<usize> {
            let n = self.word()? as usize;
            (n <= self.0.len() / stride).then_some(n)
        }
        fn list(&mut self) -> Option<Vec<u8>> {
            let n = self.word()? as usize;
            Some(self.take(n)?.to_vec())
        }
    }
    if bytes.len() < HEADER_LEN || &bytes[..4] != MAGIC {
        return None;
    }
    let body = &bytes[HEADER_LEN..];
    if bytes[4..HEADER_LEN] != entry_mac(key, body) {
        return None;
    }
    let mut r = Reader(body);
    let stage = *STAGES.get(r.word()? as usize)?;
    let dxil = r.list()?;
    let n = r.count(16)?;
    let mut user_data = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        user_data.push(UserData {
            index: r.word()?,
            slot: u8::try_from(r.word()?).ok()?,
            root: root_type(r.word()?),
            dword: r.word()?,
        });
    }
    let n = r.count(16)?;
    let mut samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        samplers.push([r.word()?, r.word()?, r.word()?, r.word()?]);
    }
    let n = r.count(40)?;
    let mut static_samplers = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        static_samplers.push(StaticSampler {
            filter: r.word()?,
            address: [r.word()?, r.word()?, r.word()?],
            mip_lod_bias: f32::from_bits(r.word()?),
            max_anisotropy: r.word()?,
            comparison: r.word()?,
            border: r.word()?,
            min_lod: f32::from_bits(r.word()?),
            max_lod: f32::from_bits(r.word()?),
        });
    }
    let root_cbvs = r.list()?;
    let root_srvs = r.list()?;
    let root_uavs = r.list()?;
    let n = r.count(20)?;
    let mut root_indexed_views = Vec::with_capacity(n.min(256));
    for _ in 0..n {
        root_indexed_views.push(RootIndexedView {
            table_slot: u8::try_from(r.word()?).ok()?,
            constant_slot: u8::try_from(r.word()?).ok()?,
            constant_dword: r.word()?,
            byte_offset: r.word()?,
            shift: u8::try_from(r.word()?).ok().filter(|&s| s < 32)?,
        });
    }
    let n = r.count(12)?;
    let mut tlas_srvs = Vec::with_capacity(n.min(16));
    for _ in 0..n {
        tlas_srvs.push((u8::try_from(r.word()?).ok()?, u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let n = r.count(12)?;
    let mut promoted_cbvs = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        promoted_cbvs.push((u8::try_from(r.word()?).ok()?, u8::try_from(r.word()?).ok()?, r.word()?));
    }
    let n = r.count(16)?;
    let mut promoted_srvs = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        promoted_srvs.push((
            u8::try_from(r.word()?).ok()?,
            u8::try_from(r.word()?).ok()?,
            r.word()?,
            r.word()?,
        ));
    }
    let n = r.count(16)?;
    let mut promoted_table_srvs = Vec::with_capacity(n.min(64));
    for _ in 0..n {
        promoted_table_srvs.push((
            u8::try_from(r.word()?).ok()?,
            u8::try_from(r.word()?).ok()?,
            r.word()?,
            u8::try_from(r.word()?).ok()?,
        ));
    }
    let promoted_bundle = u8::try_from(r.word()?).ok()?;
    let n = r.count(16)?;
    let mut promoted_samplers = Vec::with_capacity(n.min(32));
    for _ in 0..n {
        promoted_samplers.push((
            u8::try_from(r.word()?).ok()?,
            u8::try_from(r.word()?).ok()?,
            r.word()?,
            u8::try_from(r.word()?).ok()?,
        ));
    }
    let n = r.count(16)?;
    let mut promoted_table_uavs = Vec::with_capacity(n.min(32));
    for _ in 0..n {
        promoted_table_uavs.push((
            u8::try_from(r.word()?).ok()?,
            u8::try_from(r.word()?).ok()?,
            r.word()?,
            u8::try_from(r.word()?).ok()?,
        ));
    }
    let raw_uav_shift_base = u8::try_from(r.word()?).ok()?;
    let packed_shifts = match r.word()? {
        0 => false,
        1 => true,
        _ => return None,
    };
    r.0.is_empty().then_some(HostShader {
        stage,
        dxil,
        user_data,
        samplers,
        static_samplers,
        root_cbvs,
        root_srvs,
        root_uavs,
        root_indexed_views,
        tlas_srvs,
        promoted_cbvs,
        promoted_srvs,
        promoted_table_srvs,
        promoted_bundle,
        promoted_samplers,
        promoted_table_uavs,
        raw_uav_shift_base,
        packed_shifts,
    })
}

#[cfg(test)]
#[path = "../tests/unit/shader_cache.rs"]
mod tests;
