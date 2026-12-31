use prost::Message;
use tokio_stream::StreamExt;
use tokio_stream::wrappers::ReceiverStream;

use crate::client::{AkortClient, Inbound, Rpc};
use crate::{ClientError, for_each_unary_rpc, v1};

/// Answers every call with the encoded response its closure returns for the method name and encoded request.
/// Its event stream accepts each interest at cursor 1 and says nothing more.
pub(super) struct ScriptedClient<F>(pub(super) F);

impl<F: Fn(&str, Vec<u8>) -> Result<Vec<u8>, ClientError>> ScriptedClient<F> {
    fn call<R: Message + Default + 'static>(&self, method: &str, request: Vec<u8>) -> Rpc<R> {
        let answer = (self.0)(method, request).map(|body| R::decode(body.as_slice()).unwrap());
        Box::pin(async move { answer })
    }
}

fn ready(frame: v1::ClientFrame) -> Option<v1::ServerFrame> {
    let Some(v1::client_frame::Frame::Subscribe(request)) = frame.frame else {
        return None;
    };
    let ready = v1::SubscribeReady {
        interest_id: request.interest_id,
        generation: request.generation,
        snapshot_cursor: 1,
        stream_epoch: "epoch-1".into(),
    };
    Some(v1::ServerFrame {
        frame: Some(v1::server_frame::Frame::Ready(ready)),
    })
}

macro_rules! impl_scripted_client {
    ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
        impl<F> AkortClient for ScriptedClient<F>
        where
            F: Fn(&str, Vec<u8>) -> Result<Vec<u8>, ClientError> + Send + Sync + 'static,
        {
            $($(
                fn $method(&self, request: v1::$req) -> Rpc<v1::$resp> {
                    self.call(stringify!($method), request.encode_to_vec())
                }
            )*)*

            fn list_project_records(
                &self,
                request: v1::ListProjectRecordsRequest,
            ) -> Rpc<v1::ListProjectRecordsResponse> {
                self.call("list_project_records", request.encode_to_vec())
            }

            fn list_design_gates(
                &self,
                request: v1::ListDesignGatesRequest,
            ) -> Rpc<v1::ListDesignGatesResponse> {
                self.call("list_design_gates", request.encode_to_vec())
            }

            fn list_scheduled_tasks(
                &self,
                request: v1::ListScheduledTasksRequest,
            ) -> Rpc<v1::ListScheduledTasksResponse> {
                self.call("list_scheduled_tasks", request.encode_to_vec())
            }

            fn sync_events(&self, outbound: ReceiverStream<v1::ClientFrame>) -> Rpc<Inbound> {
                let inbound: Inbound = Box::pin(outbound.filter_map(ready).map(Ok::<_, ClientError>));
                Box::pin(async move { Ok(inbound) })
            }
        }
    };
}
for_each_unary_rpc!(impl_scripted_client);
