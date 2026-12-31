//! Chat: transcript, composer, receipts, media and request answers.

mod agent_queue_edit;
mod akdesign_chat_card;
mod chat_media;
mod chat_ux_trio;
mod citation_search;
mod composer_receipts;
mod composer_settlement;
mod coordinator_attachments;
mod coordinator_live_data;
mod drafts;
#[path = "chat_ux_trio/harness.rs"]
pub(crate) mod harness;
mod long_replies;
mod older_messages;
mod optimistic_send;
#[path = "older_messages/paged_client.rs"]
pub(crate) mod paged_client;
mod refusals;
#[path = "composer_receipts/refusing_client.rs"]
pub(crate) mod refusing_client;
mod request_answers;
#[path = "older_messages/screen.rs"]
pub(crate) mod screen;
mod tool_rows;
