//! Archive extraction tests for tar.gz, zip, and bare native daemon binaries.

#[cfg(unix)]
use std::io::Write;

use super::*;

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

fn extract(label: &str, artifact: &[u8]) -> Result<Vec<u8>, DaemonError> {
    let dir = TempDir::new(label);
    let source = dir.0.join("artifact.bin");
    std::fs::write(&source, artifact).expect("artifact");
    let dest = dir.0.join("akortd.candidate");
    let extracted =
        extract_daemon_binary(&source, &dest).map(|()| std::fs::read(&dest).expect("read"));
    if extracted.is_err() {
        assert!(!dest.exists(), "a failed extraction leaves nothing behind");
    }
    extracted
}

fn member(name: &str) -> String {
    format!("akort-2.0.0-x86_64/{name}")
}

#[cfg(unix)]
#[test]
fn a_release_tarball_yields_only_its_daemon_binary() {
    let daemon = member(DAEMON_BINARY_NAME);
    let tar = tar_archive(&[
        TarEntry {
            name: "akort-2.0.0-x86_64/",
            typeflag: b'5',
            data: b"",
        },
        TarEntry {
            name: &member("akort-mcp-bridge"),
            typeflag: b'0',
            data: b"#!/bin/sh\necho bridge\n",
        },
        TarEntry {
            name: &daemon,
            typeflag: b'0',
            data: NEW_BINARY,
        },
    ]);
    assert_eq!(extract("tar-ok", &gzip(&tar)).expect("extract"), NEW_BINARY);
}

#[cfg(unix)]
#[test]
fn a_real_tar_czf_release_archive_extracts() {
    let dir = TempDir::new("tar-real");
    let stage = dir.0.join("akort-2.0.0-x86_64");
    std::fs::create_dir_all(&stage).expect("stage");
    std::fs::write(stage.join(DAEMON_BINARY_NAME), NEW_BINARY).expect("daemon");
    std::fs::write(stage.join("akort-desktop"), b"#!/bin/sh\n").expect("desktop");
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
    assert_eq!(
        extract("tar-real-out", &bytes).expect("extract"),
        NEW_BINARY
    );
}

#[cfg(unix)]
#[test]
fn unsafe_release_tarballs_fail_closed() {
    let daemon = member(DAEMON_BINARY_NAME);
    let traversal = format!("../{DAEMON_BINARY_NAME}");
    let absolute = format!("/{DAEMON_BINARY_NAME}");
    let desktop = member("akort-desktop");
    let cases: [Vec<TarEntry<'_>>; 5] = [
        vec![TarEntry {
            name: &daemon,
            typeflag: b'2',
            data: b"",
        }],
        vec![TarEntry {
            name: &traversal,
            typeflag: b'0',
            data: NEW_BINARY,
        }],
        vec![TarEntry {
            name: &absolute,
            typeflag: b'0',
            data: NEW_BINARY,
        }],
        vec![
            TarEntry {
                name: &daemon,
                typeflag: b'0',
                data: NEW_BINARY,
            },
            TarEntry {
                name: &daemon,
                typeflag: b'0',
                data: NEW_BINARY,
            },
        ],
        vec![TarEntry {
            name: &desktop,
            typeflag: b'0',
            data: NEW_BINARY,
        }],
    ];
    for (i, entries) in cases.iter().enumerate() {
        let result = extract(&format!("tar-bad-{i}"), &gzip(&tar_archive(entries)));
        assert!(
            matches!(result, Err(DaemonError::QuarantineRejected(_))),
            "case {i}: {result:?}"
        );
    }
    let nested = tar_archive(&[TarEntry {
        name: &daemon,
        typeflag: b'0',
        data: &gzip(b"inner"),
    }]);
    assert!(extract("tar-archive-member", &gzip(&nested)).is_err());
}

#[test]
fn a_release_zip_yields_its_daemon_binary_and_rejects_symlinks_and_garbage() {
    let daemon = member(DAEMON_BINARY_NAME);
    let zip = stored_zip(&[
        (&member("akort-desktop"), b"MZ desktop", 0o100_755),
        (&daemon, NEW_BINARY, 0o100_755),
    ]);
    assert_eq!(extract("zip-ok", &zip).expect("extract"), NEW_BINARY);
    let symlink = stored_zip(&[(&daemon, b"/usr/bin/evil", 0o120_777)]);
    assert!(matches!(
        extract("zip-link", &symlink),
        Err(DaemonError::QuarantineRejected(_))
    ));
    let traversal = stored_zip(&[(&format!("../{DAEMON_BINARY_NAME}"), NEW_BINARY, 0o100_755)]);
    assert!(extract("zip-traversal", &traversal).is_err());
    let mut corrupt = zip.clone();
    let at = corrupt
        .windows(NEW_BINARY.len())
        .position(|window| window == NEW_BINARY)
        .expect("member data");
    corrupt[at + 12] ^= 0xff;
    assert!(
        extract("zip-crc", &corrupt).is_err(),
        "a CRC mismatch fails closed"
    );
    assert!(extract("garbage", b"not a binary at all").is_err());
    assert_eq!(extract("native", NEW_BINARY).expect("native"), NEW_BINARY);
}

#[cfg(unix)]
#[test]
fn a_deflated_release_zip_extracts_through_the_unzipper() {
    let dir = TempDir::new("zip-deflate");
    let stage = dir.0.join("akort-2.0.0-x86_64");
    std::fs::create_dir_all(&stage).expect("stage");
    let big: Vec<u8> = NEW_BINARY.iter().chain(&[b'#'; 4096]).copied().collect();
    std::fs::write(stage.join(DAEMON_BINARY_NAME), &big).expect("daemon");
    let archive = dir.0.join("release.zip");
    let Ok(status) = std::process::Command::new("zip")
        .current_dir(&dir.0)
        .arg("-qr")
        .arg(&archive)
        .arg("akort-2.0.0-x86_64")
        .status()
    else {
        eprintln!("zip is not installed; covered by the stored-zip test");
        return;
    };
    assert!(status.success());
    let bytes = std::fs::read(&archive).expect("archive");
    assert_eq!(extract("zip-deflate-out", &bytes).expect("extract"), big);
}

#[cfg(unix)]
#[tokio::test]
async fn an_activation_installs_the_binary_from_a_release_tarball() {
    let tar = tar_archive(&[TarEntry {
        name: &member(DAEMON_BINARY_NAME),
        typeflag: b'0',
        data: NEW_BINARY,
    }]);
    let fx = fixture_with_artifact("tarball-activation", &gzip(&tar));
    let runtime = FakeRuntime::new(&fx.binary);
    run_activation(&fx.plan, &runtime)
        .await
        .expect("activation");
    assert_eq!(std::fs::read(&fx.binary).expect("binary"), NEW_BINARY);
    assert_eq!(
        std::fs::read(prev_binary_path(&fx.binary).expect("prev")).expect("prev"),
        OLD_BINARY
    );
}
