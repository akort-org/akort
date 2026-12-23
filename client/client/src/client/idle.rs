use super::*;

/// Answers nothing: every call returns `unsupported`. For store tests that never need a host.
pub(crate) struct IdleClient;

macro_rules! impl_idle_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl AkortClient for IdleClient {
            $($(
                fn $method(&self, _request: v1::$req) -> Rpc<v1::$resp> {
                    unsupported(stringify!($method))
                }
            )*)*

            fn sync_events(&self, _outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                unsupported("sync_events")
            }
        }
    };
}
for_each_unary_rpc!(impl_idle_client);
