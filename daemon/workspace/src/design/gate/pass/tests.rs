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
    assert_eq!(budget(&exact), (0, 0));
}

#[test]
fn a_design_at_every_capture_limit_fits_a_fresh_budget() {
    let stamp = |len| akort_design_host::FileStamp {
        len,
        sha256: String::new(),
    };
    let largest = SourceWitness {
        files: (0..256)
            .map(|i| (format!("f{i}"), stamp(16 * 1024 * 1024 / 256)))
            .collect(),
        probes: (0..2_048)
            .map(|i| (format!("p{i}"), ProbedKind::Absent))
            .collect(),
        listings: (0..64)
            .map(|i| (format!("d{i}"), "64:x".to_owned()))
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
    assert_eq!(budget(&pass), (16 * 1024 * 1024, 8_192 - 6_784));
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
