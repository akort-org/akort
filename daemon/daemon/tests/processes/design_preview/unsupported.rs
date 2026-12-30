use super::support::*;

#[tokio::test]
async fn a_preview_carries_the_bundle_and_says_that_drawing_is_unsupported() {
    let env = Env::new("preview-unsupported");
    let answer = env.preview(inline(board("#3b82f6"))).await;
    let answer = answer.expect("an answer, not an error");
    assert_no_picture(&answer);
    assert_eq!(answer.diagnostics[0].rule, "UNSUPPORTED_PLATFORM_JAIL");
    let reason = &answer.unavailable_reason;
    assert!(
        reason.starts_with("UNSUPPORTED_PLATFORM_JAIL: "),
        "{reason}"
    );
    let bundle = env.fetch_bundle(&answer).await;
    assert_eq!(bundle_paths(&bundle), ["inline.akd"]);
}
