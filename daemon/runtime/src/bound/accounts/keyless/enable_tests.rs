use super::super::rig::{FREE, Rig, completed, local_source, rejected};
use super::is_keyless;
use crate::v1;

async fn switched(rig: &Rig, enabled: bool) -> v1::Receipt {
    let row = rig.row(FREE.account_id).await.expect("the account");
    let mut source = local_source("opencode", FREE.account_id);
    source.enabled = enabled;
    source.generation = row.generation;
    source.upstream_identity = row.provider_account_id;
    source.label = row.label;
    let home = rig.state.join("accounts/opencode").join(FREE.account_id);
    source.home_path = Some(home.to_str().unwrap().to_owned());
    rig.update(source).await
}

#[tokio::test]
async fn a_keyless_account_turns_off_and_on_until_its_home_holds_a_login() {
    let rig = Rig::new();
    assert!(completed(
        &rig.add(local_source("opencode", ""), true).await
    ));
    let row = rig.row(FREE.account_id).await.expect("under its fixed id");
    assert_eq!((row.enabled, row.label.as_str()), (true, FREE.label));

    assert!(completed(&switched(&rig, false).await));
    assert!(!rig.row(FREE.account_id).await.unwrap().enabled);
    assert!(completed(&switched(&rig, true).await));
    assert!(rig.row(FREE.account_id).await.unwrap().enabled);

    assert!(completed(&switched(&rig, false).await));
    let folder = rig.state.join("accounts/opencode/opencode-free/kept");
    std::fs::create_dir_all(&folder).unwrap();
    for file in ["first", "second"] {
        std::fs::write(folder.join(file), "key=someone").unwrap();
    }
    assert!(rejected(&switched(&rig, true).await));
    assert!(!rig.row(FREE.account_id).await.unwrap().enabled);
}

#[tokio::test]
async fn only_the_fixed_id_of_its_provider_is_keyless() {
    let rig = Rig::new();
    let port = &**rig.daemon.account_providers();
    assert!(is_keyless(port, "opencode", FREE.account_id));
    assert!(!is_keyless(port, "opencode", "other"));
    assert!(!is_keyless(port, "claude", FREE.account_id));
}
