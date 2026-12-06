use super::*;

/// The rest pipeline is made, and a list that binds it and draws its
/// point, then copies, closes and runs with the device still there.
#[test]
fn rest_pipeline_binds_draws_and_runs() {
    let Some(host) = crate::host::host() else { return };
    let rest = make(&host.device).expect("the rest pipeline");
    let list = host.new_list().unwrap();
    // SAFETY: an open list and live objects.
    unsafe {
        list.list.SetGraphicsRootSignature(&rest.root);
        list.list.SetPipelineState(&rest.pso);
        list.list.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_POINTLIST);
        list.list.DrawInstanced(1, 1, 0, 0);
    }
    list.close();
    host.execute(&[&list]);
    // SAFETY: a plain query.
    assert!(unsafe { host.device.GetDeviceRemovedReason() }.is_ok());
}
