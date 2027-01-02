use super::*;

fn authorized(host: &MockHost, headers: &HeaderMap) -> Result<(), Response> {
    if !host.alive.load(Ordering::SeqCst) {
        return Err(StatusCode::SERVICE_UNAVAILABLE.into_response());
    }
    match headers.get("authorization").and_then(|v| v.to_str().ok()) {
        Some(value) if value == host.authorization => Ok(()),
        _ => Err((
            StatusCode::UNAUTHORIZED,
            axum::Json(json!({ "_tag": "UnauthorizedError" })),
        )
            .into_response()),
    }
}

fn refusal(host: &MockHost) -> Option<Response> {
    match host.refuse_with.load(Ordering::SeqCst) {
        0 => None,
        code => Some(
            (
                StatusCode::from_u16(code).unwrap(),
                axum::Json(json!({ "_tag": "Refused" })),
            )
                .into_response(),
        ),
    }
}

fn ok(value: Value) -> Response {
    axum::Json(value).into_response()
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        axum::Json(json!({ "_tag": "NotFound" })),
    )
        .into_response()
}

pub(super) async fn info(State(host): State<Host>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some((status, body)) = host.first_info.lock().pop_front() {
        return (StatusCode::from_u16(status).unwrap(), body).into_response();
    }
    let mut info = recorded()["info"]["body"].clone();
    info["pid"] = host.pid.into();
    ok(info)
}

/// The rules of the one agent that matters, as the real program lists them: its own, the host's, and two more.
pub(super) async fn agents(
    State(host): State<Host>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    // Under any other key the real program answers for its own folder, which no test asks for.
    let Some(folder) = query.get("location[directory]") else {
        return ok(json!({ "data": [] }));
    };
    host.state.lock().asked_rules.push(folder.clone());
    let recorded = recorded();
    let own = |part: &str| recorded["agent_build"][part].as_array().unwrap().clone();
    let rules = [own("before"), host.rules.lock().clone(), own("after")].concat();
    ok(json!({ "data": [{ "id": "build", "mode": "primary", "permissions": rules }] }))
}

/// What the real program answered, by name.
pub(super) fn recorded() -> Value {
    serde_json::from_str(ANSWERS).unwrap()
}

fn recorded_registration(name: &str) -> Response {
    recorded_answer(&recorded()["register"][name])
}

fn recorded_answer(answer: &Value) -> Response {
    let status = StatusCode::from_u16(answer["status"].as_u64().unwrap() as u16).unwrap();
    match &answer["body"] {
        Value::Null => status.into_response(),
        body => (status, axum::Json(body.clone())).into_response(),
    }
}

pub(super) async fn create_session(
    State(host): State<Host>,
    headers: HeaderMap,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let id = body["id"].as_str().unwrap().to_owned();
    let mut state = host.state.lock();
    let session = state
        .sessions
        .entry(id.clone())
        .or_insert_with(|| {
            let mut session = json!({
                "id": id,
                "title": body["title"],
                "metadata": body["metadata"],
                "location": body["location"],
            });
            host.take_rules(&mut session, &body);
            session
        })
        .clone();
    ok(json!({ "data": session }))
}

pub(super) async fn list_sessions(
    State(host): State<Host>,
    headers: HeaderMap,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some(reply) = host.list_reply.lock().clone() {
        return ok(reply);
    }
    let search = query.get("search").map(|s| s.to_lowercase());
    let data: Vec<Value> = host
        .state
        .lock()
        .sessions
        .values()
        .filter(|session| {
            search.as_deref().is_none_or(|search| {
                session["title"]
                    .as_str()
                    .is_some_and(|title| title.to_lowercase().contains(search))
            })
        })
        .cloned()
        .collect();
    ok(json!({ "data": data, "cursor": { "previous": null, "next": null } }))
}

pub(super) async fn get_session(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    match host.state.lock().sessions.get(&id) {
        Some(session) => ok(json!({ "data": session })),
        None => not_found(),
    }
}

/// Takes any name, as the real program does.
pub(super) async fn set_agent(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let recorded = recorded()["session_agent"]
        .to_string()
        .replace("{session}", &id);
    let recorded: Value = serde_json::from_str(&recorded).unwrap();
    let mut state = host.state.lock();
    let Some(session) = state.sessions.get_mut(&id) else {
        return recorded_answer(&recorded["no_session"]);
    };
    host.take_rules(session, &body);
    recorded_answer(&recorded["set"])
}

pub(super) async fn patch_session(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let mut state = host.state.lock();
    let Some(session) = state.sessions.get_mut(&id) else {
        return not_found();
    };
    for field in ["title", "metadata"] {
        if !body[field].is_null() {
            session[field] = body[field].clone();
        }
    }
    host.take_rules(session, &body);
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn prompt(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some(refused) = refusal(&host) {
        return refused;
    }
    let message_id = body["id"].as_str().unwrap().to_owned();
    let text = body["text"].as_str().unwrap_or_default().to_owned();
    let item = json!({ "data": { "id": message_id, "sessionID": id, "type": "user", "payload": { "text": text } } });
    {
        let mut state = host.state.lock();
        if !state.sessions.contains_key(&id) {
            return not_found();
        }
        let held = |list: Option<&Vec<(String, String)>>| {
            list.is_some_and(|list| list.iter().any(|(m, _)| *m == message_id))
        };
        if held(state.inbox.get(&id)) || held(state.messages.get(&id)) {
            return ok(item);
        }
        state
            .prompts
            .push((id.clone(), message_id.clone(), text.clone()));
        state
            .inbox
            .entry(id.clone())
            .or_default()
            .push((message_id.clone(), text.clone()));
    }
    host.emit(
        "session.inbox.enqueued",
        json!({ "sessionID": id, "inboxID": message_id }),
    );
    if host.auto_deliver.load(Ordering::SeqCst) {
        host.emit("session.execution.started", json!({ "sessionID": id }));
        {
            let mut state = host.state.lock();
            state.deliver(&id, &message_id);
            state.running.insert(id.clone());
        }
        host.emit(
            "session.inbox.delivered",
            json!({ "sessionID": id, "inboxID": message_id }),
        );
    }
    if let Some(call) = text.strip_prefix("CALL_MCP:") {
        tokio::spawn(run_mcp_turn(host.clone(), id.clone(), call.to_owned()));
    }
    host.changed.notify_waiters();
    ok(item)
}

/// Runs the session directory's registered `akort` server the way opencode would, then ends the execution.
async fn run_mcp_turn(host: Host, session: String, call: String) {
    let config = {
        let state = host.state.lock();
        let directory = state.sessions[&session]["location"]["directory"].clone();
        state
            .mcp
            .iter()
            .rev()
            .find(|(name, location, _)| name == "akort" && directory == location.as_str())
            .map(|(_, _, config)| config.clone())
    };
    let (tool, arguments) = call.split_once(':').expect("CALL_MCP:<tool>:<json>");
    let result = match config {
        Some(config) => mcp_exchange(&config, tool, serde_json::from_str(arguments).unwrap()).await,
        None => json!({ "error": "no akort server registered for the session's directory" }),
    };
    host.state.lock().mcp_results.push(result);
    host.finish(&session, "succeeded", None);
}

/// `initialize`, `tools/list` and one `tools/call` against a local MCP server config, as an MCP client.
async fn mcp_exchange(config: &Value, tool: &str, arguments: Value) -> Value {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let command: Vec<String> = serde_json::from_value(config["command"].clone()).unwrap();
    let environment: BTreeMap<String, String> =
        serde_json::from_value(config["environment"].clone()).unwrap_or_default();
    let mut child = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .envs(&environment)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn the registered MCP server");
    let mut stdin = child.stdin.take().unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let exchange = async {
        let mut results = Vec::new();
        let requests = [
            (
                Some(1),
                "initialize",
                json!({ "protocolVersion": "2025-03-26", "capabilities": {}, "clientInfo": { "name": "mock-opencode", "version": "0" } }),
            ),
            (None, "notifications/initialized", json!({})),
            (Some(2), "tools/list", json!({})),
            (
                Some(3),
                "tools/call",
                json!({ "name": tool, "arguments": arguments }),
            ),
        ];
        for (id, method, params) in requests {
            let mut message = json!({ "jsonrpc": "2.0", "method": method, "params": params });
            if let Some(id) = id {
                message["id"] = json!(id);
            }
            stdin.write_all(format!("{message}\n").as_bytes()).await?;
            stdin.flush().await?;
            let Some(id) = id else { continue };
            loop {
                let line = lines
                    .next_line()
                    .await?
                    .ok_or(std::io::ErrorKind::UnexpectedEof)?;
                let reply: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if reply["id"] == id {
                    results.push(reply);
                    break;
                }
            }
        }
        std::io::Result::Ok(results)
    };
    match tokio::time::timeout(WAIT * 2, exchange).await {
        Ok(Ok(results)) => {
            let tools: Vec<Value> = results[1]["result"]["tools"]
                .as_array()
                .map(|tools| tools.iter().map(|tool| tool["name"].clone()).collect())
                .unwrap_or_default();
            json!({ "init": results[0], "tools": tools, "call": results[2] })
        }
        Ok(Err(error)) => json!({ "error": error.to_string() }),
        Err(_) => json!({ "error": "MCP exchange timed out" }),
    }
}

pub(super) async fn put_mcp(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(server): UrlPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
    axum::Json(body): axum::Json<Value>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some(refused) = refusal(&host) {
        return refused;
    }
    // Without a `location[directory]` the real program takes its own folder, which no test asks for.
    let location = query.get("location[directory]").cloned();
    let refused = if query.contains_key("location") {
        Some("location_not_an_object")
    } else if body.get("config").is_none() {
        Some("config_missing")
    } else if location
        .as_deref()
        .is_some_and(|folder| !Path::new(folder).is_dir())
    {
        Some("folder_missing")
    } else {
        None
    };
    if let Some(name) = refused {
        return recorded_registration(name);
    }
    let location = location.unwrap_or_else(|| "the server's own folder".to_owned());
    host.state
        .lock()
        .mcp
        .push((server, location, body["config"].clone()));
    host.changed.notify_waiters();
    recorded_registration("taken")
}

pub(super) async fn interrupt(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    if let Some(refused) = refusal(&host) {
        return refused;
    }
    let interrupted = {
        let mut state = host.state.lock();
        state.interrupts.push(id.clone());
        state.running.contains(&id)
    };
    if interrupted {
        host.finish(&id, "interrupted", None);
    }
    host.changed.notify_waiters();
    ok(json!({ "interrupted": interrupted }))
}

pub(super) async fn active(State(host): State<Host>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    pass_gate(&host, "active", None).await;
    let running: serde_json::Map<String, Value> = host
        .state
        .lock()
        .running
        .iter()
        .map(|id| (id.clone(), json!({})))
        .collect();
    ok(json!({ "data": running }))
}

pub(super) async fn get_inbox(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let state = host.state.lock();
    if state.malformed_inbox {
        return ok(json!({ "data": null }));
    }
    let data: Vec<Value> = state
        .inbox
        .get(&id)
        .into_iter()
        .flatten()
        .map(|(message_id, _)| json!({ "id": message_id, "sessionID": id }))
        .collect();
    ok(json!({ "data": data }))
}

pub(super) async fn drop_inbox_item(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath((id, message_id)): UrlPath<(String, String)>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let mut state = host.state.lock();
    if state.deliver_on_inbox_drop {
        state.deliver_on_inbox_drop = false;
        state.deliver(&id, &message_id);
        state.running.insert(id);
        return StatusCode::NO_CONTENT.into_response();
    }
    let inbox = state.inbox.entry(id).or_default();
    let before = inbox.len();
    inbox.retain(|(m, _)| *m != message_id);
    if inbox.len() == before {
        return not_found();
    }
    drop(state);
    host.changed.notify_waiters();
    StatusCode::NO_CONTENT.into_response()
}

pub(super) async fn get_message(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath((id, message_id)): UrlPath<(String, String)>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    pass_gate(&host, "history", Some(&id)).await;
    let mut state = host.state.lock();
    let held = state
        .messages
        .get(&id)
        .and_then(|list| list.iter().find(|(m, _)| *m == message_id))
        .cloned();
    match held {
        Some((m, text)) => {
            let created = state.created.get(&m).copied();
            ok(
                json!({ "data": { "id": m, "type": "user", "text": text, "time": { "created": created } } }),
            )
        }
        None => {
            let queued = state
                .inbox
                .get(&id)
                .is_some_and(|list| list.iter().any(|(m, _)| *m == message_id));
            if state.deliver_after_history_miss && queued {
                state.deliver_after_history_miss = false;
                state.deliver(&id, &message_id);
            }
            not_found()
        }
    }
}

pub(super) async fn list_messages(
    State(host): State<Host>,
    headers: HeaderMap,
    UrlPath(id): UrlPath<String>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    assert_eq!(query.get("type").map(String::as_str), Some("idle"));
    let state = host.state.lock();
    let idles = state.idles.get(&id).cloned().unwrap_or_default();
    let size = state.page_size.max(1);
    let start: usize = query
        .get("cursor")
        .map(|cursor| cursor.parse().expect("a cursor this mock issued"))
        .unwrap_or(0);
    let end = (start + size).min(idles.len());
    let data: Vec<Value> = idles[start..end]
        .iter()
        .map(|(created, outcome, error)| {
            let mut marker = json!({ "id": format!("idl_{created}"), "type": "idle", "outcome": outcome, "time": { "created": created } });
            if !error.is_null() {
                marker["error"] = error.clone();
            }
            marker
        })
        .collect();
    let next = (end < idles.len()).then(|| end.to_string());
    ok(json!({ "data": data, "cursor": { "previous": null, "next": next } }))
}

pub(super) async fn events(State(host): State<Host>, headers: HeaderMap) -> Response {
    if let Err(denied) = authorized(&host, &headers) {
        return denied;
    }
    let mut dead = host.dead.subscribe();
    let mut cut = host.cut.subscribe();
    let mut events = host.events.subscribe();
    let (tx, rx) = mpsc::channel::<Result<Bytes, Infallible>>(64);
    let _ = tx
        .send(Ok(Bytes::from(
            "data: {\"type\":\"server.connected\",\"data\":{}}\n\n: heartbeat\n\n",
        )))
        .await;
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = async { dead.wait_for(|dead| *dead).await.is_ok() } => return,
                _ = async { cut.wait_for(|cut| *cut).await.is_ok() } => return,
                event = events.recv() => match event {
                    Ok(event) => {
                        if tx.send(Ok(Bytes::from(format!("data: {event}\n\n")))).await.is_err() {
                            return;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {}
                    Err(broadcast::error::RecvError::Closed) => return,
                },
            }
        }
    });
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(ReceiverStream::new(rx)))
        .unwrap()
}

/// One request with the stand-ins' password `x`, and the status and body of its answer.
#[cfg(target_os = "linux")]
pub(super) fn ask(port: u16, method: &str, path: &str, body: &str) -> Option<(u16, Value)> {
    use std::io::{Read as _, Write as _};
    let mut socket = std::net::TcpStream::connect(("127.0.0.1", port)).ok()?;
    socket.set_read_timeout(Some(WAIT)).ok()?;
    let basic = base64::engine::general_purpose::STANDARD.encode("opencode:x");
    write!(
        socket,
        "{method} {path} HTTP/1.1\r\nHost: localhost\r\nAuthorization: Basic {basic}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .ok()?;
    let mut answer = String::new();
    socket.read_to_string(&mut answer).ok()?;
    let (head, body) = answer.split_once("\r\n\r\n")?;
    let status = head.split(' ').nth(1)?.parse().ok()?;
    let body = match body {
        "" => Value::Null,
        text => match serde_json::from_str(text) {
            Ok(Value::Null) | Err(_) => json!(format!("neither empty nor an answer: {text}")),
            Ok(value) => value,
        },
    };
    Some((status, body))
}

/// The processes whose command line names `program`.
#[cfg(target_os = "linux")]
pub(super) fn running(program: &Path) -> Vec<String> {
    let name = program.to_str().unwrap();
    std::fs::read_dir("/proc")
        .unwrap()
        .filter_map(|entry| std::fs::read(entry.ok()?.path().join("cmdline")).ok())
        .map(|line| String::from_utf8_lossy(&line).replace('\0', " "))
        .filter(|line| line.contains(name))
        .collect()
}
