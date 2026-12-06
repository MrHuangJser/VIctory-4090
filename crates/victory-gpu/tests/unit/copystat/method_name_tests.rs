#[test]
fn a_closure_type_name_is_cut_to_its_method() {
    assert_eq!(super::method_name("victory_gpu::list::state::draw_indexed::{{closure}}"), "draw_indexed");
    assert_eq!(super::method_name("victory_gpu::list::with_binding<victory_gpu::list::state::topology::{{closure}}>::{{closure}}"), "with_binding");
    assert_eq!(super::method_name("execute_indirect"), "execute_indirect");
}
