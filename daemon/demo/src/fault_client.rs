use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use akort_client_core::client::grpc_path;
use akort_client_core::{
    AkortClient, ArtifactStream, ClientError, Inbound, PairingInput, RemoteRoute, Rpc,
    for_each_extended_unary_rpc, for_each_unary_rpc, v1,
};
use futures_util::stream::unfold;
use parking_lot::Mutex;
use tokio::sync::{oneshot, watch};
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

/// A client whose connection fails on demand. RPCs are named like the methods of [`AkortClient`]; any other name panics.
pub struct FaultClient {
    inner: Arc<dyn AkortClient>,
    calls: Mutex<BTreeMap<&'static str, usize>>,
    lost: Mutex<BTreeSet<&'static str>>,
    paused: Mutex<BTreeMap<&'static str, Gate>>,
    cuts: watch::Sender<u64>,
}

struct Gate {
    arrived: oneshot::Sender<()>,
    released: oneshot::Receiver<()>,
}

/// A reply that the client holds back. Dropping this releases it too.
pub struct PausedReply {
    arrived: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl PausedReply {
    /// Returns when the host has answered, so that later changes are missing in the reply.
    pub async fn arrived(&mut self) {
        let arrived = (&mut self.arrived).await;
        arrived.expect("the paused call still runs");
    }

    pub fn release(self) {
        let released = self.release.send(());
        released.expect("the paused call still runs");
    }
}

impl FaultClient {
    pub fn wrap(inner: Arc<dyn AkortClient>) -> Arc<Self> {
        Arc::new(Self {
            inner,
            calls: Mutex::default(),
            lost: Mutex::default(),
            paused: Mutex::default(),
            cuts: watch::Sender::new(0),
        })
    }

    /// How often `rpc` was called.
    #[track_caller]
    pub fn calls(&self, rpc: &'static str) -> usize {
        check_name(rpc);
        self.calls.lock().get(rpc).copied().unwrap_or(0)
    }

    /// The host carries out the next call of `rpc`, but its reply is lost.
    #[track_caller]
    pub fn lose_next_reply(&self, rpc: &'static str) {
        check_name(rpc);
        self.lost.lock().insert(rpc);
    }

    /// Holds back the reply to the next call of `rpc`.
    #[track_caller]
    pub fn pause_next_reply(&self, rpc: &'static str) -> PausedReply {
        check_name(rpc);
        let (arrived_tx, arrived) = oneshot::channel();
        let (release, released) = oneshot::channel();
        let gate = Gate {
            arrived: arrived_tx,
            released,
        };
        self.paused.lock().insert(rpc, gate);
        PausedReply { arrived, release }
    }

    /// Ends every open event stream the way a dropped connection does; a new one works.
    #[track_caller]
    pub fn cut_streams(&self) {
        assert!(self.cuts.receiver_count() > 0, "no event stream is open");
        self.cuts.send_modify(|cuts| *cuts += 1);
    }

    fn unary<T: Send + 'static>(&self, rpc: &'static str, reply: Rpc<T>) -> Rpc<T> {
        *self.calls.lock().entry(rpc).or_default() += 1;
        let lost = self.lost.lock().remove(rpc);
        let gate = self.paused.lock().remove(rpc);
        Box::pin(async move {
            let reply = reply.await;
            if let Some(Gate { arrived, released }) = gate {
                // Both fail only when the test dropped its `PausedReply`, which releases the reply.
                let _ = arrived.send(());
                let _ = released.await;
            }
            match reply {
                Ok(_) if lost => Err(connection_lost()),
                reply => reply,
            }
        })
    }
}

#[track_caller]
fn check_name(rpc: &str) {
    assert!(grpc_path(rpc).is_some(), "{rpc} is not a unary RPC");
}

fn connection_lost() -> ClientError {
    ClientError::Transport("connection lost".to_owned())
}

fn until_cut(stream: Inbound, cuts: watch::Receiver<u64>) -> Inbound {
    Box::pin(unfold(Some((stream, cuts)), |open| async move {
        let (mut stream, mut cuts) = open?;
        tokio::select! {
            biased;
            Ok(()) = cuts.changed() => Some((Err(connection_lost()), None)),
            frame = stream.next() => frame.map(|frame| (frame, Some((stream, cuts)))),
        }
    }))
}

macro_rules! extended_methods {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.unary(stringify!($method), self.inner.$method(request))
            }
        )*)*
    };
}

macro_rules! impl_fault_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        // A method with a default body that is missing here would bypass the wrapped client.
        #[deny(clippy::missing_trait_methods)]
        impl AkortClient for FaultClient {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.unary(stringify!($method), self.inner.$method(request))
                }
            )*)*

            for_each_extended_unary_rpc!(extended_methods);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let (opening, cuts) = (self.inner.sync_events(outbound), self.cuts.subscribe());
                Box::pin(async move { Ok(until_cut(opening.await?, cuts)) })
            }

            fn fetch_artifact(&self, request: v1::FetchArtifactRequest) -> Rpc<ArtifactStream> {
                self.inner.fetch_artifact(request)
            }

            fn create_pairing_offer(
                &self,
                request: v1::CreatePairingOfferRequest,
            ) -> Rpc<v1::CreatePairingOfferResponse> {
                self.inner.create_pairing_offer(request)
            }

            fn pair_with_offer(&self, offer: PairingInput) -> Rpc<v1::PairingResult> {
                self.inner.pair_with_offer(offer)
            }

            fn get_host_pins(&self, request: v1::GetHostPinsRequest) -> Rpc<v1::GetHostPinsResponse> {
                self.inner.get_host_pins(request)
            }

            fn forward_signed_command(&self, envelope: v1::ForwardedCommandEnvelope) -> Rpc<v1::Receipt> {
                self.inner.forward_signed_command(envelope)
            }

            fn issue_read_challenge(
                &self,
                request: v1::IssueReadChallengeRequest,
            ) -> Rpc<v1::IssueReadChallengeResponse> {
                self.inner.issue_read_challenge(request)
            }

            fn set_remote_route(&self, route: RemoteRoute) -> Rpc<()> {
                self.inner.set_remote_route(route)
            }

            fn shutdown(&self) {
                self.inner.shutdown();
            }
        }
    };
}
for_each_unary_rpc!(impl_fault_client);
