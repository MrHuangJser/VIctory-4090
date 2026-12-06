use super::*;

#[test]
#[ignore = "requires a hardware D3D12 adapter"]
fn merge_preserves_gpu_writes_and_counts_cpu_changes() -> Result<()> {
    let host = crate::host::host().context("a hardware D3D12 adapter")?;
    let (root, pso) = merge_pipeline(&host.device)?;
    let buffer = |words: [u32; 4]| -> Result<_> {
        let (resource, data) = host.shared_buffer(16).context("a mapped test buffer")?;
        // SAFETY: four aligned words, before submission.
        unsafe { std::ptr::copy_nonoverlapping(words.as_ptr(), data.cast(), 4) };
        Ok((resource, data.cast::<u32>()))
    };
    let (from, _) = buffer([2, 5, 8, 9])?;
    let (to, to_words) = buffer([1, 6, 7, 9])?;
    let (base, base_words) = buffer([1, 5, 6, 9])?;
    let (counts, count_words) = buffer([0; 4])?;
    // SAFETY: the queue and all root views live until the worker's fence completes.
    let queue = unsafe { host.device.CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC::default())? };
    let mut worker = Worker::new(&host.device, &queue)?;
    worker.run(|list| unsafe {
        list.SetComputeRootSignature(&root);
        list.SetPipelineState(&pso);
        list.SetComputeRoot32BitConstants(0, 2, [4u32, 0].as_ptr().cast(), 0);
        list.SetComputeRootShaderResourceView(1, from.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(2, to.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(3, base.GetGPUVirtualAddress());
        list.SetComputeRootUnorderedAccessView(4, counts.GetGPUVirtualAddress());
        list.Dispatch(1, 1, 1);
    })?;
    // SAFETY: Worker::run waited for completion and the buffers remain mapped.
    unsafe {
        assert_eq!(std::slice::from_raw_parts(to_words, 4), &[2, 6, 7, 9]);
        assert_eq!(std::slice::from_raw_parts(base_words, 4), &[2, 5, 6, 9]);
        assert_eq!(std::slice::from_raw_parts(count_words, 4), &[1, 2, 1, 0]);
    }
    Ok(())
}
