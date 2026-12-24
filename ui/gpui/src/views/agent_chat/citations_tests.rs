use super::*;

#[test]
fn a_jump_waits_for_the_conversation_that_was_clicked() {
    let (clicked, other) = (EntityId::from(1), EntityId::from(2));
    let mut ui = TranscriptCitationUiState::default();
    ui.request_jump("t-1", "m-1");
    ui.jumps_in = Some(clicked);
    assert_eq!(ui.take_jump_of("t-1", other), None);
    assert_eq!(ui.take_jump_of("t-2", clicked), None);
    assert_eq!(ui.take_jump_of("t-1", clicked).as_deref(), Some("m-1"));
    assert_eq!(ui.take_jump_of("t-1", clicked), None, "it jumps once");
    ui.request_jump("t-1", "m-2");
    assert_eq!(ui.take_jump_of("t-1", other).as_deref(), Some("m-2"));
}
