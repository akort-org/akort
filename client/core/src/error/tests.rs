use akort_proto::{REFUSAL_METADATA_KEY, REFUSAL_OWNER_ONLY};
use tonic::metadata::MetadataMap;
use tonic::{Code, Status};

use super::ClientError;

fn refused(code: Code, reason: &'static str) -> ClientError {
    let mut metadata = MetadataMap::new();
    metadata.insert(REFUSAL_METADATA_KEY, reason.parse().unwrap());
    Status::with_metadata(code, "text", metadata).into()
}

#[test]
fn only_the_marked_refusal_is_owner_only() {
    let owner_only = refused(Code::PermissionDenied, REFUSAL_OWNER_ONLY);
    assert_eq!(owner_only, ClientError::OwnerOnly("text".into()));

    let unauthorized = ClientError::Unauthorized("text".into());
    assert_eq!(
        refused(Code::PermissionDenied, "something-new"),
        unauthorized
    );
    assert_eq!(
        refused(Code::Unauthenticated, REFUSAL_OWNER_ONLY),
        unauthorized
    );
    for status in [
        Status::permission_denied("text"),
        Status::unauthenticated("text"),
    ] {
        assert_eq!(ClientError::from(status), unauthorized);
    }
    let by_text = Status::permission_denied("owner-only read denied for paired device");
    assert!(matches!(by_text.into(), ClientError::Unauthorized(_)));
}
