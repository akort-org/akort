use crate::client::Rpc;
use crate::command::Command;
use crate::store::bounded::{rid, rrev};
use crate::store::replay::message_identity;
use crate::store::validate::require_text;
use crate::store::{AkortStore, Inner, PendingPreview, QueueEdit, SendOptions};
use crate::{ClientError, v1};

impl AkortStore {
    pub fn queue_message(&self, thread_id: &str, text: &str) -> Rpc<v1::Receipt> {
        self.queue_message_fenced(thread_id, text, None, 0, 0)
    }

    /// Queues a message; a non-zero fence must still match, a repeated `client_request_id` never makes a second message, and one that returns with another message is rejected as an idempotency conflict.
    pub fn queue_message_fenced(
        &self,
        thread_id: &str,
        text: &str,
        client_request_id: Option<String>,
        expected_revision: u64,
        owner_epoch: u64,
    ) -> Rpc<v1::Receipt> {
        if let Some(id) = &client_request_id
            && let Err(error) = require_text("client_request_id", id)
        {
            return Box::pin(async move { Err(error) });
        }
        let store = self.clone();
        let repeatable = client_request_id.clone();
        let (thread_id, text) = (thread_id.to_owned(), text.to_owned());
        let target = self.thread_target(&thread_id);
        let fenced = v1::Target {
            owner_epoch,
            ..target.clone()
        };
        let mut request = v1::SendRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: client_request_id.unwrap_or_default(),
                target: Some(fenced),
                expected_revision,
                device_id: self.inner.scope.device_id.clone(),
            }),
            delivery_mode: Some(v1::SendDeliveryMode::Queue as i32),
            ..Default::default()
        };
        let identity = message_identity(&request, &thread_id, &text);
        let preview = PendingPreview::Queue {
            thread_id,
            text: text.clone(),
        };
        let shown = self.show(&mut request.meta, "send", preview);
        Box::pin(async move {
            let inner = store.inner.clone();
            let _turn = match &repeatable {
                Some(id) => Some(inner.turns.take(id).await),
                None => None,
            };
            if let Some(id) = &repeatable {
                let asked = request.meta.as_ref().and_then(|meta| meta.target.clone());
                if let Some(command) = inner.recorded(id).await? {
                    if let Some(refused) = inner.check_identity(id, &identity, asked).await? {
                        return Ok(refused);
                    }
                    shown.set_recorded(command.clone());
                    return inner.repeat(id, command).await;
                }
                if let Some(receipt) = inner.find_receipt(id).await? {
                    if let Some(refused) = inner.check_identity(id, &identity, asked).await? {
                        return Ok(refused);
                    }
                    inner.settle(receipt.clone()).await?;
                    return Ok(receipt);
                }
            }
            let stage_target = if target.mission_id.is_some() && target.entity_id.is_some() {
                target
            } else {
                store.target()
            };
            let message_ref = store
                .stage_for(
                    v1::StagePurpose::MessageBody,
                    stage_target,
                    text.into_bytes(),
                )
                .await?;
            request.message_ref = Some(message_ref);
            let identity = repeatable.map(|_| identity);
            Inner::submit_shown(shown, Command::Send(request), identity).await
        })
    }

    pub fn send_message(&self, thread_id: &str, text: &str) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let (thread_id, text) = (thread_id.to_owned(), text.to_owned());
        Box::pin(async move {
            let target = store.thread_target(&thread_id);
            let stage_target = if target.mission_id.is_some() && target.entity_id.is_some() {
                target.clone()
            } else {
                store.target()
            };
            let message_ref = store
                .stage_for(
                    v1::StagePurpose::MessageBody,
                    stage_target,
                    text.into_bytes(),
                )
                .await?;
            let request = v1::SendRequest {
                meta: store.meta(target, 0),
                message_ref: Some(message_ref),
                citations: Vec::new(),
                delivery_mode: None,
                fresh_context: false,
                expected_turn_id: None,
                attachment_refs: Vec::new(),
            };
            store.submit(Command::Send(request)).await
        })
    }

    pub fn send_message_with_options(
        &self,
        thread_id: &str,
        body: &str,
        options: SendOptions,
    ) -> Rpc<v1::Receipt> {
        let store = self.clone();
        let (thread_id, body) = (thread_id.to_owned(), body.to_owned());
        Box::pin(async move {
            require_text("thread_id", &thread_id)?;
            let target = store.thread_target(&thread_id);
            let placeholder = v1::Ref {
                kind: "staged".into(),
                id: "pending".into(),
                ..Default::default()
            };
            options
                .clone()
                .into_command(store.meta(target.clone(), 0), placeholder)?;
            let stage_target = if target.mission_id.is_some() && target.entity_id.is_some() {
                target.clone()
            } else {
                store.target()
            };
            let message_ref = store
                .stage_for(
                    v1::StagePurpose::MessageBody,
                    stage_target,
                    body.into_bytes(),
                )
                .await?;
            let command = options.into_command(store.meta(target, 0), message_ref)?;
            store.submit(command).await
        })
    }

    pub fn clear_context(&self, thread_id: &str) -> Rpc<v1::Receipt> {
        let built = require_text("thread_id", thread_id)
            .and_then(|()| Command::clear_context(self.meta(self.thread_target(thread_id), 0)));
        self.submit_built(built)
    }

    /// Enter: sends when the agent is idle (or waiting without an armed barrier) and has no backlog.
    pub fn enter_message(&self, thread_id: &str, text: &str) -> Rpc<v1::Receipt> {
        let snapshot = self.snapshot();
        let idle = snapshot.agent_by_thread(thread_id).is_some_and(|a| {
            let agent_id = rid(&a.r#ref);
            match a.state.and_then(|s| v1::AgentState::try_from(s).ok()) {
                Some(v1::AgentState::Done | v1::AgentState::Stopped | v1::AgentState::Failed) => {
                    true
                }
                Some(v1::AgentState::Waiting) => !snapshot
                    .waves
                    .values()
                    .any(|w| w.parent_id == agent_id && w.wake_receipt.is_none()),
                _ => false,
            }
        });
        if idle && snapshot.queue_view(thread_id).is_empty() {
            self.send_message(thread_id, text)
        } else {
            self.queue_message(thread_id, text)
        }
    }

    pub fn edit_queue(&self, item_id: &str, edit: QueueEdit) -> Rpc<v1::Receipt> {
        self.edit_queue_from(item_id, edit, None)
    }

    /// Edits the item only if it is still at `revision`; the host refuses it otherwise.
    pub fn edit_queue_at(&self, item_id: &str, revision: u64, edit: QueueEdit) -> Rpc<v1::Receipt> {
        self.edit_queue_from(item_id, edit, Some(revision))
    }

    fn edit_queue_from(
        &self,
        item_id: &str,
        edit: QueueEdit,
        revision: Option<u64>,
    ) -> Rpc<v1::Receipt> {
        use v1::edit_queue_request::Edit;
        let store = self.clone();
        let snapshot = self.snapshot();
        let Some(item) = snapshot.queue.get(item_id) else {
            let missing = ClientError::NotFound(format!("queue item {item_id}"));
            return Box::pin(async move { Err(missing) });
        };
        let mission_id = snapshot
            .agent_by_thread(&item.thread_id)
            .and_then(|a| snapshot.agent_mission(rid(&a.r#ref)));
        let target = v1::Target {
            mission_id,
            thread_id: Some(item.thread_id.clone()),
            entity_id: Some(item_id.to_owned()),
            ..self.target()
        };
        let (mut held, mut removed, mut text, mut before_id) = (None, false, None, None);
        let mut request = v1::EditQueueRequest {
            meta: self.meta(
                target.clone(),
                revision.unwrap_or_else(|| rrev(&item.r#ref)),
            ),
            item_id: item_id.to_owned(),
            edit: None,
            before_id: None,
        };
        match edit {
            QueueEdit::Replace(replacement) => text = Some(replacement),
            QueueEdit::SetHeld(value) => {
                held = Some(value);
                request.edit = Some(Edit::SetHeld(value));
            }
            QueueEdit::Remove => {
                removed = true;
                request.edit = Some(Edit::Remove(v1::QueueRemove {}));
            }
            QueueEdit::MoveBefore(before) => {
                request.edit = Some(Edit::Move(v1::QueueMove {}));
                request.before_id = before.clone();
                before_id = Some(before);
            }
        }
        let preview = PendingPreview::QueueEdit {
            item_id: item_id.to_owned(),
            held,
            removed,
            text: text.clone(),
            before_id,
        };
        let shown = self.show(&mut request.meta, "edit_queue", preview);
        Box::pin(async move {
            if let Some(text) = text {
                let purpose = v1::StagePurpose::MessageBody;
                let staged = store.stage_for(purpose, target, text.into_bytes()).await?;
                request.edit = Some(Edit::ReplaceMessageRef(staged));
            }
            Inner::submit_shown(shown, Command::EditQueue(request), None).await
        })
    }

    pub fn send_with_attachments(
        &self,
        thread_id: &str,
        message_ref: v1::Ref,
        attachment_refs: Vec<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        let built = require_text("thread_id", thread_id).and_then(|()| {
            let meta = self.meta(self.thread_target(thread_id), 0);
            Command::send_with_options(meta, message_ref, Vec::new(), None, false, attachment_refs)
        });
        self.submit_built(built)
    }

    /// Stages `text` as the message body, then sends it with the attachments; bad input fails before anything is staged.
    pub fn send_message_with_attachments(
        &self,
        thread_id: &str,
        text: &str,
        attachment_refs: Vec<v1::Ref>,
    ) -> Rpc<v1::Receipt> {
        let options = SendOptions {
            attachment_refs,
            ..Default::default()
        };
        self.send_message_with_options(thread_id, text, options)
    }
}
