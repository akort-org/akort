//! Reading an attachment Akort wrote for the agent needs no owner; anything that only looks like one does.

use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};

use super::*;

/// A file as the attachment writer leaves it, below `folder` of the agent's socket folder.
fn place(rig: &Rig, agent: &str, folder: &str) -> PathBuf {
    let sockets = crate::containment::agent_socket_dir(rig.daemon.state_dir(), agent);
    let turn = sockets.expect("agent").join(folder).join("a".repeat(64));
    let mut private = std::fs::DirBuilder::new();
    private.recursive(true).mode(0o700);
    private.create(&turn).expect("folders");
    let path = turn.join("1-notes.txt");
    let mut file = std::fs::OpenOptions::new();
    file.write(true).create_new(true).mode(0o600);
    file.open(&path).expect("file");
    path
}

fn read(id: &str, paths: &[&Path]) -> PermissionAsk {
    let mut ask = ask(id, "Read", ToolEffect::Read);
    ask.paths = paths.iter().map(|path| path.to_path_buf()).collect();
    ask
}

#[tokio::test]
async fn only_the_agents_own_attachments_raise_no_card() {
    let rig = Rig::asking("permit-attachment").await;
    let own = place(&rig, AGENT, "attachments");
    let decided = rig.decided(read("own", &[&own])).await;
    assert_eq!(decided, Verdict::Allow);
    assert!(rig.cards().is_empty());

    let sibling = place(&rig, AGENT, "attachments-old");
    let foreign = place(&rig, "other", "attachments");
    let link = own.with_file_name("2-link.txt");
    std::os::unix::fs::symlink(&own, &link).expect("link");
    let asked: [(&str, &[&Path]); 5] = [
        ("none", &[]),
        ("sibling", &[&sibling]),
        ("link", &[&link]),
        ("foreign", &[&foreign]),
        ("mixed", &[&own, &sibling]),
    ];
    for (index, (id, paths)) in asked.into_iter().enumerate() {
        drop(rig.waiting(read(id, paths)).await);
        assert_eq!(rig.open_cards(), index + 1, "{id}");
    }

    let mut write = read("write", &[&own]);
    write.effect = ToolEffect::Write;
    drop(rig.waiting(write).await);
}
