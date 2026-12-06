use super::*;

#[repr(C)]
struct HudEntry {
    hash: u32,
    _pad: u32,
    comp: u64,
}

#[repr(C, align(8))]
struct HudVtable {
    slots: [u64; 6],
}

#[repr(C, align(8))]
struct HudComp {
    vtable: u64,
    _pad1: [u8; 0x2c],
    vis: u32,      // +0x34
    suppress: u16, // +0x38
    state: u8,     // +0x3a
    _pad2: [u8; 5],
}

fn make_comp(vtbl: &HudVtable, state: u8, suppress: u16, vis: u32) -> HudComp {
    HudComp {
        vtable: std::ptr::from_ref(vtbl) as u64,
        _pad1: [0; 0x2c],
        vis,
        suppress,
        state,
        _pad2: [0; 5],
    }
}

#[test]
fn hud_comp_visibility_matches_engine_check() {
    let base = 0x1000_0000usize;
    let vtbl = HudVtable {
        slots: [0, 0, 0, 0, 0, (base + HUD_STD_STATE_VFN) as u64],
    };

    let hidden_preloaded = make_comp(&vtbl, 2, 0, 1);
    let visible_normal = make_comp(&vtbl, 2, 0, 0);
    let visible_forced = make_comp(&vtbl, 2, 0, 3);
    let suppressed = make_comp(&vtbl, 2, 1, 0);
    let unloaded = make_comp(&vtbl, 1, 0, 0);

    let entries = [
        HudEntry { hash: 0x01c4_6ad2, _pad: 0, comp: std::ptr::from_ref(&suppressed) as u64 },
        HudEntry { hash: 0x1111_1111, _pad: 0, comp: std::ptr::from_ref(&visible_normal) as u64 },
        HudEntry { hash: HUD_QUICK_SELECT, _pad: 0, comp: std::ptr::from_ref(&hidden_preloaded) as u64 },
        HudEntry { hash: 0x3333_3333, _pad: 0, comp: std::ptr::from_ref(&visible_forced) as u64 },
        HudEntry { hash: 0x4444_4444, _pad: 0, comp: std::ptr::from_ref(&unloaded) as u64 },
    ];
    let ptr = entries.as_ptr() as u64;

    unsafe {
        assert!(!hud_comp_visible(base, ptr, entries.len(), HUD_QUICK_SELECT));
        assert!(hud_comp_visible(base, ptr, entries.len(), 0x1111_1111));
        assert!(hud_comp_visible(base, ptr, entries.len(), 0x3333_3333));
        assert!(!hud_comp_visible(base, ptr, entries.len(), 0x01c4_6ad2));
        assert!(!hud_comp_visible(base, ptr, entries.len(), 0x4444_4444));
    }
}

unsafe fn write_u64(buf: &mut [u8], off: usize, val: u64) {
    unsafe { buf.as_mut_ptr().add(off).cast::<u64>().write_unaligned(val) };
}

unsafe fn write_u32(buf: &mut [u8], off: usize, val: u32) {
    unsafe { buf.as_mut_ptr().add(off).cast::<u32>().write_unaligned(val) };
}

#[test]
fn vehicle_seat_distinguishes_none_driver_passenger_and_exited_driver() {
    let mut arena = vec![0u8; 0x0ac0_0000];
    let base = arena.as_ptr() as usize;

    let ped_idx = 2usize;
    let ped_handle: u32 = 0x0046_0000 | (ped_idx as u32);
    let other_ped_idx = 5usize;
    let other_ped_handle: u32 = 0x0046_0000 | (other_ped_idx as u32);
    let veh_idx = 3usize;
    let veh_handle: u32 = 0x0444_0000 | (veh_idx as u32); // type_idx = (>>17) & 0x1f = 2 (`CVehicle`)

    let mut ped_storage = [0u8; 8 * 0x100];
    let mut ped_flags = [0u32; 8];
    let mut ped_pool = [0u8; 0x40];
    let ped_storage_ptr = ped_storage.as_ptr() as u64;
    let player_ptr = ped_storage_ptr + (ped_idx * 0x100) as u64;

    let mut non_ped = [0u8; 0x100];
    #[repr(C, align(16))]
    struct AlignedVeh([u8; 0x100]);
    #[repr(C, align(8))]
    struct AlignedModelInfo([u8; 0x200]);
    let mut veh = AlignedVeh([0u8; 0x100]);
    let veh_ptr = veh.0.as_ptr() as u64;
    let mut model_info = AlignedModelInfo([0u8; 0x200]);
    let model_info_ptr = model_info.0.as_ptr() as u64;

    let ped_stride = 0x50usize;
    let mut ped_map = vec![0xffffu16; 8 * ped_stride];
    let mut ped_pools = vec![0u64; ped_stride * 2];
    let mut comp46_pool = vec![0u8; 2 * 0xe00];
    let mut comp47_pool = vec![0u8; 3 * 0x900];

    let reg_stride = 0x10usize;
    let seat_comp_slot = 0x07usize;
    let mut reg_map = vec![0xffffu16; 8 * reg_stride];
    let mut reg_pools = vec![0u64; reg_stride * 2];
    let mut seat_comp_pool = vec![0u8; 2 * 0x100];

    unsafe {
        ped_storage[ped_idx * 0x100 + 0x30] = ENTITY_TYPE_PED;
        write_u32(&mut ped_storage, ped_idx * 0x100 + 0x9c, ped_handle);
        ped_flags[ped_idx] = 0x8000_0000 | (ped_handle & 0x07fe_0000);

        ped_storage[other_ped_idx * 0x100 + 0x30] = ENTITY_TYPE_PED;
        write_u32(&mut ped_storage, other_ped_idx * 0x100 + 0x9c, other_ped_handle);
        ped_flags[other_ped_idx] = 0x8000_0000 | (other_ped_handle & 0x07fe_0000);

        non_ped[0x30] = ENTITY_TYPE_VEHICLE;
        write_u32(&mut non_ped, 0x9c, ped_handle);

        veh.0[0x30] = ENTITY_TYPE_VEHICLE;
        write_u32(&mut veh.0, 0x9c, veh_handle);

        // Wire `CPed::ms_pPool` (`0x0abb_6918`).
        write_u64(&mut ped_pool, 0x00, ped_storage_ptr);
        write_u32(&mut ped_pool, 0x08, 0x100);
        write_u64(&mut ped_pool, 0x28, ped_flags.as_ptr() as u64);
        write_u32(&mut ped_pool, 0x30, 0x8000_0000);
        write_u64(&mut arena, PED_POOL, ped_pool.as_ptr() as u64);

        // Wire `CPed` ECS components `0x46` and `0x47` for `ped_idx`.
        write_u32(&mut arena, PED_COMP_STRIDE, ped_stride as u32);
        write_u64(&mut arena, PED_COMP_MAP, ped_map.as_ptr() as u64);
        write_u64(&mut arena, PED_COMP_POOLS, ped_pools.as_ptr() as u64);
        ped_map[ped_idx * ped_stride + PED_COMP_VEH_ALT] = 1;
        ped_pools[PED_COMP_VEH_ALT * 2] = comp46_pool.as_ptr() as u64;
        ped_pools[PED_COMP_VEH_ALT * 2 + 1] = 0xe00;
        ped_map[ped_idx * ped_stride + PED_COMP_VEHICLE] = 2;
        ped_pools[PED_COMP_VEHICLE * 2] = comp47_pool.as_ptr() as u64;
        ped_pools[PED_COMP_VEHICLE * 2 + 1] = 0x900;

        // Wire `GLOBAL_COMP_REGISTRY` type 2 (`CVehicle`) `CSeatComponent` (`+0x77`).
        let reg_off = GLOBAL_COMP_REGISTRY + 2 * GLOBAL_COMP_REG_STRIDE;
        write_u32(&mut arena, reg_off + 0x14, reg_stride as u32);
        arena[reg_off + VEH_SEAT_COMP_SLOT_OFF] = seat_comp_slot as u8;
        write_u64(&mut arena, reg_off + 0x20, reg_map.as_ptr() as u64);
        write_u64(&mut arena, reg_off + 0x30, reg_pools.as_ptr() as u64);
        reg_map[veh_idx * reg_stride + seat_comp_slot] = 1;
        reg_pools[seat_comp_slot * 2] = seat_comp_pool.as_ptr() as u64;
        reg_pools[seat_comp_slot * 2 + 1] = 0x100;

        let non_ped_ptr = non_ped.as_ptr() as u64;
        let c46_off = 0xe00;
        let c47_off = 2 * 0x900;
        let seat_mgr_off = 0x100 + 0x40;

        // 1. Null / non-ped / on-foot -> None.
        assert_eq!(vehicle_seat_for_player(base, 0), VehicleSeat::None);
        assert_eq!(vehicle_seat_for_player(base, non_ped_ptr), VehicleSeat::None);
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::None);

        // 2. Seated in `CVehicle` (no model info yet) via `comp47` + `CSeatManager` -> Driver.
        write_u32(&mut comp47_pool, c47_off + 0x10, PED_IN_VEHICLE_BIT);
        write_u64(&mut comp47_pool, c47_off + 0x898, veh_ptr);
        seat_comp_pool[seat_mgr_off] = 1;
        write_u32(&mut seat_comp_pool, seat_mgr_off + 0x44 + 4, ped_handle);
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::Driver);

        // 2b. Wire `CVehicleModelInfo`: ground/water/rail types keep `Driver`; Plane(1)/Heli(5)/Blimp(6) -> `AircraftPilot`.
        write_u64(&mut veh.0, 0x20, model_info_ptr);
        model_info.0[0x99] = MODEL_TYPE_VEHICLE;
        for non_air in [0u32, 2, 7, 8, 9, 12] {
            write_u32(&mut model_info.0, VEH_MODEL_TYPE_OFF as usize, non_air);
            assert_eq!(
                vehicle_seat_for_player(base, player_ptr),
                VehicleSeat::Driver,
                "non-aircraft eVehicleType {non_air} should stay Driver"
            );
        }
        for air in [1u32, 5, 6] {
            write_u32(&mut model_info.0, VEH_MODEL_TYPE_OFF as usize, air);
            assert_eq!(
                vehicle_seat_for_player(base, player_ptr),
                VehicleSeat::AircraftPilot,
                "aircraft eVehicleType {air} should return AircraftPilot"
            );
        }
        // Wrong `MI_TYPE` at `+0x99` must not misclassify as aircraft.
        model_info.0[0x99] = 1;
        write_u32(&mut model_info.0, VEH_MODEL_TYPE_OFF as usize, 1);
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::Driver);
        model_info.0[0x99] = MODEL_TYPE_VEHICLE;

        // 3. Different ped in driver seat (even in an aircraft) -> Passenger.
        write_u32(&mut seat_comp_pool, seat_mgr_off + 0x44 + 4, other_ped_handle);
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::Passenger);
        write_u32(&mut model_info.0, VEH_MODEL_TYPE_OFF as usize, 0);

        // 4. Empty / invalid driver seat while seated in vehicle -> Passenger.
        write_u32(&mut seat_comp_pool, seat_mgr_off + 0x44 + 4, INVALID_HANDLE_IDX);
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::Passenger);
        seat_comp_pool[seat_mgr_off] = 0xff;
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::Passenger);

        // 5. Exited vehicle (`m_pLastVehicle` retained at `+0x898`, bit `0x20` cleared) -> None even if `seat_mgr` matches.
        seat_comp_pool[seat_mgr_off] = 1;
        write_u32(&mut seat_comp_pool, seat_mgr_off + 0x44 + 4, ped_handle);
        write_u32(&mut comp47_pool, c47_off + 0x10, 0x2000);
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::None);

        // 6. Fallback: `comp46` (`+0xdb2 & 1`, `+0xda0`) + `ENTITY_POOL_PED` when `PED_POOL` is null -> Driver.
        write_u32(&mut comp47_pool, c47_off + 0x10, 0);
        comp46_pool[c46_off + 0xdb2] = 1;
        write_u64(&mut comp46_pool, c46_off + 0xda0, veh_ptr);
        write_u64(&mut arena, PED_POOL, 0);
        write_u64(&mut arena, ENTITY_POOL_PED, ped_pool.as_ptr() as u64);
        assert_eq!(vehicle_seat_for_player(base, player_ptr), VehicleSeat::Driver);
    }
}

#[repr(C, align(16))]
struct FakeAutoCenter {
    bytes: [u8; 0x180],
}

#[test]
fn auto_center_hold_locks_outputs_and_zeros_spring_velocities() {
    let mut ac = FakeAutoCenter { bytes: [0xff; 0x180] };
    ac.bytes[0x17c..0x180].copy_from_slice(&0.42f32.to_ne_bytes());
    let mut out_buf = [9.0f32, 8.0, 7.0, 6.0];
    let ac_ptr = std::ptr::from_mut(&mut ac) as u64;
    unsafe {
        write_u64(&mut ac.bytes, 0xe8, out_buf.as_mut_ptr() as u64);
        apply_auto_center_hold(ac_ptr, 1.25, -0.35);

        assert_eq!(out_buf, [1.25, -0.35, 0.0, 0.0]);
        let f90 = ac.bytes.as_ptr().add(0xf0).cast::<[f32; 4]>().read_unaligned();
        assert_eq!(f90, [1.25, -0.35, 0.0, 0.0]);

        let read_f32 = |off: usize| ac.bytes.as_ptr().add(off).cast::<f32>().read_unaligned();
        // Zeroed springs (+0x48, +0x64)
        for base_off in [0x48usize, 0x64usize] {
            assert_eq!(read_f32(base_off), 0.0);
            assert_eq!(read_f32(base_off + 0x04), 0.0);
            assert_eq!(read_f32(base_off + 0x10), 0.0);
            assert_eq!(read_f32(base_off + 0x18), 1.0);
        }
        // Anchored heading (+0x80) and pitch (+0x9c) springs
        assert_eq!(read_f32(0x80), 1.25);
        assert_eq!(read_f32(0x84), 0.0);
        assert_eq!(read_f32(0x90), 1.25);
        assert_eq!(read_f32(0x98), 1.0);
        assert_eq!(read_f32(0x9c), -0.35);
        assert_eq!(read_f32(0xa0), 0.0);
        assert_eq!(read_f32(0xac), -0.35);
        assert_eq!(read_f32(0xb4), 1.0);

        assert_eq!(read_f32(0x178), 0.0);
        assert!((read_f32(0x17c) - 0.42).abs() < 1e-6);
    }
}

#[test]
fn vehicle_auto_center_toggle_flips_state_and_syncs_env() {
    let initial = vehicle_auto_center_disabled();
    let toggled = toggle_vehicle_auto_center();
    assert_eq!(toggled, !initial);
    assert_eq!(vehicle_auto_center_disabled(), toggled);
    assert_eq!(env_auto_center_disabled(), toggled);

    // Restore original state cleanly.
    let restored = toggle_vehicle_auto_center();
    assert_eq!(restored, initial);
    assert_eq!(vehicle_auto_center_disabled(), initial);
}
