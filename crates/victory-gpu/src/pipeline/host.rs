//! Host pipelines for title pipelines (decision 0007, step 3): the
//! title's graphics state with the translated shaders, under a root
//! signature of our own that the translated shaders' bindings define
//! (`victory_shader::emit`): per stage one block of root constants for the
//! user data, root views for the title's root views, static samplers for
//! the immediate samplers, and directly indexed heaps.

use std::ffi::{CStr, CString};
use std::sync::atomic::{AtomicBool, Ordering as AtomicOrdering};
use std::sync::{Arc, Mutex, OnceLock};

use victory_shader::emit::{
    PROMOTED_TABLE_SRV_SPACE, ROOT_CBV_SPACE, SAMPLER_SPACE, USER_DATA_SPACE,
    USER_PROMOTED_SRV_SHIFTS, USER_VIEW_BIAS, UserData,
};
use victory_shader::RootType;
use windows::Win32::Graphics::Direct3D::ID3DBlob;
use windows::Win32::Graphics::Direct3D12::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::core::PCSTR;

use super::{Shader, Translated};
use crate::host::host;

/// A stream's graphics state, owned (the title's stream lives only for the
/// creation call). Subobjects the stream leaves out keep D3D12's defaults.
pub(crate) struct GraphicsState {
    pub(super) blend: D3D12_BLEND_DESC,
    pub(super) sample_mask: u32,
    pub(super) rasterizer: D3D12_RASTERIZER_DESC,
    pub(super) depth: D3D12_DEPTH_STENCIL_DESC,
    pub(super) depth_bounds: bool,
    /// Input elements, their names pointing into `names`.
    pub(super) inputs: Vec<D3D12_INPUT_ELEMENT_DESC>,
    pub(super) names: Vec<CString>,
    pub(super) strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE,
    pub(crate) topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE,
    pub(crate) targets: D3D12_RT_FORMAT_ARRAY,
    pub(super) depth_format: DXGI_FORMAT,
    pub(super) samples: DXGI_SAMPLE_DESC,
}

impl Clone for GraphicsState {
    /// A copy whose input elements name its own copies of the names.
    fn clone(&self) -> Self {
        let names = self.names.clone();
        let inputs = self
            .inputs
            .iter()
            .zip(&names)
            .map(|(e, name)| D3D12_INPUT_ELEMENT_DESC {
                SemanticName: PCSTR(name.as_ptr().cast()),
                ..*e
            })
            .collect();
        GraphicsState {
            blend: self.blend,
            sample_mask: self.sample_mask,
            rasterizer: self.rasterizer,
            depth: self.depth,
            depth_bounds: self.depth_bounds,
            inputs,
            names,
            strip_cut: self.strip_cut,
            topology: self.topology,
            targets: self.targets,
            depth_format: self.depth_format,
            samples: self.samples,
        }
    }
}

impl Default for GraphicsState {
    fn default() -> Self {
        let target = D3D12_RENDER_TARGET_BLEND_DESC {
            SrcBlend: D3D12_BLEND_ONE,
            DestBlend: D3D12_BLEND_ZERO,
            BlendOp: D3D12_BLEND_OP_ADD,
            SrcBlendAlpha: D3D12_BLEND_ONE,
            DestBlendAlpha: D3D12_BLEND_ZERO,
            BlendOpAlpha: D3D12_BLEND_OP_ADD,
            LogicOp: D3D12_LOGIC_OP_NOOP,
            RenderTargetWriteMask: D3D12_COLOR_WRITE_ENABLE_ALL.0 as u8,
            ..Default::default()
        };
        let keep = D3D12_DEPTH_STENCILOP_DESC {
            StencilFailOp: D3D12_STENCIL_OP_KEEP,
            StencilDepthFailOp: D3D12_STENCIL_OP_KEEP,
            StencilPassOp: D3D12_STENCIL_OP_KEEP,
            StencilFunc: D3D12_COMPARISON_FUNC_ALWAYS,
        };
        GraphicsState {
            blend: D3D12_BLEND_DESC {
                RenderTarget: [target; 8],
                ..Default::default()
            },
            sample_mask: u32::MAX,
            rasterizer: D3D12_RASTERIZER_DESC {
                FillMode: D3D12_FILL_MODE_SOLID,
                CullMode: D3D12_CULL_MODE_BACK,
                DepthClipEnable: true.into(),
                ..Default::default()
            },
            depth: D3D12_DEPTH_STENCIL_DESC {
                DepthEnable: true.into(),
                DepthWriteMask: D3D12_DEPTH_WRITE_MASK_ALL,
                DepthFunc: D3D12_COMPARISON_FUNC_LESS,
                StencilReadMask: 0xff,
                StencilWriteMask: 0xff,
                FrontFace: keep,
                BackFace: keep,
                ..Default::default()
            },
            depth_bounds: false,
            inputs: Vec::new(),
            names: Vec::new(),
            strip_cut: D3D12_INDEX_BUFFER_STRIP_CUT_VALUE_DISABLED,
            topology: D3D12_PRIMITIVE_TOPOLOGY_TYPE_UNDEFINED,
            targets: D3D12_RT_FORMAT_ARRAY::default(),
            depth_format: DXGI_FORMAT_UNKNOWN,
            samples: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
        }
    }
}

/// Integer render target formats: D3D12 cannot blend into them.
fn integer_format(f: DXGI_FORMAT) -> bool {
    matches!(
        f,
        DXGI_FORMAT_R32G32B32A32_UINT
            | DXGI_FORMAT_R32G32B32A32_SINT
            | DXGI_FORMAT_R32G32B32_UINT
            | DXGI_FORMAT_R32G32B32_SINT
            | DXGI_FORMAT_R16G16B16A16_UINT
            | DXGI_FORMAT_R16G16B16A16_SINT
            | DXGI_FORMAT_R32G32_UINT
            | DXGI_FORMAT_R32G32_SINT
            | DXGI_FORMAT_R10G10B10A2_UINT
            | DXGI_FORMAT_R8G8B8A8_UINT
            | DXGI_FORMAT_R8G8B8A8_SINT
            | DXGI_FORMAT_R16G16_UINT
            | DXGI_FORMAT_R16G16_SINT
            | DXGI_FORMAT_R32_UINT
            | DXGI_FORMAT_R32_SINT
            | DXGI_FORMAT_R8G8_UINT
            | DXGI_FORMAT_R8G8_SINT
            | DXGI_FORMAT_R16_UINT
            | DXGI_FORMAT_R16_SINT
            | DXGI_FORMAT_R8_UINT
            | DXGI_FORMAT_R8_SINT
    )
}

/// The title's blend state as the host takes it: blending off on integer
/// render targets. The console ignores blending there, and titles leave it
/// on (the world sets it on an `R8_UINT` target), but D3D12 does not allow
/// it: vkd3d-proton refuses such a pipeline with `E_INVALIDARG` ("using
/// integer format is not supported"), and its draws are lost. With one
/// description for every target, each target gets its own copy so the
/// others keep theirs.
fn host_blend(blend: &D3D12_BLEND_DESC, targets: &D3D12_RT_FORMAT_ARRAY) -> D3D12_BLEND_DESC {
    let count = (targets.NumRenderTargets as usize).min(8);
    let per_target = blend.IndependentBlendEnable.as_bool();
    let blends = |i: usize| {
        blend.RenderTarget[if per_target { i } else { 0 }]
            .BlendEnable
            .as_bool()
    };
    if !(0..count).any(|i| integer_format(targets.RTFormats[i]) && blends(i)) {
        return *blend;
    }
    let mut host = *blend;
    if !per_target {
        host.IndependentBlendEnable = true.into();
        host.RenderTarget = [blend.RenderTarget[0]; 8];
    }
    for i in 0..count {
        if integer_format(targets.RTFormats[i]) {
            host.RenderTarget[i].BlendEnable = false.into();
        }
    }
    host
}

impl GraphicsState {
    /// Whether the draws are a pass over the screen: no vertex input, no
    /// depth or stencil, a target. Such passes fill tables once; their shaders
    /// are few. (After Belobug/VIctory-Belobug-AMD 18e57db8.)
    pub(crate) fn screen_pass(&self) -> bool {
        self.inputs.is_empty()
            && (self.depth_format == DXGI_FORMAT_UNKNOWN
                || !self.depth.DepthEnable.as_bool() && !self.depth.StencilEnable.as_bool())
            && self.targets.NumRenderTargets > 0
            && self.topology == D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE
    }

    /// Whether the draws are a depth-only shadow/z-prepass (no colour render
    /// targets, depth format present). Lightweight and high visual impact, so
    /// prioritized ahead of general material pipelines (`DexNom/VIctory` pattern).
    pub(crate) fn depth_only(&self) -> bool {
        self.targets.NumRenderTargets == 0 && self.depth_format != DXGI_FORMAT_UNKNOWN
    }

    /// Takes in one subobject of a stream: its type, then its data at +4
    /// (+8 for those holding pointers).
    ///
    /// # Safety
    /// `at` points at a whole subobject of type `kind`.
    pub(crate) unsafe fn read(&mut self, kind: u32, at: *const u8) {
        // SAFETY: the caller passes a whole subobject.
        unsafe {
            let data = at.add(4);
            match kind {
                8 => self.blend = data.cast::<D3D12_BLEND_DESC>().read_unaligned(),
                9 => self.sample_mask = data.cast::<u32>().read_unaligned(),
                10 => self.rasterizer = data.cast::<D3D12_RASTERIZER_DESC>().read_unaligned(),
                11 => {
                    self.depth = data.cast::<D3D12_DEPTH_STENCIL_DESC>().read_unaligned();
                    self.depth_bounds = false;
                }
                21 => {
                    let d = data.cast::<D3D12_DEPTH_STENCIL_DESC1>().read_unaligned();
                    self.depth_bounds = d.DepthBoundsTestEnable.as_bool();
                    self.depth = D3D12_DEPTH_STENCIL_DESC {
                        DepthEnable: d.DepthEnable,
                        DepthWriteMask: d.DepthWriteMask,
                        DepthFunc: d.DepthFunc,
                        StencilEnable: d.StencilEnable,
                        StencilReadMask: d.StencilReadMask,
                        StencilWriteMask: d.StencilWriteMask,
                        FrontFace: d.FrontFace,
                        BackFace: d.BackFace,
                    };
                }
                12 => {
                    let layout = at.add(8).cast::<D3D12_INPUT_LAYOUT_DESC>().read_unaligned();
                    if layout.pInputElementDescs.is_null() {
                        return;
                    }
                    let elements = std::slice::from_raw_parts(
                        layout.pInputElementDescs,
                        layout.NumElements as usize,
                    );
                    self.names = elements
                        .iter()
                        .map(|e| CStr::from_ptr(e.SemanticName.0.cast()).to_owned())
                        .collect();
                    self.inputs = elements
                        .iter()
                        .zip(&self.names)
                        .map(|(e, name)| D3D12_INPUT_ELEMENT_DESC {
                            SemanticName: PCSTR(name.as_ptr().cast()),
                            Format: DXGI_FORMAT(
                                crate::resource::pc_format(e.Format.0 as u32) as i32
                            ),
                            ..*e
                        })
                        .collect();
                }
                13 => {
                    self.strip_cut =
                        D3D12_INDEX_BUFFER_STRIP_CUT_VALUE(data.cast::<i32>().read_unaligned())
                }
                14 => {
                    self.topology =
                        D3D12_PRIMITIVE_TOPOLOGY_TYPE(data.cast::<i32>().read_unaligned())
                }
                15 => {
                    self.targets = data.cast::<D3D12_RT_FORMAT_ARRAY>().read_unaligned();
                    for f in &mut self.targets.RTFormats {
                        f.0 = crate::resource::target_format(crate::resource::pc_format(
                            f.0 as u32,
                        )) as i32;
                    }
                }
                16 => {
                    let f = data.cast::<u32>().read_unaligned();
                    self.depth_format = DXGI_FORMAT(crate::resource::pc_format(f) as i32);
                }
                17 => self.samples = data.cast::<DXGI_SAMPLE_DESC>().read_unaligned(),
                _ => {}
            }
        }
    }

    /// Everything the state holds, as text: part of a pipeline's name in
    /// the library and of the key a title pipeline is started early by.
    pub(crate) fn describe(&self) -> String {
        let inputs: Vec<String> = self
            .inputs
            .iter()
            .zip(&self.names)
            .map(|(e, name)| {
                format!(
                    "{name:?} {} {} {} {} {} {}",
                    e.SemanticIndex, e.Format.0, e.InputSlot, e.AlignedByteOffset, e.InputSlotClass.0, e.InstanceDataStepRate
                )
            })
            .collect();
        let bounds = if self.depth_bounds {
            " depth-bounds"
        } else {
            ""
        };
        format!(
            "{:?} {} {:?} {:?}{bounds} {inputs:?} {} {} {:?} {} {:?}",
            self.blend,
            self.sample_mask,
            self.rasterizer,
            self.depth,
            self.strip_cut.0,
            self.topology.0,
            self.targets,
            self.depth_format.0,
            self.samples
        )
    }

    fn depth1(&self) -> D3D12_DEPTH_STENCIL_DESC1 {
        let d = &self.depth;
        D3D12_DEPTH_STENCIL_DESC1 {
            DepthEnable: d.DepthEnable,
            DepthWriteMask: d.DepthWriteMask,
            DepthFunc: d.DepthFunc,
            StencilEnable: d.StencilEnable,
            StencilReadMask: d.StencilReadMask,
            StencilWriteMask: d.StencilWriteMask,
            FrontFace: d.FrontFace,
            BackFace: d.BackFace,
            DepthBoundsTestEnable: self.depth_bounds.into(),
        }
    }

    /// The vertex buffer slots the input layout reads.
    fn slots(&self) -> u32 {
        self.inputs
            .iter()
            .fold(0, |m, e| m | 1 << e.InputSlot.min(31))
    }

    /// The input elements with their byte offsets worked out.
    fn elements(&self) -> Vec<Input> {
        let mut next = [0u32; 32];
        self.inputs
            .iter()
            .map(|e| {
                let slot = e.InputSlot.min(31) as usize;
                let format = e.Format.0 as u32;
                let bytes = crate::resource::element(format).map_or(0, |(b, _)| b as u32);
                // An appended element starts at the next multiple of
                // min(4, its size) after the previous one, where D3D12 (and
                // vkd3d) place it; the host pipeline gets the title's
                // descriptions, so the offsets read here must match.
                let offset = if e.AlignedByteOffset == D3D12_APPEND_ALIGNED_ELEMENT {
                    next[slot]
                        .checked_next_multiple_of(bytes.clamp(1, 4))
                        .unwrap_or(u32::MAX)
                } else {
                    e.AlignedByteOffset
                };
                next[slot] = offset.saturating_add(bytes);
                Input {
                    slot: slot as u32,
                    offset,
                    format,
                    per_instance: e.InputSlotClass == D3D12_INPUT_CLASSIFICATION_PER_INSTANCE_DATA,
                }
            })
            .collect()
    }
}

/// One input element: vertex buffer slot, byte offset, format.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Input {
    pub(crate) slot: u32,
    pub(crate) offset: u32,
    pub(crate) format: u32,
    pub(crate) per_instance: bool,
}

/// The console's own primitive topology types.
const RECTANGLES: i32 = 19;
const QUADS: i32 = 32;

/// Whether the title's root SRVs are bound as one-view tables of the
/// buffer's host copy, whose reads past its end return zeros, rather than
/// as root descriptors, which have no size: a mesh shader's vertex fetch
/// has no record limit, and a read past the copy reaches whatever the host
/// placed after it (memory it has freed: the device is removed, upstream
/// PR #493). `VICTORY_ROOT_SRV_DIRECT=1` goes back to root descriptors.
pub(crate) fn bounded_root_srvs() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_ROOT_SRV_DIRECT").is_none())
}

/// One root view in the title and its parameter in the host root signature.
#[derive(Clone, Copy)]
pub(crate) struct RootViewBinding {
    pub(crate) slot: u8,
    pub(crate) param: u32,
    /// The shader adds the byte offset of a raw SRV whose view starts early.
    pub(crate) biased: bool,
}

impl RootViewBinding {
    fn new(slot: u8, param: u32, kind: D3D12_ROOT_PARAMETER_TYPE, words: &[UserData]) -> Self {
        let biased = kind == D3D12_ROOT_PARAMETER_TYPE_SRV
            && words.iter().any(|word| word.slot == slot && word.root == RootType::Other(USER_VIEW_BIAS));
        Self { slot, param, biased }
    }
}

/// A static table CBV promoted to a native 2-DWORD root CBV (`b<b_reg>`, space 1).
#[derive(Clone, Copy)]
pub(crate) struct PromotedCbvBinding {
    pub(crate) param: u32,
    pub(crate) table_slot: u8,
    pub(crate) entry_idx: u32,
}

/// A static constant-offset raw table buffer SRV promoted to a native 2-DWORD
/// root SRV (`t<t_reg>`, space 1).
#[derive(Clone, Copy)]
pub(crate) struct PromotedSrvBinding {
    pub(crate) param: u32,
    pub(crate) t_reg: u8,
    pub(crate) table_slot: u8,
    pub(crate) entry_idx: u32,
    pub(crate) max_bytes: u32,
}

/// A static table SRV (texture, typed buffer, or dynamic-offset raw buffer)
/// promoted to its own 1-DWORD root descriptor table (`t<t_reg>`, space 2).
#[derive(Clone, Copy)]
pub(crate) struct PromotedTableSrvBinding {
    pub(crate) param: u32,
    pub(crate) t_reg: u8,
    pub(crate) table_slot: u8,
    pub(crate) entry_idx: u32,
    pub(crate) encoded_shape: u8,
}

/// A contiguous bundle of promoted table SRVs sharing one 1-DWORD root
/// descriptor table (`t<first_reg>..`, space 2).
pub(crate) struct PromotedSrvBundleBinding {
    pub(crate) param: u32,
    pub(crate) first_reg: u8,
    pub(crate) count: u8,
    /// `(t_reg, table_slot, entry_idx, encoded_shape)`.
    pub(crate) entries: Vec<(u8, u8, u32, u8)>,
}

/// A contiguous sampler range promoted to a 1-DWORD root descriptor table
/// (`s<s_reg>..`, space 2).
#[derive(Clone, Copy)]
pub(crate) struct PromotedSamplerBinding {
    pub(crate) param: u32,
    pub(crate) table_slot: u8,
    pub(crate) first_entry: u32,
    pub(crate) count: u8,
}

/// All promoted table UAVs of a stage sharing one 1-DWORD root descriptor table
/// (`u<first_reg>..`, space 2).
pub(crate) struct PromotedUavTableBinding {
    pub(crate) param: u32,
    pub(crate) first_reg: u8,
    pub(crate) count: u8,
    /// `(u_reg, table_slot, entry_idx, encoded_shape)`.
    pub(crate) entries: Vec<(u8, u8, u32, u8)>,
}

/// One stage of a host pipeline and where its bindings go.
pub(crate) struct Stage {
    pub(crate) shader: Arc<Shader>,
    /// The root parameter of its user data, and its size in dwords.
    pub(crate) user_data: Option<(u32, u32)>,
    pub(crate) root_cbvs: Vec<RootViewBinding>,
    pub(crate) root_srvs: Vec<RootViewBinding>,
    /// Root UAVs: one-view tables like the SRVs (or root descriptors with
    /// `VICTORY_ROOT_SRV_DIRECT=1`).
    pub(crate) root_uavs: Vec<RootViewBinding>,
    /// Promoted static table CBVs (`b<128+>`, space 1).
    pub(crate) promoted_cbvs: Vec<PromotedCbvBinding>,
    /// Promoted static constant-offset raw table SRVs (`t<128+>`, space 1).
    pub(crate) promoted_srvs: Vec<PromotedSrvBinding>,
    /// Promoted individual 1-DWORD table SRVs (`t<n>`, space 2).
    pub(crate) promoted_table_srvs: Vec<PromotedTableSrvBinding>,
    /// Promoted bundled table SRVs sharing one 1-DWORD table (`t<first>..`, space 2).
    pub(crate) promoted_srv_bundle: Option<PromotedSrvBundleBinding>,
    /// Promoted sampler descriptor tables (`s<first>..`, space 2).
    pub(crate) promoted_samplers: Vec<PromotedSamplerBinding>,
    /// Promoted table UAVs sharing one 1-DWORD table (`u<first>..`, space 2).
    pub(crate) promoted_table_uavs: Option<PromotedUavTableBinding>,
    /// Number of raw table SRVs ahead of raw table UAVs in `USER_PROMOTED_SRV_SHIFTS`.
    pub(crate) raw_uav_shift_base: u8,
    /// True when this stage reads `USER_PROMOTED_SRV_SHIFTS` or carries any
    /// promoted binding (0-cost fast skip for non-promoted stages).
    pub(crate) has_promoted: bool,
    /// True when this stage reads `SLOT_STRIDES` or `SLOT_TABLE_STRIDES` so
    /// fresh dynamic descriptor table slots must populate `HostHeap::strides`.
    pub(crate) needs_table_strides: bool,
}

impl Stage {
    pub(crate) fn translated(&self) -> &Translated {
        self.shader
            .translated()
            .expect("host pipelines are made from translated shaders")
    }
}

/// Whether idle host `ID3D12PipelineState` COM objects backed by the on-disk
/// `ID3D12PipelineLibrary` are released back to disk (`VICTORY_PSO_EVICT`,
/// default on via `toggled!`), reloading lazily on first draw in ~1-2 ms.
pub(crate) fn pso_evict_enabled() -> bool {
    crate::toggled!("VICTORY_PSO_EVICT")
}

/// Free-threaded wrapper for COM `ID3D12RootSignature` captured by a lazy PSO
/// reload closure.
struct SendRoot(ID3D12RootSignature);
impl SendRoot {
    fn get(&self) -> &ID3D12RootSignature {
        &self.0
    }
}
// SAFETY: D3D12 root signatures are immutable and free-threaded.
unsafe impl Send for SendRoot {}
// SAFETY: as above.
unsafe impl Sync for SendRoot {}

/// Free-threaded wrapper for cached COM `ID3D12CommandSignature` on [`HostPipeline`].
struct SendCommandSig(ID3D12CommandSignature);
impl SendCommandSig {
    fn get(&self) -> &ID3D12CommandSignature {
        &self.0
    }
}
// SAFETY: D3D12 command signatures are immutable and free-threaded.
unsafe impl Send for SendCommandSig {}
// SAFETY: as above.
unsafe impl Sync for SendCommandSig {}

/// Free-threaded wrapper for immutable `GraphicsState` captured by a lazy PSO
/// reload closure (`inputs` semantic pointers reference its own owned `names`).
struct SendGraphicsState(GraphicsState);
impl SendGraphicsState {
    fn get(&self) -> &GraphicsState {
        &self.0
    }
}
// SAFETY: `GraphicsState` is immutable once built and owns all semantic strings.
unsafe impl Send for SendGraphicsState {}
// SAFETY: as above.
unsafe impl Sync for SendGraphicsState {}

type PsoReloader = Box<dyn Fn() -> Option<ID3D12PipelineState> + Send + Sync>;

/// Borrowed guard holding a resident `ID3D12PipelineState` without COM
/// `AddRef`/`Release` traffic on the hot draw path.
pub(crate) struct PsoGuard<'a>(std::sync::RwLockReadGuard<'a, Option<ID3D12PipelineState>>);

impl std::ops::Deref for PsoGuard<'_> {
    type Target = ID3D12PipelineState;

    #[inline]
    fn deref(&self) -> &Self::Target {
        self.0.as_ref().expect("PsoGuard always holds a resident PSO")
    }
}

/// Serializes the first `SetPipelineState` of each host PSO across worker
/// threads (`#2656`).
///
/// With deferred command lists (`VICTORY_THIN=1`) several translation threads
/// can bind the same freshly created PSO concurrently. On NVIDIA drivers two
/// simultaneous first binds of one PSO can fault inside `nvwgf2umx.dll`. One
/// thread now runs the first bind under its address-striped mutex while peers
/// wait; every subsequent bind takes a single lock-free `Acquire` load.
/// `VICTORY_PSO_FIRST_BIND_LOCK=0` disables serialization.
#[derive(Default)]
pub(crate) struct FirstBind(AtomicBool);

const FIRST_BIND_STRIPES: usize = 64;

static FIRST_BIND_LOCKS: [Mutex<()>; FIRST_BIND_STRIPES] =
    [const { Mutex::new(()) }; FIRST_BIND_STRIPES];

fn first_bind_lock_enabled() -> bool {
    static ON: OnceLock<bool> = OnceLock::new();
    *ON.get_or_init(|| {
        parse_first_bind_lock(std::env::var("VICTORY_PSO_FIRST_BIND_LOCK").ok().as_deref())
    })
}

fn parse_first_bind_lock(raw: Option<&str>) -> bool {
    !raw.map(str::trim).is_some_and(|v| {
        ["0", "off", "false", "no"]
            .iter()
            .any(|off| v.eq_ignore_ascii_case(off))
    })
}

fn first_bind_stripe(key: usize) -> usize {
    let mixed = (key as u64 >> 4).wrapping_mul(0x9E37_79B9_7F4A_7C15);
    (mixed >> 58) as usize & (FIRST_BIND_STRIPES - 1)
}

impl FirstBind {
    /// Runs `bind` for PSO address `key`, holding its stripe lock until the
    /// first bind returns, then bypassing the lock via a single `Acquire` load.
    #[inline]
    pub(crate) fn run<R>(&self, key: usize, bind: impl FnOnce() -> R) -> R {
        self.run_if(first_bind_lock_enabled, key, bind)
    }

    #[inline]
    fn run_if<R>(&self, enabled: impl FnOnce() -> bool, key: usize, bind: impl FnOnce() -> R) -> R {
        if self.0.load(AtomicOrdering::Acquire) || !enabled() {
            return bind();
        }
        self.run_locked(key, bind)
    }

    #[cold]
    #[inline(never)]
    fn run_locked<R>(&self, key: usize, bind: impl FnOnce() -> R) -> R {
        let _held = FIRST_BIND_LOCKS[first_bind_stripe(key)]
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let result = bind();
        self.0.store(true, AtomicOrdering::Release);
        result
    }

    /// Resets first-bind state when a PSO is freshly reloaded from
    /// `ID3D12PipelineLibrary`.
    #[inline]
    fn reset(&self) {
        self.0.store(false, AtomicOrdering::Release);
    }

    #[cfg(test)]
    fn done(&self) -> bool {
        self.0.load(AtomicOrdering::Acquire)
    }
}

pub(crate) struct HostPipeline {
    /// A compute pipeline (else graphics).
    pub(crate) compute: bool,
    /// A mesh pipeline (graphics without vertex input).
    pub(crate) mesh: bool,
    pso: std::sync::RwLock<Option<ID3D12PipelineState>>,
    /// Serializes the first `SetPipelineState` of the current resident PSO
    /// across worker threads (`VICTORY_PSO_FIRST_BIND_LOCK`).
    pub(crate) first_bind: FirstBind,
    /// Cached raw COM pointer while resident (0 when evicted), for diagnostics
    /// that only need an identity without forcing a reload.
    pso_raw: std::sync::atomic::AtomicUsize,
    /// Last draw/creation timestamp (`crate::host::now_ms()`), updated at most
    /// once per second to avoid cross-core cache-line bouncing.
    last_used_ms: std::sync::atomic::AtomicU64,
    /// True once a draw/dispatch actually bound this pipeline (distinguishes
    /// early-preloaded-never-drawn PSOs from active scene pipelines).
    drawn: std::sync::atomic::AtomicBool,
    /// Library entry name when backed by `ID3D12PipelineLibrary`.
    library_name: Option<String>,
    /// Lazy reloader from the disk-mapped `ID3D12PipelineLibrary`.
    reload: Option<PsoReloader>,
    pub(crate) root: ID3D12RootSignature,
    /// Lazily cached 16-byte stride 6-segment split-dispatch command signature
    /// (`USER_GROUP_BASE`) for wide indirect compute dispatches (`P0-R3.2-2`).
    split_dispatch_sig: OnceLock<Option<SendCommandSig>>,
    /// Bitmask of root descriptor parameters (< 64) carrying
    /// `DATA_STATIC_WHILE_SET_AT_EXECUTE` for non-TLAS data (root CBVs / static SRVs),
    /// invalidated selectively when `write_epoch` or `tex_write_epoch` advances.
    pub(crate) static_data_params: u64,
    /// Bitmask of root descriptor parameters (< 64) carrying
    /// `DATA_STATIC_WHILE_SET_AT_EXECUTE` for hardware-RT TLAS SRVs
    /// (`SLOT_TLAS_BASE..=SLOT_TLAS_MAX`), invalidated selectively when `tlas_epoch` advances.
    pub(crate) rtas_params: u64,
    /// Pipeline-level merged descriptor-table plan across all stages of a multi-stage
    /// graphics pipeline (`VICTORY_BIND_UNIFIED`), `None` for single-stage pipelines.
    pub(crate) unified_tables: Option<crate::draw::UnifiedTables>,
    /// Vertex, then pixel stage, or the compute stage.
    pub(crate) stages: Vec<Stage>,
    /// The vertex buffer slots it reads (bit per slot).
    pub(crate) slots: u32,
    pub(crate) inputs: Vec<Input>,
    /// Has the geometry stage that completes the console's rectangles
    /// (`victory_shader::emit::rect_list_gs`): its rectangle draws go out
    /// as the title gives them, three vertices a rectangle.
    pub(crate) rects: bool,
    /// Whether the graphics pipeline's depth-stencil state can write depth.
    pub(crate) writes_depth: bool,
    /// Whether the graphics pipeline's depth-stencil state can write stencil.
    pub(crate) writes_stencil: bool,
    /// Whether any stage of this pipeline is a known decoration-bake shader
    /// (`crate::draw::bake_shader`), precomputed once at pipeline creation.
    pub(crate) is_bake_shader: bool,
    /// Its shaders, for reports of slow submissions.
    pub(crate) name: String,
    /// Its depth, stencil, cull and blend state in short, for the frame
    /// listing (empty for compute).
    #[cfg_attr(not(feature = "diagnostics"), allow(dead_code))]
    pub(crate) state: String,
}

impl Drop for HostPipeline {
    fn drop(&mut self) {
        if self.pso.get_mut().unwrap_or_else(|e| e.into_inner()).take().is_some() {
            super::library::RESIDENT.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
        }
    }
}

impl HostPipeline {
    /// Returns a read guard to the resident `ID3D12PipelineState`, transparently
    /// reloading it from the disk-mapped `ID3D12PipelineLibrary` if previously
    /// evicted while idle.
    pub(crate) fn pso(&self) -> Option<PsoGuard<'_>> {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
        use windows::core::Interface;
        if !self.drawn.load(Relaxed) {
            self.drawn.store(true, Relaxed);
        }
        let now = crate::host::coarse_ms();
        let prev = self.last_used_ms.load(Relaxed);
        if now.saturating_sub(prev) >= 1_000 {
            self.last_used_ms.store(now, Relaxed);
        }
        loop {
            let guard = self.pso.read().unwrap_or_else(|e| e.into_inner());
            if guard.is_some() {
                return Some(PsoGuard(guard));
            }
            drop(guard);
            let reload = self.reload.as_ref()?;
            let mut w = self.pso.write().unwrap_or_else(|e| e.into_inner());
            if w.is_none() {
                let pso = reload()?;
                let raw = pso.as_raw() as usize;
                crate::host::name(&pso, || self.name.clone());
                self.first_bind.reset();
                self.pso_raw.store(raw, Release);
                *w = Some(pso);
                super::library::RESIDENT.fetch_add(1, Relaxed);
            }
            // Refresh timestamp while holding write lock so a concurrent sweep
            // sees it freshly used before releasing `w`.
            self.last_used_ms.store(crate::host::coarse_ms(), Release);
            drop(w);
            if self.pso_raw.load(Acquire) == 0 {
                return None;
            }
        }
    }

    /// Cached raw COM pointer for lock-free repeat-bind fast paths and
    /// diagnostics without forcing an `RwLock::read()` or reload.
    #[inline]
    pub(crate) fn pso_raw_hint(&self) -> usize {
        self.pso_raw.load(std::sync::atomic::Ordering::Acquire)
    }

    /// Lazily creates and caches the 16-byte stride 6-segment split-dispatch
    /// `ID3D12CommandSignature` bound to this pipeline's root signature at
    /// `(root_param, base_dword)` (`USER_GROUP_BASE`).
    pub(crate) fn split_dispatch_signature(
        &self,
        root_param: u32,
        base_dword: u32,
    ) -> Option<&ID3D12CommandSignature> {
        self.split_dispatch_sig
            .get_or_init(|| {
                let host = host()?;
                crate::indirect::split_dispatch_signature(
                    &host.device,
                    &self.root,
                    root_param,
                    base_dword,
                )
                .ok()
                .map(SendCommandSig)
            })
            .as_ref()
            .map(SendCommandSig::get)
    }

    /// Whether this pipeline is backed by the on-disk pipeline library and
    /// eligible for idle COM release.
    pub(crate) fn is_evictable(&self) -> bool {
        self.reload.is_some()
    }

    /// Releases the host `ID3D12PipelineState` COM object back to the disk-mapped
    /// `ID3D12PipelineLibrary` when idle for at least `drawn_idle_ms` (if ever
    /// drawn) or `unasked_idle_ms` (if only preloaded early) and no in-flight
    /// command list holds a COM reference.
    pub(crate) fn try_evict(&self, now_ms: u64, drawn_idle_ms: u64, unasked_idle_ms: u64) -> bool {
        use std::sync::atomic::Ordering::{Acquire, Relaxed, Release};
        if self.reload.is_none() {
            return false;
        }
        let idle_ms = if self.drawn.load(Relaxed) {
            drawn_idle_ms
        } else {
            unasked_idle_ms
        };
        let last = self.last_used_ms.load(Acquire);
        if now_ms.saturating_sub(last) < idle_ms {
            return false;
        }
        let Ok(mut w) = self.pso.try_write() else {
            return false;
        };
        let Some(pso) = w.as_ref() else {
            return false;
        };
        // Re-check timestamp under write lock in case a draw thread just bound it.
        if now_ms.saturating_sub(self.last_used_ms.load(Acquire)) < idle_ms {
            return false;
        }
        let has_live = self.library_name.as_deref().is_some_and(super::library::has_live_ref);
        let expected_refs = 1 + u32::from(has_live);
        if crate::host::references(pso) > expected_refs {
            return false;
        }
        if has_live && let Some(name) = self.library_name.as_deref() {
            super::library::release_live_ref(name);
            if crate::host::references(pso) > 1 {
                return false;
            }
        }
        let dropped = w.take();
        self.pso_raw.store(0, Release);
        drop(w);
        drop(dropped);
        super::library::RESIDENT.fetch_sub(1, Relaxed);
        super::library::EVICTED.fetch_add(1, Relaxed);
        true
    }

    fn init_pso_fields(
        pso: ID3D12PipelineState,
        library_name: Option<String>,
        reload: Option<PsoReloader>,
    ) -> (
        std::sync::RwLock<Option<ID3D12PipelineState>>,
        std::sync::atomic::AtomicUsize,
        std::sync::atomic::AtomicU64,
        std::sync::atomic::AtomicBool,
        Option<String>,
        Option<PsoReloader>,
    ) {
        use windows::core::Interface;
        let raw = pso.as_raw() as usize;
        super::library::RESIDENT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        (
            std::sync::RwLock::new(Some(pso)),
            std::sync::atomic::AtomicUsize::new(raw),
            std::sync::atomic::AtomicU64::new(crate::host::coarse_ms()),
            std::sync::atomic::AtomicBool::new(false),
            library_name,
            reload,
        )
    }
}

/// Logs a pipeline that gets no host pipeline, once per reason.
fn refuse(reason: &'static str, shaders: &[Arc<Shader>]) -> Option<HostPipeline> {
    static SEEN: std::sync::Mutex<Vec<&str>> = std::sync::Mutex::new(Vec::new());
    let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
    if !seen.contains(&reason) {
        seen.push(reason);
        tracing::warn!(?shaders, "no host pipeline: {reason} (logged once)");
    }
    None
}

/// Classifies a root descriptor parameter into `static_data_params` (non-TLAS
/// `DATA_STATIC_WHILE_SET_AT_EXECUTE`) or `rtas_params` (TLAS RTAS SRV), leaving
/// `DATA_VOLATILE` parameters and indices `>= 64` clear so fine-grained epoch
/// invalidation never re-binds volatile descriptors needlessly.
pub(crate) fn classify_root_desc_param(
    kind: D3D12_ROOT_PARAMETER_TYPE,
    slot: u8,
    param_idx: u32,
    desc_flags: D3D12_ROOT_DESCRIPTOR_FLAGS,
    static_data_params: &mut u64,
    rtas_params: &mut u64,
) {
    if param_idx >= 64
        || desc_flags != D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE
    {
        return;
    }
    let bit = 1u64 << param_idx;
    let is_tlas = kind == D3D12_ROOT_PARAMETER_TYPE_SRV
        && (victory_shader::emit::SLOT_TLAS_BASE..=victory_shader::emit::SLOT_TLAS_MAX)
            .contains(&slot);
    if is_tlas {
        *rtas_params |= bit;
    } else {
        *static_data_params |= bit;
    }
}

/// Builds the pipeline-level unified descriptor-table plan across all stages of a
/// multi-stage graphics pipeline (`None` for single-stage pipelines).
fn build_unified_tables(stages: &[Stage]) -> Option<crate::draw::UnifiedTables> {
    if stages.len() <= 1 {
        return None;
    }
    let inputs: Vec<crate::draw::StageTableInput<'_>> = stages
        .iter()
        .map(|s| {
            let t = s.translated();
            crate::draw::StageTableInput {
                used: &t.used,
                indexed: &t.host.root_indexed_views,
                written_uavs: &t.written_uavs,
                stores: t.stores,
                image_stores: t.image_stores,
                needs_table_strides: s.needs_table_strides,
            }
        })
        .collect();
    crate::draw::UnifiedTables::from_stages(&inputs)
}

impl HostPipeline {
    /// A host pipeline for vertex and pixel shaders with the graphics
    /// state `g`, or for one compute shader.
    pub(crate) fn new(shaders: &[Arc<Shader>], g: Option<&GraphicsState>) -> Option<HostPipeline> {
        // For the report when the host device is removed: what this thread
        // has in the library from here on.
        super::library::label(format!("{shaders:?}"));
        let find = |stage| shaders.iter().find(|s| s.stage == stage);
        let compute = match shaders {
            [cs] if cs.stage == "compute" => Some(cs),
            _ => None,
        };
        if compute.is_none()
            && shaders
                .iter()
                .any(|s| !matches!(s.stage, "vertex" | "pixel" | "mesh"))
        {
            return refuse(
                "only vertex, mesh, pixel and compute stages are translated",
                shaders,
            );
        }
        let mesh = find("mesh");
        let stages = if let Some(cs) = compute {
            vec![(cs, D3D12_SHADER_VISIBILITY_ALL)]
        } else {
            let first = match (mesh, find("vertex")) {
                (Some(ms), _) => (ms, D3D12_SHADER_VISIBILITY_MESH),
                (None, Some(vs)) => (vs, D3D12_SHADER_VISIBILITY_VERTEX),
                (None, None) => return refuse("no vertex or mesh shader", shaders),
            };
            let mut stages = vec![first];
            stages.extend(find("pixel").map(|ps| (ps, D3D12_SHADER_VISIBILITY_PIXEL)));
            stages
        };
        if mesh.is_some() && !host()?.mesh_shaders() {
            return refuse("the host GPU has no mesh shaders (or no shader model 6.6)", shaders);
        }
        for (s, _) in &stages {
            s.translated()?;
        }
        let host = host()?;

        let aniso_point_mip_supported = crate::sampler::aniso_point_mip(&host.device);

        // The root signature the translated shaders' bindings define.
        let mut params: Vec<D3D12_ROOT_PARAMETER1> = Vec::new();
        // The ranges table parameters point at, alive until the root
        // signature is made.
        let mut ranges: Vec<Box<D3D12_DESCRIPTOR_RANGE1>> = Vec::new();
        let mut samplers = Vec::new();
        let mut bound = Vec::new();
        let mut static_data_params = 0u64;
        let mut rtas_params = 0u64;
        for &(shader, visibility) in &stages {
            let t = &shader.translated()?.host;
            let mut stage = Stage {
                shader: shader.clone(),
                user_data: None,
                root_cbvs: Vec::new(),
                root_srvs: Vec::new(),
                root_uavs: Vec::new(),
                promoted_cbvs: Vec::new(),
                promoted_srvs: Vec::new(),
                promoted_table_srvs: Vec::new(),
                promoted_srv_bundle: None,
                promoted_samplers: Vec::new(),
                promoted_table_uavs: None,
                raw_uav_shift_base: t.raw_uav_shift_base,
                has_promoted: false,
                needs_table_strides: t.root_srvs.contains(&victory_shader::emit::SLOT_TABLE_STRIDES)
                    || t.root_srvs.contains(&victory_shader::emit::SLOT_STRIDES),
            };
            let dwords = t.user_data_dwords();
            if dwords > 0 {
                stage.user_data = Some((params.len() as u32, dwords));
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        Constants: D3D12_ROOT_CONSTANTS {
                            ShaderRegister: 0,
                            RegisterSpace: USER_DATA_SPACE,
                            Num32BitValues: dwords,
                        },
                    },
                    ShaderVisibility: visibility,
                });
            }
            for (slots, kind, out) in [
                (
                    &t.root_cbvs,
                    D3D12_ROOT_PARAMETER_TYPE_CBV,
                    &mut stage.root_cbvs,
                ),
                (
                    &t.root_srvs,
                    D3D12_ROOT_PARAMETER_TYPE_SRV,
                    &mut stage.root_srvs,
                ),
                (
                    &t.root_uavs,
                    D3D12_ROOT_PARAMETER_TYPE_UAV,
                    &mut stage.root_uavs,
                ),
            ] {
                for &slot in slots {
                    let param_idx = params.len() as u32;
                    // Promoted table CBVs (`b<128+>`) and constant-offset raw table
                    // SRVs (`t<128..232>`) are native 2-DWORD root descriptors bound
                    // by `draw/promoted.rs`, not title root views.
                    if kind == D3D12_ROOT_PARAMETER_TYPE_CBV
                        && let Some(&(_, table_slot, entry_idx)) =
                            t.promoted_cbvs.iter().find(|&&(b_reg, _, _)| b_reg == slot)
                    {
                        stage.promoted_cbvs.push(PromotedCbvBinding {
                            param: param_idx,
                            table_slot,
                            entry_idx,
                        });
                        let desc_flags = D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE;
                        classify_root_desc_param(
                            kind,
                            slot,
                            param_idx,
                            desc_flags,
                            &mut static_data_params,
                            &mut rtas_params,
                        );
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: kind,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                    ShaderRegister: u32::from(slot),
                                    RegisterSpace: ROOT_CBV_SPACE,
                                    Flags: desc_flags,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                        continue;
                    }
                    if kind == D3D12_ROOT_PARAMETER_TYPE_SRV
                        && let Some(&(t_reg, table_slot, entry_idx, max_bytes)) =
                            t.promoted_srvs.iter().find(|&&(r, _, _, _)| r == slot)
                    {
                        stage.promoted_srvs.push(PromotedSrvBinding {
                            param: param_idx,
                            t_reg,
                            table_slot,
                            entry_idx,
                            max_bytes,
                        });
                        let desc_flags = D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE;
                        classify_root_desc_param(
                            kind,
                            slot,
                            param_idx,
                            desc_flags,
                            &mut static_data_params,
                            &mut rtas_params,
                        );
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: kind,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                    ShaderRegister: u32::from(slot),
                                    RegisterSpace: ROOT_CBV_SPACE,
                                    Flags: desc_flags,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                        continue;
                    }
                    out.push(RootViewBinding::new(
                        slot, param_idx, kind, &t.user_data,
                    ));
                    let uav = kind == D3D12_ROOT_PARAMETER_TYPE_UAV;
                    // Ours, not the title's, stay root descriptors: the
                    // table of strides, the directory of title memory by
                    // address and its fault notes.
                    let ours = if uav {
                        slot == victory_shader::emit::SLOT_FAULTS || slot == victory_shader::emit::SLOT_SAMPLED
                            || slot == victory_shader::emit::SLOT_MEET
                            || slot == victory_shader::emit::SLOT_PAIR_MISSES
                    } else {
                        slot == victory_shader::emit::SLOT_STRIDES
                            || slot == victory_shader::emit::SLOT_TABLE_STRIDES
                            || slot == victory_shader::emit::SLOT_VIEW_ADDRESSES
                            || slot == victory_shader::emit::SLOT_MEMORY
                            || (victory_shader::emit::SLOT_TLAS_BASE
                                ..=victory_shader::emit::SLOT_TLAS_MAX)
                                .contains(&slot)
                    };
                    if (uav || kind == D3D12_ROOT_PARAMETER_TYPE_SRV) && !ours && bounded_root_srvs() {
                        // A one-view table: the view's size bounds the
                        // reads (and a root UAV's writes), which a root
                        // descriptor leaves unbounded.
                        // (Our own table of strides stays a descriptor.)
                        ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                            RangeType: if uav {
                                D3D12_DESCRIPTOR_RANGE_TYPE_UAV
                            } else {
                                D3D12_DESCRIPTOR_RANGE_TYPE_SRV
                            },
                            NumDescriptors: 1,
                            BaseShaderRegister: u32::from(slot),
                            RegisterSpace: ROOT_CBV_SPACE,
                            Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE
                                | D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE,
                            OffsetInDescriptorsFromTableStart: 0,
                        }));
                        let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                        params.push(D3D12_ROOT_PARAMETER1 {
                            ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                            Anonymous: D3D12_ROOT_PARAMETER1_0 {
                                DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                                    NumDescriptorRanges: 1,
                                    pDescriptorRanges: range,
                                },
                            },
                            ShaderVisibility: visibility,
                        });
                        continue;
                    }
                    // Root CBVs and TLAS SRVs are read-only while bound at execute
                    // (barriers advance `HostList::write_epoch`, which invalidates
                    // `Draw::host_root_va_mask` so re-binds start a fresh window).
                    // Internal stride/memory SRVs and all UAVs stay `DATA_VOLATILE`.
                    let is_tlas = kind == D3D12_ROOT_PARAMETER_TYPE_SRV
                        && (victory_shader::emit::SLOT_TLAS_BASE
                            ..=victory_shader::emit::SLOT_TLAS_MAX)
                            .contains(&slot);
                    let desc_flags = if kind == D3D12_ROOT_PARAMETER_TYPE_CBV || is_tlas {
                        D3D12_ROOT_DESCRIPTOR_FLAG_DATA_STATIC_WHILE_SET_AT_EXECUTE
                    } else {
                        D3D12_ROOT_DESCRIPTOR_FLAG_DATA_VOLATILE
                    };
                    classify_root_desc_param(
                        kind,
                        slot,
                        param_idx,
                        desc_flags,
                        &mut static_data_params,
                        &mut rtas_params,
                    );
                    params.push(D3D12_ROOT_PARAMETER1 {
                        ParameterType: kind,
                        Anonymous: D3D12_ROOT_PARAMETER1_0 {
                            Descriptor: D3D12_ROOT_DESCRIPTOR1 {
                                ShaderRegister: u32::from(slot),
                                RegisterSpace: ROOT_CBV_SPACE,
                                Flags: desc_flags,
                            },
                        },
                        ShaderVisibility: visibility,
                    });
                }
            }
            // Tier-3 promoted 1-DWORD root descriptor tables (`PROMOTED_TABLE_SRV_SPACE`),
            // matching `victory_shader::emit::host::Host::root_signature_for` exactly.
            let (own_tables, bundled) = t.table_srv_split();
            for &(t_reg, table_slot, entry_idx, encoded_shape) in own_tables {
                let base_shape = encoded_shape & 0x7F;
                let range_flags = if base_shape == 10 || base_shape == 11 {
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                        | D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS
                } else {
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                };
                ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                    NumDescriptors: 1,
                    BaseShaderRegister: u32::from(t_reg),
                    RegisterSpace: PROMOTED_TABLE_SRV_SPACE,
                    Flags: range_flags,
                    OffsetInDescriptorsFromTableStart: 0,
                }));
                let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                let param_idx = params.len() as u32;
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: range,
                        },
                    },
                    ShaderVisibility: visibility,
                });
                stage.promoted_table_srvs.push(PromotedTableSrvBinding {
                    param: param_idx,
                    t_reg,
                    table_slot,
                    entry_idx,
                    encoded_shape,
                });
            }
            if let Some((first_reg, count)) = t.bundle_range() {
                let has_buf = bundled.iter().any(|e| matches!(e.3 & 0x7F, 10 | 11));
                let range_flags = if has_buf {
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                        | D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS
                } else {
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                };
                ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
                    NumDescriptors: u32::from(count),
                    BaseShaderRegister: u32::from(first_reg),
                    RegisterSpace: PROMOTED_TABLE_SRV_SPACE,
                    Flags: range_flags,
                    OffsetInDescriptorsFromTableStart: 0,
                }));
                let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                let param_idx = params.len() as u32;
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: range,
                        },
                    },
                    ShaderVisibility: visibility,
                });
                stage.promoted_srv_bundle = Some(PromotedSrvBundleBinding {
                    param: param_idx,
                    first_reg,
                    count,
                    entries: bundled.to_vec(),
                });
            }
            for &(s_reg, table_slot, first_entry, count) in &t.promoted_samplers {
                ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SAMPLER,
                    NumDescriptors: u32::from(count),
                    BaseShaderRegister: u32::from(s_reg),
                    RegisterSpace: PROMOTED_TABLE_SRV_SPACE,
                    Flags: D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_VOLATILE,
                    OffsetInDescriptorsFromTableStart: 0,
                }));
                let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                let param_idx = params.len() as u32;
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: range,
                        },
                    },
                    ShaderVisibility: visibility,
                });
                stage.promoted_samplers.push(PromotedSamplerBinding {
                    param: param_idx,
                    table_slot,
                    first_entry,
                    count,
                });
            }
            if !t.promoted_table_uavs.is_empty() {
                let first_u = t.promoted_table_uavs.iter().map(|e| e.0).min().unwrap_or(0);
                let last_u = t.promoted_table_uavs.iter().map(|e| e.0).max().unwrap_or(0);
                let count = u32::from(last_u - first_u) + 1;
                let has_buf = t
                    .promoted_table_uavs
                    .iter()
                    .any(|e| matches!(e.3 & 0x3F, 10 | 11));
                let range_flags = if has_buf {
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                        | D3D12_DESCRIPTOR_RANGE_FLAG_DESCRIPTORS_STATIC_KEEPING_BUFFER_BOUNDS_CHECKS
                } else {
                    D3D12_DESCRIPTOR_RANGE_FLAG_DATA_VOLATILE
                };
                ranges.push(Box::new(D3D12_DESCRIPTOR_RANGE1 {
                    RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
                    NumDescriptors: count,
                    BaseShaderRegister: u32::from(first_u),
                    RegisterSpace: PROMOTED_TABLE_SRV_SPACE,
                    Flags: range_flags,
                    OffsetInDescriptorsFromTableStart: 0,
                }));
                let range: *const D3D12_DESCRIPTOR_RANGE1 = &**ranges.last()?;
                let param_idx = params.len() as u32;
                params.push(D3D12_ROOT_PARAMETER1 {
                    ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                    Anonymous: D3D12_ROOT_PARAMETER1_0 {
                        DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE1 {
                            NumDescriptorRanges: 1,
                            pDescriptorRanges: range,
                        },
                    },
                    ShaderVisibility: visibility,
                });
                stage.promoted_table_uavs = Some(PromotedUavTableBinding {
                    param: param_idx,
                    first_reg: first_u,
                    count: count as u8,
                    entries: t.promoted_table_uavs.clone(),
                });
            }
            stage.has_promoted = !stage.promoted_cbvs.is_empty()
                || !stage.promoted_srvs.is_empty()
                || !stage.promoted_table_srvs.is_empty()
                || stage.promoted_srv_bundle.is_some()
                || !stage.promoted_samplers.is_empty()
                || stage.promoted_table_uavs.is_some()
                || t.user_data
                    .iter()
                    .any(|u| u.root == RootType::Other(USER_PROMOTED_SRV_SHIFTS));
            super::samplers::know(&t.static_samplers);
            for (n, s) in t.static_samplers.iter().enumerate() {
                samplers.push(D3D12_STATIC_SAMPLER_DESC {
                    Filter: D3D12_FILTER(s.filter_for_host(aniso_point_mip_supported) as i32),
                    AddressU: D3D12_TEXTURE_ADDRESS_MODE(s.address[0] as i32),
                    AddressV: D3D12_TEXTURE_ADDRESS_MODE(s.address[1] as i32),
                    AddressW: D3D12_TEXTURE_ADDRESS_MODE(s.address[2] as i32),
                    MipLODBias: s.mip_lod_bias,
                    MaxAnisotropy: s.max_anisotropy,
                    ComparisonFunc: D3D12_COMPARISON_FUNC(s.comparison as i32),
                    BorderColor: D3D12_STATIC_BORDER_COLOR(s.border as i32),
                    MinLOD: s.min_lod,
                    MaxLOD: s.max_lod,
                    ShaderRegister: n as u32,
                    RegisterSpace: SAMPLER_SPACE,
                    ShaderVisibility: visibility,
                });
            }
            bound.push(stage);
        }
        let is_bake_shader = bound.iter().any(|s| crate::draw::bake_shader(&s.shader));
        let has_ps = stages.iter().any(|&(_, v)| v == D3D12_SHADER_VISIBILITY_PIXEL);
        let rs_flags = root_signature_flags(
            compute.is_some(),
            mesh.is_some(),
            has_ps,
            host.mesh_shaders(),
        );
        let stage_dxils: Vec<Vec<u8>> = stages
            .iter()
            .map(|(s, _)| s.dxil_bytes().unwrap_or_default())
            .collect();
        let (root, root_blob) =
            match root_signature_with_flags(&host.device, &params, &samplers, rs_flags) {
            Ok(root) => root,
            Err(e) => {
                let dxils: Vec<&[u8]> = stage_dxils.iter().filter(|b| !b.is_empty()).map(Vec::as_slice).collect();
                super::refused::failed("root signature", shaders, &e, &dxils);
                return None;
            }
        };
        // Not from the library if it has static samplers whose places in the
        // driver's table may differ between runs; those `samplers::prime` made
        // hold theirs (`library::with_static_samplers`).
        let places = if samplers.is_empty() {
            None
        } else {
            let all: Vec<_> = stages.iter().filter_map(|(s, _)| s.translated()).flat_map(|t| t.host.static_samplers.iter().copied()).collect();
            super::samplers::primed_places(&all)
        };
        let _samplers = super::library::with_static_samplers(!samplers.is_empty(), places.as_deref());
        // The library hashes the same live slices the driver compiles, including linked mesh variants.
        let stage_bytes = |i: usize| stage_dxils.get(i).map_or(&[][..], Vec::as_slice);
        let bytecode = |bytes: &[u8]| if bytes.is_empty() {
            D3D12_SHADER_BYTECODE::default()
        } else {
            D3D12_SHADER_BYTECODE { pShaderBytecode: bytes.as_ptr().cast(), BytecodeLength: bytes.len() }
        };
        let code = |i| bytecode(stage_bytes(i));
        if compute.is_some() {
            let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                // SAFETY: a borrowed pointer the description never releases.
                pRootSignature: unsafe { std::mem::transmute_copy(&root) },
                CS: code(0),
                ..Default::default()
            };
            let name = super::library::name("compute", &root_blob, &[stage_bytes(0)], "");
            let made = super::library::pipeline_tracked(
                &name,
                // SAFETY: the description points at live data.
                |library, name| unsafe { library.LoadComputePipeline(name, &desc) },
                // SAFETY: as above.
                || unsafe { host.device.CreateComputePipelineState(&desc) },
            );
            let (pso, backed) = match made {
                Ok(pair) => pair,
                Err(e) => {
                    let dxils: Vec<&[u8]> = stage_dxils.iter().filter(|b| !b.is_empty()).map(Vec::as_slice).collect();
                    super::refused::failed("compute", shaders, &e, &dxils);
                    // SAFETY: as above.
                    (super::refused::retry(shaders, &dxils, || unsafe { host.device.CreateComputePipelineState(&desc) })?, false)
                }
            };
            tracing::info!(?shaders, "host pipeline");
            crate::host::name(&pso, || format!("{shaders:?}"));
            // Wave 21 Track B: DXIL has been handed to the D3D12 driver / pipeline library.
            // Drop the in-RAM copy; future PSO reloads or shared-shader PSOs transparently
            // reload from the on-disk shader cache (<0.1ms OS page cache).
            for (s, _) in &stages {
                s.release_dxil();
            }
            let (lib_name, reload): (Option<String>, Option<PsoReloader>) = if backed {
                let r_root = SendRoot(root.clone());
                let r_shader = Arc::clone(stages[0].0);
                let r_name = name.clone();
                (
                    Some(name),
                    Some(Box::new(move || {
                        let host = crate::host::host()?;
                        let dxil = r_shader.dxil_bytes()?;
                        let desc = D3D12_COMPUTE_PIPELINE_STATE_DESC {
                            // SAFETY: borrowed pointer the description never releases.
                            pRootSignature: unsafe { std::mem::transmute_copy(r_root.get()) },
                            CS: D3D12_SHADER_BYTECODE { pShaderBytecode: dxil.as_ptr().cast(), BytecodeLength: dxil.len() },
                            ..Default::default()
                        };
                        super::library::reload_pso(
                            &r_name,
                            // SAFETY: `desc` points at live shader/root memory for the call.
                            |library, w| unsafe { library.LoadComputePipeline(w, &desc) },
                            // SAFETY: as above.
                            || unsafe { host.device.CreateComputePipelineState(&desc) },
                        )
                        .ok()
                    })),
                )
            } else {
                (None, None)
            };
            let (pso, pso_raw, last_used_ms, drawn, library_name, reload) =
                HostPipeline::init_pso_fields(pso, lib_name, reload);
            return Some(HostPipeline {
                compute: true,
                mesh: false,
                pso,
                first_bind: FirstBind::default(),
                pso_raw,
                last_used_ms,
                drawn,
                library_name,
                reload,
                root,
                split_dispatch_sig: OnceLock::new(),
                static_data_params,
                rtas_params,
                unified_tables: None,
                stages: bound,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                writes_depth: false,
                writes_stencil: false,
                is_bake_shader,
                state: String::new(),
            });
        }
        let Some(g) = g else {
            return refuse("graphics state not kept (plain description)", shaders);
        };
        let face_writes = |f: &D3D12_DEPTH_STENCILOP_DESC| {
            f.StencilFailOp.0 != D3D12_STENCIL_OP_KEEP.0
                || f.StencilDepthFailOp.0 != D3D12_STENCIL_OP_KEEP.0
                || f.StencilPassOp.0 != D3D12_STENCIL_OP_KEEP.0
        };
        let writes_depth = g.depth.DepthEnable.as_bool() && g.depth.DepthWriteMask.0 != 0;
        let writes_stencil = g.depth.StencilEnable.as_bool()
            && g.depth.StencilWriteMask != 0
            && (face_writes(&g.depth.FrontFace) || face_writes(&g.depth.BackFace));
        let depth_bounds = if g.depth_bounds {
            if host.depth_bounds() {
                true
            } else {
                static SEEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                if SEEN.fetch_add(1, std::sync::atomic::Ordering::Relaxed) < 4 {
                    tracing::warn!(
                        "a pipeline enables the depth bounds test, which the host GPU does not support: its draws pass at every depth"
                    );
                }
                false
            }
        } else {
            false
        };
        let state = g.describe();
        if mesh.is_some() {
            // "triangles": the stream names its topology since it did not
            // load from the library without one (see `mesh_pipeline`); a
            // new name keeps such entries, stored before, from being
            // looked up again.
            let mesh_shader = &stages[0].0;
            let linked_ms;
            let linked_ps;
            let mut ms = stage_bytes(0);
            let mut ps = stage_bytes(1);
            let requires_link = mesh_shader.translated()?.mesh_requires_link;
            let wants_link = requires_link
                || (victory_shader::emit::mesh_link_enabled()
                    && victory_shader::emit::mesh_benefits_from_link(
                        ms,
                        (!ps.is_empty()).then_some(ps),
                    )
                    .unwrap_or(false));
            let mut linked = false;
            if wants_link {
                use crate::shader_cache::{linked_shader, MeshLink};
                let pair = (|| -> Option<_> {
                    let lp = stages
                        .get(1)
                        .map(|(pixel, _)| {
                            linked_shader(
                                &pixel.container,
                                MeshLink::Pixel { masked: pixel.masked },
                            )
                        })
                        .transpose()
                        .inspect_err(|error| tracing::warn!(%error, ?shaders, "pixel signature link failed"))
                        .ok()?;
                    let pixel_dxil = lp.as_ref().map(|pixel| pixel.dxil.as_slice());
                    let lm = linked_shader(&mesh_shader.container, MeshLink::Mesh(pixel_dxil))
                        .inspect_err(|error| tracing::warn!(%error, ?shaders, "mesh signature link failed"))
                        .ok()?;
                    Some((lm, lp))
                })();
                match pair {
                    Some((lm, lp)) => {
                        linked_ms = lm;
                        linked_ps = lp;
                        ms = &linked_ms.dxil;
                        if let Some(shader) = &linked_ps {
                            ps = &shader.dxil;
                        }
                        linked = true;
                    }
                    None if requires_link => return None,
                    None => {}
                }
            }
            let name = super::library::name(
                "mesh triangles",
                &root_blob,
                &[ms, ps],
                &state,
            );
            let (pso, backed) = match mesh_pipeline(&host.device, &root, bytecode(ms), bytecode(ps), g, depth_bounds, &name, false) {
                Ok(pair) => pair,
                Err(e) => {
                    let dxils: Vec<&[u8]> = stage_dxils.iter().filter(|b| !b.is_empty()).map(Vec::as_slice).collect();
                    super::refused::failed("mesh", shaders, &e, &dxils);
                    return None;
                }
            };
            tracing::info!(?shaders, linked, "host mesh pipeline");
            crate::host::name(&pso, || format!("{shaders:?}"));
            for (s, _) in &stages {
                s.release_dxil();
            }
            let (lib_name, reload): (Option<String>, Option<PsoReloader>) = if backed {
                let r_root = SendRoot(root.clone());
                let r_ms_bytes: Option<Arc<[u8]>> = linked.then(|| Arc::from(ms));
                let r_ps_bytes: Option<Arc<[u8]>> = linked.then(|| Arc::from(ps));
                let r_ms = (!linked).then(|| Arc::clone(stages[0].0));
                let r_ps = (!linked)
                    .then(|| stages.get(1).map(|&(s, _)| Arc::clone(s)))
                    .flatten();
                let r_g = SendGraphicsState(g.clone());
                let r_name = name.clone();
                (
                    Some(name),
                    Some(Box::new(move || {
                        let host = crate::host::host()?;
                        let ms_owned;
                        let ms_bytes = match &r_ms_bytes {
                            Some(b) => b.as_ref(),
                            None => {
                                ms_owned = r_ms.as_ref()?.dxil_bytes()?;
                                ms_owned.as_slice()
                            }
                        };
                        let ps_owned;
                        let ps_bytes = match &r_ps_bytes {
                            Some(b) => b.as_ref(),
                            None => match r_ps.as_ref().and_then(|s| s.dxil_bytes()) {
                                Some(b) => {
                                    ps_owned = b;
                                    ps_owned.as_slice()
                                }
                                None => &[][..],
                            },
                        };
                        let bc = |b: &[u8]| if b.is_empty() {
                            D3D12_SHADER_BYTECODE::default()
                        } else {
                            D3D12_SHADER_BYTECODE { pShaderBytecode: b.as_ptr().cast(), BytecodeLength: b.len() }
                        };
                        mesh_pipeline(&host.device, r_root.get(), bc(ms_bytes), bc(ps_bytes), r_g.get(), depth_bounds, &r_name, true)
                            .ok()
                            .map(|(p, _)| p)
                    })),
                )
            } else {
                (None, None)
            };
            let (pso, pso_raw, last_used_ms, drawn, library_name, reload) =
                HostPipeline::init_pso_fields(pso, lib_name, reload);
            let unified_tables = build_unified_tables(&bound);
            return Some(HostPipeline {
                compute: false,
                mesh: true,
                pso,
                first_bind: FirstBind::default(),
                pso_raw,
                last_used_ms,
                drawn,
                library_name,
                reload,
                root,
                split_dispatch_sig: OnceLock::new(),
                static_data_params,
                rtas_params,
                unified_tables,
                stages: bound,
                name: format!("{shaders:?}"),
                slots: 0,
                inputs: Vec::new(),
                rects: false,
                writes_depth,
                writes_stencil,
                is_bake_shader,
                state: String::new(),
            });
        }

        // A pipeline the title makes for rectangles gets a geometry stage
        // that completes each one from the three vertices the vertex
        // shader made. Without it (refused here or by the host) the draws
        // fall back on what `draw` does for rectangles.
        let mut rect_gs = None;
        if g.topology.0 == RECTANGLES {
            let _ = stages[0].0.translated()?;
            let vs = stage_bytes(0);
            let ps = stage_bytes(1);
            match victory_shader::emit::rect_list_gs(vs, (!ps.is_empty()).then_some(ps)) {
                Ok(gs) => rect_gs = Some(gs),
                Err(e) => tracing::warn!(error = %e, ?shaders, "no rectangle geometry stage"),
            }
        }
        let mut desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
            // SAFETY: a borrowed pointer the description never releases.
            pRootSignature: unsafe { std::mem::transmute_copy(&root) },
            VS: code(0),
            PS: code(1),
            GS: rect_gs.as_ref().map_or(D3D12_SHADER_BYTECODE::default(), |gs| {
                D3D12_SHADER_BYTECODE {
                    pShaderBytecode: gs.as_ptr().cast(),
                    BytecodeLength: gs.len(),
                }
            }),
            BlendState: host_blend(&g.blend, &g.targets),
            SampleMask: g.sample_mask,
            RasterizerState: g.rasterizer,
            DepthStencilState: g.depth,
            InputLayout: D3D12_INPUT_LAYOUT_DESC {
                pInputElementDescs: g.inputs.as_ptr(),
                NumElements: g.inputs.len() as u32,
            },
            IBStripCutValue: g.strip_cut,
            // The console's rectangle and quad types draw as triangles on
            // the host (see `draw`).
            PrimitiveTopologyType: match g.topology.0 {
                RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                _ => g.topology,
            },
            NumRenderTargets: g.targets.NumRenderTargets,
            RTVFormats: g.targets.RTFormats,
            DSVFormat: g.depth_format,
            SampleDesc: g.samples,
            ..Default::default()
        };
        // A pipeline with the geometry stage has a name of its own in the
        // library; the others keep theirs.
        let name = |gs: Option<&Vec<u8>>| match gs {
            Some(gs) => super::library::name(
                "graphics rectangles",
                &root_blob,
                &[stage_bytes(0), stage_bytes(1), &gs[..]],
                &state,
            ),
            None => super::library::name(
                "graphics",
                &root_blob,
                &[stage_bytes(0), stage_bytes(1)],
                &state,
            ),
        };
        let make = |desc: &D3D12_GRAPHICS_PIPELINE_STATE_DESC, name: &str| {
            if depth_bounds {
                return graphics_depth_bounds_pipeline(&host.device, &root, desc, g.depth1(), name, false);
            }
            super::library::pipeline_tracked(
                name,
                // SAFETY: the description points at live data.
                |library, name| unsafe { library.LoadGraphicsPipeline(name, desc) },
                // SAFETY: as above.
                || unsafe { host.device.CreateGraphicsPipelineState(desc) },
            )
        };
        let mut pso_name = name(rect_gs.as_ref());
        let mut made = make(&desc, &pso_name);
        if made.is_err() && rect_gs.is_some() && !crate::memguard::deferred() {
            // The host refused the geometry stage: once more without it.
            tracing::warn!(?shaders, "host pipeline refused with the rectangle geometry stage");
            host.log_messages();
            desc.GS = D3D12_SHADER_BYTECODE::default();
            rect_gs = None;
            pso_name = name(None);
            made = make(&desc, &pso_name);
        }
        let (pso, backed) = match made {
            Ok(pair) => pair,
            Err(e) => {
                let dxils: Vec<&[u8]> = stage_dxils.iter().filter(|b| !b.is_empty()).map(Vec::as_slice).collect();
                super::refused::failed("graphics", shaders, &e, &dxils);
                if depth_bounds {
                    return None;
                }
                // SAFETY: as above.
                (super::refused::retry(shaders, &dxils, || unsafe { host.device.CreateGraphicsPipelineState(&desc) })?, false)
            }
        };
        tracing::info!(?shaders, "host pipeline");
        crate::host::name(&pso, || format!("{shaders:?}"));
        for (s, _) in &stages {
            s.release_dxil();
        }
        let (lib_name, reload): (Option<String>, Option<PsoReloader>) = if backed {
            let r_root = SendRoot(root.clone());
            let r_vs = Arc::clone(stages[0].0);
            let r_ps = stages.get(1).map(|&(s, _)| Arc::clone(s));
            let r_gs = rect_gs.clone();
            let r_g = SendGraphicsState(g.clone());
            let r_name = pso_name.clone();
            (
                Some(pso_name),
                Some(Box::new(move || {
                    let host = crate::host::host()?;
                    let vs_bytes = r_vs.dxil_bytes()?;
                    let ps_bytes = r_ps.as_ref().and_then(|s| s.dxil_bytes()).unwrap_or_default();
                    let bc = |b: &[u8]| if b.is_empty() {
                        D3D12_SHADER_BYTECODE::default()
                    } else {
                        D3D12_SHADER_BYTECODE { pShaderBytecode: b.as_ptr().cast(), BytecodeLength: b.len() }
                    };
                    let g = r_g.get();
                    let desc = D3D12_GRAPHICS_PIPELINE_STATE_DESC {
                        // SAFETY: borrowed pointer the description never releases.
                        pRootSignature: unsafe { std::mem::transmute_copy(r_root.get()) },
                        VS: bc(&vs_bytes),
                        PS: bc(&ps_bytes),
                        GS: r_gs.as_ref().map_or(D3D12_SHADER_BYTECODE::default(), |gs| bc(gs)),
                        BlendState: host_blend(&g.blend, &g.targets),
                        SampleMask: g.sample_mask,
                        RasterizerState: g.rasterizer,
                        DepthStencilState: g.depth,
                        InputLayout: D3D12_INPUT_LAYOUT_DESC {
                            pInputElementDescs: g.inputs.as_ptr(),
                            NumElements: g.inputs.len() as u32,
                        },
                        IBStripCutValue: g.strip_cut,
                        PrimitiveTopologyType: match g.topology.0 {
                            RECTANGLES | QUADS => D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
                            _ => g.topology,
                        },
                        NumRenderTargets: g.targets.NumRenderTargets,
                        RTVFormats: g.targets.RTFormats,
                        DSVFormat: g.depth_format,
                        SampleDesc: g.samples,
                        ..Default::default()
                    };
                    if depth_bounds {
                        graphics_depth_bounds_pipeline(&host.device, r_root.get(), &desc, g.depth1(), &r_name, true)
                            .ok()
                            .map(|(p, _)| p)
                    } else {
                        super::library::reload_pso(
                            &r_name,
                            // SAFETY: `desc` points at live data for the call.
                            |library, w| unsafe { library.LoadGraphicsPipeline(w, &desc) },
                            // SAFETY: as above.
                            || unsafe { host.device.CreateGraphicsPipelineState(&desc) },
                        )
                        .ok()
                    }
                })),
            )
        } else {
            (None, None)
        };
        let (pso, pso_raw, last_used_ms, drawn, library_name, reload) =
            HostPipeline::init_pso_fields(pso, lib_name, reload);
        tracing::debug!(
            ?shaders,
            depth = ?g.depth,
            depth_bounds,
            dsv = g.depth_format.0,
            targets = ?&g.targets.RTFormats[..g.targets.NumRenderTargets.min(8) as usize],
            blend = ?g.blend.RenderTarget[0],
            cull = g.rasterizer.CullMode.0,
            "host graphics state"
        );
        let unified_tables = build_unified_tables(&bound);
        Some(HostPipeline {
            compute: false,
            mesh: false,
            pso,
            first_bind: FirstBind::default(),
            pso_raw,
            last_used_ms,
            drawn,
            library_name,
            reload,
            root,
            split_dispatch_sig: OnceLock::new(),
            static_data_params,
            rtas_params,
            unified_tables,
            stages: bound,
            name: format!("{shaders:?}"),
            slots: g.slots(),
            inputs: g.elements(),
            rects: rect_gs.is_some(),
            writes_depth,
            writes_stencil,
            is_bake_shader,
            state: {
                let (d, r, b) = (&g.depth, &g.rasterizer, &g.blend.RenderTarget[0]);
                let face = |f: &D3D12_DEPTH_STENCILOP_DESC| {
                    format!(
                        "fail {} depth-fail {} pass {} func {}",
                        f.StencilFailOp.0, f.StencilDepthFailOp.0, f.StencilPassOp.0, f.StencilFunc.0
                    )
                };
                let bounds = if depth_bounds { " bounds true" } else { "" };
                format!(
                    "depth {} write {} func {}{bounds}; stencil {} read {:#x} write {:#x} front [{}] back [{}]; cull {} front-ccw {}; blend {} src {} dst {} op {} mask {:#x}",
                    d.DepthEnable.as_bool(),
                    d.DepthWriteMask.0,
                    d.DepthFunc.0,
                    d.StencilEnable.as_bool(),
                    d.StencilReadMask,
                    d.StencilWriteMask,
                    face(&d.FrontFace),
                    face(&d.BackFace),
                    r.CullMode.0,
                    r.FrontCounterClockwise.as_bool(),
                    b.BlendEnable.as_bool(),
                    b.SrcBlend.0,
                    b.DestBlend.0,
                    b.BlendOp.0,
                    b.RenderTargetWriteMask
                )
            },
        })
    }
}

/// A stream subobject: its type, then its description, pointer-aligned.
#[repr(C, align(8))]
struct Sub<T>(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE, T);

fn stream_pipeline<S>(
    device: &ID3D12Device,
    stream: &mut S,
    name: &str,
    reloading: bool,
) -> windows::core::Result<(ID3D12PipelineState, bool)> {
    use windows::core::Interface;
    let desc = D3D12_PIPELINE_STATE_STREAM_DESC {
        SizeInBytes: size_of::<S>(),
        pPipelineStateSubobjectStream: std::ptr::from_mut(stream).cast(),
    };
    let device = device.cast::<ID3D12Device2>()?;
    if reloading {
        super::library::reload_pso(
            name,
            // SAFETY: the stream holds whole subobjects pointing at live data.
            |library, name| unsafe { library.LoadPipeline(name, &desc) },
            // SAFETY: as above.
            || unsafe { device.CreatePipelineState(&desc) },
        )
        .map(|pso| (pso, true))
    } else {
        super::library::pipeline_tracked(
            name,
            // SAFETY: the stream holds whole subobjects pointing at live data.
            |library, name| unsafe { library.LoadPipeline(name, &desc) },
            // SAFETY: as above.
            || unsafe { device.CreatePipelineState(&desc) },
        )
    }
}

/// A graphics pipeline enabling the depth bounds test: `D3D12_GRAPHICS_PIPELINE_STATE_DESC`
/// has no field for `DepthBoundsTestEnable`, so it is created and loaded as a
/// pipeline-state stream with `DEPTH_STENCIL1`.
fn graphics_depth_bounds_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    d: &D3D12_GRAPHICS_PIPELINE_STATE_DESC,
    depth: D3D12_DEPTH_STENCIL_DESC1,
    name: &str,
    reloading: bool,
) -> windows::core::Result<(ID3D12PipelineState, bool)> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream {
        root: Sub<*mut std::ffi::c_void>,
        vs: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D3D12_DEPTH_STENCIL_DESC1>,
        input: Sub<D3D12_INPUT_LAYOUT_DESC>,
        strip_cut: Sub<D3D12_INDEX_BUFFER_STRIP_CUT_VALUE>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
    }
    #[repr(C)]
    struct StreamGs {
        base: Stream,
        gs: Sub<D3D12_SHADER_BYTECODE>,
    }
    let targets = D3D12_RT_FORMAT_ARRAY {
        RTFormats: d.RTVFormats,
        NumRenderTargets: d.NumRenderTargets,
    };
    let base = Stream {
        root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
        vs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_VS, d.VS),
        ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, d.PS),
        blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, d.BlendState),
        mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, d.SampleMask),
        raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, d.RasterizerState),
        depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, depth),
        input: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_INPUT_LAYOUT, d.InputLayout),
        strip_cut: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_IB_STRIP_CUT_VALUE, d.IBStripCutValue),
        topology: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY, d.PrimitiveTopologyType),
        targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, targets),
        dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, d.DSVFormat),
        samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, d.SampleDesc),
    };
    if d.GS.pShaderBytecode.is_null() {
        let mut stream = base;
        stream_pipeline(device, &mut stream, name, reloading)
    } else {
        let mut stream = StreamGs {
            base,
            gs: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_GS, d.GS),
        };
        stream_pipeline(device, &mut stream, name, reloading)
    }
}

/// A mesh pipeline from the title's graphics state: the pipeline-state
/// stream form (no input layout).
///
/// The stream names a triangle topology, which D3D12 does not need for a
/// mesh shader: without it the pipeline library refuses to load a stored
/// pipeline with the very stream it was made from (`E_INVALIDARG`; debug
/// layer message 972, "does not match the one used to create the PSO"), so
/// every mesh pipeline was compiled again, and its store then refused (970,
/// "already exists"). The translation makes triangle mesh shaders only
/// (`mesh_prologue` refuses others), and the debug layer wants the two to
/// agree (1323).
#[allow(clippy::too_many_arguments)]
fn mesh_pipeline(
    device: &ID3D12Device,
    root: &ID3D12RootSignature,
    ms: D3D12_SHADER_BYTECODE,
    ps: D3D12_SHADER_BYTECODE,
    g: &GraphicsState,
    depth_bounds: bool,
    name: &str,
    reloading: bool,
) -> windows::core::Result<(ID3D12PipelineState, bool)> {
    use windows::core::Interface;
    #[repr(C)]
    struct Stream<D> {
        root: Sub<*mut std::ffi::c_void>,
        ms: Sub<D3D12_SHADER_BYTECODE>,
        ps: Sub<D3D12_SHADER_BYTECODE>,
        blend: Sub<D3D12_BLEND_DESC>,
        mask: Sub<u32>,
        raster: Sub<D3D12_RASTERIZER_DESC>,
        depth: Sub<D>,
        targets: Sub<D3D12_RT_FORMAT_ARRAY>,
        dsv: Sub<DXGI_FORMAT>,
        samples: Sub<DXGI_SAMPLE_DESC>,
        topology: Sub<D3D12_PRIMITIVE_TOPOLOGY_TYPE>,
    }
    let build = |depth: Sub<_>| {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, g.sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth,
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, reloading)
    };
    if depth_bounds {
        let mut stream = Stream {
            root: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_ROOT_SIGNATURE, root.as_raw()),
            ms: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_MS, ms),
            ps: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PS, ps),
            blend: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_BLEND, host_blend(&g.blend, &g.targets)),
            mask: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_MASK, g.sample_mask),
            raster: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RASTERIZER, g.rasterizer),
            depth: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL1, g.depth1()),
            targets: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_RENDER_TARGET_FORMATS, g.targets),
            dsv: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL_FORMAT, g.depth_format),
            samples: Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_SAMPLE_DESC, g.samples),
            topology: Sub(
                D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_PRIMITIVE_TOPOLOGY,
                D3D12_PRIMITIVE_TOPOLOGY_TYPE_TRIANGLE,
            ),
        };
        stream_pipeline(device, &mut stream, name, reloading)
    } else {
        build(Sub(D3D12_PIPELINE_STATE_SUBOBJECT_TYPE_DEPTH_STENCIL, g.depth))
    }
}

/// Every field of `D3D12_STATIC_SAMPLER_DESC` is encoded into [`root_sig_key`].
const _: () = assert!(size_of::<D3D12_STATIC_SAMPLER_DESC>() == 13 * 4);

/// Stack-inline word buffer for root-signature cache lookups, avoiding heap
/// allocation on cache hits.
struct RootSigKeyBuf {
    inline: [u32; 256],
    len: usize,
    spill: Vec<u32>,
}

impl RootSigKeyBuf {
    fn new() -> Self {
        Self {
            inline: [0; 256],
            len: 0,
            spill: Vec::new(),
        }
    }

    fn push(&mut self, word: u32) {
        if self.spill.is_empty() {
            if self.len < self.inline.len() {
                self.inline[self.len] = word;
                self.len += 1;
                return;
            }
            self.spill.reserve(self.inline.len() * 2);
            self.spill.extend_from_slice(&self.inline);
        }
        self.spill.push(word);
    }

    fn extend<const N: usize>(&mut self, words: [u32; N]) {
        for w in words {
            self.push(w);
        }
    }

    fn as_slice(&self) -> &[u32] {
        if self.spill.is_empty() {
            &self.inline[..self.len]
        } else {
            &self.spill
        }
    }

    fn into_boxed_slice(self) -> Box<[u32]> {
        if self.spill.is_empty() {
            self.inline[..self.len].into()
        } else {
            self.spill.into_boxed_slice()
        }
    }
}

/// Builds a lossless, self-delimiting key over `device`, `flags`, `params`,
/// and `samplers` (`None` if a table parameter carries a null range pointer
/// with a non-zero range count or an unknown parameter type).
fn root_sig_key(
    device: &ID3D12Device,
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
) -> Option<RootSigKeyBuf> {
    use windows::core::Interface;
    let mut key = RootSigKeyBuf::new();
    let raw = device.as_raw() as usize as u64;
    key.extend([
        raw as u32,
        (raw >> 32) as u32,
        flags.0 as u32,
        params.len() as u32,
    ]);
    for p in params {
        key.extend([p.ParameterType.0 as u32, p.ShaderVisibility.0 as u32]);
        match p.ParameterType {
            D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS => {
                // SAFETY: `ParameterType` selects `Constants`.
                let c = unsafe { p.Anonymous.Constants };
                key.extend([c.ShaderRegister, c.RegisterSpace, c.Num32BitValues]);
            }
            D3D12_ROOT_PARAMETER_TYPE_CBV
            | D3D12_ROOT_PARAMETER_TYPE_SRV
            | D3D12_ROOT_PARAMETER_TYPE_UAV => {
                // SAFETY: `ParameterType` selects `Descriptor`.
                let d = unsafe { p.Anonymous.Descriptor };
                key.extend([d.ShaderRegister, d.RegisterSpace, d.Flags.0 as u32]);
            }
            D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE => {
                // SAFETY: `ParameterType` selects `DescriptorTable`.
                let t = unsafe { p.Anonymous.DescriptorTable };
                if t.NumDescriptorRanges > 0 && t.pDescriptorRanges.is_null() {
                    return None;
                }
                key.push(t.NumDescriptorRanges);
                if t.NumDescriptorRanges > 0 {
                    // SAFETY: caller supplies `NumDescriptorRanges` live ranges.
                    let ranges = unsafe {
                        std::slice::from_raw_parts(t.pDescriptorRanges, t.NumDescriptorRanges as usize)
                    };
                    for r in ranges {
                        key.extend([
                            r.RangeType.0 as u32,
                            r.NumDescriptors,
                            r.BaseShaderRegister,
                            r.RegisterSpace,
                            r.Flags.0 as u32,
                            r.OffsetInDescriptorsFromTableStart,
                        ]);
                    }
                }
            }
            _ => return None,
        }
    }
    key.push(samplers.len() as u32);
    for s in samplers {
        key.extend([
            s.Filter.0 as u32,
            s.AddressU.0 as u32,
            s.AddressV.0 as u32,
            s.AddressW.0 as u32,
            s.MipLODBias.to_bits(),
            s.MaxAnisotropy,
            s.ComparisonFunc.0 as u32,
            s.BorderColor.0 as u32,
            s.MinLOD.to_bits(),
            s.MaxLOD.to_bits(),
            s.ShaderRegister,
            s.RegisterSpace,
            s.ShaderVisibility.0 as u32,
        ]);
    }
    Some(key)
}

struct CachedRootSig {
    /// Retains the parent device so its COM interface pointer stays live
    /// (`refcount >= 1`) and can never be reused for a later device (`ABA`
    /// across standalone test devices).
    _device: ID3D12Device,
    root: ID3D12RootSignature,
    blob: Arc<[u8]>,
}

// SAFETY: D3D12 devices and root signatures are free-threaded COM objects;
// `blob` is an immutable `Arc<[u8]>`.
unsafe impl Send for CachedRootSig {}
// SAFETY: as above; concurrent readers only clone `root` and `blob`.
unsafe impl Sync for CachedRootSig {}

type RootSigMap = std::collections::HashMap<Box<[u32]>, CachedRootSig>;

static ROOT_SIGNATURES: std::sync::RwLock<Option<RootSigMap>> = std::sync::RwLock::new(None);

/// Computes exact D3D12 Root Signature 1.1 stage-access & input-layout flags
/// so the driver omits root-parameter allocation/upload for absent graphics
/// stages (`HS`/`DS`/`GS`/`AS`, `VS` on mesh pipelines, `MS` on VS pipelines,
/// and `PS` on depth-only passes).
fn root_signature_flags(
    compute: bool,
    mesh: bool,
    has_ps: bool,
    mesh_tier_supported: bool,
) -> D3D12_ROOT_SIGNATURE_FLAGS {
    let base = D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
    if compute {
        return base;
    }
    // `rect_gs` (synthetic rectangle expander) accesses zero root parameters.
    let mut flags = base
        | D3D12_ROOT_SIGNATURE_FLAG_DENY_HULL_SHADER_ROOT_ACCESS
        | D3D12_ROOT_SIGNATURE_FLAG_DENY_DOMAIN_SHADER_ROOT_ACCESS
        | D3D12_ROOT_SIGNATURE_FLAG_DENY_GEOMETRY_SHADER_ROOT_ACCESS;
    if mesh {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_VERTEX_SHADER_ROOT_ACCESS
            | D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS;
    } else {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT;
        if mesh_tier_supported {
            flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_AMPLIFICATION_SHADER_ROOT_ACCESS
                | D3D12_ROOT_SIGNATURE_FLAG_DENY_MESH_SHADER_ROOT_ACCESS;
        }
    }
    if !has_ps {
        flags |= D3D12_ROOT_SIGNATURE_FLAG_DENY_PIXEL_SHADER_ROOT_ACCESS;
    }
    flags
}

fn root_signature_with_flags(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
) -> windows::core::Result<(ID3D12RootSignature, Arc<[u8]>)> {
    root_signature_with_flags_in(device, params, samplers, flags, true, &ROOT_SIGNATURES)
}

#[cfg_attr(not(test), allow(dead_code))]
fn root_signature(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
) -> windows::core::Result<(ID3D12RootSignature, Arc<[u8]>)> {
    root_signature_in(device, params, samplers, compute, true, &ROOT_SIGNATURES)
}

#[cfg_attr(not(test), allow(dead_code))]
fn root_signature_in(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    compute: bool,
    cached: bool,
    cache: &std::sync::RwLock<Option<RootSigMap>>,
) -> windows::core::Result<(ID3D12RootSignature, Arc<[u8]>)> {
    let input = if compute {
        D3D12_ROOT_SIGNATURE_FLAG_NONE
    } else {
        D3D12_ROOT_SIGNATURE_FLAG_ALLOW_INPUT_ASSEMBLER_INPUT_LAYOUT
    };
    let flags = input
        | D3D12_ROOT_SIGNATURE_FLAG_CBV_SRV_UAV_HEAP_DIRECTLY_INDEXED
        | D3D12_ROOT_SIGNATURE_FLAG_SAMPLER_HEAP_DIRECTLY_INDEXED;
    root_signature_with_flags_in(device, params, samplers, flags, cached, cache)
}

fn root_signature_with_flags_in(
    device: &ID3D12Device,
    params: &[D3D12_ROOT_PARAMETER1],
    samplers: &[D3D12_STATIC_SAMPLER_DESC],
    flags: D3D12_ROOT_SIGNATURE_FLAGS,
    cached: bool,
    cache: &std::sync::RwLock<Option<RootSigMap>>,
) -> windows::core::Result<(ID3D12RootSignature, Arc<[u8]>)> {
    let key = cached.then(|| root_sig_key(device, flags, params, samplers)).flatten();
    if let Some(key) = &key
        && let Some(entry) = cache
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            .and_then(|m| m.get(key.as_slice()))
    {
        return Ok((entry.root.clone(), entry.blob.clone()));
    }
    let desc = D3D12_VERSIONED_ROOT_SIGNATURE_DESC {
        Version: windows::Win32::Graphics::Direct3D12::D3D_ROOT_SIGNATURE_VERSION_1_1,
        Anonymous: D3D12_VERSIONED_ROOT_SIGNATURE_DESC_0 {
            Desc_1_1: D3D12_ROOT_SIGNATURE_DESC1 {
                NumParameters: params.len() as u32,
                pParameters: params.as_ptr(),
                NumStaticSamplers: samplers.len() as u32,
                pStaticSamplers: samplers.as_ptr(),
                Flags: flags,
            },
        },
    };
    // SAFETY: the description points at live arrays; the blob is read in
    // full before it is released.
    let (root, blob) = unsafe {
        let mut blob: Option<ID3DBlob> = None;
        let mut error: Option<ID3DBlob> = None;
        if let Err(e) = D3D12SerializeVersionedRootSignature(&desc, &mut blob, Some(&mut error)) {
            if let Some(error) = error {
                let text = std::slice::from_raw_parts(
                    error.GetBufferPointer().cast::<u8>(),
                    error.GetBufferSize(),
                );
                tracing::warn!("root signature: {}", String::from_utf8_lossy(text));
            }
            return Err(e);
        }
        let blob = blob.ok_or_else(windows::core::Error::empty)?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        let made: ID3D12RootSignature = device.CreateRootSignature(0, bytes)?;
        (made, Arc::<[u8]>::from(bytes))
    };
    if let Some(key) = key {
        let mut guard = cache.write().unwrap_or_else(|e| e.into_inner());
        let entry = guard
            .get_or_insert_with(std::collections::HashMap::new)
            .entry(key.into_boxed_slice())
            .or_insert_with(|| CachedRootSig {
                _device: device.clone(),
                root,
                blob,
            });
        return Ok((entry.root.clone(), entry.blob.clone()));
    }
    Ok((root, blob))
}

#[cfg(test)]
#[path = "../../tests/unit/pipeline/host.rs"]
mod tests;
