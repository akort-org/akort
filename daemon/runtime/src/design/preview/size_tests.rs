use std::collections::BTreeMap;

use akort_design_host::{DesignBundle, MAX_BUNDLE_BYTES};
use akort_proto::MAX_RAW_DESIGN_BYTES;

#[test]
fn a_raw_design_of_the_largest_size_fits_a_bundle() {
    let name = "attachment.akdesign";
    let files = BTreeMap::from([(name.to_owned(), vec![7; MAX_RAW_DESIGN_BYTES])]);
    let bundle = DesignBundle::new(name, files).expect("fits");
    assert!(bundle.encode().len() <= MAX_BUNDLE_BYTES);
}
