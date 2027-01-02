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
    failing: Mutex<BTreeSet<&'static str>>,
    paused: Mutex<BTreeMap<&'static str, Gate>>,
    held: Mutex<BTreeMap<&'static str, Gate>>,
    cuts: watch::Sender<u64>,
    is_holding: watch::Sender<bool>,
}

struct Gate {
    arrived: oneshot::Sender<()>,
    released: oneshot::Receiver<()>,
}

impl Gate {
    #[track_caller]
    fn put(gates: &Mutex<BTreeMap<&'static str, Self>>, rpc: &'static str) -> PausedReply {
        check_name(rpc);
        let (arrived, on_arrival) = oneshot::channel();
        let (release, released) = oneshot::channel();
        gates.lock().insert(rpc, Self { arrived, released });
        PausedReply {
            arrived: on_arrival,
            release,
        }
    }

    /// Both fail only when the test dropped its `PausedReply`, which releases the call.
    async fn pass(self) {
        let _ = self.arrived.send(());
        let _ = self.released.await;
    }
}

/// A call or a reply that the client holds back. Dropping this releases it too.
pub struct PausedReply {
    arrived: oneshot::Receiver<()>,
    release: oneshot::Sender<()>,
}

impl PausedReply {
    /// Returns when the call has come to where it is held; a reply then lacks later changes.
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
            failing: Mutex::default(),
            paused: Mutex::default(),
            held: Mutex::default(),
            cuts: watch::Sender::new(0),
            is_holding: watch::Sender::new(false),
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

    /// The next call of `rpc` fails like a lost connection, and the host never sees it.
    #[track_caller]
    pub fn fail_next_call(&self, rpc: &'static str) {
        check_name(rpc);
        self.failing.lock().insert(rpc);
    }

    /// Holds back the reply to the next call of `rpc`.
    #[track_caller]
    pub fn pause_next_reply(&self, rpc: &'static str) -> PausedReply {
        Gate::put(&self.paused, rpc)
    }

    /// Holds back the next call of `rpc` before the host sees it.
    #[track_caller]
    pub fn hold_next_call(&self, rpc: &'static str) -> PausedReply {
        Gate::put(&self.held, rpc)
    }

    /// Holds back everything the host says on event streams, also on those opened later, until [`Self::release_events`].
    pub fn hold_events(&self) {
        self.is_holding.send_replace(true);
    }

    pub fn release_events(&self) {
        self.is_holding.send_replace(false);
    }

    /// Ends every event stream, open or still opening, the way a dropped connection does; a new one works.
    #[track_caller]
    pub fn cut_streams(&self) {
        assert!(self.cuts.receiver_count() > 0, "no event stream is open");
        self.cuts.send_modify(|cuts| *cuts += 1);
    }

    fn unary<T: Send + 'static>(
        &self,
        rpc: &'static str,
        call: impl FnOnce(&dyn AkortClient) -> Rpc<T> + Send + 'static,
    ) -> Rpc<T> {
        *self.calls.lock().entry(rpc).or_default() += 1;
        if self.failing.lock().remove(rpc) {
            return Box::pin(async { Err(connection_lost()) });
        }
        let reply = match self.held.lock().remove(rpc) {
            None => call(&*self.inner),
            Some(hold) => {
                let host = self.inner.clone();
                Box::pin(async move {
                    hold.pass().await;
                    call(&*host).await
                })
            }
        };
        let lost = self.lost.lock().remove(rpc);
        let gate = self.paused.lock().remove(rpc);
        Box::pin(async move {
            let reply = reply.await;
            if let Some(gate) = gate {
                gate.pass().await;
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

/// What `work` returns, unless the connection is cut first.
async fn or_cut<T>(cuts: &mut watch::Receiver<u64>, work: impl Future<Output = T>) -> Option<T> {
    tokio::select! {
        biased;
        Ok(()) = cuts.changed() => None,
        done = work => Some(done),
    }
}

fn faulty(
    stream: Inbound,
    cuts: watch::Receiver<u64>,
    is_holding: watch::Receiver<bool>,
) -> Inbound {
    let open = Some((stream, cuts, is_holding));
    Box::pin(unfold(open, |open| async move {
        let (mut stream, mut cuts, mut is_holding) = open?;
        let next = async {
            let frame = stream.next().await;
            // Fails only without a `FaultClient`, and then nobody holds anything back.
            let _ = is_holding.wait_for(|is_holding| !is_holding).await;
            frame
        };
        match or_cut(&mut cuts, next).await {
            None => Some((Err(connection_lost()), None)),
            Some(frame) => frame.map(|frame| (frame, Some((stream, cuts, is_holding)))),
        }
    }))
}

macro_rules! extended_methods {
    ($( $module:ident :: $client:ident { $( $method:ident => $rpc:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        $($(
            fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                self.unary(stringify!($method), move |host| host.$method(request))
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
                    self.unary(stringify!($method), move |host| host.$method(request))
                }
            )*)*

            for_each_extended_unary_rpc!(extended_methods);

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let opening = self.inner.sync_events(outbound);
                let (mut cuts, is_holding) = (self.cuts.subscribe(), self.is_holding.subscribe());
                Box::pin(async move {
                    let opened = or_cut(&mut cuts, opening).await;
                    let stream = opened.ok_or_else(connection_lost)??;
                    Ok(faulty(stream, cuts, is_holding))
                })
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
