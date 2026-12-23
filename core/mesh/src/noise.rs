//! S1 Noise IK stream (lane T1). Handshake payloads must be empty; no XX fallback.
//!
//! Wire format: every message, handshake or transport, is a 2-byte big-endian length followed by
//! that many bytes of Noise message. Transport frames carry 1..=[`MAX_PLAINTEXT`] plaintext bytes.

use std::io;
use std::pin::Pin;
use std::task::{Context, Poll, ready};

use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};
use zeroize::Zeroizing;

/// The one suite every Noise path uses (daemon↔daemon and Mode 2). Its name is mixed into the
/// handshake hash, so a peer on any other suite fails the first handshake message.
pub const NOISE_PARAMS: &str = "Noise_IK_25519_AESGCM_BLAKE2s";

const LEN_PREFIX: usize = 2;
const TAG_LEN: usize = 16;
const DH_LEN: usize = 32;
/// Largest Noise message (ciphertext including tag) a frame may carry.
pub const MAX_FRAME: usize = 65_535;
/// Largest plaintext carried by one transport frame.
pub const MAX_PLAINTEXT: usize = MAX_FRAME - TAG_LEN;
const IK_MSG1_LEN: usize = DH_LEN + (DH_LEN + TAG_LEN) + TAG_LEN;
const IK_MSG2_LEN: usize = DH_LEN + TAG_LEN;

#[derive(Debug, thiserror::Error)]
pub enum NoiseError {
    #[error("noise transport i/o: {0}")]
    Io(#[from] io::Error),
    #[error("noise protocol: {0}")]
    Protocol(#[from] snow::Error),
    #[error("local static public key does not match its private key")]
    KeyMismatch,
    #[error("handshake message {index} has length {actual}, expected {expected}")]
    HandshakeLength {
        index: u8,
        expected: usize,
        actual: usize,
    },
    #[error("handshake payload must be empty")]
    HandshakePayload,
    #[error("transport frame length {0} outside {min}..={MAX_FRAME}", min = TAG_LEN + 1)]
    FrameLength(usize),
    #[error("transport frame failed authentication")]
    Decrypt,
    #[error("noise stream is closed after an earlier failure")]
    Poisoned,
}

impl From<NoiseError> for io::Error {
    fn from(err: NoiseError) -> Self {
        match err {
            NoiseError::Io(err) => err,
            other => io::Error::new(io::ErrorKind::InvalidData, other),
        }
    }
}

pub struct StaticKeypair {
    pub private: Zeroizing<[u8; 32]>,
    pub public: [u8; 32],
}

impl StaticKeypair {
    pub fn generate() -> Result<Self, NoiseError> {
        let generated = snow::Builder::new(params()?).generate_keypair()?;
        let private = Zeroizing::new(generated.private);
        let mut key = Zeroizing::new([0u8; 32]);
        key.copy_from_slice(&private);
        Ok(Self::from_private(key))
    }

    pub fn from_private(private: Zeroizing<[u8; 32]>) -> Self {
        let public = derive_public(&private);
        Self { private, public }
    }
}

fn derive_public(private: &[u8; 32]) -> [u8; 32] {
    let secret = x25519_dalek::StaticSecret::from(*private);
    x25519_dalek::PublicKey::from(&secret).to_bytes()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HandshakeHash(pub [u8; 32]);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NoiseSession {
    pub remote_static: [u8; 32],
    pub handshake_hash: HandshakeHash,
}

/// Post-handshake AEAD stream. Writes are coalesced into frames up to [`MAX_PLAINTEXT`] and sealed
/// on flush; all buffers are allocated once per session.
pub struct NoiseStream<S> {
    inner: S,
    transport: snow::TransportState,
    rbuf: Box<[u8]>,
    rstart: usize,
    rend: usize,
    plain: Box<[u8]>,
    plain_pos: usize,
    plain_len: usize,
    staged: Box<[u8]>,
    staged_len: usize,
    wbuf: Box<[u8]>,
    wpos: usize,
    wlen: usize,
    poisoned: bool,
}

impl<S> NoiseStream<S> {
    pub fn get_ref(&self) -> &S {
        &self.inner
    }

    fn new(inner: S, transport: snow::TransportState) -> Self {
        Self {
            inner,
            transport,
            rbuf: vec![0; LEN_PREFIX + MAX_FRAME].into_boxed_slice(),
            rstart: 0,
            rend: 0,
            // ring opens in place only when the buffer holds the whole ciphertext; a shorter one
            // makes it allocate and copy every frame.
            plain: vec![0; MAX_FRAME].into_boxed_slice(),
            plain_pos: 0,
            plain_len: 0,
            staged: vec![0; MAX_PLAINTEXT].into_boxed_slice(),
            staged_len: 0,
            wbuf: vec![0; LEN_PREFIX + MAX_FRAME].into_boxed_slice(),
            wpos: 0,
            wlen: 0,
            poisoned: false,
        }
    }

    fn fail(&mut self, err: NoiseError) -> io::Error {
        self.poisoned = true;
        err.into()
    }

    /// Returns the ciphertext length of the buffered frame once its header is available.
    fn buffered_frame_len(&self) -> Result<Option<usize>, NoiseError> {
        if self.rend - self.rstart < LEN_PREFIX {
            return Ok(None);
        }
        let len = usize::from(u16::from_be_bytes([
            self.rbuf[self.rstart],
            self.rbuf[self.rstart + 1],
        ]));
        if len <= TAG_LEN {
            return Err(NoiseError::FrameLength(len));
        }
        Ok(Some(len))
    }

    fn seal_staged(&mut self) -> Result<(), NoiseError> {
        debug_assert_eq!(self.wpos, self.wlen);
        let n = self.transport.write_message(
            &self.staged[..self.staged_len],
            &mut self.wbuf[LEN_PREFIX..],
        )?;
        let header = u16::try_from(n).map_err(|_| NoiseError::FrameLength(n))?;
        self.wbuf[..LEN_PREFIX].copy_from_slice(&header.to_be_bytes());
        self.wpos = 0;
        self.wlen = LEN_PREFIX + n;
        self.staged_len = 0;
        Ok(())
    }
}

impl<S: AsyncWrite + Unpin> NoiseStream<S> {
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.wpos < self.wlen {
            let n =
                ready!(Pin::new(&mut self.inner).poll_write(cx, &self.wbuf[self.wpos..self.wlen]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.wpos += n;
        }
        Poll::Ready(Ok(()))
    }

    fn poll_seal_and_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        ready!(self.poll_drain(cx))?;
        if self.staged_len > 0 {
            if let Err(err) = self.seal_staged() {
                return Poll::Ready(Err(self.fail(err)));
            }
            ready!(self.poll_drain(cx))?;
        }
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for NoiseStream<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.poisoned {
            return Poll::Ready(Err(NoiseError::Poisoned.into()));
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        while this.plain_pos == this.plain_len {
            let frame_len = match this.buffered_frame_len() {
                Ok(len) => len,
                Err(err) => return Poll::Ready(Err(this.fail(err))),
            };
            let needed = frame_len.map_or(LEN_PREFIX, |len| LEN_PREFIX + len);
            if this.rend - this.rstart >= needed {
                let ct = &this.rbuf[this.rstart + LEN_PREFIX..this.rstart + needed];
                let n = match this.transport.read_message(ct, &mut this.plain) {
                    Ok(n) => n,
                    Err(snow::Error::Decrypt) => {
                        return Poll::Ready(Err(this.fail(NoiseError::Decrypt)));
                    }
                    Err(err) => return Poll::Ready(Err(this.fail(err.into()))),
                };
                this.rstart += needed;
                if this.rstart == this.rend {
                    this.rstart = 0;
                    this.rend = 0;
                }
                this.plain_pos = 0;
                this.plain_len = n;
                continue;
            }
            if this.rstart + needed > this.rbuf.len() {
                this.rbuf.copy_within(this.rstart..this.rend, 0);
                this.rend -= this.rstart;
                this.rstart = 0;
            }
            let mut dst = ReadBuf::new(&mut this.rbuf[this.rend..]);
            ready!(Pin::new(&mut this.inner).poll_read(cx, &mut dst))?;
            let got = dst.filled().len();
            if got == 0 {
                if this.rend == this.rstart {
                    return Poll::Ready(Ok(()));
                }
                this.poisoned = true;
                return Poll::Ready(Err(io::ErrorKind::UnexpectedEof.into()));
            }
            this.rend += got;
        }
        let n = buf.remaining().min(this.plain_len - this.plain_pos);
        buf.put_slice(&this.plain[this.plain_pos..this.plain_pos + n]);
        this.plain_pos += n;
        Poll::Ready(Ok(()))
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for NoiseStream<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let this = self.get_mut();
        if this.poisoned {
            return Poll::Ready(Err(NoiseError::Poisoned.into()));
        }
        if buf.is_empty() {
            return Poll::Ready(Ok(0));
        }
        if this.staged_len == MAX_PLAINTEXT {
            ready!(this.poll_seal_and_drain(cx))?;
        }
        let n = buf.len().min(MAX_PLAINTEXT - this.staged_len);
        this.staged[this.staged_len..this.staged_len + n].copy_from_slice(&buf[..n]);
        this.staged_len += n;
        Poll::Ready(Ok(n))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.poisoned {
            return Poll::Ready(Err(NoiseError::Poisoned.into()));
        }
        ready!(this.poll_seal_and_drain(cx))?;
        Pin::new(&mut this.inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if !this.poisoned {
            ready!(this.poll_seal_and_drain(cx))?;
        }
        Pin::new(&mut this.inner).poll_shutdown(cx)
    }
}

fn params() -> Result<snow::params::NoiseParams, NoiseError> {
    Ok(NOISE_PARAMS.parse()?)
}

fn check_local(local: &StaticKeypair) -> Result<(), NoiseError> {
    if derive_public(&local.private) == local.public {
        Ok(())
    } else {
        Err(NoiseError::KeyMismatch)
    }
}

async fn write_handshake<S: AsyncWrite + Unpin>(io: &mut S, msg: &[u8]) -> Result<(), NoiseError> {
    let mut frame = [0u8; LEN_PREFIX + IK_MSG1_LEN];
    let len = u16::try_from(msg.len()).map_err(|_| NoiseError::FrameLength(msg.len()))?;
    frame[..LEN_PREFIX].copy_from_slice(&len.to_be_bytes());
    frame[LEN_PREFIX..LEN_PREFIX + msg.len()].copy_from_slice(msg);
    io.write_all(&frame[..LEN_PREFIX + msg.len()]).await?;
    io.flush().await?;
    Ok(())
}

async fn read_handshake<S: AsyncRead + Unpin>(
    io: &mut S,
    index: u8,
    out: &mut [u8],
) -> Result<(), NoiseError> {
    let mut header = [0u8; LEN_PREFIX];
    io.read_exact(&mut header).await?;
    let actual = usize::from(u16::from_be_bytes(header));
    if actual != out.len() {
        return Err(NoiseError::HandshakeLength {
            index,
            expected: out.len(),
            actual,
        });
    }
    io.read_exact(out).await?;
    Ok(())
}

fn finish<S>(
    io: S,
    hs: snow::HandshakeState,
) -> Result<(NoiseStream<S>, NoiseSession), NoiseError> {
    let mut remote_static = [0u8; 32];
    remote_static.copy_from_slice(
        hs.get_remote_static()
            .ok_or(NoiseError::Protocol(snow::Error::Input))?,
    );
    let mut hash = [0u8; 32];
    hash.copy_from_slice(hs.get_handshake_hash());
    let session = NoiseSession {
        remote_static,
        handshake_hash: HandshakeHash(hash),
    };
    Ok((NoiseStream::new(io, hs.into_transport_mode()?), session))
}

pub async fn initiate<S: AsyncRead + AsyncWrite + Unpin>(
    mut io: S,
    local: &StaticKeypair,
    remote_static: &[u8; 32],
) -> Result<(NoiseStream<S>, NoiseSession), NoiseError> {
    check_local(local)?;
    let mut hs = snow::Builder::new(params()?)
        .local_private_key(&local.private[..])?
        .remote_public_key(remote_static)?
        .build_initiator()?;
    let mut msg1 = [0u8; IK_MSG1_LEN];
    let n = hs.write_message(&[], &mut msg1)?;
    write_handshake(&mut io, &msg1[..n]).await?;

    let mut msg2 = [0u8; IK_MSG2_LEN];
    read_handshake(&mut io, 2, &mut msg2).await?;
    let mut payload = [0u8; IK_MSG2_LEN];
    if hs.read_message(&msg2, &mut payload)? != 0 {
        return Err(NoiseError::HandshakePayload);
    }
    finish(io, hs)
}

pub async fn respond<S: AsyncRead + AsyncWrite + Unpin>(
    io: S,
    local: &StaticKeypair,
) -> Result<(NoiseStream<S>, NoiseSession), NoiseError> {
    respond_checked(io, local, |_| Ok::<(), std::convert::Infallible>(()))
        .await
        .map_err(|err| match err {
            RespondError::Noise(err) => err,
            RespondError::Refused(never) => match never {},
        })
}

#[derive(Debug, thiserror::Error)]
pub enum RespondError<E> {
    #[error(transparent)]
    Noise(#[from] NoiseError),
    /// `admit` refused the initiator's static; no msg2 was written.
    #[error("initiator static refused before msg2")]
    Refused(E),
}

/// Like [`respond`], but runs `admit` on the authenticated initiator static after msg1 and before
/// msg2; a refusal writes nothing, so the initiator never completes the handshake.
pub async fn respond_checked<S, E>(
    mut io: S,
    local: &StaticKeypair,
    admit: impl FnOnce(&[u8; 32]) -> Result<(), E>,
) -> Result<(NoiseStream<S>, NoiseSession), RespondError<E>>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    check_local(local)?;
    let mut hs = snow::Builder::new(params()?)
        .local_private_key(&local.private[..])
        .map_err(NoiseError::from)?
        .build_responder()
        .map_err(NoiseError::from)?;
    let mut msg1 = [0u8; IK_MSG1_LEN];
    read_handshake(&mut io, 1, &mut msg1).await?;
    let mut payload = [0u8; IK_MSG1_LEN];
    if hs
        .read_message(&msg1, &mut payload)
        .map_err(NoiseError::from)?
        != 0
    {
        return Err(NoiseError::HandshakePayload.into());
    }
    let initiator: [u8; 32] = hs
        .get_remote_static()
        .and_then(|key| key.try_into().ok())
        .ok_or(NoiseError::Protocol(snow::Error::Input))?;
    admit(&initiator).map_err(RespondError::Refused)?;

    let mut msg2 = [0u8; IK_MSG2_LEN];
    let n = hs.write_message(&[], &mut msg2).map_err(NoiseError::from)?;
    write_handshake(&mut io, &msg2[..n]).await?;
    Ok(finish(io, hs)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{DuplexStream, duplex};

    fn keys() -> (StaticKeypair, StaticKeypair) {
        (
            StaticKeypair::generate().unwrap(),
            StaticKeypair::generate().unwrap(),
        )
    }

    async fn pair(
        i: &StaticKeypair,
        r: &StaticKeypair,
    ) -> (
        (NoiseStream<DuplexStream>, NoiseSession),
        (NoiseStream<DuplexStream>, NoiseSession),
    ) {
        let (a, b) = duplex(1 << 20);
        let (ini, res) = tokio::join!(initiate(a, i, &r.public), respond(b, r));
        (ini.unwrap(), res.unwrap())
    }

    #[test]
    fn noise_handshake_lengths_match_ik_with_empty_payloads() {
        assert_eq!(IK_MSG1_LEN, 96);
        assert_eq!(IK_MSG2_LEN, 48);
    }

    #[tokio::test]
    async fn noise_handshake_authenticates_both_statics_and_agrees_on_hash() {
        let (i, r) = keys();
        let ((_, si), (_, sr)) = pair(&i, &r).await;
        assert_eq!(si.remote_static, r.public);
        assert_eq!(sr.remote_static, i.public);
        assert_eq!(si.handshake_hash, sr.handshake_hash);

        let ((_, again), _) = pair(&i, &r).await;
        assert_ne!(again.handshake_hash, si.handshake_hash);
    }

    #[tokio::test]
    async fn noise_round_trip_small_large_and_both_directions() {
        let (i, r) = keys();
        let ((mut a, _), (mut b, _)) = pair(&i, &r).await;
        let big: Vec<u8> = (0..(3 * MAX_PLAINTEXT + 777))
            .map(|n| (n % 251) as u8)
            .collect();

        let writer = async {
            a.write_all(b"hello").await.unwrap();
            a.write_all(&big).await.unwrap();
            a.flush().await.unwrap();
            let mut reply = [0u8; 4];
            a.read_exact(&mut reply).await.unwrap();
            assert_eq!(&reply, b"pong");
            a.shutdown().await.unwrap();
        };
        let reader = async {
            let mut got = vec![0u8; 5 + big.len()];
            b.read_exact(&mut got).await.unwrap();
            assert_eq!(&got[..5], b"hello");
            assert_eq!(&got[5..], &big[..]);
            b.write_all(b"pong").await.unwrap();
            b.flush().await.unwrap();
            let mut rest = Vec::new();
            assert_eq!(b.read_to_end(&mut rest).await.unwrap(), 0);
        };
        tokio::join!(writer, reader);
    }

    #[tokio::test]
    async fn noise_frames_never_exceed_max_and_coalesce_small_writes() {
        let (i, r) = keys();
        let (a, mut raw) = duplex(1 << 22);
        let ini = async { initiate(a, &i, &r.public).await.unwrap() };
        let res = async {
            let (b, _) = respond(&mut raw, &r).await.unwrap();
            drop(b);
        };
        let ((mut a, _), ()) = tokio::join!(ini, res);
        for _ in 0..100 {
            a.write_all(b"x").await.unwrap();
        }
        a.write_all(&vec![7u8; MAX_PLAINTEXT + 1]).await.unwrap();
        a.shutdown().await.unwrap();
        drop(a);

        let mut wire = Vec::new();
        raw.read_to_end(&mut wire).await.unwrap();
        let mut lens = Vec::new();
        let mut at = 0;
        while at < wire.len() {
            let len = usize::from(u16::from_be_bytes([wire[at], wire[at + 1]]));
            assert!(len <= MAX_FRAME);
            lens.push(len);
            at += LEN_PREFIX + len;
        }
        assert_eq!(at, wire.len());
        assert_eq!(lens, vec![MAX_FRAME, 100 + TAG_LEN + 1]);
    }

    #[tokio::test]
    async fn noise_tampered_frame_is_rejected_and_poisons_stream() {
        let (i, r) = keys();
        let (a, mut mitm_a) = duplex(1 << 16);
        let (mut mitm_b, b) = duplex(1 << 16);
        let ini = async { initiate(a, &i, &r.public).await.unwrap() };
        let res = async { respond(b, &r).await.unwrap() };
        let relay = async {
            let mut m1 = [0u8; LEN_PREFIX + IK_MSG1_LEN];
            mitm_a.read_exact(&mut m1).await.unwrap();
            mitm_b.write_all(&m1).await.unwrap();
            let mut m2 = [0u8; LEN_PREFIX + IK_MSG2_LEN];
            mitm_b.read_exact(&mut m2).await.unwrap();
            mitm_a.write_all(&m2).await.unwrap();
        };
        let ((mut a, _), (mut b, _), ()) = tokio::join!(ini, res, relay);

        a.write_all(b"secret").await.unwrap();
        a.flush().await.unwrap();
        let mut frame = [0u8; LEN_PREFIX + 6 + TAG_LEN];
        mitm_a.read_exact(&mut frame).await.unwrap();
        frame[LEN_PREFIX] ^= 1;
        mitm_b.write_all(&frame).await.unwrap();

        let mut out = [0u8; 6];
        let err = b.read_exact(&mut out).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        assert!(matches!(
            err.get_ref().and_then(|e| e.downcast_ref()),
            Some(NoiseError::Decrypt)
        ));
        let again = b.read(&mut out).await.unwrap_err();
        assert!(matches!(
            again.get_ref().and_then(|e| e.downcast_ref()),
            Some(NoiseError::Poisoned)
        ));
    }

    #[tokio::test]
    async fn noise_wrong_remote_static_is_rejected_by_responder() {
        let (i, r) = keys();
        let impostor = StaticKeypair::generate().unwrap();
        let (a, b) = duplex(1 << 16);
        let (ini, res) = tokio::join!(initiate(a, &i, &r.public), respond(b, &impostor));
        assert!(matches!(
            res,
            Err(NoiseError::Protocol(snow::Error::Decrypt))
        ));
        assert!(ini.is_err());
    }

    /// An initiator or responder on another suite (e.g. ChaChaPoly) never completes a handshake.
    #[tokio::test]
    async fn noise_another_cipher_suite_fails_the_handshake_both_ways() {
        const OTHER: &str = "Noise_IK_25519_ChaChaPoly_BLAKE2s";
        assert_ne!(OTHER, NOISE_PARAMS);
        let (i, r) = keys();

        let mut downgraded = snow::Builder::new(OTHER.parse().unwrap())
            .local_private_key(&i.private[..])
            .unwrap()
            .remote_public_key(&r.public)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut msg1 = [0u8; IK_MSG1_LEN];
        let n = downgraded.write_message(&[], &mut msg1).unwrap();
        let (mut a, b) = duplex(1 << 16);
        write_handshake(&mut a, &msg1[..n]).await.unwrap();
        assert!(matches!(
            respond(b, &r).await,
            Err(NoiseError::Protocol(snow::Error::Decrypt))
        ));

        let (a, mut b) = duplex(1 << 16);
        let ini = async { initiate(a, &i, &r.public).await };
        let res = async {
            let mut downgraded = snow::Builder::new(OTHER.parse().unwrap())
                .local_private_key(&r.private[..])
                .unwrap()
                .build_responder()
                .unwrap();
            let mut msg1 = [0u8; IK_MSG1_LEN];
            read_handshake(&mut b, 1, &mut msg1).await.unwrap();
            let read = downgraded.read_message(&msg1, &mut [0u8; IK_MSG1_LEN]);
            drop(b);
            read
        };
        let (ini, res) = tokio::join!(ini, res);
        assert!(matches!(res, Err(snow::Error::Decrypt)));
        assert!(ini.is_err());
    }

    #[tokio::test]
    async fn respond_checked_refusal_writes_no_msg2_and_the_initiator_fails() {
        let (i, r) = keys();
        let (a, b) = duplex(1 << 16);
        let seen = std::sync::Mutex::new(None);
        let res = async {
            let refused = respond_checked(b, &r, |initiator| {
                *seen.lock().unwrap() = Some(*initiator);
                Err("not pinned")
            })
            .await;
            assert!(matches!(refused, Err(RespondError::Refused("not pinned"))));
        };
        let (ini, ()) = tokio::join!(initiate(a, &i, &r.public), res);
        assert_eq!(
            *seen.lock().unwrap(),
            Some(i.public),
            "admit sees the authenticated static"
        );
        match ini {
            Err(NoiseError::Io(err)) => assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof),
            other => panic!(
                "the initiator must see no msg2: {:?}",
                other.map(|(_, s)| s)
            ),
        }
    }

    #[tokio::test]
    async fn respond_checked_admission_completes_the_handshake() {
        let (i, r) = keys();
        let (a, b) = duplex(1 << 16);
        let (ini, res) = tokio::join!(
            initiate(a, &i, &r.public),
            respond_checked(b, &r, |initiator| {
                (*initiator == i.public).then_some(()).ok_or("unexpected")
            }),
        );
        let ((mut a, si), (mut b, sr)) = (ini.unwrap(), res.unwrap());
        assert_eq!(sr.remote_static, i.public);
        assert_eq!(si.handshake_hash, sr.handshake_hash);
        a.write_all(b"ping").await.unwrap();
        a.flush().await.unwrap();
        let mut got = [0u8; 4];
        b.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"ping");
    }

    #[tokio::test]
    async fn noise_mismatched_local_keypair_is_refused() {
        let (i, r) = keys();
        let bad = StaticKeypair {
            private: i.private.clone(),
            public: r.public,
        };
        let (a, _b) = duplex(1 << 16);
        assert!(matches!(
            initiate(a, &bad, &r.public).await,
            Err(NoiseError::KeyMismatch)
        ));
        let (_a, b) = duplex(1 << 16);
        assert!(matches!(
            respond(b, &bad).await,
            Err(NoiseError::KeyMismatch)
        ));
    }

    #[tokio::test]
    async fn noise_handshake_payload_or_length_change_is_rejected() {
        let (i, r) = keys();
        let mut hs = snow::Builder::new(params().unwrap())
            .local_private_key(&i.private[..])
            .unwrap()
            .remote_public_key(&r.public)
            .unwrap()
            .build_initiator()
            .unwrap();
        let mut msg = [0u8; 256];
        let n = hs.write_message(b"0-rtt command", &mut msg).unwrap();
        let (mut a, b) = duplex(1 << 16);
        a.write_all(&u16::try_from(n).unwrap().to_be_bytes())
            .await
            .unwrap();
        a.write_all(&msg[..n]).await.unwrap();
        assert!(matches!(
            respond(b, &r).await,
            Err(NoiseError::HandshakeLength {
                index: 1,
                expected: IK_MSG1_LEN,
                ..
            })
        ));
    }

    #[tokio::test]
    async fn noise_framing_limits_reject_short_frames_and_truncation() {
        let mut stream = loopback_with_raw(vec![0u8, 0]).await;
        let err = stream.read(&mut [0u8; 8]).await.unwrap_err();
        assert!(matches!(
            err.get_ref().and_then(|e| e.downcast_ref()),
            Some(NoiseError::FrameLength(0))
        ));

        let mut stream = loopback_with_raw(vec![0u8, TAG_LEN as u8]).await;
        let err = stream.read(&mut [0u8; 8]).await.unwrap_err();
        assert!(matches!(
            err.get_ref().and_then(|e| e.downcast_ref()),
            Some(NoiseError::FrameLength(TAG_LEN))
        ));

        let mut stream = loopback_with_raw(vec![0u8, 40, 1, 2, 3]).await;
        let err = stream.read(&mut [0u8; 8]).await.unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);

        let mut stream = loopback_with_raw(Vec::new()).await;
        assert_eq!(stream.read(&mut [0u8; 8]).await.unwrap(), 0);
    }

    async fn loopback_with_raw(wire: Vec<u8>) -> NoiseStream<DuplexStream> {
        let (i, r) = keys();
        let (a, b) = duplex(1 << 16);
        let ini = async { initiate(a, &i, &r.public).await.unwrap().0 };
        let res = async { respond(b, &r).await.unwrap().0 };
        let (initiator, mut responder) = tokio::join!(ini, res);
        responder.inner.write_all(&wire).await.unwrap();
        responder.inner.shutdown().await.unwrap();
        drop(responder);
        initiator
    }
}
