use super::*;

#[test]
fn what_is_found_is_waited_for_and_a_panic_lets_the_list_go_on() {
    let (go, wait) = std::sync::mpsc::channel::<()>();
    let coming = begin(move || {
        let _ = wait.recv();
        std::sync::Arc::new(ComingBundle::default())
    });
    assert!(coming.0.lock().unwrap().is_none());
    go.send(()).unwrap();
    assert!(coming.wait().spans.is_empty());
    assert!(begin(|| panic!("a panic of the work")).wait().spans.is_empty());
    assert!(begin(|| std::sync::Arc::new(ComingBundle::default())).wait().spans.is_empty());
}
