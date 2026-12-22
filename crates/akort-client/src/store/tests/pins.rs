use super::helpers::shadow_store;

#[test]
fn a_thread_is_pinned_until_its_last_pin_drops() {
    let store = shadow_store();
    let pins = store.inner.pinned_threads.clone();
    let (first, second) = (store.pin_thread("a"), store.pin_thread("a"));
    assert_eq!((store.thread_pins("a"), store.thread_pins("b")), (2, 0));
    drop(first);
    assert_eq!(store.thread_pins("a"), 1);
    assert!(pins.lock().contains("a") && !pins.lock().contains("b"));
    assert_eq!(second.thread_id(), "a");
    drop(store);
    drop(second);
    assert!(!pins.lock().contains("a"));
}
