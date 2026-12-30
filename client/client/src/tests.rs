use akort_client_core::client::{for_each_unary_rpc, grpc_path};

/// The client signs exactly the path the daemon's forward handler dispatches on.
#[test]
fn grpc_paths_match_the_daemon_forwardable_methods() {
    let mut forwardable = 0;
    macro_rules! check {
        ($( $module:ident :: $client:ident { $( $method:ident ( $req:ident ) -> $resp:ident ; )* } )*) => {
            $($(
                if let Some(daemon) = akort_daemon_runtime::mesh_rpc::forward::method_path(stringify!($req)) {
                    assert_eq!(grpc_path(stringify!($method)).as_deref(), Some(daemon), "{}", stringify!($req));
                    forwardable += 1;
                }
            )*)*
        };
    }
    for_each_unary_rpc!(check);
    assert!(
        forwardable >= 30,
        "only {forwardable} forwardable commands matched"
    );
}
