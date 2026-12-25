//! Root-argument binding, table translation, and graphics/compute/mesh/indirect recording (`impl State`).

use super::*;

impl State {

    /// For the frame listing, after a dropped dispatch's line: its group
    /// counts and the compute root arguments it was recorded with (root
    /// constants as hex dwords, root views with the title buffer they
    /// point into). A program that does not translate has no bindings to
    /// list; these say which memory it would have read and written (the
    /// ray-tracing structure builder passes its buffers this way).
    #[cfg(feature = "diagnostics")]
    pub(super) fn list_dropped_roots(&self, groups: [u32; 3]) {
        crate::capture::op(0, || {
            use std::fmt::Write;
            let [x, y, z] = groups;
            let mut text = format!("  its roots ({x}x{y}x{z}):");
            for (slot, root) in self.compute.iter().enumerate() {
                match root {
                    Root::None => {}
                    Root::Table(a) => {
                        let _ = write!(text, " {slot}=table {a:#x}");
                    }
                    Root::Constants(v) => {
                        let _ = write!(text, " {slot}=constants {:x?}", &v[..v.len().min(48)]);
                    }
                    Root::View(a) => {
                        let _ = write!(text, " {slot}=view {a:#x}");
                        match crate::shadow::extent(*a) {
                            Some((start, len)) => {
                                let _ = write!(text, " in buffer {start:#x}+{len:#x}");
                            }
                            None => text.push_str(" in no buffer"),
                        }
                    }
                }
            }
            text
        });
    }

    /// Runs a dispatch on the host.
    pub(crate) fn dispatch(&mut self, list: &HostList, x: u32, y: u32, z: u32, flags: u32) {
        // It may write the arguments a window holds clamped.
        self.window = None;
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_skipped(self.pipeline as This) {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            crate::pipeline::note_drop(self.pipeline as This);
            return;
        }
        // The ray-tracing structure builder's stages run all or none.
        if crate::pipeline::is_builder(self.pipeline as This) && !crate::pipeline::builder_runs() {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_why("a stage of the ray-tracing structure builder, which is off".to_owned());
                self.list_dropped_roots([x, y, z]);
            }
            return;
        }
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            once!(
                pipeline = format_args!("{:#x}", self.pipeline),
                "a dispatch without a host pipeline dropped"
            );
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            {
                crate::pipeline::note_drop(self.pipeline as This);
                self.list_dropped_roots([x, y, z]);
            }
            return;
        };
        if !p.compute {
            once!("a dispatch with a graphics pipeline");
            return;
        }
        if is_hair_resolve_cs(p) {
            self.note_hair_tables();
        }
        if self.sky_miss_left_out(p) {
            return;
        }
        if !self.bind(list, p, true) {
            list.discard_pending_writes();
            DROPPED.fetch_add(1, Ordering::Relaxed);
            // A stage of the structure builder that cannot be bound is a
            // dropped stage: the others stop too.
            if crate::pipeline::is_builder(self.pipeline as This) {
                crate::pipeline::builder_rests("one of its dispatches could not be bound");
            }
            return;
        }
        #[cfg(feature = "diagnostics")]
        list.note_op(|| self.op_text(format!("dispatch {x}x{y}x{z}"), true));
        #[cfg(feature = "diagnostics")]
        if crate::pipeline::is_builder(self.pipeline as This) {
            crate::capture::op(list as *const _ as usize, || format!("builder {}", p.name));
            self.list_dropped_roots([x, y, z]);
        }
        // Counted in threads: whole groups of them, and the program is told
        // how many of the last one run, where it asks (its `bind` set that to
        // all of them).
        let size = (flags & THREAD_DIMENSIONS != 0)
            .then(|| p.stages.first().and_then(|s| s.translated().threads))
            .flatten();
        let threads = [x, y, z];
        let groups = size.map_or(threads, |size| dispatch_groups(threads, size));
        let group_base_word = compute_word(p, victory_shader::emit::USER_GROUP_BASE);
        let (chunks, clamped) =
            promoted::plan_direct_dispatch_chunks(groups, group_base_word.is_some());
        if clamped {
            let last = chunks.last().map_or([0; 3], |c| c.1);
            crate::list::warn_clamped_dispatch(self.pipeline, groups, last);
        }
        if size.is_some() {
            if !crate::pipeline::is_builder(self.pipeline as This) {
                once!(pipeline = p.name, "a dispatch counted in threads that is not the structure builder's");
            }
            if let Some((param, word)) = compute_word(p, victory_shader::emit::USER_DISPATCH_THREADS_X) {
                // SAFETY: an open list; the root signature has the word.
                unsafe { list.list.SetComputeRoot32BitConstant(param, threads[0], word) };
            }
        }
        let total_groups: u64 = chunks
            .iter()
            .map(|&(_, [cx, cy, cz])| u64::from(cx) * u64::from(cy) * u64::from(cz))
            .sum();
        note_defrag(p, Some(total_groups));
        #[cfg(feature = "diagnostics")]
        let wbi_tok = list.wbi_begin(|| {
            format!("dispatch {} ({},{},{})", p.name, groups[0], groups[1], groups[2])
        });
        for &(base_x, [cx, cy, cz]) in &chunks {
            if base_x > 0
                && let Some((param, word)) = group_base_word
            {
                // SAFETY: an open list; the root signature has the `USER_GROUP_BASE` word.
                unsafe { list.list.SetComputeRoot32BitConstant(param, base_x, word) };
            }
            // SAFETY: an open list with everything set.
            unsafe { list.list.Dispatch(cx, cy, cz) };
        }
        if chunks.len() > 1 {
            // Invalidate cached compute root constants so the next dispatch on this
            // pipeline does not inherit a non-zero `USER_GROUP_BASE`.
            self.invalidate_compute_root_consts();
        }
        #[cfg(feature = "diagnostics")]
        list.wbi_end(wbi_tok);
        if crate::barstat::on() {
            let access = self.barstat_access(p, true);
            self.bar.dispatch(access, false);
        }
        self.buffers_written(list);
        if p.stages.iter().any(|s| s.translated().image_stores) {
            list.invalidate_all_twins();
        }
        DISPATCHED.fetch_add(1, Ordering::Relaxed);
        if let Some(role) = p.stages.first().and_then(|s| s.shader.ambient)
            && crate::ambient::on(role)
            && ![x, y, z].contains(&0)
            && self.ambient(list, p, role)
        {
            self.host_pipeline = 0;
            self.clear_host_roots(true);
        }
        // `list.twins_written()` is an O(1) atomic `has_twins` fast check; run
        // unconditionally so non-explicit `image_stores` paths never skip depth-twin sync.
        self.finish_depth_writes(list);
    }

    /// Which surfaces a dispatch of the reflections' miss program (`CS_RayMiss`) is of: its first
    /// root constant (`crate::ambient::MISS_OPAQUE`, `MISS_ALPHA`, then water's); `u32::MAX` if unknown.
    pub(super) fn miss_layer(&self, p: &HostPipeline) -> u32 {
        p.stages
            .first()
            .map(|s| s.translated())
            .and_then(|t| t.used.iter().find(|u| u.root == RootType::Constants))
            .and_then(|u| match self.roots_ref(true).get(usize::from(u.slot)) {
                Some(Root::Constants(c)) => c.first().copied(),
                _ => None,
            })
            .unwrap_or(u32::MAX)
    }

    /// Whether this dispatch of `p` is the reflections' miss program for opaque or transparent
    /// surfaces, which is left out when no ray-tracing structures exist (`VICTORY_RAYMISS_KEEP=1`
    /// forces keeping it; `VICTORY_RAYMISS_KEEP=0` forces leaving it out). Without ray-tracing
    /// structures nearly every ray the screen-space march does not resolve reaches it, giving each
    /// the sky's light (play session 2026-11-27, white grain on indoor floors). When hardware RT
    /// (`VICTORY_HW_RT=1`) or the software BVH builder is active, real rays resolve hits and
    /// `CS_RayMiss` must run so missed/window reflection rays do not leave stale UAV pixels
    /// (verified in runs a163a/a164a, 2026-12-06).
    pub(super) fn sky_miss_left_out(&self, p: &HostPipeline) -> bool {
        if p.stages.first().and_then(|s| s.shader.ambient) != Some(crate::ambient::Role::Miss) {
            return false;
        }
        static OVERRIDE: std::sync::OnceLock<Option<bool>> = std::sync::OnceLock::new();
        let override_keep = *OVERRIDE.get_or_init(|| match std::env::var("VICTORY_RAYMISS_KEEP") {
            Ok(v) if v.trim() == "1" => Some(true),
            Ok(v) if v.trim() == "0" => Some(false),
            _ => None,
        });
        let keep = override_keep.unwrap_or_else(|| crate::hwrt::active() || crate::pipeline::builder_runs());
        !keep && matches!(self.miss_layer(p), crate::ambient::MISS_OPAQUE | crate::ambient::MISS_ALPHA)
    }

    /// The stand-in for the indirect light after a dispatch of `p`
    /// (`crate::ambient`). Whether it recorded anything.
    pub(super) fn ambient(&self, list: &HostList, p: &HostPipeline, role: crate::ambient::Role) -> bool {
        use crate::ambient::{AIR, DEPTH, LIGHT, MISS_DEPTH, MISS_LIGHT, MissNote, RADIANCE, Role, Views};
        let Some(t) = p.stages.first().map(|s| s.translated()) else {
            return false;
        };
        // Which surfaces the miss program's rays are of (its first root
        // constant): water's reflections are left as they are (the depth
        // here is of what lies under it).
        let layer = match role {
            Role::Miss => self.miss_layer(p),
            _ => 0,
        };
        // The alpha layer only with VICTORY_AMBIENT_SPECULAR_ALPHA=1: its pixels
        // are of transparent surfaces (glass, foam, wakes on water) and the
        // depth read is the opaque one behind them; outdoors on water that is
        // the bottom, the reflected direction is wrong and the estimate dark
        // (play session 2026-11-27: dark patches on the water around a boat).
        // On again by default (2026-11-27): those dark patches were water tiles the tile
        // list had dropped (`VICTORY_LOOPS_WAVE`), not this; without it glass in a dark room
        // mirrors the bright sky (run fix2, spectacles 75 s into the opening). `=0`: off.
        let alpha_too = !std::env::var("VICTORY_AMBIENT_SPECULAR_ALPHA").is_ok_and(|v| v.trim() == "0");
        if role == Role::Miss
            && !(layer == crate::ambient::MISS_OPAQUE || (alpha_too && layer == crate::ambient::MISS_ALPHA))
        {
            crate::ambient::note_miss(MissNote::Water);
            return false;
        }
        let Some(heap) = (self.heaps[0] != 0).then(|| crate::descriptor::heap(self.heaps[0] as This).host()).flatten()
        else {
            return false;
        };
        // The title resources of the shader views found, by their handle: the
        // depth the pass reads is made readable before it runs (it may still
        // be in the depth-read state the title's draws left it in).
        let found_views: std::cell::RefCell<Vec<(u64, usize)>> = std::cell::RefCell::default();
        let entry = |kind: ResourceType, (slot, offset): (u8, u32)| {
            t.used.iter().find(|u| {
                u.kind == kind && u.root == RootType::Table && (u.slot, u.table_offset_dwords) == (slot, offset)
            })?;
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return None;
            };
            // A view of a texture the title placed in its memory is a placed
            // record; its host texture is the one placed_texture names (run
            // final-3: the miss program's depth and most of its textures).
            let view = crate::descriptor::view(table + u64::from(offset) * 4)?;
            let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
            let resource = match view {
                View::Shader(r, _) | View::Unordered(r, ..) => r,
                _ => return None,
            };
            let start = match self.ambient_tables.iter().find(|m| m.0 == slot) {
                Some(m) => m.1,
                None => self.user_value(true, slot, RootType::Table, 0),
            };
            let host = crate::resource::host_resource(resource as This)?;
            // SAFETY: a live resource.
            let desc = unsafe { host.GetDesc() };
            let handle = heap.gpu_handle((start + offset * 4) / 32);
            if kind == ResourceType::Srv {
                found_views.borrow_mut().push((handle.ptr, resource));
            }
            Some((desc, handle))
        };
        let at = match role {
            Role::Resolve => LIGHT,
            Role::Radiance => RADIANCE,
            Role::Air => AIR,
            Role::Miss => MISS_LIGHT,
        };
        // Variants of the miss program bind the rays' image and the depth at
        // other places of their tables than the one found first (run
        // final-1: 416 of 472 dispatches had "other tables"): where the
        // usual place has none, the first table entry of that kind that
        // fits (a 2D R11G11B10 image; a 2D 32-bit depth at least its size).
        // A depth-stencil texture's view of its stencil plane (formats
        // X32_TYPELESS_G8X24_UINT, X24_TYPELESS_G8_UINT, or a 2D view of plane
        // 1) is no depth: the estimate made of it puts every point far away
        // with its normal to the camera (flat floors). Seen in the capture
        // haze2: after the _ReflectiveCaustics variant 34fb51b8a0312e82 the
        // place (0,464) named #6481's stencil plane.
        // (The description's words are D3D12_SHADER_RESOURCE_VIEW_DESC's: its
        // union starts at word 4, so a 2D view's plane is word 6; word 5 is
        // its levels, which run final-3 mistook for the plane.)
        fn stencil_view(view: Option<View>) -> bool {
            let view = view.map(|v| crate::descriptor::host::placed_texture(&v).unwrap_or(v));
            match view {
                Some(View::Shader(_, Some(d))) => {
                    matches!(crate::resource::pc_format(d[0]), 22 | 47) || (d[1] == 4 && d[6] == 1)
                }
                _ => false,
            }
        }
        let stencil_at = |(slot, offset): (u8, u32)| {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(slot)) else {
                return false;
            };
            stencil_view(crate::descriptor::view(table + u64::from(offset) * 4))
        };
        let depth_like = |d: &D3D12_RESOURCE_DESC| {
            use windows::Win32::Graphics::Dxgi::Common::{
                DXGI_FORMAT_D24_UNORM_S8_UINT, DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT,
                DXGI_FORMAT_R24G8_TYPELESS, DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
            };
            d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                && matches!(
                    d.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                        | DXGI_FORMAT_R24G8_TYPELESS
                        | DXGI_FORMAT_D24_UNORM_S8_UINT
                )
        };
        let scan = |kind: ResourceType, fits: &dyn Fn(&D3D12_RESOURCE_DESC) -> bool| {
            t.used
                .iter()
                .filter(|u| u.kind == kind && u.root == RootType::Table)
                .filter(|u| kind != ResourceType::Srv || !stencil_at((u.slot, u.table_offset_dwords)))
                .filter_map(|u| entry(kind, (u.slot, u.table_offset_dwords)))
                .find(|(desc, _)| fits(desc))
        };
        let image = match role {
            Role::Miss => entry(ResourceType::Uav, at).or_else(|| {
                scan(ResourceType::Uav, &|d| {
                    d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D && d.Format.0 == 26
                })
            }),
            _ => entry(ResourceType::Uav, at),
        };
        // The optional neutral probe pass has no depth dependency. It has
        // its own root signature and must also work when real depth exists.
        let neutral_view = || {
            let Some(Root::Table(table)) = self.roots_ref(true).get(usize::from(at.0)) else { return false };
            let Some(view) = crate::descriptor::view(table + u64::from(at.1) * 4) else { return false };
            match crate::descriptor::host::placed_texture(&view).unwrap_or(view) {
                View::Unordered(_, _, words) => crate::ambient::neutral_uav(words.as_ref()),
                _ => false,
            }
        };
        if role == Role::Resolve && crate::ambient::neutral_level().is_some() && neutral_view()
            && let Some((desc, handle)) = image.as_ref()
            && crate::ambient::neutral_after(list, role, desc, *handle)
        {
            return true;
        }
        let usual_depth = |at: (u8, u32)| {
            if stencil_at(at) {
                static STENCIL: AtomicU64 = AtomicU64::new(0);
                if STENCIL.fetch_add(1, Ordering::Relaxed) == 0 {
                    tracing::info!(?role, ?at, "stand-in: the depth place names a stencil plane; another depth view of the tables is taken (counted once)");
                }
                None
            } else {
                entry(ResourceType::Srv, at)
            }
        };
        let depth = match role {
            Role::Resolve => usual_depth(DEPTH).or_else(|| {
                let size = image.as_ref().map(|(d, _)| (d.Width, d.Height));
                scan(ResourceType::Srv, &|d| depth_like(d) && size == Some((d.Width, d.Height)))
            }),
            Role::Miss => usual_depth(MISS_DEPTH)
                .filter(|(d, _)| {
                    image.as_ref().is_some_and(|(i, _)| {
                        d.Width.abs_diff(i.Width * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(i.Height) * 2) <= 1
                    })
                })
                .or_else(|| {
                let half = image.as_ref().map(|(d, _)| (d.Width, d.Height));
                // The picture's depth: twice the rays' image each way (run
                // final-4: a looser match took another depth texture, which the
                // size check then refused, "another image").
                scan(ResourceType::Srv, &|d| {
                    use windows::Win32::Graphics::Dxgi::Common::{
                        DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                        DXGI_FORMAT_R32G8X24_TYPELESS,
                    };
                    depth_like(d)
                        && matches!(
                            d.Format,
                            DXGI_FORMAT_R32_TYPELESS
                                | DXGI_FORMAT_D32_FLOAT
                                | DXGI_FORMAT_R32G8X24_TYPELESS
                                | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                        )
                        && half.is_some_and(|(w, h)| {
                            d.Width.abs_diff(w * 2) <= 1 && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1
                        })
                })
            })
            .or_else(|| {
                // In the opening's cutscenes the miss program's own places hold no depth of
                // the picture (its usual place a 1x1 texture; run loops1: no stand-in for 80 s,
                // reflections of the bright sky in dark rooms and on eyes). The picture's
                // depth is still in the frame's table, at a place this program does not read
                // (capture haze2: place 752 of table 0, the depth plane of the depth-stencil
                // target; place 448 its stencil plane). So: every place of that table, the
                // depth-stencil target's depth plane first, then any 32-bit depth of that size.
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_TYPELESS,
                    DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                let (w, h) = image.as_ref().map(|(d, _)| (d.Width, d.Height))?;
                let Some(Root::Table(table)) = self.roots_ref(true).first() else { return None };
                let start = match self.ambient_tables.iter().find(|m| m.0 == 0) {
                    Some(m) => m.1,
                    None => self.user_value(true, 0, RootType::Table, 0),
                };
                let mut plain = None;
                for offset in (0..1600u32).step_by(8) {
                    let Some(view) = crate::descriptor::view(table + u64::from(offset) * 4) else { continue };
                    if stencil_view(Some(view.clone())) {
                        continue;
                    }
                    let view = crate::descriptor::host::placed_texture(&view).unwrap_or(view);
                    let View::Shader(resource, _) = view else { continue };
                    let Some(host) = crate::resource::host_resource(resource as This) else { continue };
                    // SAFETY: a live resource.
                    let d = unsafe { host.GetDesc() };
                    let fits = d.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                        && d.Width.abs_diff(w * 2) <= 1
                        && u64::from(d.Height).abs_diff(u64::from(h) * 2) <= 1;
                    if !fits {
                        continue;
                    }
                    let found = (d, heap.gpu_handle((start + offset * 4) / 32));
                    found_views.borrow_mut().push((found.1.ptr, resource));
                    match d.Format {
                        DXGI_FORMAT_R32G8X24_TYPELESS | DXGI_FORMAT_D32_FLOAT_S8X24_UINT => {
                            static WIDE: AtomicU64 = AtomicU64::new(0);
                            if WIDE.fetch_add(1, Ordering::Relaxed) == 0 {
                                tracing::info!(offset, "reflections stand-in: the picture's depth taken from the frame's table, a place the miss program does not read (counted once)");
                            }
                            return Some(found);
                        }
                        DXGI_FORMAT_R32_TYPELESS | DXGI_FORMAT_D32_FLOAT if plain.is_none() => plain = Some(found),
                        _ => {}
                    }
                }
                plain
            }),
            Role::Radiance | Role::Air => image,
        };
        // The rays' image alone, for a miss program whose tables hold no depth
        // of the picture (`crate::ambient::without_depth`).
        let without_depth = |of: &D3D12_RESOURCE_DESC, image: D3D12_GPU_DESCRIPTOR_HANDLE| {
            role == Role::Miss
                && of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE2D
                && of.Format.0 == 26
                && crate::ambient::without_depth(list, &Views {
                    image,
                    depth: image,
                    size: [of.Width as u32, of.Height],
                    slices: 1,
                    depth_size: [of.Width as u32, of.Height],
                })
        };
        let (Some((of, image)), Some((seen, depth))) = (image, depth) else {
            once!(?role, "no stand-in for the indirect light: other tables");
            // With the image and no depth: the light around, without a
            // direction, if that is asked for.
            let bound = image.is_some_and(|(of, image)| without_depth(&of, image));
            if role == Role::Miss {
                crate::ambient::note_miss(if bound { MissNote::Bound } else { MissNote::NotReady });
                // Once per program: what its tables hold, so one run names
                // the place of the rays' image and of the depth.
                static SEEN: std::sync::Mutex<Vec<String>> = std::sync::Mutex::new(Vec::new());
                let mut seen = SEEN.lock().unwrap_or_else(|e| e.into_inner());
                if seen.len() < 16 && !seen.contains(&p.name) {
                    seen.push(p.name.clone());
                    let held: Vec<String> = t
                        .used
                        .iter()
                        .filter(|u| u.root == RootType::Table && matches!(u.kind, ResourceType::Uav | ResourceType::Srv))
                        .map(|u| {
                            let at = (u.slot, u.table_offset_dwords);
                            match entry(u.kind, at) {
                                Some((d, _)) => format!(
                                    "{:?}{:?} {}x{} f{} dim{}{}",
                                    u.kind,
                                    at,
                                    d.Width,
                                    d.Height,
                                    d.Format.0,
                                    d.Dimension.0,
                                    if stencil_at(at) { " stencil" } else { "" }
                                ),
                                None => format!("{:?}{:?} -", u.kind, at),
                            }
                        })
                        .collect();
                    tracing::info!(program = %p.name, tables = %held.join("; "), "reflections stand-in: a miss program whose rays' image or depth was not found");
                }
            }
            return bound;
        };
        // (R32_UINT holding R9G9B9E5; R11G11B10_FLOAT.)
        let format = if role == Role::Resolve { 42 } else { 26 };
        let volume = of.Dimension == D3D12_RESOURCE_DIMENSION_TEXTURE3D;
        // The miss program's image is of half the picture's size, its depth
        // (32-bit) of the whole.
        let sizes = match role {
            Role::Miss => {
                use windows::Win32::Graphics::Dxgi::Common::{
                    DXGI_FORMAT_D32_FLOAT, DXGI_FORMAT_D32_FLOAT_S8X24_UINT, DXGI_FORMAT_R32_FLOAT,
                    DXGI_FORMAT_R32_TYPELESS, DXGI_FORMAT_R32G8X24_TYPELESS,
                };
                matches!(
                    seen.Format,
                    DXGI_FORMAT_R32_TYPELESS
                        | DXGI_FORMAT_R32_FLOAT
                        | DXGI_FORMAT_D32_FLOAT
                        | DXGI_FORMAT_R32G8X24_TYPELESS
                        | DXGI_FORMAT_D32_FLOAT_S8X24_UINT
                ) && seen.Width >= of.Width
                    && seen.Height >= of.Height
                    && seen.Width <= of.Width * 4
            }
            _ => (seen.Width, seen.Height) == (of.Width, of.Height),
        };
        if of.Format.0 != format || !sizes || volume != (role == Role::Air) {
            once!(?role, format = of.Format.0, "no stand-in for the indirect light: another image");
            // The image is the rays', the depth found is not the picture's.
            if without_depth(&of, image) {
                crate::ambient::note_miss(MissNote::Bound);
                return true;
            }
            if role == Role::Miss {
                crate::ambient::note_miss(MissNote::NotReady);
            }
            return false;
        }
        // The depth the pass reads (Resolve and Miss; Radiance and Air read
        // none): a shader resource, and still depth-read for the title's
        // draws that test it (D3D12 debug layer message 538 otherwise). A
        // texture that is no depth target takes the shader states only.
        let depth_title = found_views.borrow().iter().find(|(h, _)| *h == depth.ptr).map(|&(_, r)| r);
        if let Some(resource) = depth_title {
            let state = if seen.Flags.contains(D3D12_RESOURCE_FLAG_ALLOW_DEPTH_STENCIL) {
                DEPTH_READ | SHADER_RESOURCE
            } else {
                SHADER_RESOURCE
            };
            crate::list::ensure_state(list, resource as This, state);
        }
        let ran = crate::ambient::after(list, role, &Views {
            image,
            depth,
            size: [of.Width as u32, of.Height],
            slices: u32::from(of.DepthOrArraySize),
            depth_size: [seen.Width as u32, seen.Height],
        });
        if ran && role == Role::Miss {
            crate::ambient::note_miss(MissNote::Ran(layer));
        }
        ran
    }

    /// What a draw or dispatch runs, for the device-removed report
    /// (diagnostics): the pipeline, then per stage the user data it gets
    /// (with the view at that heap index, if one is), the host addresses
    /// of its root views and the views its tables name.
    #[cfg(feature = "diagnostics")]
    pub(super) fn op_text(&self, kind: String, compute: bool) -> String {
        use std::fmt::Write;
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return kind;
        };
        let mut text = format!("{kind} {}", p.name);
        // What it draws into (a dispatch writes through its views below).
        if !compute {
            let described = |t: usize| {
                crate::resource::host_made(t as This).map(|r| {
                    // SAFETY: a live resource.
                    let d = unsafe { r.GetDesc() };
                    format!("{t:#x} {}x{} f{}", d.Width, d.Height, d.Format.0)
                })
            };
            let targets: Vec<String> = self.targets.iter().filter_map(|&t| described(t)).collect();
            let _ = write!(text, " targets {targets:?} depth {:?} state [{}]", described(self.depth), p.state);
            // The title's scissor and viewport at this draw (the first of
            // each): the title draws what it sees through a
            // portal (a window, from inside a room) under the portal's
            // rectangle, and the listing did not say which draws those are.
            if let Some(r) = self.scissors.first() {
                let _ = write!(text, " scissor [{} {} {} {}]", r.left, r.top, r.right, r.bottom);
            }
            if let Some(v) = self.viewports.first() {
                let _ = write!(
                    text,
                    " viewport [{} {} {} {} depth {}..{}]",
                    v.TopLeftX, v.TopLeftY, v.Width, v.Height, v.MinDepth, v.MaxDepth
                );
            }
        }
        let views = (self.heaps[0] != 0)
            .then(|| crate::descriptor::heap(self.heaps[0] as This).host())
            .flatten();
        for stage in &p.stages {
            let t = stage.translated();
            let _ = write!(text, " | {}:", stage.shader.hash);
            for u in &t.host.user_data {
                let v = match u.root {
                    RootType::Other(kind) => self.host_word(compute, kind, u.slot, u.dword, None, 0),
                    _ => self.user_value(compute, u.slot, u.root, u.dword),
                };
                let _ = write!(text, " u{}={v:#x}", u.index);
                let index = if u.root == RootType::Table { v / 32 } else { v };
                if let Some(slot) = views.and_then(|h| h.describe_slot(index)) {
                    let _ = write!(text, " [heap {index}: {slot}]");
                }
            }
            for &RootViewBinding { slot, .. } in stage.root_cbvs.iter().chain(&stage.root_srvs).chain(&stage.root_uavs) {
                if let Some(Root::View(address)) = self.roots_ref(compute).get(usize::from(slot)) {
                    let host = crate::shadow::find(*address, 1)
                        .map(|s| (s.gpu(*address), s.left(*address)));
                    let _ = write!(text, " root{slot}={address:#x} host {host:#x?}");
                }
            }
        }
        let _ = write!(text, " tables {:?}", self.reads(compute));
        if !compute && !list_slots().is_empty() {
            text.push_str(&self.slots_text());
        }
        text
    }

    /// For the frame listing, after a draw whose shader `VICTORY_LIST_SLOTS`
    /// names: the heap slots it will pick textures from by index, and what
    /// the title and the host hold there (one `~slot` line each), with the
    /// words they were read from (`~raw` lines, to decode offline what is
    /// not decoded here).
    ///
    /// Where the slots are, for the title's character shaders
    /// (`PS_DeferredPedTexturedNC`, from their native code): in the small
    /// buffers and constants of the draw's own table (every word of those
    /// that names a texture view gets a line); in the material record, at
    /// the byte offset the draw's constants (table 1, dword 56) hold at
    /// 0x1c, of the buffer at table 0, dword 160; and in the record at the
    /// byte offset the second root constant holds of the buffer at table 0,
    /// dword 688. A word that is a small number by chance and names a
    /// texture gets a line too.
    #[cfg(feature = "diagnostics")]
    pub(super) fn slots_text(&self) -> String {
        use std::fmt::Write;
        const MATERIALS: u32 = 160;
        const GLOBAL: u32 = 688;
        const DRAW_CONSTANTS: u32 = 56;
        let wanted = list_slots();
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return String::new();
        };
        let Some(stage) = p.stages.iter().find(|s| wanted.iter().any(|w| s.shader.hash.starts_with(w.as_str())))
        else {
            return String::new();
        };
        let Some(heap) = self
            .heaps
            .iter()
            .filter(|&&h| h != 0)
            .map(|&h| crate::descriptor::heap(h as This))
            .find(|h| !h.samplers())
        else {
            return String::new();
        };
        let t = stage.translated();
        let mut text = String::new();
        let entry = |slot: u8, dwords: u32| -> Option<View> {
            let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(slot)) else {
                return None;
            };
            crate::descriptor::view(table + u64::from(dwords) * 4)
        };
        let mut material = None;
        for u in t.used.iter().filter(|u| u.root == RootType::Table && u.kind != ResourceType::Sampler) {
            let label = format!("s{}+{}", u.slot, u.table_offset_dwords);
            let Some(view) = entry(u.slot, u.table_offset_dwords) else {
                let _ = write!(text, "\n    ~table {label} no view");
                continue;
            };
            let range = match &view {
                View::Constant(address, size) => Some((*address, u64::from(*size))),
                other => crate::descriptor::host::buffer_range(other),
            };
            match range {
                // A small buffer or constants: its words.
                Some((address, len)) if len <= 2048 => {
                    Self::slot_words(&mut text, heap, &label, address, len as usize);
                    if u.slot == 1 && u.table_offset_dwords == DRAW_CONSTANTS && len >= 0x20 {
                        let mut word = [0u8; 4];
                        if crate::host::read_into((address + 0x1c) as *const u8, &mut word) {
                            material = Some(u32::from_le_bytes(word));
                        }
                    }
                }
                Some(_) => {}
                // A texture read through the table: the title slot it sits in.
                None => {
                    let Some(Root::Table(table)) = self.roots_ref(false).get(usize::from(u.slot)) else {
                        continue;
                    };
                    match heap.index(table + u64::from(u.table_offset_dwords) * 4) {
                        Some(index) => text.push_str(&Self::slot_line(heap, &format!("table:{label}"), 0, index)),
                        None => {
                            let _ = write!(text, "\n    ~table {label} title=[{}]", view_state(Some(&view)));
                        }
                    }
                }
            }
        }
        let uses = |slot: u8, dwords: u32| {
            t.used.iter().any(|u| u.root == RootType::Table && u.slot == slot && u.table_offset_dwords == dwords)
        };
        if let Some(at) = material
            && uses(0, MATERIALS)
            && let Some((base, len)) = entry(0, MATERIALS).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~material record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "M", base + at, 64);
            }
            if at + 1936 + 512 <= len {
                Self::slot_words(&mut text, heap, "M+1936", base + at + 1936, 512);
            }
        }
        if uses(0, GLOBAL)
            && let Some(slot) = t.used.iter().find(|u| u.root == RootType::Constants).map(|u| u.slot)
            && let Some(Root::Constants(words)) = self.roots_ref(false).get(usize::from(slot))
            && let Some(&at) = words.get(1)
            && let Some((base, len)) = entry(0, GLOBAL).as_ref().and_then(crate::descriptor::host::buffer_range)
        {
            let at = u64::from(at);
            let _ = write!(text, "\n    ~root constants {words:08x?}: record at {at:#x} of the buffer at {base:#x} bytes {len}");
            if at + 64 <= len {
                Self::slot_words(&mut text, heap, "G", base + at, 64);
            }
        }
        text
    }

    /// Up to 512 bytes of title memory at `address` as hex words (a `~raw`
    /// line), and a `~slot` line for every word of them that names a
    /// texture view in `heap`.
    #[cfg(feature = "diagnostics")]
    pub(super) fn slot_words(text: &mut String, heap: &crate::descriptor::Heap, label: &str, address: u64, len: usize) {
        use std::fmt::Write;
        let mut bytes = vec![0u8; len.min(512) & !3];
        if bytes.is_empty() || !crate::host::read_into(address as *const u8, &mut bytes) {
            let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}: unreadable");
            return;
        }
        let words: Vec<u32> =
            bytes.chunks_exact(4).map(|w| u32::from_le_bytes([w[0], w[1], w[2], w[3]])).collect();
        let _ = write!(text, "\n    ~raw {label} at {address:#x} bytes {len}:");
        for w in &words {
            let _ = write!(text, " {w:08x}");
        }
        for (i, &index) in words.iter().enumerate() {
            let names = index != 0
                && heap
                    .handle(index)
                    .and_then(crate::descriptor::view)
                    .as_ref()
                    .is_some_and(crate::descriptor::host::is_texture_view);
            if names {
                text.push_str(&Self::slot_line(heap, label, i * 4, index));
            }
        }
    }

    /// One `~slot` line: where the slot number was read (`from`, byte
    /// `at`), what the title's heap holds in slot `index` with the state
    /// of that texture ([`view_state`]), what the host slot was made from,
    /// and what the queue of textures picked by index knows of it.
    #[cfg(feature = "diagnostics")]
    pub(super) fn slot_line(heap: &crate::descriptor::Heap, from: &str, at: usize, index: u32) -> String {
        let title = heap.handle(index).and_then(crate::descriptor::view);
        let host: String = heap
            .host()
            .and_then(|h| h.describe_slot(index))
            .unwrap_or_else(|| "none".into())
            .chars()
            .take(90)
            .collect();
        let queue = match heap.host() {
            Some(h) => h.texture_slot_state(index, crate::frame::current()),
            None => "no host heap".into(),
        };
        format!(
            "\n    ~slot from={from}+{at:#x} slot={index} title=[{}] host=[{host}] queue=[{queue}]",
            view_state(title.as_ref())
        )
    }

    /// Records the three group counts supplied by the command list.
    pub(crate) fn dispatch_mesh(&mut self, list: &HostList, groups: [u32; 3]) {
        self.window = None;
        let grid = direct_mesh_grid(groups);
        if grid.map(|(dims, _)| dims) != Some(groups) {
            once!(?groups, "mesh dispatch exceeds D3D12 grid limits");
        }
        #[cfg(feature = "diagnostics")]
        self.trace("mesh", groups[0], 0);
        let ran = if let Some(([x, y, z], _total)) = grid
            && self.prepare_for(list, false, true)
        {
            match list.list6() {
                Some(l6) => {
                    #[cfg(feature = "diagnostics")]
                    list.note_op(|| self.op_text(format!("mesh {x}x{y}x{z}"), false));
                    #[cfg(feature = "diagnostics")]
                    if let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) {
                        list.ran_indirect(p.pso_raw_hint(), &p.name, crate::host::indirects::DIRECT, _total, &self.user);
                    }
                    #[cfg(feature = "diagnostics")]
                    let wbi_tok = list.wbi_begin(|| {
                        let name = crate::pipeline::host_pipeline(self.pipeline as This)
                            .map_or("?", |p| p.name.as_str());
                        format!("mesh_draw {name} ({x},{y},{z})")
                    });
                    // SAFETY: an open list with the pipeline bound and a grid within host limits.
                    unsafe { l6.DispatchMesh(x, y, z) };
                    #[cfg(feature = "diagnostics")]
                    list.wbi_end(wbi_tok);
                    self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
                    self.finish_depth_writes(list);
                    DRAWN.fetch_add(1, Ordering::Relaxed);
                    true
                }
                None => false,
            }
        } else {
            false
        };
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// The walls trace (`crate::host::walls_trace`): one log line per
    /// frame with the draws of its main pass (four or more colour targets)
    /// by scissor rectangle, and how often each of the title's culling
    /// programs was dispatched. The title clips what it draws
    /// through a window or door to that opening's rectangle while it holds
    /// the camera to be in a room (run 182, frame 1529: 1,386 draws under
    /// `531 0 1789 1337`); in a launch without the room's walls the same
    /// shot has no such rectangle (run 187, frame 1414). The line shows
    /// the frame in which that changes.
    pub(super) fn walls_census(&self, p: &HostPipeline, compute: bool) {
        const CULL: [(&str, &str); 9] = [
            ("55679a0547649d0b", "tree"),
            ("89d08e561897d4e5", "tree_imposter"),
            ("9209777e8face9dd", "grass"),
            ("17af15c4015cb4b6", "prop"),
            ("fdd56d97a806bcca", "prop_nocull"),
            ("42f717f1b4d18e94", "simple"),
            ("1c4b3c0547e3e6fa", "slod"),
            ("9146291b38ea9ce1", "meshlet_args"),
            ("42683eebec081520", "depth_pyramid_cpu_occlusion"),
        ];
        type Census = (u64, std::collections::BTreeMap<[i32; 4], u32>, [u32; 9]);
        static CENSUS: std::sync::Mutex<Census> =
            std::sync::Mutex::new((u64::MAX, std::collections::BTreeMap::new(), [0; 9]));
        let frame = crate::frame::current();
        let mut census = CENSUS.lock().unwrap_or_else(|e| e.into_inner());
        if census.0 != frame {
            let draws: u32 = census.1.values().sum();
            if draws > 0 {
                let mut rects: Vec<([i32; 4], u32)> = census.1.iter().map(|(r, n)| (*r, *n)).collect();
                rects.sort_unstable_by_key(|r| std::cmp::Reverse(r.1));
                let scissors: Vec<String> = rects
                    .iter()
                    .take(5)
                    .map(|(r, n)| format!("{} {} {} {} x{n}", r[0], r[1], r[2], r[3]))
                    .collect();
                let counts = census.2;
                let culling: Vec<String> = CULL
                    .iter()
                    .zip(counts)
                    .filter(|(_, n)| *n > 0)
                    .map(|(c, n)| format!("{}={n}", c.1))
                    .collect();
                tracing::info!(
                    frame = census.0,
                    main_pass_draws = draws,
                    rectangles = rects.len(),
                    scissors = ?scissors,
                    culling = ?culling,
                    "walls trace: the frame's main pass by scissor rectangle, and its culling dispatches"
                );
            }
            census.0 = frame;
            census.1.clear();
            census.2 = [0; 9];
        }
        if compute {
            for (i, c) in CULL.iter().enumerate() {
                if p.stages.iter().any(|s| s.shader.hash.as_str() == c.0) {
                    census.2[i] += 1;
                }
            }
        } else if self.targets.iter().filter(|&&t| t != 0).count() >= 4 {
            let r = self.scissors.first().map_or([0; 4], |r| [r.left, r.top, r.right, r.bottom]);
            *census.1.entry(r).or_insert(0) += 1;
        }
    }

    pub(super) fn roots_ref(&self, compute: bool) -> &Vec<Root> {
        if compute {
            &self.compute
        } else {
            &self.graphics
        }
    }

    /// The descriptors a shader reads through tables. Tables holding a
    /// constant buffer are made afresh for the draw in dynamic slots, with
    /// the constant data copied to upload memory when the list is
    /// submitted: the host wants constant buffers 256-byte aligned, the
    /// console only 16. Returns those tables' new byte offsets by root
    /// parameter; the other tables' slots are made from the title's.
    ///
    /// Within a list, the same table holding the same descriptors is made
    /// once: its constant data is copied at submission either way, and the
    /// big tables the world binds would otherwise take hundreds of slots per
    /// draw, wrapping the dynamic slots onto lists not yet submitted.
    #[allow(dead_code)]
    pub(crate) fn tables(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        compute: bool,
    ) -> Few<(u8, u32), 16> {
        let all = victory_shader::WrittenUavs::all();
        let mut ctx = None;
        self.tables_with_written(list, plan, &all, compute, true, &mut ctx)
    }

    pub(super) fn tables_with_written(
        &mut self,
        list: &HostList,
        plan: &TablePlan,
        written: &victory_shader::WrittenUavs,
        compute: bool,
        needs_table_strides: bool,
        batch_ctx: &mut Option<crate::descriptor::host::TableBatchContext>,
    ) -> Few<(u8, u32), 16> {
        #[cfg(feature = "diagnostics")]
        let mut mark = crate::copystat::stage_mark();
        let prof = crate::asked_for!("VICTORY_PROF_TABLES");
        let mut prof_t = prof.then(std::time::Instant::now);
        let mut retired: Vec<ID3D12Resource> = Vec::new();
        let mut fresh = [0u64; 4];
        let selected_slot = |mask: &[u64; 4], slot: u8| mask[usize::from(slot / 64)] & (1u64 << (slot % 64)) != 0;
        let mut resolved: Few<Option<(u64, &'static crate::descriptor::Heap, &'static crate::descriptor::host::HostHeap)>, 8> =
            Few::default();
        let mut any_direct = false;
        for group in &plan.groups {
            let slot = group.slot;
            let info = match self.roots_ref(compute).get(usize::from(slot)) {
                Some(&Root::Table(table)) => self
                    .heap_of(table)
                    .and_then(|heap| heap.host().map(|host| (table, heap, host))),
                _ => None,
            };
            let needs_snapshot = group.has_cbv
                || info.is_some_and(|(table, heap, host)| {
                    group.needs_snapshot(heap, host.count(), table)
                });
            if needs_snapshot {
                fresh[usize::from(slot / 64)] |= 1u64 << (slot % 64);
            } else if info.is_some() {
                any_direct = true;
            }
            resolved.push(info);
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.check", &mut mark);
        if let Some(t) = prof_t.as_mut() {
            TABLES_PROF[0].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            *t = std::time::Instant::now();
        }
        let mut direct_n = 0u64;
        let stores_on = STORES.get();
        let img_stores_on = IMAGE_STORES.get();
        let declare_once = crate::host::declare_once();
        let same_on = table_same();
        let mut watch_hi = crate::watch::changes().rotate_left(32);
        let refresh_epochs = |watch_hi: &mut u64| {
            *watch_hi = crate::watch::changes().rotate_left(32);
            (
                list.epoch().wrapping_add(*watch_hi),
                list.write_epoch().wrapping_add(*watch_hi),
            )
        };
        if any_direct && !plan.direct.is_empty() {
            let mut cur_epoch = list.epoch().wrapping_add(watch_hi);
            let mut cur_w_epoch = list.write_epoch().wrapping_add(watch_hi);
            let l1_on = same_on && direct_l1_on();
            let mut depth_before = TESTED_DEPTH.get();
            SAME_BUF_L1.with_borrow_mut(|l1| {
                SAME_TEX_L1.with_borrow_mut(|l1_tex| {
                    for &(g, e) in &plan.direct {
                        let group = &plan.groups[g];
                        if selected_slot(&fresh, group.slot) {
                            continue;
                        }
                        direct_n += 1;
                        let u = &group.entries[e];
                        let Some((table, heap, host)) = resolved[g] else {
                            continue;
                        };
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        let cache_ok = same_on && u.kind != ResourceType::Uav;
                        let desc_key: Option<u64> = cache_ok
                            .then(|| crate::descriptor::record_at(handle))
                            .flatten()
                            .map(|[_, i, generation]| u64::from(generation) << 32 | u64::from(i));
                        if l1_on
                            && u.kind == ResourceType::Srv
                            && let Some(dkey) = desc_key
                        {
                            if l1[direct_l1_idx(handle)] == (cur_w_epoch, handle, dkey) {
                                #[cfg(feature = "diagnostics")]
                                {
                                    crate::copystat::add(crate::copystat::C::TableEntries, 1);
                                    crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
                                }
                                continue;
                            }
                            let te = l1_tex[direct_tex_l1_idx(handle)];
                            if te.0 == cur_epoch && te.1 == handle && te.2 == dkey && te.3 == depth_before.0 {
                                if te.4 != 0 && !depth_before.1 {
                                    depth_before.1 = true;
                                    TESTED_DEPTH.set(depth_before);
                                }
                                #[cfg(feature = "diagnostics")]
                                {
                                    crate::copystat::add(crate::copystat::C::TableEntries, 1);
                                    crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
                                }
                                continue;
                            }
                        }
                        let (heap, host, index) = match heap.index(handle) {
                            Some(index) => (heap, host, index),
                            None => {
                                let Some(h) = self.heap_of(handle) else {
                                    continue;
                                };
                                let (Some(hh), Some(idx)) = (h.host(), h.index(handle)) else {
                                    continue;
                                };
                                (h, hh, idx)
                            }
                        };
                        let _ = heap;
                        #[cfg(feature = "diagnostics")]
                        crate::copystat::add(crate::copystat::C::TableEntries, 1);
                        let used_idx = group.used_indices[e];
                        let buf_writes = stores_on && written.writes_used_buffer(used_idx);
                        let img_writes = img_stores_on && written.writes_used_image(used_idx);
                        // Never cache UAV entries: repeated buffer UAV writes in
                        // the same command list must always invoke
                        // `shadow.shader_writes` -> `list.note_pending_write` so
                        // `commit_in_list_writes` invalidates any aliasing shadow
                        // refreshed between two dispatches.
                        if let Some(dkey) = desc_key {
                            if u.kind == ResourceType::Srv {
                                let buf_hit = SAME_BUF_ENTRIES.with_borrow_mut(|(bat, bseen)| {
                                    if *bat != cur_w_epoch {
                                        *bat = cur_w_epoch;
                                        bseen.clear();
                                        false
                                    } else {
                                        !bseen.is_empty() && bseen.contains(&(handle, dkey))
                                    }
                                });
                                if buf_hit {
                                    if l1_on {
                                        l1[direct_l1_idx(handle)] = (cur_w_epoch, handle, dkey);
                                    }
                                    #[cfg(feature = "diagnostics")]
                                    crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
                                    continue;
                                }
                            }
                            let flags = (u8::from(buf_writes) << 1) | u8::from(img_writes);
                            let key: SameEntry = (handle, dkey, u.kind, depth_before.0, flags);
                            let seen_hit = SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                                if *at != cur_epoch {
                                    *at = cur_epoch;
                                    seen.clear();
                                    None
                                } else {
                                    seen.get(&key).copied()
                                }
                            });
                            if let Some(depth) = seen_hit {
                                if l1_on && u.kind == ResourceType::Srv && flags == 0 {
                                    l1_tex[direct_tex_l1_idx(handle)] =
                                        (cur_epoch, handle, dkey, depth_before.0, u8::from(depth));
                                }
                                if depth && !depth_before.1 {
                                    depth_before.1 = true;
                                    TESTED_DEPTH.set(depth_before);
                                }
                                #[cfg(feature = "diagnostics")]
                                crate::copystat::add(crate::copystat::C::TableEntriesSame, 1);
                                continue;
                            }
                            let _ = crate::residency::take_staging_deferred();
                            TESTED_DEPTH.set((depth_before.0, false));
                            if let Some(is_buf_srv) = host.mirror_with(index, handle, true, |view| {
                                readable_uav(list, u.kind, view, buf_writes, img_writes);
                                let is_tex = crate::descriptor::host::is_texture_view(view);
                                if is_tex {
                                    host.texture_slot_tabled(index, true);
                                } else {
                                    host.slot_tabled(index);
                                }
                                u.kind == ResourceType::Srv
                                    && crate::descriptor::host::is_buffer_srv_view(view)
                            }) {
                                (cur_epoch, cur_w_epoch) = refresh_epochs(&mut watch_hi);
                                let depth = TESTED_DEPTH.get().1;
                                depth_before.1 |= depth;
                                TESTED_DEPTH.set(depth_before);
                                if !crate::residency::take_staging_deferred() {
                                    if is_buf_srv {
                                        SAME_BUF_ENTRIES.with_borrow_mut(|(bat, bseen)| {
                                            if *bat != cur_w_epoch {
                                                *bat = cur_w_epoch;
                                                bseen.clear();
                                            }
                                            if bseen.len() < 4096 {
                                                bseen.insert((handle, dkey));
                                            }
                                        });
                                        if l1_on {
                                            l1[direct_l1_idx(handle)] = (cur_w_epoch, handle, dkey);
                                        }
                                    } else {
                                        SAME_ENTRIES.with_borrow_mut(|(at, seen)| {
                                            if *at != cur_epoch {
                                                *at = cur_epoch;
                                                seen.clear();
                                            }
                                            if seen.len() < 4096 {
                                                seen.insert(key, depth);
                                            }
                                        });
                                        if l1_on && u.kind == ResourceType::Srv && flags == 0 {
                                            l1_tex[direct_tex_l1_idx(handle)] =
                                                (cur_epoch, handle, dkey, depth_before.0, u8::from(depth));
                                        }
                                    }
                                }
                            } else {
                                TESTED_DEPTH.set(depth_before);
                            }
                        } else if host
                            .mirror_with(index, handle, true, |view| {
                                readable_uav(list, u.kind, view, buf_writes, img_writes);
                                if crate::descriptor::host::is_texture_view(view) {
                                    host.texture_slot_tabled(index, true);
                                } else {
                                    host.slot_tabled(index);
                                }
                            })
                            .is_some()
                        {
                            (cur_epoch, cur_w_epoch) = refresh_epochs(&mut watch_hi);
                        }
                    }
                });
            });
        }
        #[cfg(feature = "diagnostics")]
        crate::copystat::stage("tables.direct", &mut mark);
        if let Some(t) = prof_t.as_mut() {
            TABLES_PROF[1].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            if direct_n > 0 {
                TABLES_PROF_N[0].fetch_add(direct_n, Ordering::Relaxed);
            }
            *t = std::time::Instant::now();
        }
        let mut made = Few::default();
        for (g_idx, group) in plan.groups.iter().enumerate() {
            let slot = group.slot;
            if !selected_slot(&fresh, slot) {
                continue;
            }
            let Some((table, heap, host)) = resolved[g_idx] else {
                continue;
            };
            let entries = &group.entries;
            if heap.samplers() || (table - heap.start) % 32 != 0 {
                continue;
            }
            let mut selected: Few<u32, 16> = Few::default();
            if !group.indexed.is_empty() {
                for index in &group.indexed {
                    let constant = self.user_value(
                        compute,
                        index.constant_slot,
                        RootType::Constants,
                        index.constant_dword,
                    );
                    // The shader adds i32 byte offsets and shifts by 5.
                    selected.push(index.byte_offset.wrapping_add(constant << index.shift) / 32);
                }
                if selected.len() > 1 {
                    selected.sort_unstable();
                    selected.dedup();
                }
            }
            let n = (group.max_dword / 8).max(selected.last().copied().unwrap_or(0)) + 1;
            let last = table.checked_add(u64::from(n - 1) * 32);
            if n > crate::descriptor::host::DYNAMIC
                || last.and_then(|handle| heap.index(handle)).is_none()
            {
                once!(slot, n, "fresh descriptor table exceeds the available span");
                continue;
            }
            // Hash the `n` 32-byte slot headers directly in two parallel lanes
            // without spilling 768 bytes to the stack on the ~85% hit path; on
            // misses the slot headers are still hot in L1D.
            // SAFETY: `table..table + n * 32` is validated inside `heap` above.
            let key = (table, n, unsafe { RecordHash::hash_slots(table, n) });
            // Who reads of it, and as what, as far as [`readable`] goes by it.
            let reader = ReadyReader {
                plan: std::ptr::from_ref(plan) as usize,
                tested_depth: TESTED_DEPTH.get().0,
                direct_len: plan.direct.len() as u32,
                stores: stores_on,
                image_stores: img_stores_on,
                depth: false,
            };
            let heap_ptr = std::ptr::from_ref(heap) as usize;
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("tables.key", &mut mark);
            if let Some(known) = self.fresh_tables.get_mut(&key) {
                if prof {
                    TABLES_PROF_N[1].fetch_add(1, Ordering::Relaxed);
                }
                let first = known.first;
                if needs_table_strides && !known.strides_written {
                    for k in 0..n {
                        let at = table + u64::from(k) * 32;
                        let rec = crate::descriptor::record_at(at);
                        host.backfill_dynamic_stride(first + k, rec, at);
                    }
                    known.strides_written = true;
                }
                // This reader had it brought up to date, and nothing in the
                // list changed since: nothing to do again.
                let once = selected.is_empty() && (!group.has_uav || declare_once);
                let use_buf_epoch = once && known.buf_only && !group.has_uav;
                let mut cur_ready_epoch = list.epoch().wrapping_add(watch_hi);
                let mut cur_w_ready_epoch = if use_buf_epoch {
                    list.write_epoch().wrapping_add(watch_hi)
                } else {
                    0
                };
                let hit_ready = if use_buf_epoch {
                    let mut buf_reader = reader;
                    buf_reader.tested_depth = 0;
                    known.find_ready(cur_w_ready_epoch, &buf_reader)
                } else if once {
                    known.find_ready(cur_ready_epoch, &reader)
                } else {
                    None
                };
                if let Some(depth) = hit_ready {
                    if depth {
                        TESTED_DEPTH.set((reader.tested_depth, true));
                    }
                    #[cfg(feature = "diagnostics")]
                    crate::copystat::stage("tables.hit", &mut mark);
                    if let Some(t) = prof_t.as_mut() {
                        TABLES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        *t = std::time::Instant::now();
                    }
                    made.push((slot, first * 32));
                    continue;
                }
                let (dyn_buf_writes, dyn_img_writes) = if !selected.is_empty() {
                    group.dynamic_uav_writes(written)
                } else {
                    (false, false)
                };
                let _ = crate::residency::take_staging_deferred();
                let mut any_deferred = false;
                let depth_before = TESTED_DEPTH.get();
                TESTED_DEPTH.set((depth_before.0, false));
                let mut cur_write_epoch = list.write_epoch();
                crate::descriptor::host::with_listed_entries(|lookup| {
                    let mut key_readable =
                        |handle: u64, kind: Option<ResourceType>, buf_w: bool, img_w: bool| {
                            let bw = stores_on && buf_w;
                            let iw = img_stores_on && img_w;
                            let rec = crate::descriptor::record_at(handle);
                            if let Some(words) = rec
                                && lookup
                                    .with_entry(words, |listed, pooled| {
                                        let Some(kind) = kind.or_else(|| listed.kind()) else {
                                            return;
                                        };
                                        if kind == ResourceType::Srv
                                            && listed.is_buffer_srv()
                                            && listed.ready_buf() == cur_write_epoch
                                        {
                                            return;
                                        }
                                        if kind == ResourceType::Srv
                                            && listed.is_buffer_srv()
                                            && let Some((shadow, address, len)) = listed.buf_copy_arc(pooled)
                                        {
                                            shadow.refresh(list, address, len);
                                            listed.set_ready_buf(cur_write_epoch);
                                            return;
                                        }
                                        let tested = TESTED_DEPTH.get();
                                        if kind == ResourceType::Srv {
                                            let r = listed.ready();
                                            if r.0 == cur_ready_epoch && r.1 == tested.0 {
                                                if r.2 {
                                                    TESTED_DEPTH.set((tested.0, true));
                                                }
                                                return;
                                            }
                                        }
                                        if kind == ResourceType::Uav
                                            && declare_once
                                            && !bw
                                            && listed.ready_uav() == (cur_ready_epoch, bw, iw)
                                        {
                                            return;
                                        }
                                        let _ = crate::residency::take_staging_deferred();
                                        TESTED_DEPTH.set((tested.0, false));
                                        readable_listed_uav(
                                            list,
                                            kind,
                                            listed.view_ref(),
                                            listed.buf_copy_arc(pooled),
                                            bw,
                                            iw,
                                        );
                                        let (re, we) = refresh_epochs(&mut watch_hi);
                                        cur_ready_epoch = re;
                                        cur_write_epoch = list.write_epoch();
                                        if use_buf_epoch {
                                            cur_w_ready_epoch = we;
                                        }
                                        let d = TESTED_DEPTH.get().1;
                                        TESTED_DEPTH.set((tested.0, tested.1 || d));
                                        let deferred = crate::residency::take_staging_deferred();
                                        any_deferred |= deferred;
                                        if !deferred {
                                            if kind == ResourceType::Srv && listed.is_buffer_srv() {
                                                listed.set_ready_buf(cur_write_epoch);
                                            } else if kind == ResourceType::Srv {
                                                listed.set_ready((cur_ready_epoch, tested.0, d));
                                            } else if kind == ResourceType::Uav && declare_once {
                                                listed.set_ready_uav((cur_ready_epoch, bw, iw));
                                            }
                                        }
                                    })
                                    .is_some()
                            {
                                return;
                            }
                            if let Some(view) = crate::descriptor::view(handle)
                                && let Some(kind) = kind.or_else(|| view_kind(&view))
                            {
                                readable_uav(list, kind, &view, bw, iw);
                                let (re, we) = refresh_epochs(&mut watch_hi);
                                cur_ready_epoch = re;
                                cur_write_epoch = list.write_epoch();
                                if use_buf_epoch {
                                    cur_w_ready_epoch = we;
                                }
                                any_deferred |= crate::residency::take_staging_deferred();
                            }
                        };
                    for (ei, u) in entries
                        .iter()
                        .enumerate()
                        .filter(|(_, u)| u.kind != ResourceType::Cbv)
                    {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        let used_idx = group.used_indices[ei];
                        key_readable(
                            handle,
                            Some(u.kind),
                            written.writes_used_buffer(used_idx),
                            written.writes_used_image(used_idx),
                        );
                    }
                    for &k in selected.iter() {
                        if group.entry(k).is_some() {
                            continue;
                        }
                        let handle = table + u64::from(k) * 32;
                        key_readable(handle, None, dyn_buf_writes, dyn_img_writes);
                    }
                });
                let depth = TESTED_DEPTH.get().1;
                TESTED_DEPTH.set((depth_before.0, depth_before.1 || depth));
                if once
                    && !any_deferred
                    && !crate::residency::take_staging_deferred()
                {
                    // (The epoch as it is now: what this changed itself it
                    // need not do again.)
                    if use_buf_epoch {
                        let mut buf_reader = reader;
                        buf_reader.tested_depth = 0;
                        known.note_ready(cur_w_ready_epoch, buf_reader, false);
                    } else {
                        known.note_ready(cur_ready_epoch, reader, depth);
                    }
                }
                #[cfg(feature = "diagnostics")]
                crate::copystat::stage("tables.hit", &mut mark);
                if let Some(t) = prof_t.as_mut() {
                    TABLES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                    *t = std::time::Instant::now();
                }
                made.push((slot, first * 32));
                continue;
            }
            if let Some(t) = prof_t.as_mut() {
                TABLES_PROF[2].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                *t = std::time::Instant::now();
            }
            let prep_t = prof.then(std::time::Instant::now);
            let Some(first) = self.alloc_dynamic_raw(heap_ptr, host, n) else {
                // The draw must not run with the title's own offsets
                // (slots never made for it); `bind` drops it.
                made.push((slot, u32::MAX));
                continue;
            };
            if prof {
                TABLES_PROF_N[2].fetch_add(1, Ordering::Relaxed);
                TABLES_PROF_N[3].fetch_add(u64::from(n), Ordering::Relaxed);
            }
            // The title's own slots of this table: what the draw reads of
            // them it brings up to date here, in the dynamic slots.
            let title_first = heap.index(table).filter(|first| first + n <= host.count());
            // They are such a table's, whatever they hold. (Of a big one,
            // which may lie over slots shaders pick by index, only the ones
            // the shader names.)
            let ctx = *batch_ctx.get_or_insert_with(crate::descriptor::host::TableBatchContext::current);
            if let Some(title) = title_first {
                if n <= 64 {
                    host.mark_slots_tabled(title, n, ctx.frame());
                } else {
                    for k in (0..n).filter(|&k| group.entry(k).is_some()) {
                        host.slot_tabled(title + k);
                    }
                }
            }
            if self.recording == 0 {
                static NEXT: AtomicU64 = AtomicU64::new(1);
                self.recording = NEXT.fetch_add(1, Ordering::Relaxed);
            }
            let recording = self.recording;
            let mut batch = host.begin_table_batch_with(ctx, needs_table_strides);
            if let Some(pt) = prep_t {
                TABLES_PROF[10].fetch_add(pt.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
            let mut listed_ns = 0u64;
            let mut other_ns = 0u64;
            let mut stage_hit_ns = 0u64;
            let mut stage_cold_ns = 0u64;
            let mut rd_run_ns = 0u64;
            let mut tabled_ns = 0u64;
            let (dyn_buf_writes, dyn_img_writes) = if !selected.is_empty() {
                group.dynamic_uav_writes(written)
            } else {
                (false, false)
            };
            let tabled_reread = crate::descriptor::host::tabled_reread();
            let mut cur_ready_epoch = list.epoch().wrapping_add(watch_hi);
            let mut cur_write_epoch = list.write_epoch();
            let mut entry_cursor = 0usize;
            let mut sel_cursor = 0usize;
            let _ = crate::residency::take_staging_deferred();
            let mut miss_any_deferred = false;
            let mut miss_has_cbv = false;
            let mut miss_buf_only = !group.has_uav && selected.is_empty();
            let miss_depth_before = TESTED_DEPTH.get();
            TESTED_DEPTH.set((miss_depth_before.0, false));
            // The whole range: a shader may index past the entries its
            // used-resource list names (descriptor arrays).
            batch.with_session(recording, |session| {
                let cur_frame = session.frame();
                for k in 0..n {
                    let slot_t = prof.then(std::time::Instant::now);
                    let index = first + k;
                    let at = table + u64::from(k) * 32;
                    while entry_cursor < group.by_descriptor.len()
                        && group.by_descriptor[entry_cursor].0 < k
                    {
                        entry_cursor += 1;
                    }
                    let span_start = entry_cursor;
                    let mut span_end = entry_cursor;
                    while span_end < group.by_descriptor.len()
                        && group.by_descriptor[span_end].0 == k
                    {
                        span_end += 1;
                    }
                    let entry_span = &group.by_descriptor[span_start..span_end];
                    let used = (!entry_span.is_empty()).then(|| &group.entries[entry_span[0].1]);
                    while sel_cursor < selected.len() && selected[sel_cursor] < k {
                        sel_cursor += 1;
                    }
                    let is_selected = sel_cursor < selected.len() && selected[sel_cursor] == k;
                    let record_words = crate::descriptor::record_at(at);
                    // A view this list has made before: its descriptor staged for
                    // one coalesced CopyDescriptors call, and nothing more if
                    // nothing changed in the list since. Non-listable views
                    // (CBV/RTAS) are returned directly to skip a second lock.
                    let direct_view = if let Some(words) = record_words {
                        if let Some((address, size)) = crate::descriptor::constant_from_record(words) {
                            Some(View::Constant(address, size))
                        } else {
                            let outcome = session.stage_listed_with(
                                words,
                                index,
                                &mut retired,
                                |listed, pooled, hit| {
                                    if let Some(t) = slot_t {
                                        let ns = t.elapsed().as_nanos() as u64;
                                        if hit {
                                            stage_hit_ns += ns;
                                        } else {
                                            stage_cold_ns += ns;
                                        }
                                        TABLES_PROF_N[if hit { 4 } else { 5 }]
                                            .fetch_add(1, Ordering::Relaxed);
                                    }
                                    let is_buf_srv = listed.is_buffer_srv();
                                    if !is_buf_srv {
                                        miss_buf_only = false;
                                    }
                                    let kind = used
                                        .map(|u| u.kind)
                                        .or_else(|| is_selected.then(|| listed.kind()).flatten());
                                    if let Some(kind) = kind {
                                        if kind == ResourceType::Srv
                                            && is_buf_srv
                                            && listed.ready_buf() == cur_write_epoch
                                        {
                                            if prof {
                                                TABLES_PROF_N[6].fetch_add(1, Ordering::Relaxed);
                                            }
                                        } else if kind == ResourceType::Srv && !is_buf_srv {
                                            let tested = TESTED_DEPTH.get();
                                            let r = listed.ready();
                                            if r.0 == cur_ready_epoch && r.1 == tested.0 {
                                                if prof {
                                                    TABLES_PROF_N[6].fetch_add(1, Ordering::Relaxed);
                                                }
                                                if r.2 {
                                                    TESTED_DEPTH.set((tested.0, true));
                                                }
                                            } else {
                                                let rd_t = prof.then(std::time::Instant::now);
                                                if prof {
                                                    TABLES_PROF_N[7].fetch_add(1, Ordering::Relaxed);
                                                }
                                                let _ = crate::residency::take_staging_deferred();
                                                TESTED_DEPTH.set((tested.0, false));
                                                readable_listed_uav(
                                                    list,
                                                    kind,
                                                    listed.view_ref(),
                                                    listed.buf_copy_arc(pooled),
                                                    false,
                                                    false,
                                                );
                                                (cur_ready_epoch, _) = refresh_epochs(&mut watch_hi);
                                                cur_write_epoch = list.write_epoch();
                                                let depth = TESTED_DEPTH.get().1;
                                                TESTED_DEPTH.set((tested.0, tested.1 || depth));
                                                let deferred = crate::residency::take_staging_deferred();
                                                miss_any_deferred |= deferred;
                                                if !deferred {
                                                    listed.set_ready((cur_ready_epoch, tested.0, depth));
                                                }
                                                if let Some(rt) = rd_t {
                                                    rd_run_ns += rt.elapsed().as_nanos() as u64;
                                                }
                                            }
                                        } else if kind == ResourceType::Srv {
                                            // Buffer SRV whose `ready_buf != cur_write_epoch`: skip
                                            // `TESTED_DEPTH` & `take_staging_deferred` (buffers never
                                            // read tested depth or defer texture staging).
                                            let rd_t = prof.then(std::time::Instant::now);
                                            if prof {
                                                TABLES_PROF_N[7].fetch_add(1, Ordering::Relaxed);
                                            }
                                            if let Some((shadow, address, len)) = listed.buf_copy_arc(pooled) {
                                                shadow.refresh(list, address, len);
                                                listed.set_ready_buf(cur_write_epoch);
                                            } else {
                                                readable_listed_uav(
                                                    list,
                                                    kind,
                                                    listed.view_ref(),
                                                    None,
                                                    false,
                                                    false,
                                                );
                                                (cur_ready_epoch, _) = refresh_epochs(&mut watch_hi);
                                                cur_write_epoch = list.write_epoch();
                                                listed.set_ready_buf(cur_write_epoch);
                                            }
                                            if let Some(rt) = rd_t {
                                                rd_run_ns += rt.elapsed().as_nanos() as u64;
                                            }
                                        } else {
                                            let (buf_w, img_w) = if !entry_span.is_empty() {
                                                group.span_uav_writes(entry_span, written)
                                            } else {
                                                (dyn_buf_writes, dyn_img_writes)
                                            };
                                            let bw = stores_on && buf_w;
                                            let iw = img_stores_on && img_w;
                                            if kind == ResourceType::Uav
                                                && declare_once
                                                && !bw
                                                && listed.ready_uav() == (cur_ready_epoch, bw, iw)
                                            {
                                                if prof {
                                                    TABLES_PROF_N[6].fetch_add(1, Ordering::Relaxed);
                                                }
                                            } else {
                                                let tested = TESTED_DEPTH.get();
                                                let rd_t = prof.then(std::time::Instant::now);
                                                if prof {
                                                    TABLES_PROF_N[7].fetch_add(1, Ordering::Relaxed);
                                                }
                                                let _ = crate::residency::take_staging_deferred();
                                                TESTED_DEPTH.set((tested.0, false));
                                                readable_listed_uav(
                                                    list,
                                                    kind,
                                                    listed.view_ref(),
                                                    listed.buf_copy_arc(pooled),
                                                    bw,
                                                    iw,
                                                );
                                                (cur_ready_epoch, _) = refresh_epochs(&mut watch_hi);
                                                cur_write_epoch = list.write_epoch();
                                                let depth = TESTED_DEPTH.get().1;
                                                TESTED_DEPTH.set((tested.0, tested.1 || depth));
                                                let deferred = crate::residency::take_staging_deferred();
                                                miss_any_deferred |= deferred;
                                                if !deferred && kind == ResourceType::Uav && declare_once {
                                                    listed.set_ready_uav((cur_ready_epoch, bw, iw));
                                                }
                                                if let Some(rt) = rd_t {
                                                    rd_run_ns += rt.elapsed().as_nanos() as u64;
                                                }
                                            }
                                        }
                                    }
                                    // (Told once per record and frame; with
                                    // `VICTORY_TABLED_REREAD=1` also of a slot the queue
                                    // holds again since, or if its host slot was unmade.)
                                    if listed.is_texture()
                                        && let Some(title) = title_first
                                    {
                                        let key = (u64::from(words[2]) << 32) | u64::from(words[1]);
                                        let need_mirror = kind.is_some() && !host.is_quick_key(title + k, key);
                                        if listed.tabled_rec() != cur_frame
                                            || listed.tabled() != Some((title + k, kind.is_some()))
                                            || need_mirror
                                            || (tabled_reread
                                                && kind.is_some()
                                                && host.texture_slot_queued(title + k))
                                        {
                                            let tb_t = prof.then(std::time::Instant::now);
                                            listed.set_tabled(Some((title + k, kind.is_some())), cur_frame);
                                            host.texture_slot_tabled(title + k, kind.is_some());
                                            if need_mirror {
                                                host.mirror_after(list, title + k, at);
                                            }
                                            if let Some(tt) = tb_t {
                                                tabled_ns += tt.elapsed().as_nanos() as u64;
                                            }
                                        }
                                    }
                                },
                            );
                            match outcome {
                                crate::descriptor::host::ListedOutcome::Hit => {
                                    if let Some(t) = slot_t {
                                        listed_ns += t.elapsed().as_nanos() as u64;
                                    }
                                    continue;
                                }
                                crate::descriptor::host::ListedOutcome::Direct(view) => Some(view),
                                crate::descriptor::host::ListedOutcome::Empty => None,
                            }
                        }
                    } else {
                        // `record_at(at)` already verified `w[0] != VIEW_TAG`, so
                        // `descriptor::view(at)` is guaranteed to return `None`.
                        None
                    };
                    match direct_view {
                        Some(View::Constant(address, size)) => {
                            miss_has_cbv = true;
                            // Renderer port 5: title memory in place is the
                            // card's to read where it is; nothing is copied.
                            if crate::port_cbv::in_place_on() {
                                match crate::shadow::find(address, u64::from(size))
                                    .filter(|s| s.in_place())
                                {
                                    Some(shadow) => {
                                        session.flush();
                                        if host.constant_raw_at(
                                            index,
                                            &shadow.buffer,
                                            shadow.gpu(address),
                                            size,
                                        ) {
                                            crate::port_cbv::in_place(size);
                                            if let Some(t) = slot_t {
                                                other_ns += t.elapsed().as_nanos() as u64;
                                            }
                                            continue;
                                        }
                                        crate::port_cbv::copied(false);
                                    }
                                    None => crate::port_cbv::copied(true),
                                }
                            }
                            if let Some((buffer, gpu)) =
                                list.place_constant(address as usize, size as usize)
                            {
                                session.constant_at(index, &buffer, gpu, size, &mut retired);
                                if let Some(t) = slot_t {
                                    other_ns += t.elapsed().as_nanos() as u64;
                                }
                                continue;
                            }
                            let cur_rgen = list.refresh_gen();
                            if self.list_cbv_gen != cur_rgen {
                                self.list_cbv_cache.clear();
                                self.list_cbv_gen = cur_rgen;
                            }
                            if let Some((gpu, res_raw, cbv_handle)) = self.list_cbv_cache.get_mut(&(address, size)) {
                                if session.constant_handle_at(index, size, *cbv_handle) {
                                    if let Some(t) = slot_t {
                                        other_ns += t.elapsed().as_nanos() as u64;
                                    }
                                    continue;
                                }
                                if let Some(h) = session.constant_cached_at(index, *gpu, size, *res_raw) {
                                    *cbv_handle = h;
                                    if let Some(t) = slot_t {
                                        other_ns += t.elapsed().as_nanos() as u64;
                                    }
                                    continue;
                                }
                            }
                            let slot_id = (std::ptr::from_ref(heap) as usize, index);
                            let mut cbv_handle = crate::descriptor::host::CachedCbvHandle::default();
                            match list.with_constants_held(
                                address as *const u8,
                                u64::from(size),
                                slot_id,
                                |buffer, gpu| {
                                    if let Some(h) = session.constant_at(index, buffer, gpu, size, &mut retired) {
                                        cbv_handle = h;
                                    }
                                },
                            ) {
                                Some(Some((gpu, res_raw))) => {
                                    self.list_cbv_cache.insert((address, size), (gpu, res_raw, cbv_handle));
                                }
                                Some(None) => {}
                                None => session.make_null(index, &mut retired),
                            }
                        }
                        Some(view) => {
                            miss_buf_only = false;
                            session.make_at(index, &view, &mut retired);
                            let kind = used
                                .map(|u| u.kind)
                                .or_else(|| is_selected.then(|| view_kind(&view)).flatten());
                            if let Some(kind) = kind {
                                let (buf_w, img_w) = if !entry_span.is_empty() {
                                    group.span_uav_writes(entry_span, written)
                                } else {
                                    (dyn_buf_writes, dyn_img_writes)
                                };
                                readable_uav(
                                    list,
                                    kind,
                                    &view,
                                    stores_on && buf_w,
                                    img_stores_on && img_w,
                                );
                                (cur_ready_epoch, _) = refresh_epochs(&mut watch_hi);
                                cur_write_epoch = list.write_epoch();
                                miss_any_deferred |= crate::residency::take_staging_deferred();
                            }
                            // The title's slot is a table's: out of the queue
                            // of textures picked by index if the draw read it
                            // (its texture is up to date now), and made in
                            // place as the texture pass would have made it,
                            // for a shader that picks it by index all the same.
                            if let Some(title) = title_first
                                && crate::descriptor::host::is_texture_view(&view)
                            {
                                host.texture_slot_tabled(title + k, kind.is_some());
                                if kind.is_some() {
                                    host.mirror_after(list, title + k, at);
                                }
                            }
                        }
                        None => {
                            session.make_null(index, &mut retired);
                            if used.is_some() {
                                once!(slot, "a table entry without a view");
                            }
                        }
                    }
                    if let Some(t) = slot_t {
                        other_ns += t.elapsed().as_nanos() as u64;
                    }
                }
            });
            let miss_depth = TESTED_DEPTH.get().1;
            TESTED_DEPTH.set((miss_depth_before.0, miss_depth_before.1 || miss_depth));
            let once = selected.is_empty() && (!group.has_uav || declare_once);
            let mut ft = FreshTable::new(first, miss_buf_only, needs_table_strides);
            if once && !miss_any_deferred && !crate::residency::take_staging_deferred() {
                if miss_buf_only {
                    let mut buf_reader = reader;
                    buf_reader.tested_depth = 0;
                    ft.note_ready(list.write_epoch().wrapping_add(watch_hi), buf_reader, false);
                } else {
                    ft.note_ready(cur_ready_epoch, reader, miss_depth);
                }
            }
            self.fresh_tables.insert(key, ft);
            let flush_t = prof.then(std::time::Instant::now);
            batch.finish();
            self.push_dynamic(heap_ptr, host.id(), first, n);
            if prof {
                note_fresh_miss_reuse(ctx.frame(), n, key.2, miss_has_cbv);
                if listed_ns > 0 {
                    TABLES_PROF[3].fetch_add(listed_ns, Ordering::Relaxed);
                }
                if other_ns > 0 {
                    TABLES_PROF[4].fetch_add(other_ns, Ordering::Relaxed);
                }
                if stage_hit_ns > 0 {
                    TABLES_PROF[6].fetch_add(stage_hit_ns, Ordering::Relaxed);
                }
                if stage_cold_ns > 0 {
                    TABLES_PROF[7].fetch_add(stage_cold_ns, Ordering::Relaxed);
                }
                if rd_run_ns > 0 {
                    TABLES_PROF[8].fetch_add(rd_run_ns, Ordering::Relaxed);
                }
                if tabled_ns > 0 {
                    TABLES_PROF[9].fetch_add(tabled_ns, Ordering::Relaxed);
                }
                if let Some(t) = flush_t {
                    TABLES_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
                }
                prof_t = Some(std::time::Instant::now());
            }
            #[cfg(feature = "diagnostics")]
            crate::copystat::stage("tables.new", &mut mark);
            made.push((slot, first * 32));
        }
        if !retired.is_empty() {
            let retire_t = prof.then(std::time::Instant::now);
            crate::host::retire_resources(retired);
            if let Some(t) = retire_t {
                TABLES_PROF[5].fetch_add(t.elapsed().as_nanos() as u64, Ordering::Relaxed);
            }
        }
        made
    }

    /// The first draws, at debug level: what they bind and read
    /// (diagnostics builds).
    #[cfg(feature = "diagnostics")]
    pub(super) fn trace(&self, kind: &str, count: u32, first: u32) {
        static TRACED: AtomicU64 = AtomicU64::new(0);
        if !tracing::enabled!(tracing::Level::DEBUG) {
            return;
        }
        let listed = crate::capture::listed(crate::queue::presented() + 1);
        let logged = listed || TRACED.fetch_add(1, Ordering::Relaxed) < 64;
        let targets: Vec<String> = self
            .targets
            .iter()
            .filter_map(|&t| crate::resource::host_made(t as This))
            .map(|t| {
                // SAFETY: a live resource.
                let d = unsafe { t.GetDesc() };
                format!("{}x{} f{}", d.Width, d.Height, d.Format.0)
            })
            .collect();
        let v = self.vertex[0];
        let line = format!(
            "{kind} {count} from {first} topology {} pipeline {:#x} targets {targets:?} vb {:#x}+{} stride {} reads {:?}",
            self.topology,
            self.pipeline,
            v.address,
            v.size,
            v.stride,
            self.reads(false)
        );
        if logged {
            tracing::debug!("draw {line}");
        }
        let mut frame = FRAME.lock().unwrap_or_else(|e| e.into_inner());
        if frame.len() < 256 {
            frame.push(line);
        }
    }

    /// What a draw's shaders read, one line per used resource (diagnostics
    /// builds).
    #[cfg(feature = "diagnostics")]
    pub(super) fn reads(&self, compute: bool) -> Vec<String> {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return vec!["no host pipeline".into()];
        };
        let mut out = Vec::new();
        for stage in &p.stages {
            let t = stage.translated();
            for u in &t.used {
                let what = match (u.root, self.roots_ref(compute).get(usize::from(u.slot))) {
                    (RootType::Table, Some(Root::Table(table))) => {
                        let handle = table + u64::from(u.table_offset_dwords) * 4;
                        describe(crate::descriptor::view(handle).as_ref())
                    }
                    (root, _) => format!("{root:?}"),
                };
                out.push(format!(
                    "{} {:?} s{}+{}: {what}",
                    stage.shader.hash, u.kind, u.slot, u.table_offset_dwords
                ));
            }
        }
        out
    }

    pub(super) fn record_framegen_camera(&self, list: &HostList) {
        if !crate::streamline::fsr::ml_active() {
            return;
        }
        let Some(pipeline) = crate::pipeline::host_pipeline(self.pipeline as This) else { return };
        // The fullscreen velocity pass verified in Marvisak/VIctory PR #2751.
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "4adcfeaa24ae6450")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "9ab96b7a002d6ac8")
        {
            return;
        }
        let Some(Root::Table(table)) = self.roots_ref(false).get(1) else { return };
        let Some(handle) = table.checked_add(8 * 4) else { return };
        let Some(View::Constant(address, size)) = crate::descriptor::view(handle) else { return };
        let Some(viewport) = self.viewports.first() else { return };
        crate::streamline::fsr::camera::record(list, address, size, [viewport.Width, viewport.Height]);
    }

    pub(crate) fn draw(
        &mut self,
        list: &HostList,
        vertices: u32,
        instances: u32,
        first: u32,
        first_instance: u32,
    ) {
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("draw", vertices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, vertices == 3 && instances == 1);
        }
        let ready = self.prepare(list, false);
        // A pipeline with the rectangle geometry stage draws the title's
        // vertices as they are; any other gets its rectangles expanded.
        let rects = self.topology == RECTANGLES && !self.completes_rects();
        let ran = ready && (!rects || self.rectangles(list, vertices, first));
        if ran {
            // Rectangles were expanded into their own vertex buffers.
            let (count, from) = if rects {
                (vertices / 3 * 6, 0)
            } else {
                (vertices, first)
            };
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("draw {count}x{instances}"), false));
            let frontend = if count == 3 && instances == 1 { self.native_frontend_viewport() } else { None };
            if let Some(viewport) = frontend {
                viewports(list, &[viewport]);
            }
            #[cfg(feature = "diagnostics")]
            let wbi_tok = list.wbi_begin(|| {
                let name = crate::pipeline::host_pipeline(self.pipeline as This)
                    .map_or("?", |p| p.name.as_str());
                format!("draw {name} v={count} i={instances}")
            });
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawInstanced(count, instances, from, first_instance)
            };
            #[cfg(feature = "diagnostics")]
            list.wbi_end(wbi_tok);
            if frontend.is_some() {
                viewports(list, &self.viewports);
            }
            if count == 3 && instances == 1 {
                self.record_framegen_camera(list);
            }
            self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
            self.finish_depth_writes(list);
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }

    /// With frame generation (`crate::streamline`), before a draw into one
    /// colour target without depth: if the target is one the title presents,
    /// the draw is told there, where the colour without the interface is
    /// copied in front of the title's interface composite. `triangle`: one
    /// triangle, one instance (the composite's shape). Only copies and
    /// barriers are recorded; the target is moved back to a render target by
    /// the draw's own preparation.
    pub(super) fn before_shown_target(&self, list: &HostList, triangle: bool) {
        if self.depth != 0 {
            return;
        }
        let &[target] = self.targets.as_slice() else {
            return;
        };
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return;
        };
        if p.compute || p.mesh {
            return;
        }
        crate::streamline::before_target_draw(list, target as This, p, triangle);
    }

    /// Whether the bound pipeline completes rectangles itself, in the
    /// geometry stage rectangle pipelines get (`HostPipeline::rects`).
    pub(super) fn completes_rects(&self) -> bool {
        crate::pipeline::host_pipeline(self.pipeline as This).is_some_and(|p| p.rects)
    }

    /// With a 1440p output (`VICTORY_NATIVE_1440P=1`, set by the runner when
    /// it patches the image for it): the frontend's last triangle is drawn
    /// in output pixels, but some screens project it against the legacy
    /// 3840x2160 canvas; for that draw the viewport is the canvas, so that
    /// the projection lands on the 2560x1440 target. The scissor and target
    /// stay 1440p. From DexNom's fork (`State::native_frontend_viewport`,
    /// GPL-3.0-or-later).
    pub(super) fn native_frontend_viewport(&self) -> Option<D3D12_VIEWPORT> {
        static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
        if !*ENABLED.get_or_init(|| std::env::var("VICTORY_NATIVE_1440P").as_deref() == Ok("1"))
            || self.depth != 0
        {
            return None;
        }
        let [viewport] = self.viewports.as_slice() else {
            return None;
        };
        if (viewport.TopLeftX, viewport.TopLeftY, viewport.Width, viewport.Height) != (0.0, 0.0, 2560.0, 1440.0) {
            return None;
        }
        let pipeline = crate::pipeline::host_pipeline(self.pipeline as This)?;
        if !pipeline.stages.iter().any(|stage| stage.shader.hash == "0602c2384acbb3b2")
            || !pipeline.stages.iter().any(|stage| stage.shader.hash == "a78d088fa55aa495")
        {
            return None;
        }
        let Root::Table(table) = self.roots_ref(false).first()? else {
            return None;
        };
        let View::Constant(address, 480) = crate::descriptor::view(table.checked_add(64)?)? else {
            return None;
        };
        let mut matrix = [0u8; 64];
        if !crate::host::read_into(address.checked_add(64)? as *const u8, &mut matrix) {
            return None;
        }
        #[rustfmt::skip]
        let legacy_projection: [f32; 16] = [
            2.0 / 3840.0, 0.0, 0.0, 0.0,
            0.0, -2.0 / 2160.0, 0.0, 0.0,
            0.0, 0.0, -1.0, 0.0,
            -1.0, 1.0, 0.0, 1.0,
        ];
        if !matrix.as_chunks::<4>().0.iter().zip(legacy_projection).all(|(word, expected)| f32::from_le_bytes(*word) == expected)
        {
            return None;
        }
        static FIRST: std::sync::Once = std::sync::Once::new();
        FIRST.call_once(|| tracing::info!("the frontend's legacy 4K projection drawn on the 1440p target"));
        Some(D3D12_VIEWPORT { Width: 3840.0, Height: 2160.0, ..*viewport })
    }

    /// Binds vertex buffers holding the rectangles of vertices `first..first
    /// + count` as triangles, made when the list is submitted.
    pub(super) fn rectangles(&mut self, list: &HostList, count: u32, first: u32) -> bool {
        let Some(p) = crate::pipeline::host_pipeline(self.pipeline as This) else {
            return false;
        };
        let rects = u64::from(count / 3);
        for slot in 0..32 {
            let elements: Vec<(u32, u32)> = p
                .inputs
                .iter()
                .filter(|e| e.slot == slot && !e.per_instance)
                .map(|e| (e.offset, e.format))
                .collect();
            if elements.is_empty() {
                continue;
            }
            let v = self.vertex[slot as usize];
            let stride = u64::from(v.stride);
            let from = v.address + u64::from(first) * stride;
            if v.address == 0
                || stride == 0
                || u64::from(first + count) * stride > u64::from(v.size)
                || crate::shadow::find(from, rects * 3 * stride).is_none()
            {
                once!(slot, "rectangle vertices outside their buffer");
                return false;
            }
            let Some((gpu, to)) = list.scratch(rects * 6 * stride) else {
                return false;
            };
            let (from, to, stride) = (from as usize, to as usize, stride as usize);
            let n = rects as usize;
            list.defer_host_read(from, n * 3 * stride, move || {
                // The vertices are read through the kernel, at submission; in
                // place only if that fails, with no change of mapping under
                // the read (see `crate::watch::title_memory_reading`): while
                // the world streams a change is under way most of the time,
                // and this is the thread that submits.
                let mut read = vec![0u8; n * 3 * stride];
                let held = (!crate::host::read_into(from as *const u8, &mut read)).then(crate::watch::title_memory_reading);
                // SAFETY: the vertices lie in a title buffer (checked when
                // recorded) and the scratch memory is the list's.
                let (src, dst) = unsafe {
                    (
                        if held.is_some() { std::slice::from_raw_parts(from as *const u8, n * 3 * stride) } else { &read[..] },
                        std::slice::from_raw_parts_mut(to as *mut u8, n * 6 * stride),
                    )
                };
                crate::primitive::expand_rects(src, dst, stride, &elements);
            });
            let view = D3D12_VERTEX_BUFFER_VIEW {
                BufferLocation: gpu,
                SizeInBytes: (rects * 6 * stride as u64) as u32,
                StrideInBytes: v.stride,
            };
            self.host_vertex_mask &= !(1u32 << slot);
            // SAFETY: an open list; the view names live scratch memory.
            unsafe { list.list.IASetVertexBuffers(slot, Some(&[view])) };
        }
        true
    }

    pub(crate) fn draw_indexed(
        &mut self,
        list: &HostList,
        indices: u32,
        instances: u32,
        first: u32,
        base: i32,
        first_instance: u32,
    ) {
        self.window = None;
        #[cfg(feature = "diagnostics")]
        self.trace("indexed", indices, first);
        if crate::streamline::hudless_wanted() {
            self.before_shown_target(list, false);
        }
        // Indexed rectangles are drawn by the rectangle geometry stage
        // alone (nothing expands them on the CPU).
        let lost = self.topology == RECTANGLES && !self.completes_rects();
        if lost {
            once!("indexed rectangles not drawn");
        }
        let ran = !lost && self.prepare(list, true);
        if ran {
            #[cfg(feature = "diagnostics")]
            list.note_op(|| self.op_text(format!("indexed {indices}x{instances}"), false));
            #[cfg(feature = "diagnostics")]
            let wbi_tok = list.wbi_begin(|| {
                let name = crate::pipeline::host_pipeline(self.pipeline as This)
                    .map_or("?", |p| p.name.as_str());
                format!("draw_idx {name} idx={indices} i={instances}")
            });
            // SAFETY: an open list with everything set.
            unsafe {
                list.list
                    .DrawIndexedInstanced(indices, instances, first, base, first_instance)
            };
            #[cfg(feature = "diagnostics")]
            list.wbi_end(wbi_tok);
            self.drew(list, crate::pipeline::host_pipeline(self.pipeline as This));
            self.finish_depth_writes(list);
            DRAWN.fetch_add(1, Ordering::Relaxed);
        }
        if !ran {
            DROPPED.fetch_add(1, Ordering::Relaxed);
            #[cfg(feature = "diagnostics")]
            dropped(self.pipeline);
        }
    }
}
