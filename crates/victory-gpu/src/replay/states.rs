//! The states textures are in, as lists that ran left them: from the
//! barriers, the copies that promote a texture out of the common state, and
//! the decay at the end of a submission. Buffers are in the common state
//! between submissions, always, and are not kept here.

use std::collections::HashMap;

use super::wire::{ALL, Barrier, Cmd, Loc};

pub const COMMON: u32 = 0;
pub const RENDER_TARGET: u32 = 0x4;
pub const UNORDERED_ACCESS: u32 = 0x8;
pub const DEPTH_WRITE: u32 = 0x10;
pub const COPY_DEST: u32 = 0x400;
pub const COPY_SOURCE: u32 = 0x800;
pub const RESOLVE_DEST: u32 = 0x1000;

/// A change of state a list makes, to apply when it runs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Change {
    pub res: u32,
    pub sub: u32,
    pub after: u32,
    /// A copy into it: it is in the copy-destination state afterwards if it
    /// was in the common state, else as it was.
    pub promoted: bool,
    /// An aliasing barrier made it the one in use.
    pub alias: bool,
}

#[derive(Clone, Debug)]
struct One {
    subs: u32,
    /// Decays to the common state after each submission.
    decays: bool,
    /// Created with Enhanced Barriers (`Create*Resource2/3`): tracks
    /// `D3D12_BARRIER_LAYOUT`, never implicitly promotes or decays.
    enhanced: bool,
    all: u32,
    each: Vec<u32>,
}

/// The states of textures, by id.
#[derive(Clone, Debug, Default)]
pub struct States {
    map: HashMap<u32, One>,
    touched: Vec<u32>,
    /// When a placed resource was last the one in use (made, or named by an
    /// aliasing barrier), by id; higher is later.
    pub used: HashMap<u32, u64>,
    clock: u64,
}

impl States {
    /// A texture of `subs` subresources starts in `state`.
    pub fn add(&mut self, res: u32, subs: u32, state: u32, decays: bool) {
        self.map.insert(
            res,
            One {
                subs: subs.max(1),
                decays,
                enhanced: false,
                all: state,
                each: Vec::new(),
            },
        );
    }

    /// An Enhanced-Barriers texture (`Create*Resource2/3`) starts in `layout`
    /// and never implicitly promotes or decays.
    pub fn add_enhanced(&mut self, res: u32, subs: u32, layout: u32) {
        self.map.insert(
            res,
            One {
                subs: subs.max(1),
                decays: false,
                enhanced: true,
                all: layout,
                each: Vec::new(),
            },
        );
    }

    /// A placed resource is the one in use now.
    pub fn in_use(&mut self, res: u32) {
        self.clock += 1;
        self.used.insert(res, self.clock);
    }

    pub fn remove(&mut self, res: u32) {
        self.map.remove(&res);
        self.used.remove(&res);
    }

    /// One state, or one for each subresource.
    pub fn get(&self, res: u32) -> Option<Vec<u32>> {
        let one = self.map.get(&res)?;
        Some(if one.each.is_empty() {
            vec![one.all]
        } else {
            one.each.clone()
        })
    }

    pub fn change(&mut self, c: &Change) {
        if c.alias {
            self.in_use(c.res);
            return;
        }
        let Some(one) = self.map.get_mut(&c.res) else {
            return;
        };
        if c.promoted && one.enhanced {
            return;
        }
        let new = |old: u32| match (c.promoted, old) {
            (true, COMMON) => COPY_DEST,
            (true, old) => old,
            (false, _) => c.after,
        };
        if c.sub == ALL || one.subs == 1 {
            one.all = new(one.all);
            if c.promoted {
                one.each.iter_mut().for_each(|s| *s = new(*s));
            } else {
                one.each.clear();
            }
        } else if c.sub < one.subs {
            if one.each.is_empty() {
                one.each = vec![one.all; one.subs as usize];
            }
            let s = &mut one.each[c.sub as usize];
            *s = new(*s);
            if one.each.iter().all(|s| *s == one.each[0]) {
                one.all = one.each[0];
                one.each.clear();
            }
        }
        if one.decays {
            self.touched.push(c.res);
        }
    }

    /// The end of a submission (one `ExecuteCommandLists`).
    pub fn decay(&mut self) {
        for res in std::mem::take(&mut self.touched) {
            if let Some(one) = self.map.get_mut(&res) {
                one.all = COMMON;
                one.each.clear();
            }
        }
    }
}

/// The changes a command makes.
pub fn changes(cmd: &Cmd, out: &mut Vec<Change>) {
    let promoted = |res, sub| Change {
        res,
        sub,
        after: COPY_DEST,
        promoted: true,
        alias: false,
    };
    match cmd {
        Cmd::Barriers { all } => {
            for b in all {
                match *b {
                    // The first half of a split barrier changes nothing yet.
                    Barrier::Transition {
                        flags,
                        res,
                        sub,
                        after,
                        ..
                    } if flags & 1 == 0 => {
                        out.push(Change {
                            res,
                            sub,
                            after: after as u32,
                            promoted: false,
                            alias: false,
                        });
                    }
                    Barrier::Alias { after, .. } if after != 0 => {
                        out.push(Change {
                            res: after,
                            sub: ALL,
                            after: 0,
                            promoted: false,
                            alias: true,
                        });
                    }
                    _ => {}
                }
            }
        }
        Cmd::EnhancedBarriers { textures, .. } => {
            for t in textures {
                if t.res == 0 || t.layout_before == t.layout_after {
                    continue;
                }
                let sub = if t.num_mips == 0
                    || (t.num_mips == 1 && t.num_slices == 1 && t.first_slice == 0 && t.first_plane == 0)
                {
                    t.index_or_first_mip
                } else {
                    ALL
                };
                out.push(Change {
                    res: t.res,
                    sub,
                    after: t.layout_after as u32,
                    promoted: false,
                    alias: false,
                });
            }
        }
        Cmd::CopyTexture {
            dst: Loc::Sub { res, sub },
            ..
        } => out.push(promoted(*res, *sub)),
        Cmd::CopyResource { dst, .. } => out.push(promoted(*dst, ALL)),
        _ => {}
    }
}

#[cfg(test)]
#[path = "../../tests/unit/replay/states.rs"]
mod tests;
