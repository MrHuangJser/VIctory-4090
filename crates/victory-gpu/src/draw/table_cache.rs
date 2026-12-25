//! Zero-allocation descriptor-table staging (`Few`, `ReadyReader`, `FreshTable`, `RecordHash`) and cached command signatures.

use super::*;

/// The host command signature for one argument of `kind` with records
/// `stride` bytes apart (no root arguments, so no root signature), made
/// once and cached per thread as a `'static` reference (zero COM refcount
/// traffic per indirect execution and zero COM calls during thread teardown).
pub(super) fn host_signature(kind: u32, stride: u32) -> Option<&'static ID3D12CommandSignature> {
    type Entry = ((u32, u32), &'static ID3D12CommandSignature);
    static MADE: std::sync::Mutex<Vec<Entry>> = std::sync::Mutex::new(Vec::new());
    thread_local! {
        static CACHE: std::cell::RefCell<Vec<Entry>> = const { std::cell::RefCell::new(Vec::new()) };
    }
    let key = (kind, stride);
    if let Ok(Some(sig)) = CACHE.try_with(|cache| {
        cache
            .borrow()
            .iter()
            .find_map(|&(k, s)| (k == key).then_some(s))
    }) {
        return Some(sig);
    }
    let sig = {
        let mut made = MADE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(&(_, s)) = made.iter().find(|&&(k, _)| k == key) {
            s
        } else {
            let argument = D3D12_INDIRECT_ARGUMENT_DESC {
                Type: D3D12_INDIRECT_ARGUMENT_TYPE(kind as i32),
                ..Default::default()
            };
            let desc = D3D12_COMMAND_SIGNATURE_DESC {
                ByteStride: stride,
                NumArgumentDescs: 1,
                pArgumentDescs: &argument,
                NodeMask: 0,
            };
            let mut signature: Option<ID3D12CommandSignature> = None;
            // SAFETY: a description of one argument; no root arguments.
            let result = unsafe {
                crate::host::host()?.device.CreateCommandSignature(
                    &desc,
                    None::<&ID3D12RootSignature>,
                    &mut signature,
                )
            };
            if let Err(e) = result {
                once!(error = %e, kind, stride, "host command signature refused");
                return None;
            }
            let sig: &'static ID3D12CommandSignature = Box::leak(Box::new(signature?));
            made.push((key, sig));
            sig
        }
    };
    let _ = CACHE.try_with(|cache| {
        let mut cache = cache.borrow_mut();
        if !cache.iter().any(|&(k, _)| k == key) {
            cache.push((key, sig));
        }
    });
    Some(sig)
}

/// Gets what a shader reads or writes through a view ready: buffer data
/// copied, textures moved to the state they need.
pub(crate) fn view_kind(view: &View) -> Option<ResourceType> {
    match view {
        View::Shader(..) | View::Placed(false, ..) => Some(ResourceType::Srv),
        View::Unordered(..) | View::Placed(true, ..) => Some(ResourceType::Uav),
        _ => None,
    }
}

/// The host state a depth view needs of its texture: the read state if the
/// view writes no plane the format has (the title's read-only flags), else
/// the write state.
/// shortcut: whole textures have one state, so a view that writes one of
/// two planes counts as writing.
pub(super) fn depth_state(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> u32 {
    // D16_UNORM and D32_FLOAT: depth formats without a stencil plane.
    const ONE_PLANE: [i32; 2] = [55, 40];
    let Some(desc) = desc else {
        return DEPTH_WRITE;
    };
    let format = if desc.Format.0 == 0 {
        // SAFETY: a live texture; a view without a format has its own.
        unsafe { texture.GetDesc() }.Format.0
    } else {
        desc.Format.0
    };
    let mut needed = D3D12_DSV_FLAG_READ_ONLY_DEPTH.0;
    if !ONE_PLANE.contains(&format) {
        needed |= D3D12_DSV_FLAG_READ_ONLY_STENCIL.0;
    }
    if desc.Flags.0 & needed == needed {
        DEPTH_READ
    } else {
        DEPTH_WRITE
    }
}

/// A few things, up to `N` of them without memory of the heap: what a draw's
/// tables are gone through with, some six lists a stage.
pub(crate) struct Few<T, const N: usize> {
    pub(super) few: [T; N],
    pub(super) len: usize,
    /// All of them, if they are more.
    pub(super) many: Vec<T>,
}

impl<T: Copy + Default, const N: usize> Default for Few<T, N> {
    fn default() -> Self {
        Few { few: [T::default(); N], len: 0, many: Vec::new() }
    }
}

impl<T: Copy, const N: usize> Few<T, N> {
    #[inline]
    pub(super) fn push(&mut self, what: T) {
        if self.many.is_empty() && self.len < N {
            self.few[self.len] = what;
            self.len += 1;
        } else {
            if self.many.is_empty() {
                self.many.extend_from_slice(&self.few);
            }
            self.many.push(what);
        }
    }

    #[inline]
    pub(super) fn dedup(&mut self)
    where
        T: PartialEq,
    {
        if self.many.is_empty() {
            if self.len <= 1 {
                return;
            }
            let mut write = 1;
            for read in 1..self.len {
                if self.few[read] != self.few[write - 1] {
                    self.few[write] = self.few[read];
                    write += 1;
                }
            }
            self.len = write;
        } else {
            self.many.dedup();
            if self.many.len() <= N {
                let n = self.many.len();
                self.few[..n].copy_from_slice(&self.many);
                self.len = n;
                self.many.clear();
            }
        }
    }
}

impl<T: PartialEq, const N: usize> PartialEq for Few<T, N> {
    fn eq(&self, other: &Self) -> bool {
        **self == **other
    }
}

impl<T: Eq, const N: usize> Eq for Few<T, N> {}

impl<T: std::fmt::Debug, const N: usize> std::fmt::Debug for Few<T, N> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_list().entries(self.iter()).finish()
    }
}

impl<T, const N: usize> std::ops::Deref for Few<T, N> {
    type Target = [T];
    #[inline]
    fn deref(&self) -> &[T] {
        if self.many.is_empty() { &self.few[..self.len] } else { &self.many }
    }
}

impl<T, const N: usize> std::ops::DerefMut for Few<T, N> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [T] {
        if self.many.is_empty() { &mut self.few[..self.len] } else { &mut self.many }
    }
}

/// A reader whose entries of a [`FreshTable`] were brought up to date at the
/// table's epoch, plus whether those entries read the tested depth target.
#[derive(Clone, Copy, Default)]
pub(super) struct ReadyReader {
    pub(super) plan: usize,
    pub(super) tested_depth: usize,
    pub(super) direct_len: u32,
    pub(super) stores: bool,
    pub(super) image_stores: bool,
    pub(super) depth: bool,
}

impl ReadyReader {
    #[inline]
    pub(super) fn same_reader(&self, other: &Self) -> bool {
        self.plan == other.plan
            && self.direct_len == other.direct_len
            && self.stores == other.stores
            && self.image_stores == other.image_stores
            && self.tested_depth == other.tested_depth
    }
}

/// Inline-1 / spilled-Vec storage for [`FreshTable`]'s ready readers in
/// exactly 24 bytes so `((u64, u32, u64), FreshTable)` stays inside one
/// 64-byte cache line while avoiding heap allocations for the 99% 0- and
/// 1-reader tables.
pub(super) union ReadyStorage {
    empty: (),
    one: ReadyReader,
    many: std::mem::ManuallyDrop<Vec<ReadyReader>>,
}

#[repr(u8)]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ReadyMode {
    Empty = 0,
    One = 1,
    Many = 2,
}

/// A table made afresh in dynamic slots, in a list ([`State::tables`]).
pub(super) struct FreshTable {
    pub(super) first: u32,
    pub(super) mode: ReadyMode,
    /// True when every non-CBV slot in this table is a read-only buffer SRV
    /// (`listed.is_buffer_srv`), allowing `find_ready` to validate against
    /// `list.write_epoch() + watch::changes()` across texture state barriers,
    /// indirect batch opens, and `tested_depth` changes.
    pub(super) buf_only: bool,
    /// True once `HostHeap::strides` has been populated for this table's
    /// dynamic slots (`first..first+n`). Stages without `SLOT_STRIDES` /
    /// `SLOT_TABLE_STRIDES` skip WC stride writes; if a later stride-reading
    /// stage reuses this table, its strides are backfilled on demand.
    pub(super) strides_written: bool,
    /// The list's epoch ([`HostList::epoch`], or [`HostList::write_epoch`] when
    /// `buf_only`) at which all its entries that these readers read were brought
    /// up to date, and whether that read the tested depth target.
    pub(super) epoch: u64,
    pub(super) ready: ReadyStorage,
}

impl Drop for FreshTable {
    fn drop(&mut self) {
        if self.mode == ReadyMode::Many {
            // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many`
            // is the active union variant and has not been dropped yet.
            unsafe { std::mem::ManuallyDrop::drop(&mut self.ready.many) };
        }
    }
}

impl FreshTable {
    #[inline]
    pub(super) fn new(first: u32, buf_only: bool, strides_written: bool) -> Self {
        Self {
            first,
            mode: ReadyMode::Empty,
            buf_only,
            strides_written,
            epoch: 0,
            ready: ReadyStorage { empty: () },
        }
    }

    #[cfg(test)]
    #[inline]
    pub(super) fn ready_slice(&self) -> &[ReadyReader] {
        match self.mode {
            ReadyMode::Empty => &[],
            // SAFETY: `self.mode == ReadyMode::One` guarantees `self.ready.one` is initialized.
            ReadyMode::One => std::slice::from_ref(unsafe { &self.ready.one }),
            // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is initialized.
            ReadyMode::Many => unsafe { self.ready.many.as_slice() },
        }
    }

    #[cfg(test)]
    pub(super) fn ready_capacity(&self) -> usize {
        match self.mode {
            ReadyMode::Empty | ReadyMode::One => 0,
            // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is initialized.
            ReadyMode::Many => unsafe { self.ready.many.capacity() },
        }
    }

    #[inline]
    pub(super) fn find_ready(&self, epoch: u64, reader: &ReadyReader) -> Option<bool> {
        if self.epoch != epoch {
            return None;
        }
        match self.mode {
            ReadyMode::Empty => None,
            ReadyMode::One => {
                // SAFETY: `self.mode == ReadyMode::One` guarantees `self.ready.one` is initialized.
                let one = unsafe { &self.ready.one };
                one.same_reader(reader).then_some(one.depth)
            }
            ReadyMode::Many => {
                // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is initialized.
                unsafe { self.ready.many.as_slice() }
                    .iter()
                    .find(|r| r.same_reader(reader))
                    .map(|r| r.depth)
            }
        }
    }

    #[inline]
    pub(super) fn note_ready(&mut self, epoch: u64, mut reader: ReadyReader, depth: bool) {
        reader.depth = depth;
        if self.epoch != epoch {
            self.epoch = epoch;
            match self.mode {
                ReadyMode::Empty | ReadyMode::One => {
                    self.ready = ReadyStorage { one: reader };
                    self.mode = ReadyMode::One;
                }
                ReadyMode::Many => {
                    // Preserve existing heap Vec capacity across epoch resets.
                    // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is active.
                    let vec = unsafe { &mut *self.ready.many };
                    vec.clear();
                    vec.push(reader);
                }
            }
            return;
        }
        match self.mode {
            ReadyMode::Empty => {
                self.ready = ReadyStorage { one: reader };
                self.mode = ReadyMode::One;
            }
            ReadyMode::One => {
                // SAFETY: `self.mode == ReadyMode::One` guarantees `self.ready.one` is active.
                let first = unsafe { self.ready.one };
                let mut vec = Vec::with_capacity(4);
                vec.push(first);
                vec.push(reader);
                self.ready = ReadyStorage { many: std::mem::ManuallyDrop::new(vec) };
                self.mode = ReadyMode::Many;
            }
            ReadyMode::Many => {
                // SAFETY: `self.mode == ReadyMode::Many` guarantees `self.ready.many` is active.
                let vec = unsafe { &mut *self.ready.many };
                if vec.len() < 16 {
                    vec.push(reader);
                }
            }
        }
    }
}

/// Whether an entry of a table not made afresh, read again in a list for the
/// same reader with nothing changed in the list since, is left as it is
/// (`VICTORY_TABLE_SAME`, default on; `0` re-walks every entry on every draw).
/// Uses separate `SAME_BUF_ENTRIES` (`write_epoch`) and `SAME_ENTRIES` (`epoch`,
/// `tested_depth`, and write flags) caches for non-UAV entries and skips
/// caching whenever residency staging deferred.
pub(super) fn table_same() -> bool {
    crate::toggled!("VICTORY_TABLE_SAME")
}

/// Fast 64-bit hash of descriptor record words (`~200K` slots/frame).
#[derive(Default)]
pub(super) struct RecordHash(#[cfg(test)] pub(super) u64);

impl RecordHash {
    #[cfg(test)]
    #[inline]
    pub(super) fn add(&mut self, [a, b, c]: [u32; 3]) {
        const K1: u64 = 0x9e37_79b9_7f4a_7c15;
        const K2: u64 = 0x517c_c1b7_2722_0a95;
        let lo = (u64::from(a) << 32) | u64::from(b);
        let h = (self.0 ^ lo.wrapping_add(K2) ^ u64::from(c).rotate_left(17)).wrapping_mul(K1);
        self.0 = h ^ (h >> 31);
    }

    /// Hashes `n` consecutive 32-byte descriptor slots starting at `table`
    /// (first 12 bytes `[u32; 3]` of each slot) using two independent multiply
    /// lanes and unaligned `u64`+`u32` loads to hide `imul` latency on the
    /// ~40K/frame fresh-table lookup path without spilling slot headers to the
    /// stack.
    ///
    /// # Safety
    /// `table` must point to at least `n` readable 32-byte descriptor slots in
    /// title memory.
    #[inline]
    pub(super) unsafe fn hash_slots(table: u64, n: u32) -> u64 {
        const K1: u64 = 0x9e37_79b9_7f4a_7c15;
        const K2: u64 = 0x517c_c1b7_2722_0a95;
        let mut h0 = K1;
        let mut h1 = u64::from(n).wrapping_mul(K2);
        let mut ptr = table as *const u8;
        let mut rem = n;
        while rem >= 2 {
            // SAFETY: caller guarantees `rem >= 2` readable 32-byte slots from `ptr`.
            let (ab0, c0, ab1, c1) = unsafe {
                (
                    ptr.cast::<u64>().read_unaligned(),
                    ptr.add(8).cast::<u32>().read_unaligned(),
                    ptr.add(32).cast::<u64>().read_unaligned(),
                    ptr.add(40).cast::<u32>().read_unaligned(),
                )
            };
            let x0 = (h0 ^ ab0.wrapping_add(K2) ^ u64::from(c0).rotate_left(17)).wrapping_mul(K1);
            let x1 = (h1 ^ ab1.wrapping_add(K1) ^ u64::from(c1).rotate_left(17)).wrapping_mul(K2);
            h0 = x0 ^ (x0 >> 31);
            h1 = x1 ^ (x1 >> 31);
            // SAFETY: advancing by 2 slots within caller-guaranteed span.
            ptr = unsafe { ptr.add(64) };
            rem -= 2;
        }
        if rem != 0 {
            // SAFETY: caller guarantees 1 remaining readable 32-byte slot at `ptr`.
            let (ab0, c0) = unsafe {
                (
                    ptr.cast::<u64>().read_unaligned(),
                    ptr.add(8).cast::<u32>().read_unaligned(),
                )
            };
            let x0 = (h0 ^ ab0.wrapping_add(K2) ^ u64::from(c0).rotate_left(17)).wrapping_mul(K1);
            h0 = x0 ^ (x0 >> 31);
        }
        let h = (h0 ^ h1.rotate_left(23)).wrapping_mul(K1);
        h ^ (h >> 31)
    }
}

#[allow(dead_code)]
pub(super) fn readable(list: &HostList, kind: ResourceType, view: &View) {
    readable_uav(list, kind, view, STORES.get(), IMAGE_STORES.get());
}

/// Fast-path `readable_uav` for entries cached in `ListViews`: non-texture
/// buffer views with a pre-resolved `buf_copy` refresh/declare writes directly
/// without `placed_texture`, `buffer_copy`, `shadow::find`, `Arc::clone`, or
/// texture state/alias/seed checks. Any texture view (including `View::Unordered`
/// texture UAVs, where `is_texture_view` is false!) has `buf_copy == None` and
/// falls through to full `readable_uav`.
pub(super) fn readable_listed_uav(
    list: &HostList,
    kind: ResourceType,
    view: Option<&View>,
    buf_copy: Option<(&std::sync::Arc<crate::shadow::Shadow>, u64, u64)>,
    buf_stores: bool,
    img_stores: bool,
) {
    if let Some((shadow, address, len)) = buf_copy {
        shadow.refresh(list, address, len);
        if kind == ResourceType::Uav {
            if buf_stores {
                shadow.shader_writes(list, address, len, 0);
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
        return;
    }
    if let Some(view) = view {
        readable_uav(list, kind, view, buf_stores, img_stores);
    }
}

pub(super) fn readable_uav(list: &HostList, kind: ResourceType, view: &View, buf_stores: bool, img_stores: bool) {
    #[cfg(feature = "diagnostics")]
    let mut mark = crate::copystat::stage_mark();
    const UNORDERED_ACCESS: u32 = 0x8;
    let placed = crate::descriptor::host::placed_texture(view);
    let view = placed.as_ref().unwrap_or(view);
    // Buffer views read title memory: their range is copied at submission;
    // what shaders write through unordered access goes back to it after.
    if placed.is_none()
        && let Some((shadow, address, len)) = crate::descriptor::host::buffer_copy(view)
    {
        shadow.refresh(list, address, len);
        if kind == ResourceType::Uav {
            // A shader that cannot store to this buffer leaves the range as
            // the title has it: nothing to find afterwards.
            if buf_stores {
                shadow.shader_writes(list, address, len, 0);
            } else {
                #[cfg(feature = "diagnostics")]
                {
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOut, 1);
                    crate::copystat::add(crate::copystat::C::GpuWritesLeftOutBytes, len);
                }
            }
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("rd.buffer", &mut mark);
        return;
    }
    #[cfg(feature = "diagnostics")]
    crate::copystat::stage("rd.buffer", &mut mark);
    match (view, kind) {
        (View::Shader(resource, _), ResourceType::Srv) => {
            // A view the title placed, in another format, in the memory of
            // a texture the host writes: that texture's texels, copied on
            // the host (title memory does not have them).
            crate::texture::seed_pending(list, *resource as This);
            let aliased = crate::resource::alias_of(*resource as This)
                .is_some_and(|source| crate::texture::alias(list, *resource as This, source.get()));
            if !aliased
                && let Some(t) = crate::resource::host_copy(*resource as This)
                && t.flags() & 0x7 == 0
            {
                // (A texture the title writes: no target, depth or unordered
                // access, `crate::texture::title_written`.)
                // Of a texture the title placed, the levels the view shows.
                let first = match (&placed, view) {
                    (Some(_), View::Shader(_, Some(desc))) => crate::resource::first_mip(desc),
                    _ => 0,
                };
                crate::texture::upload_from(list, *resource as This, first);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.texture", &mut mark);
            // A depth texture shaders also write: what they wrote, first.
            list.twin_use(*resource as This, false, false);
            // The depth target the draw only tests is read in both ways at
            // once: both read states, which its preparation asks for too.
            let (tested, _) = TESTED_DEPTH.get();
            let state = if tested != 0 && tested == *resource {
                TESTED_DEPTH.set((tested, true));
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            if !crate::barriers::title_enhanced() || !list.keep_enhanced_title(*resource as This) {
                crate::list::queue_state(list, *resource as This, state);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.state", &mut mark);
            // `VICTORY_DUMP_READS=1`: textures shaders read are dumped with the targets too
            // (a pass's input written in an earlier frame, which no pass of the frame writes).
            #[cfg(feature = "diagnostics")]
            {
                static READS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
                // Only textures the card writes (targets, depth, unordered access), not materials.
                if *READS.get_or_init(|| crate::switch::on("VICTORY_DUMP_READS"))
                    && crate::resource::host_copy(*resource as This).is_some_and(|t| t.flags() & 0x7 != 0)
                {
                    crate::capture::note_target(*resource as This);
                }
            }
            #[cfg(feature = "diagnostics")]
            if tracing::enabled!(tracing::Level::DEBUG)
                && let Some(t) = crate::resource::host_resource(*resource as This)
            {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                if d.Flags.0 & 7 == 0 {
                    tracing::debug!(
                        resource = format_args!("{resource:#x}"),
                        ?d,
                        "a shader reads a texture the title fills"
                    );
                }
            }
        }
        (View::Unordered(resource, _, _), ResourceType::Uav) => {
            let img_writes = img_stores;
            #[cfg(feature = "diagnostics")]
            if img_writes {
                crate::capture::note_target(*resource as This);
            }
            if img_writes {
                // Some compute-written textures are also read by the title CPU.
                list.texture_written(*resource as This);
            }
            // Unordered access to a depth texture is its colour twin's.
            if !list.twin_use(*resource as This, true, img_writes)
                && (!crate::barriers::title_enhanced()
                    || !list.keep_enhanced_title(*resource as This))
            {
                crate::list::queue_state(list, *resource as This, UNORDERED_ACCESS);
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("rd.uav", &mut mark);
        }
        _ => {}
    }
}

/// The pixel shaders whose draws get their slots listed
/// ([`State::slots_text`]): `VICTORY_LIST_SLOTS`, hash prefixes separated
/// by commas. None by default.
#[cfg(feature = "diagnostics")]
pub(super) fn list_slots() -> &'static [String] {
    static LIST: std::sync::OnceLock<Vec<String>> = std::sync::OnceLock::new();
    LIST.get_or_init(|| {
        std::env::var("VICTORY_LIST_SLOTS")
            .unwrap_or_default()
            .split(',')
            .map(|s| s.trim().to_ascii_lowercase())
            .filter(|s| !s.is_empty())
            .collect()
    })
}

/// A fingerprint of the 4 KiB of title memory at `at` (FNV-1a, 64 bits; of
/// 4 KiB of zeros it is always the same value, which `slots.py` knows), or
/// "unreadable".
#[cfg(feature = "diagnostics")]
pub(super) fn print_4k(at: u64) -> String {
    let mut bytes = [0u8; 4096];
    if at == 0 || !crate::host::read_into(at as *const u8, &mut bytes) {
        return "unreadable".into();
    }
    let mut hash = 0xcbf2_9ce4_8422_2325_u64;
    for b in bytes {
        hash = (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// The `bytes` of title memory at `at`: how many are mapped, and the
/// fingerprints of the first and the last 4 KiB (a texture's smallest
/// levels lie first, its largest last).
#[cfg(feature = "diagnostics")]
pub(super) fn memory_state(at: u64, bytes: u64) -> String {
    let mapped = crate::texture::mapped_bytes(at as *const u8, bytes as usize);
    let last = at + bytes.saturating_sub(4096);
    format!("memory={at:#x} mapped={mapped}/{bytes} first4k={} last4k={}", print_4k(at), print_4k(last))
}

/// Title texture `this` for the frame listing: its size, whether it has a
/// host copy (not made here), its staging buffer's state, whether the host
/// copied into it, and its memory ([`memory_state`]).
#[cfg(feature = "diagnostics")]
pub(super) fn texture_state(this: This) -> String {
    let Some((at, desc)) = crate::resource::texture_memory(this) else {
        return "not a texture".into();
    };
    // SAFETY: 56 bytes in the description's layout.
    let words = unsafe { std::ptr::from_ref(&desc).cast::<[u32; 14]>().read_unaligned() };
    let bytes = crate::resource::placed_bytes(&words).unwrap_or(0);
    let staged = match crate::texture::staged_state(this) {
        Some((uploaded, dirty)) => format!("staged=yes uploaded={uploaded} dirty={dirty}"),
        None => "staged=no".into(),
    };
    format!(
        "{}x{} f{} levels={} host_copy={} {staged} host_written={} title_fills={} {}",
        u64::from(words[4]) | u64::from(words[5]) << 32,
        words[6],
        words[8],
        words[7] >> 16,
        crate::resource::host_made(this).is_some(),
        crate::texture::host_wrote(this as usize),
        crate::resource::title_fills(this),
        memory_state(at as u64, bytes)
    )
}

/// A view of the title's heap for the frame listing: a texture with its
/// state ([`texture_state`]; a placed one that has no resource yet with
/// its memory alone), anything else in a few words.
#[cfg(feature = "diagnostics")]
pub(super) fn view_state(view: Option<&View>) -> String {
    match view {
        None => "no view".into(),
        Some(View::Placed(false, r, d)) if r[0] != 1 => {
            let address = u64::from(d[10]) | u64::from(d[11]) << 32;
            let state = match crate::resource::texture_at_made(address, r) {
                Some(this) => texture_state(this),
                None => format!(
                    "{}x{} f{} levels={} resource=none {}",
                    u64::from(r[4]) | u64::from(r[5]) << 32,
                    r[6],
                    r[8],
                    r[7] >> 16,
                    memory_state(address, crate::resource::placed_bytes(r).unwrap_or(0))
                ),
            };
            // (Last, so that readers of the older lines still find
            // theirs: the level the view starts at, and how many it shows.)
            format!("placed texture view_format={} {state} view_levels={}+{}", d[0], d[4], d[5] as i32)
        }
        Some(View::Shader(r, d)) if crate::resource::texture_memory(*r as This).is_some() => {
            format!(
                "texture object {r:#x} view_format={} {} view_levels={}",
                d.as_ref().map_or(0, |d| d[0]),
                texture_state(*r as This),
                d.as_ref().map_or("all".to_owned(), |d| format!("{}+{}", d[4], d[5] as i32))
            )
        }
        Some(v) => format!("{v:?}").chars().take(80).collect(),
    }
}

/// A view in a few words (diagnostics builds).
#[cfg(feature = "diagnostics")]
pub(super) fn describe(view: Option<&View>) -> String {
    let texture = |r: This| {
        crate::resource::host_made(r).map(|t| {
            // SAFETY: a live resource.
            let d = unsafe { t.GetDesc() };
            format!("{}x{} f{} flags {:#x} of {r:?}", d.Width, d.Height, d.Format.0, d.Flags.0)
        })
    };
    match view {
        None => "no view".into(),
        Some(v @ View::Shader(r, _)) => texture(*r as This)
            .unwrap_or_else(|| format!("buffer {:?}", crate::descriptor::host::buffer_range(v))),
        Some(v @ View::Unordered(r, ..)) => match texture(*r as This) {
            Some(t) => format!("uav texture {t}"),
            None => format!(
                "uav resource {r:#x} buffer {:?}",
                crate::descriptor::host::buffer_range(v)
            ),
        },
        Some(View::Placed(u, r, d)) => format!(
            "placed uav={u} dim {} {}x{} f{} layout {:#x} at {:#x}",
            r[0],
            u64::from(r[4]) | u64::from(r[5]) << 32,
            r[6],
            r[8],
            r[11],
            u64::from(d[10]) | u64::from(d[11]) << 32
        ),
        // The first four values, as a colour rectangle's constants are.
        Some(View::Constant(address, size))
            if *size >= 16 && crate::texture::committed(*address as *const u8, 16) =>
        {
            // SAFETY: 16 committed bytes of title memory.
            let v = unsafe { (*address as *const [f32; 4]).read_unaligned() };
            format!("Constant({address:#x}, {size}) {v:?}")
        }
        Some(v) => format!("{v:?}").chars().take(60).collect(),
    }
}

/// The console's own primitive topologies.
pub(super) const TRIANGLE_FAN: u32 = 6;
pub(super) const RECTANGLES: u32 = 17;
pub(super) const LINE_LOOP: u32 = 18;
pub(super) const QUADS: u32 = 19;
pub(super) const QUAD_STRIP: u32 = 20;

/// Effective `(width, height)` of a bound render target view at its mip slice.
pub(super) fn rtv_bounds(texture: &ID3D12Resource, desc: Option<&D3D12_RENDER_TARGET_VIEW_DESC>) -> Option<(i32, i32)> {
    // SAFETY: a live resource.
    let r = unsafe { texture.GetDesc() };
    if r.Dimension == D3D12_RESOURCE_DIMENSION_BUFFER {
        return None;
    }
    let mip = match desc {
        // SAFETY: each arm reads the union variant matching `d.ViewDimension`.
        Some(d) => unsafe {
            match d.ViewDimension {
                D3D12_RTV_DIMENSION_TEXTURE1D => d.Anonymous.Texture1D.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE1DARRAY => d.Anonymous.Texture1DArray.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE2D => d.Anonymous.Texture2D.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE2DARRAY => d.Anonymous.Texture2DArray.MipSlice,
                D3D12_RTV_DIMENSION_TEXTURE3D => d.Anonymous.Texture3D.MipSlice,
                _ => 0,
            }
        },
        None => 0,
    };
    let w = (r.Width >> mip).max(1).min(i32::MAX as u64) as i32;
    let h = if r.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D {
        1
    } else {
        (r.Height >> mip).max(1).min(i32::MAX as u32) as i32
    };
    Some((w, h))
}

/// Effective `(width, height)` of a bound depth-stencil view at its mip slice.
pub(super) fn dsv_bounds(texture: &ID3D12Resource, desc: Option<&D3D12_DEPTH_STENCIL_VIEW_DESC>) -> (i32, i32) {
    // SAFETY: a live resource.
    let r = unsafe { texture.GetDesc() };
    let mip = match desc {
        // SAFETY: each arm reads the union variant matching `d.ViewDimension`.
        Some(d) => unsafe {
            match d.ViewDimension {
                D3D12_DSV_DIMENSION_TEXTURE1D => d.Anonymous.Texture1D.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE1DARRAY => d.Anonymous.Texture1DArray.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE2D => d.Anonymous.Texture2D.MipSlice,
                D3D12_DSV_DIMENSION_TEXTURE2DARRAY => d.Anonymous.Texture2DArray.MipSlice,
                _ => 0,
            }
        },
        None => 0,
    };
    let w = (r.Width >> mip).max(1).min(i32::MAX as u64) as i32;
    let h = if r.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE1D {
        1
    } else {
        (r.Height >> mip).max(1).min(i32::MAX as u32) as i32
    };
    (w, h)
}

/// Clamps `rect` to `[0..width, 0..height]` when target bounds are present so
/// the viewport/scissor render area never exceeds the smallest bound target.
pub(super) fn clamp_scissor(rect: RECT, bounds: Option<(i32, i32)>) -> RECT {
    match bounds {
        Some((w, h)) => {
            let left = rect.left.clamp(0, w);
            let top = rect.top.clamp(0, h);
            RECT {
                left,
                top,
                right: rect.right.clamp(left, w),
                bottom: rect.bottom.clamp(top, h),
            }
        }
        None => rect,
    }
}

/// Fixed-function state, straight onto the host list.
pub(crate) fn viewports(list: &HostList, viewports: &[D3D12_VIEWPORT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetViewports(viewports) };
}

pub(crate) fn scissors(list: &HostList, rects: &[RECT]) {
    // SAFETY: an open list.
    unsafe { list.list.RSSetScissorRects(rects) };
}

pub(crate) fn blend_factor(list: &HostList, factor: Option<&[f32; 4]>) {
    // SAFETY: an open list.
    unsafe { list.list.OMSetBlendFactor(factor) };
}

pub(crate) fn stencil_ref(list: &HostList, reference: u32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || format!("STENCIL REF {reference:#x}"));
    // SAFETY: an open list.
    unsafe { list.list.OMSetStencilRef(reference) };
}

pub(crate) fn depth_bounds(list: &HostList, min: f32, max: f32) {
    #[cfg(feature = "diagnostics")]
    crate::capture::op(std::ptr::from_ref(list) as usize, || {
        format!("DEPTH BOUNDS {min}..{max}")
    });
    if crate::host::host().is_some_and(|h| h.depth_bounds())
        && let Ok(l1) = list.list.cast::<ID3D12GraphicsCommandList1>()
    {
        // SAFETY: an open list on a device that supports depth bounds.
        unsafe { l1.OMSetDepthBounds(min, max) };
    }
}

/// The frame [`PASS_FRAME_NANOS`] counts for, and the nanoseconds its runs
/// of the pass over textures picked by index took ([`texspk_pass_ms`]).
pub(super) static PASS_FRAME: AtomicU64 = AtomicU64::new(u64::MAX);
pub(super) static PASS_FRAME_NANOS: AtomicU64 = AtomicU64::new(0);

/// The milliseconds a frame's runs of the pass over textures picked by index
/// take together at most (`VICTORY_TEXSPK_PASS_MS=<n>`, 1 to 1000; unset or
/// 0: each run within `VICTORY_TEXTURE_STAGE_MS` alone, as before). The
/// slots left wait for the next frame's runs, as those past a run's time do
/// now; runs before a bake keep their own budget.
///
/// The pass runs several times a frame (its own, the early one at the
/// frame's first draw, 16 ms each in the launcher): walking through the
/// world it took 2.2-2.7 s of each 5 seconds in the stretches with frames
/// over 50 ms (3,000 uploads a second, every one through a staging buffer
/// made for it and detiled whole), 0.6-0.9 s in calm ones. With 8 ms (RTX
/// 4090, Ryzen 9 7950X3D, DLSS Quality, no frame cap, the walking route
/// through the first boat mission) the mean went from 39.4 to 47.0 fps.
/// What changes for the picture: a texture picked by index may show a frame
/// or more later in such a burst (its slot shows what it showed until then,
/// `VICTORY_SHOW_NEW_LATER`).
pub(super) fn texspk_pass_ms() -> Option<u64> {
    static MS: std::sync::OnceLock<Option<u64>> = std::sync::OnceLock::new();
    *MS.get_or_init(|| match std::env::var("VICTORY_TEXSPK_PASS_MS") {
        Ok(v) => v.trim().parse::<u64>().ok().filter(|&ms| ms > 0).map(|ms| ms.min(1000)),
        Err(_) if !cfg!(test) => Some(8),
        Err(_) => None,
    })
}

/// A run's time within the frame's cap of `cap_ms` milliseconds when the
/// frame's runs took `spent_ns` nanoseconds already: no more than `span`.
pub(super) fn pass_span_left(span: std::time::Duration, cap_ms: u64, spent_ns: u64) -> std::time::Duration {
    let cap = std::time::Duration::from_millis(cap_ms);
    span.min(cap.saturating_sub(std::time::Duration::from_nanos(spent_ns)))
}

/// Effective per-frame foreground texture pass cap in milliseconds from the
/// configured `VICTORY_TEXSPK_PASS_MS` baseline.
///
/// Cards with > 12 GiB VRAM and free room get twice the baseline cap (capped
/// at 1000 ms) so larger staging budgets can drain. During an active catch-up
/// burst (`fresh_due >= 512`, `room`, not critically low on commit), keep the
/// foreground frame-pass cap bounded (`2x` on `<= 12 GiB`, `3x` on `> 12 GiB`,
/// e.g. `24 ms` instead of the old `12x = 96 ms`) so high-speed driving into
/// new map areas does not collapse frame rates to 10 FPS; heavy sustained
/// streaming bursts drain asynchronously on `victory-heap-textures` (`async_bg`).
/// Cards at `<= 12 GiB`, full cards (`!room`), or critical commit pressure keep
/// the baseline cap.
pub(super) fn texspk_cap_ms(
    base_cap_ms: u64,
    vram_budget: Option<u64>,
    room: bool,
    pressured: bool,
    catchup_active: bool,
) -> u64 {
    const GIB: u64 = 1 << 30;
    if !room || pressured {
        return base_cap_ms;
    }
    let large_vram = vram_budget.is_some_and(|b| b > 12 * GIB);
    let scaled = match (large_vram, catchup_active) {
        (true, true) => base_cap_ms.saturating_mul(3),
        (false, true) => base_cap_ms.saturating_mul(2),
        (true, false) => base_cap_ms.saturating_mul(2),
        (false, false) => base_cap_ms,
    };
    scaled.min(1000)
}

/// Preserve the existing per-axis clamp and check the grid before submitting it.
pub(super) fn direct_mesh_grid(groups: [u32; 3]) -> Option<([u32; 3], u32)> {
    // DirectX-Headers d3d12.h. The pinned windows bindings omit this constant.
    const D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_GRID: u64 = 0x3f_ffff;
    let dims = groups.map(|n| n.min(D3D12_CS_DISPATCH_MAX_THREAD_GROUPS_PER_DIMENSION));
    let [x, y, z] = dims.map(u64::from);
    let total = x * y * z;
    (total <= D3D12_MS_DISPATCH_MAX_THREAD_GROUPS_PER_GRID).then_some((dims, total as u32))
}

/// Per-frame texture staging byte budget scaled from the adapter's local VRAM
/// budget (`None` keeps the 192 MiB 12 GiB baseline).
pub(super) fn staging_budget_per_frame(vram_budget: Option<u64>) -> u64 {
    const GIB: u64 = 1 << 30;
    const MIB: u64 = 1 << 20;
    match vram_budget {
        Some(budget) if budget <= 6 * GIB => 96 * MIB,
        Some(budget) if budget >= 20 * GIB => 384 * MIB,
        Some(budget) if budget > 12 * GIB => 256 * MIB,
        _ => 192 * MIB,
    }
}
