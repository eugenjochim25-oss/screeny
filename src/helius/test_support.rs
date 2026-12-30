// Copyright (c) 2024-2026 ScreenerBot (screenerbot.io)
// SPDX-License-Identifier: BUSL-1.1

//! A JSON-RPC endpoint on this machine, for tests that follow a copy to its
//! landing or resolve a lookup table without reaching the network.

use std::sync::{Arc, Mutex};

use serde_json::{json, Value};

/// What a test endpoint was asked, in order.
pub(crate) type Asked = Arc<Mutex<Vec<Value>>>;

/// The answer script of a test endpoint: a request's method and params in,
/// its result out.
type Script = Arc<dyn Fn(&str, &Value) -> Value + Send + Sync>;

async fn respond(script: Script, asked: Asked, request: Value) -> axum::Json<Value> {
    let id = request["id"].clone();
    let result = (script)(
        request["method"].as_str().unwrap_or_default(),
        &request["params"],
    );
    asked.lock().expect("the asked requests").push(request);
    axum::Json(json!({ "jsonrpc": "2.0", "id": id, "result": result }))
}

/// Serve `script` on a local port: each request is answered from its method and
/// params, and remembered.
pub(crate) async fn rpc(
    script: impl Fn(&str, &Value) -> Value + Send + Sync + 'static,
) -> (String, Asked) {
    let script: Script = Arc::new(script);
    let asked: Asked = Arc::new(Mutex::new(Vec::new()));
    let answered = Arc::clone(&asked);
    let app = axum::Router::new().route(
        "/",
        axum::routing::post(move |axum::Json(request): axum::Json<Value>| {
            respond(Arc::clone(&script), Arc::clone(&answered), request)
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("a local port");
    let url = format!(
        "http://{}/",
        listener.local_addr().expect("the bound address")
    );
    tokio::spawn(async move {
        axum::serve(listener, app)
            .await
            .expect("the endpoint answers");
    });
    (url, asked)
}
