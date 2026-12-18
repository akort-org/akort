//! Host identity (T4): ed25519, Noise and sealing statics plus the TLS leaf, persisted 0600 under the state dir.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use akort_mesh::noise::StaticKeypair;
use akort_mesh::tls::{self, LeafIdentity};
use ed25519_dalek::SigningKey;
use rand::TryRngCore;
use x25519_dalek::StaticSecret;
use zeroize::Zeroizing;

use super::pairing::{announce_rotation, current_rotation, finalize_rotation, load_rotation};
use super::{HostIdentity, MeshRuntime, read_auth};
use crate::daemon::AkortDaemon;
use crate::error::{DaemonError, Rejection};
use crate::storage::Tx;

pub const HOST_KEYS_DIR: &str = "mesh";
pub const HOST_KEYS_FILE: &str = "host_keys";
pub const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
const MAGIC: &[u8; 8] = b"AKHK\0\0\0\x02";
/// The verifier ignores the hostname; dialers present this fixed name.
pub const TLS_SERVER_NAME: &str = "akortd";

/// Serializes leaf-rotation steps (explicit calls and the boot/sweep driver) within the process.
static ROTATION: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct HostKeys {
    pub ed25519: SigningKey,
    pub noise: StaticKeypair,
    pub sealing: StaticSecret,
    /// The leaf the listener serves right now.
    pub tls_leaf: LeafIdentity,
    rotation: Option<LeafRotation>,
    /// Where leaf-rotation steps persist this identity; `None` for an in-memory daemon.
    path: Option<PathBuf>,
}

enum LeafRotation {
    Announced {
        next: LeafIdentity,
        next_not_before_ms: u64,
        finalize_at_ms: u64,
    },
    Switched {
        retired: LeafIdentity,
        finalize_at_ms: u64,
    },
}

/// S1 rollover state of the TLS leaf, as persisted in the key file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeafPhase {
    Stable,
    Announced {
        next_spki: [u8; 32],
        next_not_before_ms: u64,
        finalize_at_ms: u64,
    },
    Switched {
        retired_spki: [u8; 32],
        finalize_at_ms: u64,
    },
}

impl std::fmt::Debug for HostKeys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HostKeys")
            .field(
                "ed25519_pub",
                &hex::encode(self.ed25519.verifying_key().as_bytes()),
            )
            .field("noise_pub", &hex::encode(self.noise.public))
            .field("sealing_pub", &hex::encode(self.sealing_pub()))
            .field("tls_spki_sha256", &hex::encode(self.tls_leaf.spki_sha256))
            .field("leaf_phase", &self.leaf_phase())
            .finish_non_exhaustive()
    }
}

fn random32() -> Result<Zeroizing<[u8; 32]>, DaemonError> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    rand::rngs::OsRng
        .try_fill_bytes(bytes.as_mut())
        .map_err(|error| DaemonError::Invalid(format!("os csprng failed: {error}")))?;
    Ok(bytes)
}

fn corrupt(what: &str) -> DaemonError {
    DaemonError::Invalid(format!("host key file is corrupt: {what}"))
}

fn generate_leaf() -> Result<LeafIdentity, DaemonError> {
    tls::generate_leaf(&[TLS_SERVER_NAME.to_owned()])
        .map_err(|error| DaemonError::Invalid(format!("tls leaf: {error}")))
}

fn clone_leaf(leaf: &LeafIdentity) -> LeafIdentity {
    LeafIdentity {
        cert_der: leaf.cert_der.clone(),
        key_der: leaf.key_der.clone(),
        spki_sha256: leaf.spki_sha256,
    }
}

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Result<&'a [u8; N], DaemonError> {
        let (head, tail) = self
            .0
            .split_first_chunk::<N>()
            .ok_or_else(|| corrupt("truncated"))?;
        self.0 = tail;
        Ok(head)
    }

    fn key(&mut self) -> Result<Zeroizing<[u8; 32]>, DaemonError> {
        Ok(Zeroizing::new(*self.take::<32>()?))
    }

    fn u64(&mut self) -> Result<u64, DaemonError> {
        Ok(u64::from_be_bytes(*self.take::<8>()?))
    }

    fn part(&mut self) -> Result<&'a [u8], DaemonError> {
        let len = u32::from_be_bytes(*self.take::<4>()?) as usize;
        if self.0.len() < len {
            return Err(corrupt("short field"));
        }
        let (field, tail) = self.0.split_at(len);
        self.0 = tail;
        Ok(field)
    }

    fn leaf(&mut self) -> Result<LeafIdentity, DaemonError> {
        let cert_der = self.part()?.to_vec();
        let key_der = Zeroizing::new(self.part()?.to_vec());
        let spki_sha256 = tls::spki_sha256(&cert_der).map_err(|_| corrupt("tls certificate"))?;
        let leaf = LeafIdentity {
            cert_der,
            key_der,
            spki_sha256,
        };
        tls::server_config(&leaf, &[tls::ALPN_H2]).map_err(|_| corrupt("tls key"))?;
        Ok(leaf)
    }
}

fn put_leaf(out: &mut Vec<u8>, leaf: &LeafIdentity) {
    for part in [&leaf.cert_der[..], &leaf.key_der[..]] {
        out.extend_from_slice(&(part.len() as u32).to_be_bytes());
        out.extend_from_slice(part);
    }
}

impl HostKeys {
    pub fn generate() -> Result<Self, DaemonError> {
        Ok(Self {
            ed25519: SigningKey::from_bytes(&*random32()?),
            noise: StaticKeypair::from_private(random32()?),
            sealing: StaticSecret::from(*random32()?),
            tls_leaf: generate_leaf()?,
            rotation: None,
            path: None,
        })
    }

    pub fn sealing_pub(&self) -> [u8; 32] {
        x25519_dalek::PublicKey::from(&self.sealing).to_bytes()
    }

    pub fn identity(&self, env_id: impl Into<String>) -> HostIdentity {
        HostIdentity {
            env_id: env_id.into(),
            ed25519_pub: self.ed25519.verifying_key().to_bytes(),
            noise_x25519_pub: self.noise.public,
            sealing_x25519_pub: self.sealing_pub(),
        }
    }

    pub fn leaf_phase(&self) -> LeafPhase {
        match &self.rotation {
            None => LeafPhase::Stable,
            Some(LeafRotation::Announced {
                next,
                next_not_before_ms,
                finalize_at_ms,
            }) => LeafPhase::Announced {
                next_spki: next.spki_sha256,
                next_not_before_ms: *next_not_before_ms,
                finalize_at_ms: *finalize_at_ms,
            },
            Some(LeafRotation::Switched {
                retired,
                finalize_at_ms,
            }) => LeafPhase::Switched {
                retired_spki: retired.spki_sha256,
                finalize_at_ms: *finalize_at_ms,
            },
        }
    }

    /// Same identity keys, different leaf state.
    fn with_leaves(&self, tls_leaf: LeafIdentity, rotation: Option<LeafRotation>) -> Self {
        Self {
            ed25519: self.ed25519.clone(),
            noise: StaticKeypair::from_private(self.noise.private.clone()),
            sealing: self.sealing.clone(),
            tls_leaf,
            rotation,
            path: self.path.clone(),
        }
    }

    fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut out = Zeroizing::new(Vec::with_capacity(4096));
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(self.ed25519.as_bytes());
        out.extend_from_slice(&self.noise.private[..]);
        out.extend_from_slice(self.sealing.as_bytes());
        put_leaf(&mut out, &self.tls_leaf);
        match &self.rotation {
            None => out.push(0),
            Some(LeafRotation::Announced {
                next,
                next_not_before_ms,
                finalize_at_ms,
            }) => {
                out.push(1);
                put_leaf(&mut out, next);
                out.extend_from_slice(&next_not_before_ms.to_be_bytes());
                out.extend_from_slice(&finalize_at_ms.to_be_bytes());
            }
            Some(LeafRotation::Switched {
                retired,
                finalize_at_ms,
            }) => {
                out.push(2);
                put_leaf(&mut out, retired);
                out.extend_from_slice(&finalize_at_ms.to_be_bytes());
            }
        }
        out
    }

    fn decode(bytes: &[u8]) -> Result<Self, DaemonError> {
        let mut r = Reader(
            bytes
                .strip_prefix(MAGIC.as_slice())
                .ok_or_else(|| corrupt("unknown format"))?,
        );
        let ed25519 = SigningKey::from_bytes(&*r.key()?);
        let noise = StaticKeypair::from_private(r.key()?);
        let sealing = StaticSecret::from(*r.key()?);
        let tls_leaf = r.leaf()?;
        let rotation = match r.take::<1>()?[0] {
            0 => None,
            1 => Some(LeafRotation::Announced {
                next: r.leaf()?,
                next_not_before_ms: r.u64()?,
                finalize_at_ms: r.u64()?,
            }),
            2 => Some(LeafRotation::Switched {
                retired: r.leaf()?,
                finalize_at_ms: r.u64()?,
            }),
            _ => return Err(corrupt("unknown rotation state")),
        };
        if !r.0.is_empty() {
            return Err(corrupt("trailing bytes"));
        }
        Ok(Self {
            ed25519,
            noise,
            sealing,
            tls_leaf,
            rotation,
            path: None,
        })
    }

    pub fn path(state_dir: &Path) -> PathBuf {
        state_dir.join(HOST_KEYS_DIR).join(HOST_KEYS_FILE)
    }

    /// Loads `<state_dir>/mesh/host_keys`, creating it on first boot; a corrupt or group/world-readable file fails closed.
    pub fn load_or_create(state_dir: &Path) -> Result<Self, DaemonError> {
        let path = Self::path(state_dir);
        match read_private(&path)? {
            Some(bytes) => Ok(Self {
                path: Some(path),
                ..Self::decode(&bytes)?
            }),
            None => {
                let keys = Self::generate()?;
                write_private(&path, &keys.encode())?;
                Ok(Self {
                    path: Some(path),
                    ..keys
                })
            }
        }
    }
}

/// Reads the key file after verifying it is private; `None` when it does not exist yet.
#[cfg(unix)]
fn read_private(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, DaemonError> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let bytes = Zeroizing::new(bytes);
            check_private(path)?;
            Ok(Some(bytes))
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

#[cfg(windows)]
fn read_private(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, DaemonError> {
    win_private::read_verified(path)
}

#[cfg(windows)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), DaemonError> {
    win_private::write(path, bytes)
}

#[cfg(not(any(unix, windows)))]
fn read_private(_path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, DaemonError> {
    Err(unsupported_privacy())
}

#[cfg(not(any(unix, windows)))]
fn write_private(_path: &Path, _bytes: &[u8]) -> Result<(), DaemonError> {
    Err(unsupported_privacy())
}

#[cfg(not(any(unix, windows)))]
fn unsupported_privacy() -> DaemonError {
    DaemonError::Unsupported(
        "persistent host-key file privacy enforcement requires Unix or Windows".into(),
    )
}

/// SDDL for a protected (non-inheriting) DACL that grants full access to `sid` alone, owned by `sid`.
#[cfg(any(windows, test))]
fn owner_only_sddl(sid: &str, container: bool) -> Result<String, DaemonError> {
    let well_formed = sid.strip_prefix("S-").is_some_and(|rest| {
        rest.split('-')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
    });
    if !well_formed {
        return Err(DaemonError::Invalid(format!(
            "malformed Windows SID {sid:?}"
        )));
    }
    let inherit = if container { "OICI" } else { "" };
    Ok(format!("O:{sid}D:P(A;{inherit};FA;;;{sid})"))
}

/// Byte length of an ACE's SID given its SubAuthorityCount, or `None` when it would overrun the ACE.
#[cfg(any(windows, test))]
fn ace_sid_extent(ace_size: usize, sid_offset: usize, sub_authority_count: u8) -> Option<usize> {
    if sub_authority_count > 15 {
        return None;
    }
    let avail = ace_size.checked_sub(sid_offset)?;
    let needed = 8 + usize::from(sub_authority_count) * 4;
    (needed <= avail).then_some(needed)
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win_private {
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::io::{self, Read, Write};
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        ERROR_ALREADY_EXISTS, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetSecurityInfo, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, ACL_SIZE_INFORMATION, AclSizeInformation,
        DACL_SECURITY_INFORMATION, EqualSid, GetAce, GetAclInformation, GetLengthSid,
        GetSecurityDescriptorControl, GetTokenInformation, IsValidSid, OWNER_SECURITY_INFORMATION,
        PSECURITY_DESCRIPTOR, PSID, SE_DACL_PRESENT, SE_DACL_PROTECTED, SECURITY_ATTRIBUTES,
        TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, CREATE_NEW, CreateDirectoryW, CreateFileW, DELETE,
        FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL, FILE_ATTRIBUTE_REPARSE_POINT,
        FILE_DISPOSITION_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_NAME_NORMALIZED, FILE_READ_ATTRIBUTES, FILE_RENAME_INFO, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE, FileDispositionInfo, FileRenameInfo,
        GetFileInformationByHandle, GetFinalPathNameByHandleW, GetVolumeInformationByHandleW,
        OPEN_EXISTING, READ_CONTROL, SetFileInformationByHandle, VOLUME_NAME_DOS,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    use zeroize::Zeroizing;

    use super::owner_only_sddl;
    use crate::error::DaemonError;

    /// `ACCESS_ALLOWED_ACE_TYPE` lives behind the unused `Win32_System_SystemServices` feature.
    const ACCESS_ALLOWED_ACE_TYPE: u8 = 0;
    /// `FILE_PERSISTENT_ACLS` lives behind the same unused feature.
    const FILE_PERSISTENT_ACLS: u32 = 0x8;

    struct LocalGuard(*mut c_void);

    impl Drop for LocalGuard {
        fn drop(&mut self) {
            if !self.0.is_null() {
                // SAFETY: the pointer was LocalAlloc'd by a successful Win32 call and is freed exactly once.
                unsafe { LocalFree(self.0) };
            }
        }
    }

    /// The current user's SID, both raw (inside the owned `TOKEN_USER` buffer) and as a string.
    struct CurrentUser {
        token_user: Vec<u64>,
        sid_string: String,
    }

    impl CurrentUser {
        fn query() -> Result<Self, DaemonError> {
            let mut raw: HANDLE = std::ptr::null_mut();
            // SAFETY: GetCurrentProcess returns a pseudo-handle; `raw` is a valid out-pointer.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut raw) } == 0 {
                return Err(os_error("OpenProcessToken"));
            }
            // SAFETY: OpenProcessToken succeeded, so `raw` is an owned handle closed exactly once.
            let token = unsafe { OwnedHandle::from_raw_handle(raw) };
            let mut len = 0u32;
            // SAFETY: a null buffer with length 0 only queries the required size into `len`.
            unsafe {
                GetTokenInformation(
                    token.as_raw_handle(),
                    TokenUser,
                    std::ptr::null_mut(),
                    0,
                    &mut len,
                )
            };
            if len == 0 {
                return Err(os_error("GetTokenInformation(size)"));
            }
            let mut token_user = vec![0u64; (len as usize).div_ceil(8)];
            // SAFETY: `token_user` is 8-aligned and at least `len` bytes, as TOKEN_USER requires.
            if unsafe {
                GetTokenInformation(
                    token.as_raw_handle(),
                    TokenUser,
                    token_user.as_mut_ptr().cast(),
                    len,
                    &mut len,
                )
            } == 0
            {
                return Err(os_error("GetTokenInformation(TokenUser)"));
            }
            let mut user = Self {
                token_user,
                sid_string: String::new(),
            };
            let mut text: *mut u16 = std::ptr::null_mut();
            // SAFETY: `user.sid()` points into the live `token_user` buffer; `text` is a valid out-pointer.
            if unsafe { ConvertSidToStringSidW(user.sid(), &mut text) } == 0 {
                return Err(os_error("ConvertSidToStringSidW"));
            }
            let _text = LocalGuard(text.cast());
            // SAFETY: ConvertSidToStringSidW returns a NUL-terminated UTF-16 string.
            let units = unsafe { std::slice::from_raw_parts(text, wcslen(text)) };
            user.sid_string = String::from_utf16(units)
                .map_err(|_| DaemonError::Invalid("SID string is not UTF-16".into()))?;
            Ok(user)
        }

        fn sid(&self) -> PSID {
            // SAFETY: `token_user` holds a TOKEN_USER filled by GetTokenInformation; its SID points into the same buffer.
            unsafe { (*self.token_user.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }

        fn owns(&self, sid: PSID) -> bool {
            // SAFETY: both SIDs are valid for the duration of the call; EqualSid only reads them.
            !sid.is_null() && unsafe { EqualSid(sid, self.sid()) } != 0
        }
    }

    /// A self-relative security descriptor from SDDL, freed on drop.
    struct Descriptor(LocalGuard);

    impl Descriptor {
        fn from_sddl(sddl: &str) -> Result<Self, DaemonError> {
            let sddl = wide(sddl.as_ref());
            let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
            // SAFETY: `sddl` is NUL-terminated; `sd` is a valid out-pointer and the size is optional.
            if unsafe {
                ConvertStringSecurityDescriptorToSecurityDescriptorW(
                    sddl.as_ptr(),
                    SDDL_REVISION_1,
                    &mut sd,
                    std::ptr::null_mut(),
                )
            } == 0
            {
                return Err(os_error(
                    "ConvertStringSecurityDescriptorToSecurityDescriptorW",
                ));
            }
            Ok(Self(LocalGuard(sd)))
        }

        fn attributes(&self) -> SECURITY_ATTRIBUTES {
            SECURITY_ATTRIBUTES {
                nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
                lpSecurityDescriptor: self.0.0,
                bInheritHandle: 0,
            }
        }
    }

    fn os_error(what: &str) -> DaemonError {
        let error = io::Error::last_os_error();
        DaemonError::Io(io::Error::new(error.kind(), format!("{what}: {error}")))
    }

    fn wide(s: &std::ffi::OsStr) -> Vec<u16> {
        s.encode_wide().chain(std::iter::once(0)).collect()
    }

    /// Safety: `text` must point to a NUL-terminated UTF-16 string.
    unsafe fn wcslen(text: *const u16) -> usize {
        // SAFETY: the caller guarantees a terminator, so every read up to it is in bounds.
        (0..).take_while(|&i| unsafe { *text.add(i) } != 0).count()
    }

    fn invalid(path: &Path, why: &str) -> DaemonError {
        DaemonError::Invalid(format!(
            "{}: {why}; host keys must be owner-only",
            path.display()
        ))
    }

    /// Opens `path` itself (never a reparse target) and returns it with its attributes.
    fn open_no_follow(path: &Path, access: u32, share: u32, flags: u32) -> io::Result<(File, u32)> {
        let name = wide(path.as_os_str());
        // SAFETY: `name` is NUL-terminated; no security attributes or template handle are passed.
        let raw = unsafe {
            CreateFileW(
                name.as_ptr(),
                access,
                share,
                std::ptr::null(),
                OPEN_EXISTING,
                FILE_FLAG_OPEN_REPARSE_POINT | flags,
                std::ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW succeeded, so `raw` is an owned handle that `File` closes exactly once.
        let file = unsafe { File::from_raw_handle(raw) };
        let mut info = BY_HANDLE_FILE_INFORMATION::default();
        // SAFETY: `file` is a live handle and `info` a valid out-pointer.
        if unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) } == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok((file, info.dwFileAttributes))
    }

    /// Verifies owner, protection and every ACE of `file`'s DACL against the current user.
    fn verify_owner_only(file: &File, path: &Path, user: &CurrentUser) -> Result<(), DaemonError> {
        let mut owner: PSID = std::ptr::null_mut();
        let mut dacl: *mut ACL = std::ptr::null_mut();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: `file` is a live handle opened with READ_CONTROL; all out-pointers are valid.
        let status = unsafe {
            GetSecurityInfo(
                file.as_raw_handle(),
                SE_FILE_OBJECT,
                OWNER_SECURITY_INFORMATION | DACL_SECURITY_INFORMATION,
                &mut owner,
                std::ptr::null_mut(),
                &mut dacl,
                std::ptr::null_mut(),
                &mut sd,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32).into());
        }
        let _sd = LocalGuard(sd);
        if !user.owns(owner) {
            return Err(invalid(path, "not owned by the current user"));
        }
        let (mut control, mut revision) = (0u16, 0u32);
        // SAFETY: `sd` is the live descriptor returned above; out-pointers are valid.
        if unsafe { GetSecurityDescriptorControl(sd, &mut control, &mut revision) } == 0 {
            return Err(os_error("GetSecurityDescriptorControl"));
        }
        if control & SE_DACL_PRESENT == 0 || dacl.is_null() {
            return Err(invalid(path, "no DACL grants everyone access"));
        }
        if control & SE_DACL_PROTECTED == 0 {
            return Err(invalid(path, "DACL inherits from its parent"));
        }
        let mut size = ACL_SIZE_INFORMATION::default();
        // SAFETY: `dacl` points into the live descriptor; `size` is a correctly sized out-buffer.
        if unsafe {
            GetAclInformation(
                dacl,
                (&raw mut size).cast(),
                size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        } == 0
        {
            return Err(os_error("GetAclInformation"));
        }
        if size.AceCount == 0 {
            return Err(invalid(path, "empty DACL"));
        }
        let sid_offset = std::mem::offset_of!(ACCESS_ALLOWED_ACE, SidStart);
        for index in 0..size.AceCount {
            let mut ace: *mut c_void = std::ptr::null_mut();
            // SAFETY: `index` < AceCount of the live `dacl`; `ace` is a valid out-pointer.
            if unsafe { GetAce(dacl, index, &mut ace) } == 0 {
                return Err(os_error("GetAce"));
            }
            // SAFETY: GetAce returns a pointer to an ACE inside the DACL, which starts with an ACE_HEADER.
            let header = unsafe { ace.cast::<ACE_HEADER>().read_unaligned() };
            if header.AceType != ACCESS_ALLOWED_ACE_TYPE {
                return Err(invalid(path, "DACL holds a non-allow ACE"));
            }
            let ace_size = usize::from(header.AceSize);
            if ace_size < sid_offset + 8 {
                return Err(invalid(path, "truncated ACE"));
            }
            // SAFETY: AceSize >= sid_offset + 8, so the SID's SubAuthorityCount byte lies within this ACE.
            let sub_authority_count = unsafe { *ace.cast::<u8>().add(sid_offset + 1) };
            let Some(expected_sid_len) =
                super::ace_sid_extent(ace_size, sid_offset, sub_authority_count)
            else {
                return Err(invalid(path, "ACE SID overruns its ACE"));
            };
            // SAFETY: sid_offset < AceSize, so SidStart lies within this ACE.
            let sid: PSID = unsafe { ace.cast::<u8>().add(sid_offset) }.cast();
            // SAFETY: ace_sid_extent proved the whole SID (header and sub-authorities) lies within the ACE.
            let sid_fits = unsafe { IsValidSid(sid) } != 0
                && unsafe { GetLengthSid(sid) } as usize == expected_sid_len;
            if !sid_fits {
                return Err(invalid(path, "malformed ACE SID"));
            }
            if !user.owns(sid) {
                return Err(invalid(path, "DACL grants access to another principal"));
            }
        }
        Ok(())
    }

    /// Verifies and reads the key file through one handle, so no path swap can slip in between.
    pub(super) fn read_verified(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, DaemonError> {
        let (mut file, attributes) =
            match open_no_follow(path, GENERIC_READ | READ_CONTROL, FILE_SHARE_READ, 0) {
                Ok(opened) => opened,
                Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
                Err(error) => return Err(error.into()),
            };
        if attributes & (FILE_ATTRIBUTE_REPARSE_POINT | FILE_ATTRIBUTE_DIRECTORY) != 0 {
            return Err(invalid(path, "not a regular file"));
        }
        verify_volume_persistent_acls(&file, path)?;
        verify_owner_only(&file, path, &CurrentUser::query()?)?;
        let mut bytes = Zeroizing::new(Vec::new());
        file.read_to_end(&mut bytes)?;
        Ok(Some(bytes))
    }

    /// Creates `dir` with an owner-only DACL if missing, then returns a handle to it once it is a real directory.
    fn ensure_private_dir(dir: &Path, user: &CurrentUser) -> Result<File, DaemonError> {
        if let Some(parent) = dir.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let sd = Descriptor::from_sddl(&owner_only_sddl(&user.sid_string, true)?)?;
        let sa = sd.attributes();
        let name = wide(dir.as_os_str());
        // SAFETY: `name` is NUL-terminated and `sa` with its descriptor outlives the call.
        if unsafe { CreateDirectoryW(name.as_ptr(), &sa) } == 0 {
            let error = io::Error::last_os_error();
            if error.raw_os_error() != Some(ERROR_ALREADY_EXISTS as i32) {
                return Err(error.into());
            }
        }
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;
        let (handle, attributes) = open_no_follow(dir, 0, share, FILE_FLAG_BACKUP_SEMANTICS)?;
        if attributes & FILE_ATTRIBUTE_REPARSE_POINT != 0
            || attributes & FILE_ATTRIBUTE_DIRECTORY == 0
        {
            return Err(invalid(dir, "not a real directory"));
        }
        Ok(handle)
    }

    /// The normalized `\\?\`-prefixed path of an open handle, without its NUL.
    fn final_path(file: &File) -> io::Result<Vec<u16>> {
        let mut buf = vec![0u16; 260];
        loop {
            // SAFETY: `file` is a live handle and `buf` holds `buf.len()` writable UTF-16 units.
            let len = unsafe {
                GetFinalPathNameByHandleW(
                    file.as_raw_handle(),
                    buf.as_mut_ptr(),
                    buf.len() as u32,
                    FILE_NAME_NORMALIZED | VOLUME_NAME_DOS,
                )
            } as usize;
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            if len < buf.len() {
                buf.truncate(len);
                return Ok(buf);
            }
            buf.resize(len, 0);
        }
    }

    /// Refuses volumes (e.g. FAT/exFAT) that silently drop the owner-only DACL.
    fn verify_volume_persistent_acls(file: &File, path: &Path) -> Result<(), DaemonError> {
        let mut fs_flags = 0u32;
        // SAFETY: `file` is a live handle; only the flags out-pointer is non-null and every buffer size is 0.
        if unsafe {
            GetVolumeInformationByHandleW(
                file.as_raw_handle(),
                std::ptr::null_mut(),
                0,
                std::ptr::null_mut(),
                std::ptr::null_mut(),
                &mut fs_flags,
                std::ptr::null_mut(),
                0,
            )
        } == 0
        {
            return Err(os_error("GetVolumeInformationByHandleW"));
        }
        if fs_flags & FILE_PERSISTENT_ACLS == 0 {
            return Err(DaemonError::Unsupported(format!(
                "{} is on a volume without persistent Windows ACL support",
                path.display()
            )));
        }
        Ok(())
    }

    /// Deletes the file when its last handle closes; needs the DELETE access `create_private` requests.
    fn mark_delete_on_close(file: &File) -> io::Result<()> {
        let info = FILE_DISPOSITION_INFO { DeleteFile: true };
        // SAFETY: `file` is a live handle and `info` a correctly sized FILE_DISPOSITION_INFO.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileDispositionInfo,
                (&raw const info).cast(),
                size_of::<FILE_DISPOSITION_INFO>() as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Renames the open file to `dir`'s absolute path + `target_name` (a bare name would resolve against the CWD).
    fn rename_by_handle(file: &File, dir: &File, target_name: &OsStr) -> io::Result<()> {
        let target: Vec<u16> = target_name.encode_wide().collect();
        let is_bare = !target.is_empty()
            && target != [u16::from(b'.')]
            && target != [u16::from(b'.'); 2]
            && !target
                .iter()
                .any(|&u| u == u16::from(b'\\') || u == u16::from(b'/') || u == u16::from(b':'));
        if !is_bare {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "rename target must be a bare file name",
            ));
        }
        let mut name = final_path(dir)?;
        if name.last() != Some(&u16::from(b'\\')) {
            name.push(u16::from(b'\\'));
        }
        name.extend_from_slice(&target);
        let name_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let bytes = (name_offset + (name.len() + 1) * 2).max(size_of::<FILE_RENAME_INFO>());
        let mut buf = vec![0u64; bytes.div_ceil(8)];
        let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: `buf` is 8-aligned, zeroed and large enough for the header plus the NUL-terminated name.
        unsafe {
            (*info).Anonymous.ReplaceIfExists = true;
            (*info).RootDirectory = std::ptr::null_mut();
            (*info).FileNameLength = (name.len() * 2) as u32;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                info.cast::<u8>().add(name_offset).cast::<u16>(),
                name.len(),
            );
        }
        // SAFETY: `file` is a live handle opened with DELETE; `info` spans `bytes` initialized bytes.
        if unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileRenameInfo,
                info.cast(),
                bytes as u32,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// Creates `tmp` born private: CREATE_NEW refuses anything already there, links included.
    fn create_private(tmp: &Path, sd: &Descriptor) -> io::Result<File> {
        let sa = sd.attributes();
        let name = wide(tmp.as_os_str());
        // SAFETY: `name` is NUL-terminated and `sa` with its descriptor outlives the call.
        let raw = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE | READ_CONTROL | DELETE | FILE_READ_ATTRIBUTES,
                0,
                &sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL | FILE_FLAG_OPEN_REPARSE_POINT,
                std::ptr::null_mut(),
            )
        };
        if raw == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: CreateFileW succeeded, so `raw` is an owned handle that `File` closes exactly once.
        Ok(unsafe { File::from_raw_handle(raw) })
    }

    pub(super) fn write(path: &Path, bytes: &[u8]) -> Result<(), DaemonError> {
        write_with_verify(path, bytes, |file, tmp, user| {
            verify_volume_persistent_acls(file, tmp)?;
            verify_owner_only(file, tmp, user)
        })
    }

    /// Verifies the exclusively held temp handle before any secret byte, then renames that same handle over `path`.
    fn write_with_verify(
        path: &Path,
        bytes: &[u8],
        verify: impl FnOnce(&File, &Path, &CurrentUser) -> Result<(), DaemonError>,
    ) -> Result<(), DaemonError> {
        let dir = path
            .parent()
            .ok_or_else(|| super::corrupt("no parent directory"))?;
        let target = path
            .file_name()
            .ok_or_else(|| super::corrupt("no file name"))?;
        let user = CurrentUser::query()?;
        let dir_handle = ensure_private_dir(dir, &user)?;
        let sd = Descriptor::from_sddl(&owner_only_sddl(&user.sid_string, false)?)?;
        let tmp = dir.join(format!(
            "{}.{}.tmp",
            super::HOST_KEYS_FILE,
            uuid::Uuid::now_v7()
        ));
        let mut file = create_private(&tmp, &sd)?;
        let published = verify(&file, &tmp, &user).and_then(|()| {
            file.write_all(bytes)?;
            file.sync_all()?;
            rename_by_handle(&file, &dir_handle, target)?;
            Ok(())
        });
        if published.is_err() {
            let _ = mark_delete_on_close(&file);
        }
        drop(file);
        published
    }

    #[cfg(test)]
    mod tests {
        use std::path::PathBuf;

        use super::*;

        #[test]
        fn windows_write_rejects_unverified_acl_before_writing_secret_bytes() {
            let dir = std::env::temp_dir().join(format!("akort-hk-win-{}", uuid::Uuid::now_v7()));
            let path = dir
                .join(super::super::HOST_KEYS_DIR)
                .join(super::super::HOST_KEYS_FILE);
            let result = write_with_verify(&path, b"secret", |file, _, _| {
                assert_eq!(
                    file.metadata()?.len(),
                    0,
                    "no secret bytes before verification"
                );
                Err(DaemonError::Unsupported("unverified".into()))
            });
            assert!(matches!(result, Err(DaemonError::Unsupported(_))));
            assert!(!path.exists());
            let leftovers: Vec<_> = std::fs::read_dir(path.parent().expect("dir"))
                .expect("read dir")
                .map(|entry| entry.expect("entry").file_name())
                .filter(|name| name.to_string_lossy().ends_with(".tmp"))
                .collect();
            assert!(leftovers.is_empty(), "{leftovers:?}");
            let _ = std::fs::remove_dir_all(dir);
        }

        #[test]
        fn windows_write_lands_in_state_dir_not_cwd_and_replaces() {
            const CHILD_ENV: &str = "AKORT_HOST_KEYS_CWD_CHILD";
            const MARKER: &str = "HOST_KEYS_CWD_OK";
            if let Some(base) = std::env::var_os(CHILD_ENV) {
                let base = PathBuf::from(base);
                let (state, cwd) = (base.join("state"), base.join("cwd"));
                let path = state
                    .join(super::super::HOST_KEYS_DIR)
                    .join(super::super::HOST_KEYS_FILE);
                let reload = |path: &Path| read_verified(path).expect("read").expect("exists");
                write(&path, b"first").expect("create");
                assert_eq!(&reload(&path)[..], b"first");
                write(&path, b"second, longer").expect("replace");
                assert_eq!(&reload(&path)[..], b"second, longer");
                let names = |dir: &Path| -> Vec<_> {
                    std::fs::read_dir(dir)
                        .expect("read dir")
                        .map(|entry| entry.expect("entry").file_name())
                        .collect()
                };
                assert!(names(&cwd).is_empty(), "CWD got {:?}", names(&cwd));
                assert_eq!(
                    names(path.parent().expect("mesh")),
                    [std::ffi::OsString::from(super::super::HOST_KEYS_FILE)]
                );
                println!("{MARKER}");
                return;
            }
            struct TempBase(PathBuf);
            impl Drop for TempBase {
                fn drop(&mut self) {
                    let _ = std::fs::remove_dir_all(&self.0);
                }
            }
            let base = TempBase(
                std::env::temp_dir().join(format!("akort-hk-cwd-{}", uuid::Uuid::now_v7())),
            );
            let (state, cwd) = (base.0.join("state"), base.0.join("cwd"));
            std::fs::create_dir_all(&state).expect("state dir");
            std::fs::create_dir_all(&cwd).expect("cwd dir");
            let output = std::process::Command::new(std::env::current_exe().expect("exe"))
                .args([
                    "--exact",
                    "mesh::host_keys::win_private::tests::windows_write_lands_in_state_dir_not_cwd_and_replaces",
                    "--test-threads=1",
                    "--nocapture",
                ])
                .env(CHILD_ENV, &base.0)
                .current_dir(&cwd)
                .output()
                .expect("child");
            let stdout = String::from_utf8_lossy(&output.stdout);
            assert!(
                output.status.success(),
                "child failed: {stdout}{}",
                String::from_utf8_lossy(&output.stderr)
            );
            assert!(
                stdout.contains(MARKER),
                "child did not run the assertions: {stdout}"
            );
        }
    }
}

#[cfg(unix)]
fn check_private(path: &Path) -> Result<(), DaemonError> {
    use std::os::unix::fs::PermissionsExt;
    let mode = std::fs::metadata(path)?.permissions().mode();
    if mode & 0o077 != 0 {
        return Err(DaemonError::Invalid(format!(
            "{} has mode {:o}; host keys must be 0600",
            path.display(),
            mode & 0o777
        )));
    }
    Ok(())
}

#[cfg(unix)]
fn write_private(path: &Path, bytes: &[u8]) -> Result<(), DaemonError> {
    use std::io::Write;
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
    let dir = path
        .parent()
        .ok_or_else(|| corrupt("no parent directory"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension("tmp");
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    options.mode(0o600);
    let mut file = options.open(&tmp)?;
    file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    std::fs::rename(&tmp, path)?;
    std::fs::File::open(dir)?.sync_all()?;
    Ok(())
}

/// Called by `AkortDaemon::open`: loads or creates the identity (ephemeral for an in-memory daemon) and installs it.
pub fn load_or_create_and_install(state_dir: &Path, mesh: &MeshRuntime) -> Result<(), DaemonError> {
    let keys = if state_dir.as_os_str().is_empty() {
        HostKeys::generate()?
    } else {
        HostKeys::load_or_create(state_dir)?
    };
    tracing::info!(keys = ?keys, "mesh host identity loaded");
    mesh.install_host_keys(Arc::new(keys))
}

/// The key-file change a rotation step makes after its record (if any) has committed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FileStep {
    Keep,
    Switch,
    Finalize,
    Abort,
    SwitchAndFinalize,
}

/// Clients retire the old pin at the signed `current_not_after`, which Announce may cap below the
/// key file's `finalize_at_ms`; convergence must follow the earlier, signed one.
fn signed_deadline(
    tx: &Tx,
    env_id: &str,
    next: [u8; 32],
    file_deadline_ms: u64,
) -> Result<u64, Rejection> {
    Ok(load_rotation(tx)?
        .filter(|record| {
            record.env_id == env_id && record.next_spki.as_deref() == Some(next.as_slice())
        })
        .map_or(file_deadline_ms, |record| {
            record.current_not_after_ms.min(file_deadline_ms)
        }))
}

/// Commits the record each rotation state requires, in the writer tx, before its file step takes effect.
fn record_step(tx: &mut Tx, keys: &HostKeys, finalize_early: bool) -> Result<FileStep, Rejection> {
    let now = tx.now.timestamp_millis().max(0) as u64;
    let env_id = tx.env.to_owned();
    let signer = &keys.ed25519;
    let served = keys.tls_leaf.spki_sha256;
    match &keys.rotation {
        None => {
            current_rotation(tx, signer, &env_id, served)?;
            Ok(FileStep::Keep)
        }
        Some(LeafRotation::Announced {
            next,
            next_not_before_ms,
            finalize_at_ms,
        }) => {
            if now >= signed_deadline(tx, &env_id, next.spki_sha256, *finalize_at_ms)? {
                // Down through Switch and Finalize: converge forward to B, never renew A.
                if finalize_rotation(tx, signer, &env_id, next.spki_sha256).is_err() {
                    current_rotation(tx, signer, &env_id, next.spki_sha256)?;
                }
                return Ok(FileStep::SwitchAndFinalize);
            }
            let record = current_rotation(tx, signer, &env_id, served)?;
            if record.next_spki.as_deref() != Some(next.spki_sha256.as_slice()) {
                let announced = record.next_spki.is_none()
                    && announce_rotation(
                        tx,
                        signer,
                        &env_id,
                        served,
                        next.spki_sha256,
                        *next_not_before_ms,
                        *finalize_at_ms,
                    )
                    .is_ok();
                if !announced {
                    return Ok(FileStep::Abort);
                }
            }
            Ok(match now >= *next_not_before_ms {
                true => FileStep::Switch,
                false => FileStep::Keep,
            })
        }
        // S1 Switch writes no record: `next` covers the served leaf until Finalize.
        Some(LeafRotation::Switched { finalize_at_ms, .. })
            if !finalize_early && now < signed_deadline(tx, &env_id, served, *finalize_at_ms)? =>
        {
            Ok(FileStep::Keep)
        }
        Some(LeafRotation::Switched { .. }) => {
            let record = current_rotation(tx, signer, &env_id, served)?;
            if record.next_spki.as_deref() == Some(served.as_slice()) {
                finalize_rotation(tx, signer, &env_id, served)?;
            }
            Ok(FileStep::Finalize)
        }
    }
}

/// Boot writer tx, after the key file is durable: the rotation record must match the on-disk leaf state (idempotent).
pub fn converge_rotation(tx: &mut Tx, mesh: &MeshRuntime) -> Result<(), Rejection> {
    let refuse = || crate::error::issue(crate::v1::IssueCode::Unsupported);
    let keys = mesh.host_keys().ok_or_else(refuse)?;
    let step = record_step(tx, &keys, false)?;
    let applied = apply_step(mesh, &keys, step);
    mesh.pairing().invalidate_pins();
    applied.map(drop).map_err(|error| {
        tracing::error!(%error, "leaf rotation step at boot failed");
        refuse()
    })
}

fn installed(daemon: &AkortDaemon) -> Result<Arc<HostKeys>, DaemonError> {
    daemon
        .mesh()
        .host_keys()
        .ok_or_else(|| DaemonError::Invalid("host keys are not installed".into()))
}

/// File first (tmp+fsync+rename), then the runtime swap the listener and `GetHostPins` read.
fn commit_keys(mesh: &MeshRuntime, keys: HostKeys) -> Result<LeafPhase, DaemonError> {
    if let Some(path) = &keys.path {
        write_private(path, &keys.encode())?;
    }
    let phase = keys.leaf_phase();
    mesh.replace_host_keys(Arc::new(keys));
    Ok(phase)
}

/// The file and runtime change for a step whose record (if any) is already written; shared by boot and advance.
fn apply_step(
    mesh: &MeshRuntime,
    keys: &HostKeys,
    step: FileStep,
) -> Result<LeafPhase, DaemonError> {
    let next = match (step, &keys.rotation) {
        (
            FileStep::Switch,
            Some(LeafRotation::Announced {
                next,
                finalize_at_ms,
                ..
            }),
        ) => keys.with_leaves(
            clone_leaf(next),
            Some(LeafRotation::Switched {
                retired: clone_leaf(&keys.tls_leaf),
                finalize_at_ms: *finalize_at_ms,
            }),
        ),
        (FileStep::SwitchAndFinalize, Some(LeafRotation::Announced { next, .. })) => {
            keys.with_leaves(clone_leaf(next), None)
        }
        (FileStep::Finalize, Some(LeafRotation::Switched { .. }))
        | (FileStep::Abort, Some(LeafRotation::Announced { .. })) => {
            keys.with_leaves(clone_leaf(&keys.tls_leaf), None)
        }
        _ => return Ok(keys.leaf_phase()),
    };
    if step == FileStep::Abort {
        tracing::warn!("leaf rotation abandoned: its announce window could not be committed");
    }
    commit_keys(mesh, next)
}

async fn advance_locked(
    daemon: &Arc<AkortDaemon>,
    finalize_early: bool,
) -> Result<LeafPhase, DaemonError> {
    let keys = installed(daemon)?;
    let step = {
        let keys = keys.clone();
        daemon
            .host(move |tx| record_step(tx, &keys, finalize_early))
            .await
            .map_err(|status| DaemonError::Invalid(status.message().to_owned()))?
            .map_err(|rejection| {
                DaemonError::Invalid(format!("rotation rejected: {rejection:?}"))
            })?
    };
    let phase = apply_step(daemon.mesh(), &keys, step);
    daemon.mesh().pairing().invalidate_pins();
    phase
}

/// Performs whichever rotation step is due (Announce resume, Switch at `next_not_before`, Finalize at the deadline).
pub async fn advance_leaf_rotation(daemon: &Arc<AkortDaemon>) -> Result<LeafPhase, DaemonError> {
    let _guard = ROTATION.lock().await;
    advance_locked(daemon, false).await
}

/// Explicit early Finalize of a switched rotation: signs `seq+2` for the served leaf, then drops the retired one.
pub async fn finalize_leaf_rotation(daemon: &Arc<AkortDaemon>) -> Result<LeafPhase, DaemonError> {
    let _guard = ROTATION.lock().await;
    if !matches!(installed(daemon)?.leaf_phase(), LeafPhase::Switched { .. }) {
        return Err(DaemonError::Invalid(
            "only a switched leaf rotation can be finalized".into(),
        ));
    }
    advance_locked(daemon, true).await
}

/// Starts an S1 leaf rotation: persists the next leaf, then commits the signed Announce record.
pub async fn rotate_leaf(
    daemon: &Arc<AkortDaemon>,
    next_not_before_ms: u64,
    finalize_at_ms: u64,
) -> Result<LeafPhase, DaemonError> {
    let _guard = ROTATION.lock().await;
    let keys = installed(daemon)?;
    if keys.rotation.is_some() {
        return Err(DaemonError::Invalid(
            "a TLS leaf rotation is already in progress".into(),
        ));
    }
    let now = daemon.now().timestamp_millis().max(0) as u64;
    if next_not_before_ms < now || finalize_at_ms <= next_not_before_ms {
        return Err(DaemonError::Invalid(
            "rotation needs now <= next_not_before < finalize_at".into(),
        ));
    }
    let announced = keys.with_leaves(
        clone_leaf(&keys.tls_leaf),
        Some(LeafRotation::Announced {
            next: generate_leaf()?,
            next_not_before_ms,
            finalize_at_ms,
        }),
    );
    commit_keys(daemon.mesh(), announced)?;
    advance_locked(daemon, false).await
}

/// Starts the periodic driver: read-auth expiry sweep plus due leaf-rotation steps; it ends on daemon shutdown.
pub fn start(daemon: &Arc<AkortDaemon>) -> tokio::task::JoinHandle<()> {
    let daemon = daemon.clone();
    let mut stop = daemon.shutdown_tx.subscribe();
    crate::mesh::credentials::register_reconnect_hook(&daemon);
    tokio::spawn(async move {
        let clock = daemon.mesh().clock().clone();
        loop {
            if let Err(error) = advance_leaf_rotation(&daemon).await {
                tracing::warn!(%error, "leaf rotation step failed");
            }
            crate::mesh::credentials::sweep(&daemon).await;
            crate::mesh::peer_lane::flush_outbox(&daemon).await;
            tokio::select! {
                _ = stop.wait_for(|stopped| *stopped) => return,
                tick = clock.boottime_deadline(SWEEP_INTERVAL) => {
                    if let Err(error) = tick {
                        tracing::warn!(%error, "mesh sweep timer failed; sweep stopped");
                        return;
                    }
                }
            }
            match read_auth::sweep_expired(&daemon).await {
                Ok(0) => {}
                Ok(removed) => tracing::debug!(removed, "read-auth sweep"),
                Err(status) => tracing::warn!(%status, "read-auth sweep failed"),
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use akort_mesh::tls::SpkiPolicy;
    use bytes::Bytes;
    use chrono::{DateTime, Utc};
    use http_body_util::Empty;
    use hyper_util::rt::{TokioExecutor, TokioIo};
    use prost::Message;
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsConnector;

    use super::*;
    use crate::clock::ManualClock;
    use crate::v1;

    const HOUR: u64 = 3_600_000;

    fn tempdir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("akort-hk-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).expect("tempdir");
        dir
    }

    #[test]
    fn host_keys_persist_0600_and_reload_identically() {
        let dir = tempdir("persist");
        let first = HostKeys::load_or_create(&dir).expect("create");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(HostKeys::path(&dir))
                .expect("meta")
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(!HostKeys::path(&dir).with_extension("tmp").exists());
        let second = HostKeys::load_or_create(&dir).expect("reload");
        assert_eq!(first.identity("env"), second.identity("env"));
        assert_eq!(first.tls_leaf.spki_sha256, second.tls_leaf.spki_sha256);
        assert_eq!(first.tls_leaf.key_der, second.tls_leaf.key_der);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn owner_only_sddl_is_protected_and_single_principal() {
        let sid = "S-1-5-21-1004336348-1177238915-682003330-512";
        assert_eq!(
            owner_only_sddl(sid, false).expect("file"),
            format!("O:{sid}D:P(A;;FA;;;{sid})")
        );
        assert_eq!(
            owner_only_sddl(sid, true).expect("dir"),
            format!("O:{sid}D:P(A;OICI;FA;;;{sid})")
        );
        for bad in ["", "S-", "S-1--5", "S-1-5)(A;;FA;;;WD", "WD"] {
            assert!(owner_only_sddl(bad, false).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn ace_sid_extent_rejects_truncated_and_oversized_sids() {
        assert_eq!(ace_sid_extent(36, 8, 5), Some(28));
        assert_eq!(ace_sid_extent(16, 8, 0), Some(8));
        assert_eq!(ace_sid_extent(35, 8, 5), None, "one byte short");
        assert_eq!(ace_sid_extent(4, 8, 0), None, "ACE smaller than SidStart");
        assert_eq!(
            ace_sid_extent(1024, 8, 16),
            None,
            "more than 15 sub-authorities"
        );
        assert_eq!(ace_sid_extent(1024, 8, 15), Some(68));
    }

    #[test]
    fn rotation_states_round_trip_through_the_key_file() {
        let keys = HostKeys::generate().expect("keys");
        let next = generate_leaf().expect("leaf");
        let announced = keys.with_leaves(
            clone_leaf(&keys.tls_leaf),
            Some(LeafRotation::Announced {
                next,
                next_not_before_ms: 5,
                finalize_at_ms: 9,
            }),
        );
        let decoded = HostKeys::decode(&announced.encode()).expect("decode");
        assert_eq!(decoded.leaf_phase(), announced.leaf_phase());
        assert_eq!(decoded.identity("e"), keys.identity("e"));
        let switched = keys.with_leaves(
            generate_leaf().expect("leaf"),
            Some(LeafRotation::Switched {
                retired: clone_leaf(&keys.tls_leaf),
                finalize_at_ms: 9,
            }),
        );
        let decoded = HostKeys::decode(&switched.encode()).expect("decode");
        assert_eq!(decoded.leaf_phase(), switched.leaf_phase());
        assert_eq!(decoded.tls_leaf.spki_sha256, switched.tls_leaf.spki_sha256);
    }

    #[test]
    fn corrupt_or_exposed_host_keys_fail_closed() {
        let dir = tempdir("corrupt");
        let keys = HostKeys::load_or_create(&dir).expect("create");
        let path = HostKeys::path(&dir);
        let mut bytes = keys.encode().to_vec();
        bytes.push(0);
        write_private(&path, &bytes).expect("rewrite");
        assert!(HostKeys::load_or_create(&dir).is_err(), "trailing bytes");
        write_private(&path, &bytes[..40]).expect("rewrite");
        assert!(HostKeys::load_or_create(&dir).is_err(), "truncated");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            write_private(&path, &keys.encode()).expect("rewrite");
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).expect("chmod");
            assert!(HostKeys::load_or_create(&dir).is_err(), "world-readable");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn identity_derives_from_the_installed_keys() {
        let runtime = super::super::MeshRuntime::default();
        let keys = Arc::new(HostKeys::generate().expect("generate"));
        runtime.install_host_keys(keys.clone()).expect("install");
        assert!(
            runtime.install_host_keys(keys.clone()).is_err(),
            "install once"
        );
        let identity = runtime.host_keys().expect("installed").identity("env-a");
        assert_eq!(identity.noise_x25519_pub, keys.noise.public);
        assert_eq!(
            identity.ed25519_pub,
            keys.ed25519.verifying_key().to_bytes()
        );
        assert_eq!(identity.sealing_x25519_pub, keys.sealing_pub());
    }

    struct Host {
        dir: PathBuf,
        clock: Arc<ManualClock>,
        daemon: Arc<AkortDaemon>,
    }

    impl Host {
        fn open(dir: &Path, clock: &Arc<ManualClock>) -> Self {
            let daemon = AkortDaemon::open(crate::DaemonConfig::new(dir).with_clock(clock.clone()))
                .expect("open");
            Self {
                dir: dir.to_path_buf(),
                clock: clock.clone(),
                daemon,
            }
        }

        fn reopen(self) -> Self {
            let (dir, clock) = (self.dir.clone(), self.clock.clone());
            self.daemon.shutdown();
            drop(self.daemon);
            Self::open(&dir, &clock)
        }

        fn at(&self, ms: u64) {
            self.clock
                .set(DateTime::<Utc>::from_timestamp_millis(ms as i64).expect("time"));
        }

        fn keys(&self) -> Arc<HostKeys> {
            self.daemon.mesh().host_keys().expect("keys")
        }

        async fn record(&self) -> v1::SpkiRotationRecord {
            let stored = self
                .daemon
                .host(|tx| Ok(crate::storage::read_meta(tx.sql(), "mesh.spki_rotation")))
                .await
                .expect("host")
                .expect("read")
                .expect("meta")
                .expect("record");
            v1::SpkiRotationRecord::decode(hex::decode(stored).expect("hex").as_slice())
                .expect("decode")
        }

        fn policy(&self) -> Arc<tls::RotationPolicy> {
            Arc::new(tls::RotationPolicy::new(
                self.daemon.environment_id(),
                self.keys().ed25519.verifying_key().to_bytes(),
            ))
        }
    }

    fn install(policy: &tls::RotationPolicy, record: &v1::SpkiRotationRecord) {
        policy
            .install(
                super::super::pairing::rotation_message(record).as_bytes(),
                &record.origin_ed25519_sig,
            )
            .expect("signed record");
    }

    fn real_now_ms() -> u64 {
        Utc::now().timestamp_millis() as u64
    }

    /// Connects over pinned TLS and returns the stream and the SPKI the listener presented.
    async fn connect(
        addr: std::net::SocketAddr,
        policy: Arc<tls::RotationPolicy>,
    ) -> Result<(tokio_rustls::client::TlsStream<TcpStream>, [u8; 32]), std::io::Error> {
        let config = tls::pinned_client_config(policy, &[tls::ALPN_H2]).expect("config");
        let name = rustls::pki_types::ServerName::try_from(TLS_SERVER_NAME).expect("name");
        let tcp = TcpStream::connect(addr).await?;
        let stream = TlsConnector::from(config).connect(name, tcp).await?;
        let cert = stream.get_ref().1.peer_certificates().expect("cert")[0].clone();
        let spki = tls::spki_sha256(&cert).expect("spki");
        Ok((stream, spki))
    }

    async fn call(sender: &mut hyper::client::conn::http2::SendRequest<Empty<Bytes>>) -> bool {
        let request = http::Request::post("http://akortd/akort.v1.Nope/Nope")
            .header("content-type", "application/grpc")
            .header("te", "trailers")
            .body(Empty::new())
            .expect("request");
        sender.send_request(request).await.is_ok()
    }

    #[tokio::test]
    async fn leaf_rotation_announce_switch_finalize_against_a_live_listener() {
        let dir = tempdir("rotate");
        let t0 = real_now_ms() - 3 * HOUR;
        let (nnb, fin) = (t0 + HOUR, t0 + 4 * HOUR);
        let clock = Arc::new(ManualClock::new(
            DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
        ));
        let host = Host::open(&dir, &clock);
        let a = host.keys().tls_leaf.spki_sha256;
        let genesis = host.record().await;
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(crate::mesh::transport::serve_tls_listener_with_shutdown(
            host.daemon.clone(),
            listener,
            std::future::pending(),
        ));

        let stale = host.policy();
        install(&stale, &genesis);
        let (early, served) = connect(addr, stale.clone()).await.expect("pre-rotation");
        assert_eq!(served, a);
        let (mut early, conn) =
            hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(early))
                .await
                .expect("h2");
        tokio::spawn(conn);
        assert!(call(&mut early).await);

        let phase = rotate_leaf(&host.daemon, nnb, fin).await.expect("announce");
        let LeafPhase::Announced { next_spki: b, .. } = phase else {
            panic!("announced: {phase:?}");
        };
        let announce = host.record().await;
        assert_eq!(announce.rotation_seq, genesis.rotation_seq + 1);
        assert_eq!(announce.current_spki, a.to_vec());
        assert_eq!(announce.next_spki.as_deref(), Some(b.as_slice()));
        assert_eq!(announce.current_not_after_ms, fin);
        assert_eq!(connect(addr, stale.clone()).await.expect("still A").1, a);
        let pinned = host.policy();
        install(&pinned, &announce);
        assert!(
            pinned.accepts(&b, real_now_ms()),
            "next accepted once announced"
        );

        host.at(nnb);
        assert!(matches!(
            advance_leaf_rotation(&host.daemon).await.expect("switch"),
            LeafPhase::Switched { .. }
        ));
        assert_eq!(host.record().await, announce, "Switch writes no record");
        assert_eq!(
            connect(addr, pinned.clone()).await.expect("B via next").1,
            b
        );
        assert!(
            connect(addr, stale.clone()).await.is_err(),
            "a pre-announce pin rejects B"
        );
        assert!(call(&mut early).await, "a pre-Switch connection survives");

        host.at(fin);
        assert_eq!(
            advance_leaf_rotation(&host.daemon).await.expect("finalize"),
            LeafPhase::Stable
        );
        let finalized = host.record().await;
        assert_eq!(finalized.rotation_seq, genesis.rotation_seq + 2);
        assert_eq!(finalized.current_spki, b.to_vec());
        assert_eq!(finalized.next_spki, None);
        assert_eq!(
            HostKeys::load_or_create(&dir).expect("file").leaf_phase(),
            LeafPhase::Stable
        );
        assert!(call(&mut early).await, "and survives Finalize");

        assert!(
            !pinned.accepts(&a, fin),
            "missed Finalize: A retires at current_not_after"
        );
        assert!(
            !pinned.accepts(&b, fin),
            "missed Finalize: must fetch seq+2"
        );
        install(&pinned, &finalized);
        assert!(pinned.accepts(&b, fin));
        assert_eq!(connect(addr, pinned).await.expect("final").1, b);
        host.daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_crash_after_each_rotation_phase_converges_on_reopen() {
        let dir = tempdir("rotate-crash");
        let t0 = real_now_ms();
        let (nnb, fin) = (t0 + HOUR, t0 + 2 * HOUR);
        let clock = Arc::new(ManualClock::new(
            DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
        ));
        let host = Host::open(&dir, &clock);
        let genesis = host.record().await;
        let keys = host.keys();
        let next = generate_leaf().expect("leaf");
        let b = next.spki_sha256;

        let announced = keys.with_leaves(
            clone_leaf(&keys.tls_leaf),
            Some(LeafRotation::Announced {
                next,
                next_not_before_ms: nnb,
                finalize_at_ms: fin,
            }),
        );
        write_private(&HostKeys::path(&dir), &announced.encode()).expect("file only");
        let host = host.reopen();
        let record = host.record().await;
        assert_eq!(
            record.rotation_seq,
            genesis.rotation_seq + 1,
            "boot resumes Announce"
        );
        assert_eq!(record.next_spki.as_deref(), Some(b.as_slice()));

        host.at(nnb);
        let current = host.keys();
        let LeafRotation::Announced { next, .. } = current.rotation.as_ref().expect("announced")
        else {
            panic!("announced");
        };
        let switched = current.with_leaves(
            clone_leaf(next),
            Some(LeafRotation::Switched {
                retired: clone_leaf(&current.tls_leaf),
                finalize_at_ms: fin,
            }),
        );
        write_private(&HostKeys::path(&dir), &switched.encode()).expect("file, no swap");
        let host = host.reopen();
        assert_eq!(host.keys().tls_leaf.spki_sha256, b, "reopen serves B");
        assert_eq!(host.record().await, record, "no record for Switch");

        host.at(fin);
        let keys = host.keys();
        let step = host
            .daemon
            .host(move |tx| record_step(tx, &keys, false))
            .await
            .expect("host")
            .expect("finalize record only");
        assert_eq!(step, FileStep::Finalize);
        let finalized = host.record().await;
        assert_eq!(finalized.rotation_seq, genesis.rotation_seq + 2);
        let host = host.reopen();
        assert_eq!(
            host.record().await,
            finalized,
            "reopen does not re-finalize"
        );
        assert_eq!(
            advance_leaf_rotation(&host.daemon).await.expect("drop A"),
            LeafPhase::Stable
        );
        assert_eq!(host.record().await, finalized);
        assert_eq!(
            HostKeys::load_or_create(&dir).expect("file").leaf_phase(),
            LeafPhase::Stable
        );
        host.daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn first_boot_and_a_lost_record_tx_converge_on_reopen() {
        let dir = tempdir("rotation");
        let clock = Arc::new(ManualClock::new(Utc::now()));
        let first = HostKeys::load_or_create(&dir).expect("key file written, boot tx never ran");
        let host = Host::open(&dir, &clock);
        let record = host.record().await;
        assert_eq!(
            record.rotation_seq, 1,
            "first boot publishes the initial record"
        );
        assert_eq!(record.current_spki, first.tls_leaf.spki_sha256.to_vec());
        let host = host.reopen();
        assert_eq!(
            host.record().await,
            record,
            "an unchanged leaf is not re-announced"
        );

        let replaced = first.with_leaves(generate_leaf().expect("leaf"), None);
        write_private(&HostKeys::path(&dir), &replaced.encode()).expect("new leaf, tx lost");
        let host = host.reopen();
        let converged = host.record().await;
        assert_eq!(converged.rotation_seq, 2, "strictly monotonic");
        assert_eq!(
            converged.current_spki,
            replaced.tls_leaf.spki_sha256.to_vec()
        );
        let policy = host.policy();
        install(&policy, &converged);
        assert!(policy.accepts(&replaced.tls_leaf.spki_sha256, real_now_ms()));
        assert!(!policy.accepts(&first.tls_leaf.spki_sha256, real_now_ms()));
        host.daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_restart_past_the_deadline_converges_forward_to_the_announced_leaf() {
        let dir = tempdir("rotate-late");
        let t0 = real_now_ms();
        let (nnb, fin) = (t0 + HOUR, t0 + 2 * HOUR);
        let clock = Arc::new(ManualClock::new(
            DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
        ));
        let host = Host::open(&dir, &clock);
        let a = host.keys().tls_leaf.spki_sha256;
        let LeafPhase::Announced { next_spki: b, .. } =
            rotate_leaf(&host.daemon, nnb, fin).await.expect("announce")
        else {
            panic!("announced");
        };
        let announce = host.record().await;
        host.at(fin + HOUR);
        let host = host.reopen();
        assert_eq!(
            host.keys().tls_leaf.spki_sha256,
            b,
            "boot serves B, not a renewed A"
        );
        assert_eq!(host.keys().leaf_phase(), LeafPhase::Stable);
        let finalized = host.record().await;
        assert_eq!(finalized.rotation_seq, announce.rotation_seq + 1);
        assert_eq!(finalized.current_spki, b.to_vec());
        assert_eq!(finalized.next_spki, None);
        assert_ne!(finalized.current_spki, a.to_vec());
        assert_eq!(
            HostKeys::load_or_create(&dir)
                .expect("file")
                .tls_leaf
                .spki_sha256,
            b
        );
        let host = host.reopen();
        assert_eq!(host.record().await, finalized, "convergence is idempotent");
        host.daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn a_restart_past_a_capped_signed_deadline_converges_forward() {
        let dir = tempdir("rotate-capped");
        let t0 = real_now_ms();
        let clock = Arc::new(ManualClock::new(
            DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
        ));
        let host = Host::open(&dir, &clock);
        let a = host.keys().tls_leaf.spki_sha256;
        let signed = host.record().await.current_not_after_ms;
        let (nnb, fin) = (signed - HOUR, signed + 2 * HOUR);
        let LeafPhase::Announced { next_spki: b, .. } =
            rotate_leaf(&host.daemon, nnb, fin).await.expect("announce")
        else {
            panic!("announced");
        };
        let announce = host.record().await;
        assert_eq!(
            announce.current_not_after_ms, signed,
            "signed deadline capped below the file's"
        );
        host.at(signed + HOUR);
        let host = host.reopen();
        assert_eq!(
            host.keys().tls_leaf.spki_sha256,
            b,
            "boot between the deadlines serves B, not a renewed A"
        );
        assert_eq!(host.keys().leaf_phase(), LeafPhase::Stable);
        let finalized = host.record().await;
        assert_eq!(finalized.rotation_seq, announce.rotation_seq + 1);
        assert_eq!(finalized.current_spki, b.to_vec());
        assert_ne!(finalized.current_spki, a.to_vec());
        host.daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The 60 s `GetHostPins` cache never outlives a rotation step: each step's record is served at once.
    #[tokio::test]
    async fn host_pins_follow_every_rotation_step_immediately() {
        let dir = tempdir("rotate-pins");
        let t0 = real_now_ms();
        let (nnb, fin) = (t0 + HOUR, t0 + 2 * HOUR);
        let clock = Arc::new(ManualClock::new(
            DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
        ));
        let host = Host::open(&dir, &clock);
        let pins = || async {
            let ctx =
                crate::mesh::ConnCtx::from_peer_transport(crate::daemon::PeerTransport::UnixSocket);
            super::super::pairing::get_host_pins(&host.daemon, &ctx, v1::GetHostPinsRequest {})
                .await
                .expect("pins")
                .pins
                .expect("pins")
        };
        let a = host.keys().tls_leaf.spki_sha256;
        let genesis = pins().await;
        assert_eq!(pins().await, genesis, "cached within the window");

        let LeafPhase::Announced { next_spki: b, .. } =
            rotate_leaf(&host.daemon, nnb, fin).await.expect("announce")
        else {
            panic!("announced");
        };
        let announced = pins().await;
        assert_eq!(announced.spki_rotation, Some(host.record().await));
        assert_eq!(
            announced
                .spki_rotation
                .as_ref()
                .expect("record")
                .next_spki
                .as_deref(),
            Some(b.as_slice()),
            "Announce is served immediately"
        );
        assert_eq!(announced.origin_direct_spki, a.to_vec());

        host.at(nnb);
        advance_leaf_rotation(&host.daemon).await.expect("switch");
        assert_eq!(
            pins().await.origin_direct_spki,
            b.to_vec(),
            "Switch is served immediately"
        );

        finalize_leaf_rotation(&host.daemon)
            .await
            .expect("finalize");
        let finalized = pins().await;
        let record = finalized.spki_rotation.expect("record");
        assert_eq!(record.current_spki, b.to_vec());
        assert_eq!(record.next_spki, None, "Finalize is served immediately");
        host.daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn rotation_rejects_overlap_and_bad_windows() {
        let dir = tempdir("rotate-bad");
        let t0 = real_now_ms();
        let clock = Arc::new(ManualClock::new(
            DateTime::from_timestamp_millis(t0 as i64).expect("t0"),
        ));
        let host = Host::open(&dir, &clock);
        assert!(rotate_leaf(&host.daemon, t0 - 1, t0 + HOUR).await.is_err());
        assert!(
            rotate_leaf(&host.daemon, t0 + HOUR, t0 + HOUR)
                .await
                .is_err()
        );
        assert!(
            finalize_leaf_rotation(&host.daemon).await.is_err(),
            "nothing switched"
        );
        rotate_leaf(&host.daemon, t0 + HOUR, t0 + 2 * HOUR)
            .await
            .expect("first");
        assert!(
            rotate_leaf(&host.daemon, t0 + HOUR, t0 + 2 * HOUR)
                .await
                .is_err()
        );
        let announce = host.record().await;
        assert!(
            finalize_leaf_rotation(&host.daemon).await.is_err(),
            "announced, not switched"
        );
        host.at(t0 + HOUR);
        advance_leaf_rotation(&host.daemon).await.expect("switch");
        let served = host.keys().tls_leaf.spki_sha256;
        assert_eq!(
            finalize_leaf_rotation(&host.daemon)
                .await
                .expect("early finalize"),
            LeafPhase::Stable
        );
        let finalized = host.record().await;
        assert_eq!(finalized.rotation_seq, announce.rotation_seq + 1);
        assert_eq!(finalized.current_spki, served.to_vec());
        assert_eq!(finalized.next_spki, None);
        host.daemon.shutdown();
        let _ = std::fs::remove_dir_all(dir);
    }
}
