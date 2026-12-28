//! Every error response is a JSON exception with `code` and `description` (WX-081).
//!
//! Handlers build their errors from [`ExceptionResponse`], but not every error comes from a
//! handler: axum's extractors answer a query string that does not deserialise
//! (`resolution-x=abc` for a `u32` field) with a `text/plain` 400 before the handler runs, an
//! unknown path is an empty 404, a wrong method an empty 405, and a few handlers write their
//! own JSON bodies (`status`, `detail`). [`json_errors`] sits on the router and makes all of
//! them the same shape:
//!
//! - a 4xx/5xx body that is not a JSON object becomes the exception for its status, with the
//!   original text as `detail` / `description`;
//! - a JSON object body gains `code` and `description` if it lacks them; every member it
//!   already has is kept.
//!
//! [`panic_response`] is the same body for a handler that panicked (see `main.rs`,
//! `CatchPanicLayer`): a 500 instead of a dropped connection.

use axum::{
    body::Body,
    http::{header, HeaderValue, StatusCode},
    response::Response,
};
use edr_protocol::responses::ExceptionResponse;

/// Error bodies larger than this are replaced rather than read (no error of ours is close).
const MAX_ERROR_BODY: usize = 1 << 20;

/// The JSON exception body for an error response with `status`, given the body a handler or
/// an extractor wrote. `None` when the body is already complete (nothing to rewrite).
pub fn exception_body(status: u16, body: &[u8]) -> Option<Vec<u8>> {
    let reason = || {
        StatusCode::from_u16(status)
            .ok()
            .and_then(|s| s.canonical_reason())
            .unwrap_or("Error")
            .to_string()
    };
    match serde_json::from_slice::<serde_json::Value>(body) {
        Ok(serde_json::Value::Object(mut object)) => {
            let has_code = object.get("code").is_some_and(|c| c.is_string());
            let has_description = object.get("description").is_some_and(|d| d.is_string());
            if has_code && has_description {
                return None;
            }
            if !has_code {
                // a numeric `code` some body may carry is kept under the name it means
                object.insert(
                    "code".to_string(),
                    ExceptionResponse::code_for_status(status).into(),
                );
            }
            if !has_description {
                let description = ["detail", "message", "error", "title"]
                    .iter()
                    .find_map(|key| object.get(*key).and_then(|v| v.as_str()))
                    .map(str::to_string)
                    .unwrap_or_else(reason);
                object.insert("description".to_string(), description.into());
            }
            serde_json::to_vec(&serde_json::Value::Object(object)).ok()
        }
        // plain text (an extractor rejection), nothing at all (unknown route, wrong method),
        // or JSON that is not an object
        _ => {
            let text = String::from_utf8_lossy(body);
            let text = text.trim();
            let detail = if text.is_empty() {
                reason()
            } else {
                text.to_string()
            };
            serde_json::to_vec(&ExceptionResponse::for_status(status, detail)).ok()
        }
    }
}

/// Response middleware (`axum::middleware::map_response`): see the module doc.
pub async fn json_errors(response: Response) -> Response {
    let status = response.status();
    if !(status.is_client_error() || status.is_server_error()) {
        return response;
    }
    let (mut parts, body) = response.into_parts();
    let bytes = axum::body::to_bytes(body, MAX_ERROR_BODY)
        .await
        .unwrap_or_default();
    match exception_body(status.as_u16(), &bytes) {
        Some(rewritten) => {
            parts.headers.remove(header::CONTENT_LENGTH);
            parts.headers.remove(header::CONTENT_ENCODING);
            parts.headers.insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            Response::from_parts(parts, Body::from(rewritten))
        }
        None => Response::from_parts(parts, Body::from(bytes)),
    }
}

/// The 500 a panicking handler is answered with (`CatchPanicLayer::custom`). The panic message
/// goes to the log, not to the client.
pub fn panic_response(panic: Box<dyn std::any::Any + Send + 'static>) -> Response {
    let message = panic
        .downcast_ref::<String>()
        .map(String::as_str)
        .or_else(|| panic.downcast_ref::<&'static str>().copied())
        .unwrap_or("non-string panic payload");
    tracing::error!(panic = message, "request handler panicked");
    let body = serde_json::to_vec(&ExceptionResponse::internal_error(
        "The server failed while answering this request",
    ))
    .unwrap_or_default();
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = StatusCode::INTERNAL_SERVER_ERROR;
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::Query, routing::get, Router};
    use serde::Deserialize;
    use tower::ServiceExt;

    fn json(bytes: &[u8]) -> serde_json::Value {
        serde_json::from_slice(bytes).expect("a JSON body")
    }

    #[test]
    fn plain_text_and_empty_bodies_become_the_exception_of_their_status() {
        let body = exception_body(
            400,
            b"Failed to deserialize query string: resolution-x: invalid digit found in string",
        )
        .unwrap();
        let v = json(&body);
        assert_eq!(v["code"], "InvalidParameterValue");
        assert!(v["description"].as_str().unwrap().contains("resolution-x"));
        assert_eq!(v["detail"], v["description"]);
        assert_eq!(v["status"], 400);

        let v = json(&exception_body(404, b"").unwrap());
        assert_eq!(v["code"], "NotFound");
        assert_eq!(v["description"], "Not Found");
        let v = json(&exception_body(405, b"").unwrap());
        assert_eq!(v["code"], "MethodNotAllowed");
        // JSON that is not an object is not an exception body either
        let v = json(&exception_body(500, b"\"boom\"").unwrap());
        assert_eq!(v["code"], "ServerError");
    }

    #[test]
    fn a_json_error_keeps_its_members_and_gains_code_and_description() {
        // the shape nws-alerts and other hand-written errors use
        let body =
            exception_body(400, br#"{"status":400,"detail":"limit must be a number"}"#).unwrap();
        let v = json(&body);
        assert_eq!(v["status"], 400);
        assert_eq!(v["detail"], "limit must be a number");
        assert_eq!(v["code"], "InvalidParameterValue");
        assert_eq!(v["description"], "limit must be a number");

        // an existing description is kept, only the code is added
        let v =
            json(&exception_body(503, br#"{"description":"warming up","ready":false}"#).unwrap());
        assert_eq!(v["description"], "warming up");
        assert_eq!(v["code"], "ServiceUnavailable");
        assert_eq!(v["ready"], false);

        // already complete: untouched
        let complete = serde_json::to_vec(&ExceptionResponse::not_found("nope")).unwrap();
        assert_eq!(exception_body(404, &complete), None);
    }

    #[derive(Deserialize)]
    struct Typed {
        #[allow(dead_code)]
        #[serde(rename = "resolution-x")]
        resolution_x: Option<u32>,
    }

    fn app() -> Router {
        Router::new()
            .route("/typed", get(|Query(_): Query<Typed>| async { "fine" }))
            .route(
                "/boom",
                get(|| async {
                    if true {
                        panic!("handler bug");
                    }
                    "unreachable"
                }),
            )
            .layer(axum::middleware::map_response(json_errors))
            .layer(tower_http::catch_panic::CatchPanicLayer::custom(
                panic_response,
            ))
    }

    async fn call(uri: &str, method: &str) -> (StatusCode, String, serde_json::Value) {
        let request = axum::http::Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap();
        let response = app().oneshot(request).await.unwrap();
        let status = response.status();
        let content_type = response
            .headers()
            .get(header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or_default()
            .to_string();
        let bytes = axum::body::to_bytes(response.into_body(), MAX_ERROR_BODY)
            .await
            .unwrap();
        let value = serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null);
        (status, content_type, value)
    }

    /// F-EDR-14: `resolution-x=abc` on a typed query field was axum's `text/plain` 400.
    #[tokio::test]
    async fn an_extractor_rejection_is_a_json_exception() {
        let (status, content_type, body) = call("/typed?resolution-x=abc", "GET").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(content_type, "application/json");
        assert_eq!(body["code"], "InvalidParameterValue");
        assert!(body["description"]
            .as_str()
            .unwrap()
            .contains("query string"));
        assert_eq!(body["status"], 400);
    }

    #[tokio::test]
    async fn an_unknown_route_and_a_wrong_method_are_json_exceptions() {
        let (status, content_type, body) = call("/nowhere", "GET").await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(content_type, "application/json");
        assert_eq!(body["code"], "NotFound");

        let (status, content_type, body) = call("/typed", "DELETE").await;
        assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(content_type, "application/json");
        assert_eq!(body["code"], "MethodNotAllowed");
    }

    #[tokio::test]
    async fn a_success_is_left_alone() {
        let request = axum::http::Request::builder()
            .uri("/typed?resolution-x=4")
            .body(Body::empty())
            .unwrap();
        let response = app().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let bytes = axum::body::to_bytes(response.into_body(), 1024)
            .await
            .unwrap();
        assert_eq!(&bytes[..], b"fine");
    }

    /// WX-082: a handler panic is a JSON 500, not a dropped connection.
    #[tokio::test]
    async fn a_panicking_handler_is_a_json_500() {
        let (status, content_type, body) = call("/boom", "GET").await;
        assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
        assert_eq!(content_type, "application/json");
        assert_eq!(body["code"], "ServerError");
        // the panic message is not sent to the client
        assert!(!body.to_string().contains("handler bug"));
    }
}
