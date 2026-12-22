use super::{IssueNotification, LinearClient};
use axum::{
    Router,
    body::Bytes,
    extract::State,
    extract::rejection::BytesRejection,
    http::{HeaderMap, StatusCode},
    routing::post,
};
use std::sync::Arc;
use tokio::sync::mpsc;

#[derive(Clone)]
struct AppState {
    linear: Arc<LinearClient>,
    events: mpsc::Sender<IssueNotification>,
}

pub fn webhook_router(
    linear: Arc<LinearClient>,
    events: mpsc::Sender<IssueNotification>,
) -> Router {
    Router::new()
        .route("/webhooks/linear", post(receive))
        .with_state(AppState { linear, events })
}

async fn receive(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: Result<Bytes, BytesRejection>,
) -> StatusCode {
    let header = |name| headers.get(name).and_then(|value| value.to_str().ok());
    let (Some(signature), Some(delivery), Ok(body)) =
        (header("linear-signature"), header("linear-delivery"), body)
    else {
        return StatusCode::NOT_FOUND;
    };
    let Ok(event) = state.linear.verify_webhook(signature, delivery, &body) else {
        return StatusCode::NOT_FOUND;
    };
    if let Ok(event) = state.linear.notification(event).await
        && event.is_none_or(|event| state.events.try_send(event).is_ok())
    {
        return StatusCode::OK;
    }
    StatusCode::SERVICE_UNAVAILABLE
}
