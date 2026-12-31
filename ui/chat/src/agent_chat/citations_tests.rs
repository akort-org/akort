use super::*;

#[test]
fn a_jump_waits_for_the_conversation_that_was_clicked() {
    let (clicked, other) = (EntityId::from(1), EntityId::from(2));
    let mut ui = TranscriptCitationUiState::default();
    ui.request_jump("t-1", "m-1", 7);
    ui.jumps_in = Some(clicked);
    assert_eq!(ui.take_jump_of("t-1", other), None);
    assert_eq!(ui.take_jump_of("t-2", clicked), None);
    let place = |item: &str, offset| {
        Some(QuotedPlace {
            item: item.to_owned(),
            offset,
        })
    };
    assert_eq!(ui.take_jump_of("t-1", clicked), place("m-1", 7));
    assert_eq!(ui.take_jump_of("t-1", clicked), None, "it jumps once");
    ui.request_jump("t-1", "m-2", 0);
    assert_eq!(ui.take_jump_of("t-1", other), place("m-2", 0));
}
