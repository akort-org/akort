// SPDX-License-Identifier: AGPL-3.0-only
//! An OpenAI-compatible server on loopback: `/v1/models` and streaming chat completions.

use std::convert::Infallible;
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::extract::State;
use axum::response::Response;
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Value, json};

#[derive(Default)]
struct Shared {
    models: Mutex<Vec<String>>,
    requests: Mutex<Vec<Value>>,
}

pub struct Mock {
    pub url: String,
    shared: Arc<Shared>,
    server: tokio::task::JoinHandle<()>,
}

impl Mock {
    pub async fn start(models: &[&str]) -> Self {
        let shared = Arc::new(Shared::default());
        *shared.models.lock().unwrap() = models.iter().map(|m| (*m).to_owned()).collect();
        let app = Router::new()
            .route("/v1/models", get(list))
            .route("/v1/chat/completions", post(complete))
            .with_state(shared.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        Self {
            url,
            shared,
            server,
        }
    }

    pub fn serve_also(&self, model: &str) {
        self.shared.models.lock().unwrap().push(model.to_owned());
    }

    /// Closes the listener, so the next connection is refused.
    pub async fn stop(&mut self) {
        self.server.abort();
        let _ = (&mut self.server).await;
    }

    /// Every chat request body so far, as JSON text.
    pub fn requests(&self) -> Vec<String> {
        let requests = self.shared.requests.lock().unwrap();
        requests.iter().map(Value::to_string).collect()
    }

    /// The text of the reply to the `n`th request, counted from 1.
    pub fn reply(n: usize) -> String {
        format!("mock reply number {n}")
    }
}

impl Drop for Mock {
    fn drop(&mut self) {
        self.server.abort();
    }
}

async fn list(State(shared): State<Arc<Shared>>) -> Json<Value> {
    let models = shared.models.lock().unwrap();
    let data: Vec<Value> = models.iter().map(|id| json!({ "id": id })).collect();
    Json(json!({ "object": "list", "data": data }))
}

async fn complete(State(shared): State<Arc<Shared>>, Json(request): Json<Value>) -> Response {
    let model = request["model"].clone();
    let n = {
        let mut requests = shared.requests.lock().unwrap();
        requests.push(request);
        requests.len()
    };
    let chunks = [
        json!({ "model": model, "choices": [{ "index": 0, "delta": { "content": Mock::reply(n) } }] }),
        json!({ "model": model, "choices": [{ "index": 0, "delta": {}, "finish_reason": "stop" }] }),
        json!({ "model": model, "choices": [], "usage": { "prompt_tokens": 3, "completion_tokens": 2 } }),
    ];
    let mut body: String = chunks.iter().map(|c| format!("data: {c}\n\n")).collect();
    body.push_str("data: [DONE]\n\n");
    let stream = tokio_stream::once(Ok::<_, Infallible>(body));
    Response::builder()
        .header("content-type", "text/event-stream")
        .body(Body::from_stream(stream))
        .unwrap()
}
