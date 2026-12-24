use crate::mesh::lane_process::test_shim_entry;

/// libtest re-entry: the test binary serves as the shim when its argv carries `__lane-shim`.
#[test]
fn shim_entry() {
    test_shim_entry();
}

#[test]
fn shim_entry_constant_names_the_entry_test() {
    let (_, module) = module_path!().split_once("::").expect("module path");
    assert_eq!(crate::SHIM_ENTRY, format!("{module}::shim_entry"));
}
