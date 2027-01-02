use std::os::unix::fs::PermissionsExt;

use akort_daemon_kernel::test_support::TempDir;

use super::*;

const STAMP: AccountStamp = AccountStamp {
    generation: 4,
    credential_epoch: 2,
};

struct Rig {
    dir: TempDir,
    shims: PathBuf,
}

impl Rig {
    fn new() -> Self {
        let dir = TempDir::new("claude-launched");
        std::fs::create_dir_all(&dir.0).unwrap();
        let shims = ensure_shims_dir(&dir.0, "claude").unwrap();
        Self { dir, shims }
    }

    /// Each adapter stands for one daemon run.
    fn adapter(&self) -> ClaudeCli {
        let config = ClaudeConfig {
            state_dir: Some(self.dir.0.clone()),
            ..ClaudeConfig::default()
        };
        ClaudeCli::new(Arc::new(ProcfsHost), config)
    }

    fn record(&self, readable: bool) -> LaunchRecord {
        let spec = LaunchSpec {
            cwd: self.dir.0.clone(),
            account: Some(STAMP),
            ..LaunchSpec::default()
        };
        LaunchRecord::capture(&spec, readable).unwrap()
    }

    fn path(&self, shim_id: &akort_shim::ShimId) -> PathBuf {
        self.shims.join(record_name(shim_id))
    }

    /// Writes the settings of a launch as the launch does.
    fn settings(&self, shim_id: &akort_shim::ShimId) -> PathBuf {
        let (folder, name) = settings_place(&self.dir.0, &akort_shim::shim_uri(shim_id));
        let file = folder.join(name);
        akort_daemon_kernel::fsutil::atomic_write_secure_file(&file, b"{}").unwrap();
        file
    }
}

fn launch(uri: Option<String>) -> SessionLaunch {
    SessionLaunch {
        pid: None,
        start_identity: None,
        external_session_id: "sess".into(),
        control_channel_uri: uri,
        session_bind_token: "bind:launched".into(),
        process_group_token: None,
    }
}

#[test]
fn a_kept_record_answers_after_a_restart_until_the_session_is_gone() {
    let rig = Rig::new();
    let shim_id = akort_shim::ShimId::new();
    let session = launch(Some(akort_shim::shim_uri(&shim_id)));
    assert_eq!(
        rig.adapter().attachments_readable(&session),
        Err(NOT_READABLE.to_owned())
    );
    assert_eq!(rig.adapter().launched_account(&session), None);

    let settings = rig.settings(&shim_id);
    RecordFile::write(&rig.shims, &shim_id, rig.record(true))
        .unwrap()
        .keep();
    let mode = std::fs::metadata(rig.path(&shim_id)).unwrap().permissions();
    assert_eq!(mode.mode() & 0o777, 0o600);
    let restarted = rig.adapter();
    assert_eq!(restarted.attachments_readable(&session), Ok(()));
    assert_eq!(restarted.launched_account(&session), Some(STAMP));
    assert!(settings.exists());

    restarted.forget_launch(&session);
    assert!(!settings.exists());
    assert!(!rig.path(&shim_id).exists());
    assert_eq!(restarted.launched_account(&session), None);
}

#[test]
fn a_failed_launch_leaves_no_record_and_a_hidden_folder_is_not_readable() {
    let rig = Rig::new();
    let shim_id = akort_shim::ShimId::new();
    let session = launch(Some(akort_shim::shim_uri(&shim_id)));
    let settings = rig.settings(&shim_id);
    drop(RecordFile::write(&rig.shims, &shim_id, rig.record(true)).unwrap());
    assert!(!settings.exists());
    assert!(!rig.path(&shim_id).exists());

    let mut record = RecordFile::write(&rig.shims, &shim_id, rig.record(true)).unwrap();
    record.set_attachments_readable(false).unwrap();
    record.keep();
    let cli = rig.adapter();
    assert_eq!(
        cli.attachments_readable(&session),
        Err(NOT_READABLE.to_owned())
    );
    assert_eq!(cli.launched_account(&session), Some(STAMP));

    std::fs::write(rig.path(&shim_id), "{}").unwrap();
    assert_eq!(cli.launched_account(&session), None);
}

#[test]
fn the_sweep_removes_only_old_records_and_settings_without_a_socket() {
    let rig = Rig::new();
    let [dead, live, fresh] = std::array::from_fn(|_| akort_shim::ShimId::new());
    for shim_id in [&dead, &live, &fresh] {
        RecordFile::write(&rig.shims, shim_id, rig.record(true))
            .unwrap()
            .keep();
    }
    let settings = [&dead, &live, &fresh].map(|shim_id| rig.settings(shim_id));
    let name = settings[0].file_name().unwrap().to_str().unwrap();
    let unfinished = settings[0].with_file_name(format!(".{name}.tmp.x"));
    std::fs::write(&unfinished, "{}").unwrap();
    let old = std::time::SystemTime::now() - LEFTOVER_AGE - Duration::from_secs(60);
    let records = [&dead, &live].map(|shim_id| rig.path(shim_id));
    for path in records.iter().chain(&settings[..2]).chain([&unfinished]) {
        let file = std::fs::File::options().write(true).open(path).unwrap();
        file.set_modified(old).unwrap();
    }
    std::fs::write(rig.path(&live).with_extension("sock"), "").unwrap();
    sweep_leftovers(&rig.shims);
    let left = [&dead, &live, &fresh].map(|shim_id| rig.path(shim_id).exists());
    assert_eq!(left, [false, true, true]);
    assert_eq!(settings.map(|file| file.exists()), [false, true, true]);
    assert!(!unfinished.exists());
}

#[test]
fn a_session_without_a_shim_is_remembered_by_its_own_daemon_only() {
    let rig = Rig::new();
    let cli = rig.adapter();
    let session = launch(None);
    let launched = Launched {
        attachments_readable: true,
        account: Some(STAMP),
    };
    cli.remember_direct(&session, launched);
    assert_eq!(cli.attachments_readable(&session), Ok(()));
    assert_eq!(cli.launched_account(&session), Some(STAMP));
    assert_eq!(rig.adapter().launched_account(&session), None);
    cli.forget_launch(&session);
    assert_eq!(cli.launched_account(&session), None);
}
