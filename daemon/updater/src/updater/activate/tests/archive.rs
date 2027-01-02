//! Archive extraction tests: all five binaries from tar.gz and zip, or nothing.

#[cfg(unix)]
use std::io::Write;

use super::*;

#[cfg(unix)]
struct TarEntry<'a> {
    name: &'a str,
    typeflag: u8,
    data: &'a [u8],
}

#[cfg(unix)]
fn tar_archive(entries: &[TarEntry<'_>]) -> Vec<u8> {
    let mut out = Vec::new();
    for entry in entries {
        let mut header = [0u8; 512];
        header[..entry.name.len()].copy_from_slice(entry.name.as_bytes());
        header[100..108].copy_from_slice(b"0000755\0");
        header[124..136].copy_from_slice(format!("{:011o}\0", entry.data.len()).as_bytes());
        header[156] = entry.typeflag;
        header[257..263].copy_from_slice(b"ustar\0");
        header[263..265].copy_from_slice(b"00");
        header[148..156].copy_from_slice(b"        ");
        let sum: u32 = header.iter().map(|byte| u32::from(*byte)).sum();
        header[148..156].copy_from_slice(format!("{sum:06o}\0 ").as_bytes());
        out.extend_from_slice(&header);
        out.extend_from_slice(entry.data);
        out.resize(out.len() + tar_padding(entry.data.len() as u64) as usize, 0);
    }
    out.resize(out.len() + 1024, 0);
    out
}

#[cfg(unix)]
fn gzip(bytes: &[u8]) -> Vec<u8> {
    let mut child = std::process::Command::new("gzip")
        .arg("-c")
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("gzip");
    child
        .stdin
        .take()
        .expect("stdin")
        .write_all(bytes)
        .expect("feed gzip");
    child.wait_with_output().expect("gzip output").stdout
}

fn stored_zip(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
    let mut out = Vec::new();
    let mut central = Vec::new();
    for (name, data, mode) in entries {
        let offset = out.len() as u32;
        let crc = crc32_update(0, data);
        let size = data.len() as u32;
        out.extend_from_slice(b"PK\x03\x04");
        out.extend_from_slice(&[20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        out.extend_from_slice(&crc.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&size.to_le_bytes());
        out.extend_from_slice(&(name.len() as u16).to_le_bytes());
        out.extend_from_slice(&0u16.to_le_bytes());
        out.extend_from_slice(name.as_bytes());
        out.extend_from_slice(data);
        central.extend_from_slice(b"PK\x01\x02");
        central.extend_from_slice(&[20, 3, 20, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&crc.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&size.to_le_bytes());
        central.extend_from_slice(&(name.len() as u16).to_le_bytes());
        central.extend_from_slice(&[0, 0, 0, 0, 0, 0, 0, 0]);
        central.extend_from_slice(&(mode << 16).to_le_bytes());
        central.extend_from_slice(&offset.to_le_bytes());
        central.extend_from_slice(name.as_bytes());
    }
    let cd_offset = out.len() as u32;
    out.extend_from_slice(&central);
    out.extend_from_slice(b"PK\x05\x06\0\0\0\0");
    let count = (entries.len() as u16).to_le_bytes();
    out.extend_from_slice(&count);
    out.extend_from_slice(&count);
    out.extend_from_slice(&(central.len() as u32).to_le_bytes());
    out.extend_from_slice(&cd_offset.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out
}

fn member(name: &str) -> String {
    format!("akort-2.0.0-x86_64/{name}")
}

/// Each binary's archive path and new contents, in bundle order.
fn release() -> Vec<(String, Vec<u8>)> {
    BUNDLE_BINARIES
        .iter()
        .map(|name| (member(name), new_binary(name)))
        .collect()
}

fn zip_of(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let entries: Vec<(&str, &[u8], u32)> = files
        .iter()
        .map(|(name, data)| (name.as_str(), data.as_slice(), 0o100_755))
        .collect();
    stored_zip(&entries)
}

/// A whole release as a stored zip, which every platform reads without a helper program.
pub(super) fn bundle_zip() -> Vec<u8> {
    zip_of(&release())
}

#[cfg(unix)]
fn tar_of(files: &[(String, Vec<u8>)]) -> Vec<u8> {
    let entries: Vec<TarEntry<'_>> = files
        .iter()
        .map(|(name, data)| TarEntry {
            name,
            typeflag: b'0',
            data,
        })
        .collect();
    gzip(&tar_archive(&entries))
}

fn extract(label: &str, artifact: &[u8]) -> Result<Vec<Vec<u8>>, DaemonError> {
    let dir = TempDir::new(label);
    let source = dir.0.join("artifact.bin");
    std::fs::write(&source, artifact).expect("artifact");
    let dests = BUNDLE_BINARIES.map(|name| dir.0.join(format!("{name}.candidate")));
    let extracted = extract_bundle(&source, &dests);
    if extracted.is_err() {
        assert!(
            dests.iter().all(|dest| !dest.exists()),
            "a failed extraction leaves nothing behind"
        );
    }
    extracted.map(|()| {
        dests
            .iter()
            .map(|dest| std::fs::read(dest).expect("read"))
            .collect()
    })
}

fn all_new() -> Vec<Vec<u8>> {
    BUNDLE_BINARIES
        .iter()
        .map(|name| new_binary(name))
        .collect()
}

fn assert_refused(label: &str, artifact: &[u8], reason: &str) {
    match extract(label, artifact) {
        Err(DaemonError::QuarantineRejected(error)) => {
            assert!(error.contains(reason), "{label}: {error}")
        }
        other => panic!("{label}: expected a refusal, got {other:?}"),
    }
}

#[test]
fn a_release_zip_yields_all_five_binaries_and_ignores_other_files() {
    let mut files = release();
    files.insert(0, (member("README.md"), b"read me".to_vec()));
    assert_eq!(
        extract("zip-ok", &zip_of(&files)).expect("extract"),
        all_new()
    );
}

#[test]
fn a_zip_with_a_missing_duplicate_or_unsafe_member_is_refused() {
    for (index, name) in BUNDLE_BINARIES.iter().enumerate() {
        let mut files = release();
        files.remove(index);
        assert_refused("zip-missing", &zip_of(&files), &format!("has no {name}"));
        let mut files = release();
        files.push(files[index].clone());
        assert_refused(
            "zip-twice",
            &zip_of(&files),
            &format!("more than one {name}"),
        );
    }
    let mut files = release();
    files[4].0 = format!("../{DAEMON_BINARY_NAME}");
    assert_refused("zip-traversal", &zip_of(&files), "is unsafe");

    let files = release();
    let mut entries: Vec<(&str, &[u8], u32)> = files
        .iter()
        .map(|(name, data)| (name.as_str(), data.as_slice(), 0o100_755))
        .collect();
    entries[3] = (&files[3].0, b"/usr/bin/evil", 0o120_777);
    assert_refused("zip-link", &stored_zip(&entries), "is not a regular file");
}

#[test]
fn corrupt_and_foreign_artifacts_are_refused() {
    let mut corrupt = bundle_zip();
    let at = corrupt
        .windows(NEW_BINARY.len())
        .position(|window| window == NEW_BINARY)
        .expect("member data");
    corrupt[at + 12] ^= 0xff;
    assert_refused("zip-crc", &corrupt, "does not match its size and CRC-32");
    assert_refused(
        "garbage",
        b"not a binary at all",
        "is not a release archive",
    );
    assert_refused("bare", NEW_BINARY, "is not a release archive");
    let mut nested = release();
    nested[0].1 = b"PK\x03\x04 an archive".to_vec();
    assert_refused("nested", &zip_of(&nested), "is not a native executable");
}

#[cfg(unix)]
#[test]
fn a_release_tarball_yields_all_five_binaries() {
    assert_eq!(
        extract("tar-ok", &tar_of(&release())).expect("extract"),
        all_new()
    );
}

/// Packs the five binaries, each filled up to `padding` more bytes, with the platform's archiver.
#[cfg(unix)]
fn staged_release(dir: &TempDir, padding: usize) {
    let stage = dir.0.join("akort-2.0.0-x86_64");
    std::fs::create_dir_all(&stage).expect("stage");
    for name in BUNDLE_BINARIES {
        let mut data = new_binary(name);
        data.resize(data.len() + padding, b'#');
        std::fs::write(stage.join(name), data).expect("member");
    }
}

#[cfg(unix)]
#[test]
fn a_real_tar_czf_release_archive_extracts() {
    let dir = TempDir::new("tar-real");
    staged_release(&dir, 0);
    let archive = dir.0.join("release.tar.gz");
    let status = std::process::Command::new("tar")
        .arg("-C")
        .arg(&dir.0)
        .arg("-czf")
        .arg(&archive)
        .arg("akort-2.0.0-x86_64")
        .status()
        .expect("tar");
    assert!(status.success());
    let bytes = std::fs::read(&archive).expect("archive");
    assert_eq!(extract("tar-real-out", &bytes).expect("extract"), all_new());
}

#[cfg(unix)]
#[test]
fn unsafe_or_incomplete_release_tarballs_are_refused() {
    for (index, name) in BUNDLE_BINARIES.iter().enumerate() {
        let mut files = release();
        files.remove(index);
        assert_refused("tar-missing", &tar_of(&files), &format!("has no {name}"));
        let mut files = release();
        files.push(files[index].clone());
        assert_refused(
            "tar-twice",
            &tar_of(&files),
            &format!("more than one {name}"),
        );
    }
    for path in [
        format!("../{DAEMON_BINARY_NAME}"),
        format!("/{DAEMON_BINARY_NAME}"),
    ] {
        let mut files = release();
        files[4].0 = path;
        assert_refused("tar-path", &tar_of(&files), "is unsafe");
    }
    let link = member(DAEMON_BINARY_NAME);
    let symlink = tar_archive(&[TarEntry {
        name: &link,
        typeflag: b'2',
        data: b"",
    }]);
    assert_refused("tar-link", &gzip(&symlink), "is not a regular file");
}

#[cfg(unix)]
#[test]
fn a_deflated_release_zip_extracts_through_the_unzipper() {
    let dir = TempDir::new("zip-deflate");
    staged_release(&dir, 4096);
    let archive = dir.0.join("release.zip");
    let status = match std::process::Command::new("zip")
        .current_dir(&dir.0)
        .arg("-qr")
        .arg(&archive)
        .arg("akort-2.0.0-x86_64")
        .status()
    {
        Ok(status) => status,
        Err(error) => {
            akort_daemon_kernel::test_support::without_rig(format!(
                "zip is not installed: {error}"
            ));
            return;
        }
    };
    assert!(status.success());
    let bytes = std::fs::read(&archive).expect("archive");
    let expected: Vec<Vec<u8>> = all_new()
        .into_iter()
        .map(|mut data| {
            data.resize(data.len() + 4096, b'#');
            data
        })
        .collect();
    assert_eq!(
        extract("zip-deflate-out", &bytes).expect("extract"),
        expected
    );
}

#[cfg(unix)]
#[tokio::test]
async fn an_activation_installs_all_binaries_from_a_release_tarball() {
    let fx = fixture_with_artifact("tarball-activation", &tar_of(&release()));
    let runtime = FakeRuntime::new(&fx.binary);
    run_activation(&fx.plan, &runtime)
        .await
        .expect("activation");
    fx.assert_all_new();
    assert_eq!(fx.journal().phase, BundlePhase::Swapping);
    recover_interrupted_update_on_boot(&fx.state_dir, "2.0.0").expect("boot");
    fx.assert_all_new();
    assert_eq!(fx.extra_files(), Vec::<String>::new());
}
