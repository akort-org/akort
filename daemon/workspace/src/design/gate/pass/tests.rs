// SPDX-License-Identifier: AGPL-3.0-only
use std::path::PathBuf;

use akort_design_host::{Companions, ProbedKind, capture};

use super::*;
use crate::test_support::TempDir;

struct Workspace {
    _dir: TempDir,
    root: PathBuf,
}

impl Workspace {
    fn new(designs: &[&str]) -> Self {
        let dir = TempDir::new("design-gate-pass");
        // A symlinked temp dir such as `/var` on macOS would be refused as a root.
        #[cfg(unix)]
        let root = std::fs::canonicalize(&dir.0).expect("canonical temp dir");
        #[cfg(not(unix))]
        let root = dir.0.clone();
        let workspace = Self { _dir: dir, root };
        for name in designs {
            workspace.write(name, "before");
        }
        workspace
    }

    fn write(&self, name: &str, title: &str) {
        let source = format!("frame \"{title}\" id=\"home\" w=100 h=100 {{\n}}\n");
        std::fs::write(self.root.join(name), source).expect("write design");
    }

    fn witness(&self, name: &str) -> SourceWitness {
        let fs = RootedFs::open(&self.root).expect("open root");
        capture(&fs, name, Companions::default())
            .expect("capture")
            .witness
    }
}

fn pass(bytes_left: u64, operations_left: u64) -> WitnessPass {
    WitnessPass {
        bytes_left,
        operations_left,
        checked: HashMap::new(),
    }
}

fn budget(pass: &WitnessPass) -> (u64, u64) {
    (pass.bytes_left, pass.operations_left)
}

#[test]
fn either_budget_part_alone_stops_a_check_and_charges_nothing() {
    let workspace = Workspace::new(&["a.akd"]);
    let witness = workspace.witness("a.akd");
    let (bytes, operations) = (witness.hashed_bytes(), witness.max_operations());
    assert!(bytes > 0 && operations > 0);

    for (bytes_left, operations_left) in [(bytes - 1, operations), (bytes, operations - 1)] {
        let mut pass = pass(bytes_left, operations_left);
        let check = pass.check(&workspace.root, &witness);
        assert_eq!(check, WitnessCheck::OverBudget);
        assert!(!check.opens_gate("n"));
        assert_eq!(budget(&pass), (bytes_left, operations_left));
    }
    let mut exact = pass(bytes, operations);
    let check = exact.check(&workspace.root, &witness);
    assert_eq!(check, WitnessCheck::Unchanged);
    assert!(check.opens_gate("n"));
    assert_eq!(budget(&exact), (0, witness.listings.len() as u64));
}

#[test]
fn a_design_at_every_capture_limit_fits_a_fresh_budget() {
    let stamp = |len| akort_design_host::FileStamp {
        len,
        sha256: "0".repeat(64),
    };
    let largest = SourceWitness {
        files: (0..256)
            .map(|i| (format!("f{i}"), stamp(16 * 1024 * 1024 / 256)))
            .collect(),
        probes: (0..2_048)
            .map(|i| (format!("p{i}"), ProbedKind::Absent))
            .collect(),
        listings: (0..64)
            .map(|i| (format!("d{i}"), format!("64:{}", "0".repeat(64))))
            .collect(),
    };
    let workspace = Workspace::new(&[]);
    let mut pass = WitnessPass::default();
    let check = pass.check(&workspace.root, &largest);
    assert_eq!(
        check,
        WitnessCheck::Changed,
        "checked, and nothing is there"
    );
    let largest_need = (largest.hashed_bytes(), largest.max_operations());
    assert_eq!(largest_need, (16 * 1024 * 1024, 6_784));
    let (bytes_left, operations_left) = budget(&pass);
    assert_eq!(bytes_left, MAX_HASHED_BYTES, "nothing was hashed");
    assert_eq!(
        operations_left,
        MAX_OPERATIONS - 2_049,
        "every probe and the first folder"
    );
}

#[test]
fn an_equal_witness_is_checked_once_per_root() {
    let workspace = Workspace::new(&["a.akd"]);
    let twin = Workspace::new(&["a.akd"]);
    let witness = workspace.witness("a.akd");
    assert_eq!(witness, twin.witness("a.akd"));
    let (bytes, operations) = (witness.hashed_bytes(), witness.max_operations());

    let mut pass = pass(bytes, operations);
    let first = pass.check(&workspace.root, &witness);
    assert_eq!(first, WitnessCheck::Unchanged);
    workspace.write("a.akd", "after");
    let second = pass.check(&workspace.root, &witness.clone());
    assert_eq!(second, WitnessCheck::Unchanged, "answered without a read");
    let elsewhere = pass.check(&twin.root, &witness);
    assert_eq!(elsewhere, WitnessCheck::OverBudget, "another root is new");
}

#[test]
fn a_design_over_budget_is_checked_by_the_next_request() {
    let workspace = Workspace::new(&["a.akd", "b.akd"]);
    let (a, b) = (workspace.witness("a.akd"), workspace.witness("b.akd"));
    assert_ne!(a, b);
    let (bytes, operations) = (a.hashed_bytes(), a.max_operations());

    let mut first = pass(bytes, operations);
    assert_eq!(first.check(&workspace.root, &a), WitnessCheck::Unchanged);
    assert_eq!(first.check(&workspace.root, &b), WitnessCheck::OverBudget);
    let mut next = pass(bytes, operations);
    assert_eq!(next.check(&workspace.root, &b), WitnessCheck::Unchanged);
}

#[test]
fn a_changed_design_does_not_block_later_ones() {
    let workspace = Workspace::new(&["a.akd", "b.akd", "c.akd"]);
    let [a, b, c] = ["a.akd", "b.akd", "c.akd"].map(|name| workspace.witness(name));
    workspace.write("a.akd", "after");
    std::fs::remove_file(workspace.root.join("b.akd")).expect("remove design");

    let mut pass = WitnessPass::default();
    for (witness, expected) in [
        (&a, WitnessCheck::Changed),
        (&b, WitnessCheck::Changed),
        (&c, WitnessCheck::Unchanged),
    ] {
        assert_eq!(pass.check(&workspace.root, witness), expected);
    }
}

#[test]
fn a_missing_root_reads_as_changed() {
    let workspace = Workspace::new(&["a.akd"]);
    let witness = workspace.witness("a.akd");
    let gone = workspace.root.join("gone");
    let check = WitnessPass::default().check(&gone, &witness);
    assert_eq!(check, WitnessCheck::Changed);
}

#[test]
fn a_check_is_charged_for_what_it_did_and_not_for_its_maximum() {
    let workspace = Workspace::new(&["a.akd"]);
    let folder = workspace.root.join("assets");
    std::fs::create_dir(&folder).expect("folder");
    for name in ["one.png", "two.png"] {
        std::fs::write(folder.join(name), name).expect("entry");
    }
    let page = "frame \"Home\" id=\"home\" w=100 h=100 {\n  image \"one\" id=\"i\" w=1 h=1\n}\n";
    std::fs::write(workspace.root.join("a.akd"), page).expect("page");
    let witness = workspace.witness("a.akd");
    let listings = witness.listings.len() as u64;
    assert!(listings > 0, "{witness:?}");
    let (bytes, operations) = (witness.hashed_bytes(), witness.max_operations());

    let mut unchanged = pass(bytes, operations);
    let check = unchanged.check(&workspace.root, &witness);
    assert_eq!(check, WitnessCheck::Unchanged);
    let unused = "each folder ended before the one entry past its count";
    assert_eq!(budget(&unchanged), (0, listings), "{unused}");

    std::fs::write(workspace.root.join("a.akd"), format!("{page}\n")).expect("longer page");
    let mut stale = pass(bytes, operations);
    let check = stale.check(&workspace.root, &witness);
    assert_eq!(check, WitnessCheck::Changed);
    let (bytes_left, operations_left) = budget(&stale);
    assert_eq!(bytes_left, bytes, "a wrong length stops before hashing");
    assert!(operations_left > listings);
}

#[test]
fn stale_designs_leave_the_budget_to_later_ones() {
    let workspace = Workspace::new(&["a.akd", "b.akd", "c.akd"]);
    let [a, b, c] = ["a.akd", "b.akd", "c.akd"].map(|name| workspace.witness(name));
    for name in ["a.akd", "b.akd"] {
        workspace.write(name, "a longer title");
    }
    let mut pass = pass(c.hashed_bytes(), MAX_OPERATIONS);
    for (witness, expected) in [
        (&a, WitnessCheck::Changed),
        (&b, WitnessCheck::Changed),
        (&c, WitnessCheck::Unchanged),
    ] {
        assert_eq!(pass.check(&workspace.root, witness), expected);
    }
}

#[test]
fn an_impossible_witness_is_changed_and_never_over_budget() {
    let workspace = Workspace::new(&["a.akd"]);
    let valid = workspace.witness("a.akd");
    let sha256 = "0".repeat(64);
    for stamp in [
        "many".to_owned(),
        format!("x:{sha256}"),
        format!("01:{sha256}"),
        format!("+1:{sha256}"),
        format!("1:{}", "A".repeat(64)),
        "1:abc".to_owned(),
        format!("9000:{sha256}"),
    ] {
        let mut witness = valid.clone();
        witness.listings.insert("assets".to_owned(), stamp.clone());
        let mut pass = pass(0, 0);
        let check = pass.check(&workspace.root, &witness);
        assert_eq!(check, WitnessCheck::Changed, "{stamp}");
        assert_eq!(budget(&pass), (0, 0));
    }
}

#[test]
fn a_malformed_file_digest_is_changed_and_never_over_budget() {
    let workspace = Workspace::new(&["a.akd"]);
    let valid = workspace.witness("a.akd");
    for sha256 in [
        String::new(),
        "0".repeat(63),
        valid.files["a.akd"].sha256.to_uppercase() + "g",
    ] {
        let mut witness = valid.clone();
        witness.files.get_mut("a.akd").expect("file").sha256 = sha256.clone();
        let check = pass(0, 0).check(&workspace.root, &witness);
        assert_eq!(check, WitnessCheck::Changed, "{sha256:?}");
    }
    let check = pass(0, 0).check(&workspace.root, &valid);
    assert_eq!(check, WitnessCheck::OverBudget, "a valid witness waits");
}
