use super::*;

#[test]
fn layouts_match_the_console() {
    assert_layout!(BasicInformation, 64, { host: 0, flags: 48, tag_code: 56, tag: 60 });
    // The fields up to `KernelPoolLimit`: 0x50 bytes, where
    // `DirectStorageUsed` begins in the newer layout (0x78 bytes in all).
    assert_layout!(WorkingSet, 80, {
        title_limit: 0, title_used: 8, tools_limit: 16, tools_used: 24, stack_used: 32,
        physical_pages: 36, gpu_optimal_limit: 40, gpu_optimal_used: 48,
        tools_gpu_optimal_limit: 56, tools_gpu_optimal_used: 64, kernel_pool_used: 72,
        kernel_pool_limit: 76,
    });
    assert_layout!(MemOption, 16, { option: 0, value: 8 });
    // The rest of the newer layout, from 0x50: 80 + 40 = 0x78.
    assert_layout!(WorkingSetTail, 40, {
        direct_storage_used: 0, frame_preserve_bytes: 4, title_used_peak: 8,
        gpu_page_table_bytes: 16, cpu_page_table_bytes: 20, reserved: 24,
    });
}

/// The smaller XMem exports: hysteresis kept per memory type and heap
/// size, a named host heap, the title heap, write watch refused for
/// memory that does not watch writes.
#[test]
fn heaps_and_hysteresis_are_answered() {
    assert_eq!(XMemGetAllocationHysteresis(7, 1), 0);
    assert_eq!(XMemSetAllocationHysteresis(7, 1, 4 << 20), 1);
    assert_eq!(XMemGetAllocationHysteresis(7, 1), 4 << 20);
    assert_eq!(XMemGetAllocationHysteresis(7, 0), 0);
    assert_eq!(XMemPreallocateFreeSpace(7, 1), 1);

    let heap = XMemCreateWin32Heap(0, std::ptr::null_mut());
    assert!(!heap.is_null());
    let mut length = 0;
    let mut name = [0xffu8; 8];
    let get = |size, name: &mut [u8; 8], length: &mut usize| {
        XMemGetWin32HeapName(heap, name.as_mut_ptr(), size, length)
    };
    assert_eq!(get(8, &mut name, &mut length), 0);
    assert_eq!(XMemSetWin32HeapName(heap, c"Audio".as_ptr().cast(), 6), 1);
    assert_eq!(get(3, &mut name, &mut length), 0);
    assert_eq!(length, 6);
    assert_eq!(get(8, &mut name, &mut length), 1);
    assert_eq!(&name[..6], b"Audio\0");
    // SAFETY: the heap made above.
    let destroyed = unsafe { windows_sys::Win32::System::Memory::HeapDestroy(heap) };
    assert_ne!(destroyed, 0);

    assert!(!XMemGetTitleHeap().is_null());
    XMemSetOption(MemOption {
        option: 1,
        value: 1,
    });
    let mut plain = [0u8; 64];
    let refused = XMemResetWriteWatch(plain.as_mut_ptr().cast(), plain.len());
    assert_ne!(refused, 0);
}

/// Only titles linked with runtime stub 26100.9661 or a newer one
/// get the longer statistics; older or unknown builds the first 0x50
/// bytes.
#[test]
fn the_longer_working_set_follows_the_runtime_build() {
    assert!(has_working_set_tail(WORKING_SET_TAIL_BUILD));
    assert!(has_working_set_tail((26100 << 32) | 10000));
    assert!(!has_working_set_tail((26100 << 32) | 7901));
    assert!(!has_working_set_tail(0));
    let tail = WorkingSetTail::with_peak(5 << 30);
    assert_eq!(tail.title_used_peak, 5 << 30);
    assert_eq!(tail.direct_storage_used, 0);
}
