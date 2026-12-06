use super::{
    COPY_TASK_BYTES, PARALLEL_COPY_MIN_BYTES, PARALLEL_COPY_MIN_RUNS, PARALLEL_COPY_SMALL_BYTES,
    pack_copy_tasks, parallel_copy_work,
};

#[test]
fn parallel_copy_threshold_requires_multiple_tasks() {
    assert!(!parallel_copy_work(
        PARALLEL_COPY_MIN_RUNS,
        COPY_TASK_BYTES as u64,
        false
    ));
    assert!(parallel_copy_work(
        PARALLEL_COPY_MIN_RUNS,
        PARALLEL_COPY_SMALL_BYTES,
        false
    ));
    assert!(!parallel_copy_work(
        PARALLEL_COPY_MIN_RUNS - 1,
        PARALLEL_COPY_SMALL_BYTES,
        false
    ));
    assert!(parallel_copy_work(1, PARALLEL_COPY_MIN_BYTES, false));
    assert!(parallel_copy_work(1, 0, true));
}

#[test]
fn pack_copy_tasks_splits_large_and_groups_small() {
    let moves = vec![
        (0x1000, 0x2000, 4096),
        (0x3000, 0x4000, 8192),
        (0x10_0000, 0x20_0000, COPY_TASK_BYTES * 2 + 5000),
        (0x90_0000, 0xa0_0000, 1024),
    ];
    let (pieces, tasks) = pack_copy_tasks(&moves);
    assert!(tasks.len() >= 3);
    let mut covered = 0usize;
    let mut reconstructed = Vec::new();
    for &(lo, hi) in &tasks {
        assert!(lo < hi);
        assert_eq!(lo, covered);
        covered = hi;
        for &p in &pieces[lo..hi] {
            reconstructed.push(p);
        }
    }
    assert_eq!(covered, pieces.len());
    let expected_bytes: usize = moves.iter().map(|m| m.2).sum();
    let actual_bytes: usize = reconstructed.iter().map(|m| m.2).sum();
    assert_eq!(actual_bytes, expected_bytes);
    // Verify contiguous reconstruction of the large split move
    assert_eq!(reconstructed[2], (0x10_0000, 0x20_0000, COPY_TASK_BYTES));
    assert_eq!(reconstructed[3], (0x10_0000 + COPY_TASK_BYTES, 0x20_0000 + COPY_TASK_BYTES, COPY_TASK_BYTES));
    assert_eq!(reconstructed[4], (0x10_0000 + COPY_TASK_BYTES * 2, 0x20_0000 + COPY_TASK_BYTES * 2, 5000));
}

#[test]
fn pack_copy_tasks_handles_empty_exact_and_zero_length() {
    let (pieces, tasks) = pack_copy_tasks(&[]);
    assert!(pieces.is_empty());
    assert!(tasks.is_empty());

    let (pieces, tasks) = pack_copy_tasks(&[(0x1000, 0x2000, 0), (0x3000, 0x4000, 0)]);
    assert!(pieces.is_empty());
    assert!(tasks.is_empty());

    let (pieces, tasks) = pack_copy_tasks(&[
        (0x1000, 0x2000, 0),
        (0x10_0000, 0x20_0000, COPY_TASK_BYTES),
        (0x30_0000, 0x40_0000, 0),
    ]);
    assert_eq!(pieces, vec![(0x10_0000, 0x20_0000, COPY_TASK_BYTES)]);
    assert_eq!(tasks, vec![(0, 1)]);
}

#[test]
fn streaming_wc_copy_matches_bytewise_across_alignments() {
    let src: Vec<u8> = (0..4096usize).map(|i| ((i * 37 + 13) & 0xff) as u8).collect();
    for dst_off in [0usize, 1, 7, 15, 16, 31, 32] {
        for src_off in [0usize, 3, 17] {
            for len in [0usize, 1, 31, 128, 255, 256, 257, 513, 1024, 1537] {
                let mut dst = vec![0xAAu8; dst_off + len + 64];
                // SAFETY: slices are disjoint and within allocated bounds.
                unsafe {
                    copy_to_send(
                        src.as_ptr().add(src_off),
                        dst.as_mut_ptr().add(dst_off),
                        len,
                        true,
                    );
                }
                flush_wc_stores();
                assert!(dst[..dst_off].iter().all(|&b| b == 0xAA));
                assert_eq!(&dst[dst_off..dst_off + len], &src[src_off..src_off + len]);
                assert!(dst[dst_off + len..].iter().all(|&b| b == 0xAA));
            }
        }
    }
}

use super::*;

/// A compiler that drops the embedded root signature must not silently
/// turn submission-owned short uploads into missing writes.
#[test]
#[ignore = "requires a D3D12 adapter and a working helper-shader compiler"]
fn scatter_updates_selected_words_and_keeps_the_rest() {
    let host = host().expect("a real D3D12 host is required");
    let pass = pass(host).expect("the submission-owned scatter shader must be available");
    let initial: [u32; 64] = std::array::from_fn(|i| 0x1234_0000 | i as u32);
    let updates = [(3usize, 0xdead_beefu32), (29, 0x0123_4567), (61, 0x89ab_cdef)];
    let mut expected = initial;
    for &(index, value) in &updates {
        expected[index] = value;
    }
    let (upload, data) = host.upload_buffer(296).expect("upload buffer");
    let output = host.uav_buffer(256).expect("scatter destination");
    let readback = host.read_back_buffer(256).expect("readback buffer");
    let commands = host.new_list().expect("command list");
    // SAFETY: all mappings and copies stay inside their owned buffers.
    // Every resource remains alive until the synchronous submission ends.
    let actual = unsafe {
        data.cast::<u32>().copy_from_nonoverlapping(initial.as_ptr(), initial.len());
        data.add(256).write_bytes(0, 40);
        for (i, &(index, value)) in updates.iter().enumerate() {
            let pair = data.add(272 + i * 8).cast::<u32>();
            pair.write((index * 4) as u32);
            pair.add(1).write(value);
        }
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_COMMON, D3D12_RESOURCE_STATE_COPY_DEST,
        )]);
        commands.list.CopyBufferRegion(&output, 0, &upload, 0, 256);
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_COPY_DEST, D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
        )]);
        commands.list.SetComputeRootSignature(&pass.root);
        commands.list.SetPipelineState(&pass.pso);
        let constants = [16u32, updates.len() as u32];
        commands.list.SetComputeRoot32BitConstants(0, 2, constants.as_ptr().cast(), 0);
        commands.list.SetComputeRootShaderResourceView(1, upload.GetGPUVirtualAddress() + 256);
        commands.list.SetComputeRootUnorderedAccessView(2, output.GetGPUVirtualAddress());
        commands.list.Dispatch(1, 1, 1);
        commands.list.ResourceBarrier(&[transition(
            &output, D3D12_RESOURCE_STATE_UNORDERED_ACCESS, D3D12_RESOURCE_STATE_COPY_SOURCE,
        )]);
        commands.list.CopyBufferRegion(&readback, 0, &output, 0, 256);
        commands.list.Close().expect("close scatter list");
        host.execute_sync_internal(&commands);
        let mut mapped = std::ptr::null_mut();
        readback.Map(0, Some(&D3D12_RANGE { Begin: 0, End: 256 }), Some(&mut mapped))
            .expect("map completed readback");
        let words = *mapped.cast::<[u32; 64]>();
        readback.Unmap(0, Some(&D3D12_RANGE { Begin: 0, End: 0 }));
        host.device.GetDeviceRemovedReason().expect("device remains healthy");
        words
    };
    assert_eq!(actual, expected, "changed words and untouched neighbors");
}
