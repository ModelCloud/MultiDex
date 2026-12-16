//! Poll queued Responses and deliver their final output through the ordinary turn event path.

use crate::common::ResponseEvent;
use crate::common::ResponseStream;
use crate::common::ResponseStreamReceiver;
use crate::endpoint::session::EndpointSession;
use crate::error::ApiError;
use crate::sse::responses::ResponsesStreamEvent;
use crate::sse::responses::process_responses_event;
use codex_client::HttpTransport;
use codex_client::Response;
use codex_protocol::models::ResponseItem;
use http::HeaderMap;
use http::Method;
use serde_json::Value;
use serde_json::json;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

const POLL_INTERVAL: Duration = Duration::from_secs(2);

pub(super) async fn start<T: HttpTransport + 'static>(
    session: EndpointSession<T>,
    headers: HeaderMap,
    body: Value,
) -> Result<ResponseStream, ApiError> {
    let response = session
        .execute(Method::POST, "/responses", headers.clone(), Some(body))
        .await?;
    let upstream_request_id = response
        .headers
        .get("x-request-id")
        .and_then(|header| header.to_str().ok())
        .map(str::to_owned);
    let snapshot = decode(&response)?;
    let id = snapshot
        .get("id")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())
        .ok_or_else(|| ApiError::Stream("background response is missing its ID".to_string()))?
        .to_owned();
    let encoded_id: String = url::form_urlencoded::byte_serialize(id.as_bytes()).collect();
    let path = format!("/responses/{encoded_id}");
    let (sender, receiver) = mpsc::channel(32);
    let cancellation = CancellationToken::new();
    let task_cancellation = cancellation.clone();
    tokio::spawn(async move {
        let run = async {
            if sender
                .send(Ok(ResponseEvent::Created {
                    response_id: Some(id),
                }))
                .await
                .is_err()
            {
                return Ok(());
            }
            let mut snapshot = snapshot;
            while matches!(
                snapshot.get("status").and_then(Value::as_str),
                Some("queued" | "in_progress")
            ) {
                tokio::time::sleep(POLL_INTERVAL).await;
                let response = session
                    .execute(Method::GET, &path, headers.clone(), None)
                    .await?;
                snapshot = decode(&response)?;
            }
            for event in terminal_events(snapshot)? {
                if sender.send(Ok(event)).await.is_err() {
                    break;
                }
            }
            Ok::<(), ApiError>(())
        };
        tokio::select! {
            () = task_cancellation.cancelled() => {},
            result = run => {
                if let Err(error) = result {
                    let _ = sender.send(Err(error)).await;
                }
            }
        }
    });
    Ok(ResponseStream {
        routing_affinity: None,
        rx_event: ResponseStreamReceiver::new(receiver, cancellation),
        upstream_request_id,
        accept_encoding: None,
        capabilities: None,
        interrupt: None,
    })
}

fn decode(response: &Response) -> Result<Value, ApiError> {
    serde_json::from_slice(&response.body)
        .map_err(|err| ApiError::Stream(format!("invalid background response: {err}")))
}

fn terminal_events(snapshot: Value) -> Result<Vec<ResponseEvent>, ApiError> {
    let status = snapshot.get("status").and_then(Value::as_str);
    let kind = match status {
        Some("completed") => "response.completed",
        Some("incomplete") => "response.incomplete",
        Some("failed") => "response.failed",
        Some("cancelled" | "canceled") => {
            return Err(ApiError::Stream(
                "background response was cancelled".to_string(),
            ));
        }
        _ => {
            return Err(ApiError::Stream(format!(
                "unexpected background response status: {status:?}"
            )));
        }
    };

    let mut events = Vec::new();
    if status == Some("completed") {
        let output = snapshot
            .get("output")
            .and_then(Value::as_array)
            .ok_or_else(|| {
                ApiError::Stream("background response is missing its output".to_string())
            })?;
        for item in output {
            let item = serde_json::from_value::<ResponseItem>(item.clone()).map_err(|err| {
                ApiError::Stream(format!("invalid background response item: {err}"))
            })?;
            events.push(ResponseEvent::OutputItemDone(item));
        }
    }
    let event = serde_json::from_value::<ResponsesStreamEvent>(json!({
        "type": kind,
        "response": snapshot,
    }))
    .map_err(|err| ApiError::Stream(format!("invalid background completion: {err}")))?;
    if let Some(event) = process_responses_event(event).map_err(|err| err.into_api_error())? {
        events.push(event);
    }
    Ok(events)
}
