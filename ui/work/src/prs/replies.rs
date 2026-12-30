//! PR review thread resolve and reply commands.

use super::*;

pub fn build_resolve_thread_command(
    store: &akort_client::AkortStore,
    thread: &v1::ReviewThread,
    resolved: bool,
) -> Result<Command, String> {
    let thread_id = thread
        .r#ref
        .as_ref()
        .map(|r| r.id.as_str())
        .filter(|id| !id.is_empty())
        .ok_or_else(|| "Missing review thread reference".to_owned())?;
    let expected_revision = thread.r#ref.as_ref().map_or(0, |r| r.revision);
    let target = v1::Target {
        environment_id: store.scope().environment_id.clone(),
        entity_id: Some(thread_id.to_owned()),
        ..Default::default()
    };
    let meta = Some(v1::CommandMeta {
        client_request_id: String::new(),
        target: Some(target),
        expected_revision,
        device_id: store.scope().device_id.clone(),
    });
    Ok(Command::ResolveThread(v1::ResolveThreadRequest {
        meta,
        thread_id: thread_id.to_owned(),
        resolved,
    }))
}

pub fn resolve_pr_thread(
    session: &mut DesktopSession,
    thread: &v1::ReviewThread,
    resolved: bool,
    cx: &mut Context<DesktopSession>,
) {
    let cmd = match build_resolve_thread_command(&session.store, thread, resolved) {
        Ok(cmd) => cmd,
        Err(err) => {
            session.push_error_toast(err, None, cx);
            return;
        }
    };
    let thread_id = thread
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .unwrap_or_default();
    let pr_id = thread.pr_id.clone();
    let env_id = session.snapshot.environment_id.clone();
    let op_key = (env_id.clone(), thread_id);
    if !cx
        .default_global::<PrFetchState>()
        .ui_local
        .pending_thread_ops
        .insert(op_key.clone())
    {
        return;
    }
    let rpc = session.store.submit(cmd);
    let handle = session.rt.spawn(rpc);
    let success_msg = if resolved {
        "Review thread resolved"
    } else {
        "Review thread reopened"
    };
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        cx.update(|cx| {
            cx.default_global::<PrFetchState>()
                .ui_local
                .pending_thread_ops
                .remove(&op_key);
        });
        let _ = this.update(cx, |session, cx| {
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("resolve review thread", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        session.last_error = None;
                        if !pr_id.is_empty() {
                            let fp = session
                                .snapshot
                                .prs
                                .get(&pr_id)
                                .map(pr_threads_fingerprint)
                                .unwrap_or_default();
                            request_manual_pr_collection_refresh(
                                session,
                                PrCollectionKind::Threads,
                                &pr_id,
                                &fp,
                                cx,
                            );
                        }
                        session.push_info_toast(success_msg, None, cx);
                    }
                    ReceiptOutcome::Rejected(msg) | ReceiptOutcome::Failed(msg) => {
                        session.last_error = Some(msg.clone());
                        session.push_error_toast(msg, None, cx);
                    }
                },
                Ok(Err(err)) => {
                    let msg = format!("resolve review thread: {err}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
                Err(join) => {
                    let msg = format!("resolve review thread: {join}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
            }
            cx.notify();
        });
    })
    .detach();
}

pub fn reply_to_pr_thread(
    session: &mut DesktopSession,
    thread: &v1::ReviewThread,
    head_sha: &str,
    body: String,
    cx: &mut Context<DesktopSession>,
) {
    let trimmed = body.trim().to_owned();
    if trimmed.is_empty() {
        session.push_error_toast("Reply body cannot be empty", None, cx);
        return;
    }
    let head = head_sha.trim().to_owned();
    if head.is_empty() {
        session.push_error_toast("Cannot reply: missing PR head commit SHA", None, cx);
        return;
    }
    let Some(thread_id) = thread
        .r#ref
        .as_ref()
        .map(|r| r.id.clone())
        .filter(|id| !id.is_empty())
    else {
        session.push_error_toast("Missing review thread reference", None, cx);
        return;
    };
    let expected_revision = thread.r#ref.as_ref().map_or(0, |r| r.revision);
    let pr_id = thread.pr_id.clone();
    let env_id = session.snapshot.environment_id.clone();
    let op_key = (env_id.clone(), thread_id.clone());
    if !cx
        .default_global::<PrFetchState>()
        .ui_local
        .pending_thread_ops
        .insert(op_key.clone())
    {
        return;
    }
    let store = session.store.clone();
    let target = v1::Target {
        environment_id: store.scope().environment_id.clone(),
        entity_id: Some(thread_id.clone()),
        ..Default::default()
    };
    let device_id = store.scope().device_id.clone();
    let thread_for_rpc = thread_id.clone();
    let handle = session.rt.spawn(async move {
        let message_ref = store
            .stage_for(
                v1::StagePurpose::MessageBody,
                target.clone(),
                trimmed.into_bytes(),
            )
            .await?;
        let request = v1::ReplyRequest {
            meta: Some(v1::CommandMeta {
                client_request_id: String::new(),
                target: Some(target),
                expected_revision,
                device_id,
            }),
            thread_id: thread_for_rpc,
            head_sha: head,
            message_ref: Some(message_ref),
        };
        store.submit(Command::Reply(request)).await
    });
    let input_key = format!("pr-thread-reply-{thread_id}");
    let pr_for_state = pr_id.clone();
    cx.spawn(async move |this, cx| {
        let outcome = handle.await;
        cx.update(|cx| {
            cx.default_global::<PrFetchState>()
                .ui_local
                .pending_thread_ops
                .remove(&op_key);
        });
        let _ = this.update(cx, |session, cx| {
            match outcome {
                Ok(Ok(receipt)) => match classify_receipt("reply to review thread", &receipt) {
                    ReceiptOutcome::Accepted | ReceiptOutcome::Completed => {
                        session.last_error = None;
                        let input = text_input::input_for(
                            &input_key,
                            TextInputConfig::single_line("Write a reply…"),
                            cx,
                        );
                        input.update(cx, |ti, cx| ti.sync_external("", cx));
                        {
                            let ui = &mut cx.default_global::<PrFetchState>().ui_local;
                            let reply_key = (env_id.clone(), pr_for_state.clone());
                            if ui.replying_thread.get(&reply_key).map(String::as_str)
                                == Some(thread_id.as_str())
                            {
                                ui.replying_thread.remove(&reply_key);
                            }
                        }
                        if !pr_id.is_empty() {
                            let fp = session
                                .snapshot
                                .prs
                                .get(&pr_id)
                                .map(pr_threads_fingerprint)
                                .unwrap_or_default();
                            request_manual_pr_collection_refresh(
                                session,
                                PrCollectionKind::Threads,
                                &pr_id,
                                &fp,
                                cx,
                            );
                        }
                        session.push_info_toast("Reply posted", None, cx);
                    }
                    ReceiptOutcome::Rejected(msg) | ReceiptOutcome::Failed(msg) => {
                        session.last_error = Some(msg.clone());
                        session.push_error_toast(msg, None, cx);
                    }
                },
                Ok(Err(err)) => {
                    let msg = format!("reply to review thread: {err}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
                Err(join) => {
                    let msg = format!("reply to review thread: {join}");
                    session.last_error = Some(msg.clone());
                    session.push_error_toast(msg, None, cx);
                }
            }
            cx.notify();
        });
    })
    .detach();
}
