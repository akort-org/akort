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
#[path = "chat_ux_trio/harness.rs"]
mod harness;
mod older_messages;
mod optimistic_send;
#[path = "older_messages/paged_client.rs"]
mod paged_client;
mod refusals;
#[path = "composer_receipts/refusing_client.rs"]
mod refusing_client;
mod request_answers;
#[path = "older_messages/screen.rs"]
mod screen;
