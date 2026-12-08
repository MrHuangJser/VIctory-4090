//! Everything specific to the title: its container formats, build
//! identities, and the hooks we place in its code (located by per-build
//! offsets or byte-pattern signatures). What may and may not be stored here
//! is defined in docs/asset-policy.md.

pub mod prompts;
pub mod settings;
pub mod sgd5;

/// A specific build of the title executable we know how to run.
#[derive(Debug, Clone, Copy)]
pub struct KnownBuild {
    /// Our own label, e.g. "1.0.0 retail".
    pub label: &'static str,
    /// BLAKE3 of the original executable, hex.
    pub blake3: &'static str,
    /// Changes to its code made before it is mapped.
    pub patches: &'static [CodePatch],
    /// The RPF9 archive the title opens first during its start, beside the executable.
    pub startup_archive: &'static str,
    /// The archives beside the executable, by name.
    pub archives: &'static [&'static str],
    /// Files of the package the title cannot start without, checked before
    /// it runs.
    pub required_files: &'static [RequiredFile],
    /// Checked offsets for the keyboard prompt hook.
    pub key_prompts: prompts::HookOffsets,
    /// Checked offsets for demand-committing the title's write-combined heap.
    pub wc_heap: Option<WcHeapHooks>,
    /// Checked offsets for the title's settings manager (`victory_game::settings`).
    pub settings: Option<SettingsManagerHooks>,
}

/// A title function entry verified before detouring.
#[derive(Debug, Clone, Copy)]
pub struct HookFunction {
    pub rva: usize,
    pub entry: &'static [u8],
    pub rip_relative: &'static [usize],
}

/// Exact retail-build hooks for the title's write-combined heap allocator
/// (`xmem_extheap_alloc_vfn` / `xmem_extheap_free_vfn`), enabling safe demand
/// `MEM_COMMIT` on allocation and `MEM_DECOMMIT` on free (`victory_gpu::wcdemand`).
#[derive(Debug, Clone, Copy)]
pub struct WcHeapHooks {
    /// RVA of `g_mem_wc_heap_allocator`.
    pub allocator: usize,
    /// `xmem_extheap_alloc_vfn(allocator, size, align) -> address`.
    pub alloc: HookFunction,
    /// `xmem_extheap_free_vfn(allocator, address)`.
    pub free: HookFunction,
}

/// Exact retail-build hooks for the title's settings manager
/// (`frame_settings_mgr_apply`, `frame_settings_mgr_needs_update`, and
/// `frame_settings_mgr_update`), allowing hidden console graphics settings in
/// the `0x6F8`-byte settings block to be overridden at boot and hot-reloaded
/// at runtime (`victory_game::settings`).
#[derive(Debug, Clone, Copy)]
pub struct SettingsManagerHooks {
    /// `frame_settings_mgr_apply(manager, settings, flag)`: copies a `0x6F8`-byte
    /// settings block over the manager's current block and applies it. Every
    /// settings commit (boot preset, pending, restart-pending) passes here.
    pub apply: HookFunction,
    /// `frame_settings_mgr_update(manager)` (vtable +0x18): commits a pending
    /// block when its flag is set. Used for diagnostics telemetry.
    pub update: HookFunction,
    /// `frame_settings_mgr_needs_update(manager) -> bool` (vtable +0x20):
    /// polled every frame by the title's job graph before scheduling an update.
    pub needs_update: HookFunction,
    /// Offset of the active `0x6F8`-byte settings block inside the manager.
    pub current_at: usize,
    /// Offset of the 1-byte pending-update flag inside the manager.
    pub pending_flag_at: usize,
    /// Offset of the 1-byte restart-pending flag inside the manager.
    pub restart_flag_at: usize,
    /// Vtable byte offset of `frame_settings_mgr_set(manager, block) -> bool`.
    pub set_slot: usize,
}

/// A file of the package that the build needs, relative to its folder
/// (`/`-separated), with its size in a copy that runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RequiredFile {
    pub path: &'static str,
    pub size: u64,
    /// What the title does without it, as told to the player.
    pub without: &'static str,
}

/// A change to title code: at `rva`, the bytes `expect` (a short signature
/// checked before anything is written) become `write`, our own code.
#[derive(Debug, Clone, Copy)]
pub struct CodePatch {
    /// Our name for it, as logged.
    pub name: &'static str,
    pub rva: u32,
    pub expect: &'static [u8],
    pub write: &'static [u8],
}

/// `mov eax, 6; ret`: the upscaler a Series X uses.
const UPSCALER_6: &[u8] = &[0xb8, 0x06, 0x00, 0x00, 0x00, 0xc3];

/// Builds we support.
pub const KNOWN_BUILDS: &[KnownBuild] = &[KnownBuild {
    label: "Xbox Series master",
    blake3: "b99f876b74d4a77f03af5f878223b27bd647b5c35a79d5decd9f716504239e93",
    // The title picks its upscaler by console: on a Series S with the
    // FidelityFX upscaler's capability, FSR 4 (type 7), else its own
    // (type 6, as on a Series X). Both functions that make the choice
    // return 6, so a Series S runs its own render profile with its own
    // upscaler. (From fxceless/victory-fork#798, where FSR 4's frames were
    // black with `--console series-s`.) On this tree FSR 4 runs, through
    // the translator, and costs: in the prologue's cell (RTX 3090 Ti,
    // 4,300 to 4,700 draws a frame) a median of 28.5 frames a second with
    // it against 30.9 without, 88 against 38 MB a frame of title memory
    // copied for the card and 21.6 against 0.8 MB a frame copied back.
    // Not applied when the title's FidelityFX path is asked for (DLSS,
    // frame generation, `VICTORY_FSR_PATH`: `victory run` says so).
    patches: &[
        CodePatch {
            name: "upscaler choice",
            rva: 0x7e_93f0,
            expect: &[0x48, 0x83, 0xec, 0x28, 0x80, 0x3d],
            write: UPSCALER_6,
        },
        CodePatch {
            name: "upscaler choice (the per-frame copy)",
            rva: 0x540_0190,
            expect: &[0x48, 0x83, 0xec, 0x28, 0x48, 0x8b],
            write: UPSCALER_6,
        },
    ],
    startup_archive: "appdata0.rpf",
    archives: &[
        "anim.rpf",
        "appdata0.rpf",
        "audio.rpf",
        "common.rpf",
        "data.rpf",
        "levels.rpf",
        "movies.rpf",
        "navmeshes.rpf",
        "packs.rpf",
        "script.rpf",
        "shaders.rpf",
        "textures.rpf",
    ],
    // A key the title looks up while loading is registered only from this
    // texture database. A package without it (a `data/ttdb` of another
    // packaging: `ttdb_peds.ttpf`, `ttdb_props.ttpf`, `textures_loose.ttpf`
    // and no `graphics` folder) never opens it, and the title stops at its
    // own breakpoint, +0x3e42541, with nothing saying why (#421, #595,
    // #1622).
    required_files: &[RequiredFile {
        path: "data/ttdb/graphics/ttdb_graphics.ttpf",
        size: 34_411_776,
        without: "the title stops while loading, at its own breakpoint +0x3e42541 (#421)",
    }],
    key_prompts: prompts::HookOffsets {
        movie_address_builder: prompts::PointerOffset(0x62f_3388),
        string_assign: prompts::CodeOffset(0xeb_ba60),
    },
    wc_heap: Some(WcHeapHooks {
        allocator: 0x71C_2808,
        // `xmem_extheap_alloc_vfn`: push r14, rsi, rdi, rbx; sub rsp, 28h.
        alloc: HookFunction {
            rva: 0x221_A620,
            entry: &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x28],
            rip_relative: &[],
        },
        // `xmem_extheap_free_vfn`: push rsi, rdi, rbx; sub rsp, 20h.
        free: HookFunction {
            rva: 0x53E_A000,
            entry: &[0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x20],
            rip_relative: &[],
        },
    }),
    settings: Some(SettingsManagerHooks {
        // `frame_settings_mgr_apply`: push r15, r14, r13, r12, rsi, rdi, rbp, rbx.
        apply: HookFunction {
            rva: 0x1D7_0C40,
            entry: &[0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53],
            rip_relative: &[],
        },
        // `frame_settings_mgr_update`: push rsi; sub rsp, 20h.
        update: HookFunction {
            rva: 0xCA_B420,
            entry: &[0x56, 0x48, 0x83, 0xEC, 0x20],
            rip_relative: &[],
        },
        // `frame_settings_mgr_needs_update`: mov edx, [rcx+840h]; mov al, 1.
        needs_update: HookFunction {
            rva: 0x4F_6C90,
            entry: &[0x8B, 0x91, 0x40, 0x08, 0x00, 0x00, 0xB0, 0x01],
            rip_relative: &[],
        },
        current_at: 0x848,
        pending_flag_at: 0x2488,
        restart_flag_at: 0x248B,
        set_slot: 0x40,
    }),
}];

/// What is wrong with a package's required files: those not there, and
/// those of another size than in a copy that runs (`(path, size)`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct PackageCheck {
    pub missing: Vec<&'static RequiredFile>,
    pub other_size: Vec<(&'static RequiredFile, u64)>,
}

/// Checks the build's required files in the package folder `dir`.
pub fn check_package(build: &'static KnownBuild, dir: &std::path::Path) -> PackageCheck {
    let mut check = PackageCheck::default();
    for file in build.required_files {
        let path = file
            .path
            .split('/')
            .fold(dir.to_path_buf(), |p, part| p.join(part));
        match std::fs::metadata(&path) {
            Ok(m) if m.is_file() && m.len() == file.size => {}
            Ok(m) if m.is_file() => check.other_size.push((file, m.len())),
            _ => check.missing.push(file),
        }
    }
    check
}

/// Looks up a build by the BLAKE3 hash of its executable.
pub fn identify(blake3_hex: &str) -> Option<&'static KnownBuild> {
    KNOWN_BUILDS
        .iter()
        .find(|b| b.blake3.eq_ignore_ascii_case(blake3_hex))
}

#[cfg(test)]
#[path = "../tests/unit/lib.rs"]
mod tests;
