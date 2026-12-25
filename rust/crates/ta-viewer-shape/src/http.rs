// SPDX-License-Identifier: GPL-3.0-or-later
//! The HTTP boundary: rewrite the JSON body of a listed route's success response.
use crate::{convert, manifest};
use axum::{
    Router,
    body::{Body, HttpBody as _, to_bytes},
    extract::{Request, State},
    http::{HeaderMap, HeaderValue, Method, StatusCode, header},
    middleware::{self, Next},
    response::{IntoResponse, Response},
};
use chrono::TimeZone;
use tower::ServiceExt;

/// Wrap an application router so both GET and automatic HEAD responses are shaped
/// with matching `Content-Length` and `Content-Type` headers, while explicit HEAD
/// handlers (such as 405 rejections) are preserved untouched.
pub fn wrap(inner: Router) -> Router {
    Router::new()
        .fallback_service(inner.clone())
        .layer(middleware::from_fn_with_state(inner, layer_with_head))
}

async fn layer_with_head(State(inner): State<Router>, request: Request, next: Next) -> Response {
    if request.method() != Method::HEAD {
        return layer(request, next).await;
    }
    let Some(fields) = manifest::route("GET", request.uri().path()) else {
        return next.run(request).await;
    };
    let mut get_request = Request::builder()
        .method(Method::GET)
        .uri(request.uri().clone())
        .version(request.version())
        .body(Body::empty())
        .expect("HEAD request metadata builds a valid GET request");
    *get_request.headers_mut() = request.headers().clone();
    get_request.headers_mut().remove(header::RANGE);

    let response = next.run(request).await;
    let headers = response.headers();
    if !response.status().is_success()
        || !json(headers)
        || headers.contains_key(header::CONTENT_ENCODING)
    {
        return response;
    }
    let response = if response.body().size_hint().exact() == Some(0) {
        match inner.oneshot(get_request).await {
            Ok(get_response) => get_response,
            Err(_) => return response,
        }
    } else {
        response
    };
    let shaped = rewrite(response, fields, &chrono::Local).await;
    let (parts, _) = shaped.into_parts();
    Response::from_parts(parts, Body::empty())
}

/// Axum middleware for the viewer router. Install it inside the CORS and panic layers.
pub async fn layer(request: Request, next: Next) -> Response {
    let method = if request.method() == Method::HEAD {
        "GET"
    } else {
        request.method().as_str()
    };
    let Some(fields) = manifest::route(method, request.uri().path()) else {
        return next.run(request).await;
    };
    let response = next.run(request).await;
    rewrite(response, fields, &chrono::Local).await
}

fn json(headers: &HeaderMap) -> bool {
    headers
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("application/json"))
}

/// Rewrite one response. Every header except `Content-Length` is kept as it is.
/// Bodies without an exact size (streams), non-JSON bodies, encoded bodies and errors pass
/// through untouched, so nothing is buffered that was not already whole in memory.
pub async fn rewrite<Z: TimeZone>(
    response: Response,
    fields: &[manifest::Field],
    zone: &Z,
) -> Response {
    let headers = response.headers();
    if !response.status().is_success()
        || !json(headers)
        || headers.contains_key(header::CONTENT_ENCODING)
    {
        return response;
    }
    let Some(size) = response.body().size_hint().exact() else {
        ta_say::say!(
            Warn,
            "web.main",
            "v10 shape: a listed route answered with a stream; sent unchanged"
        );
        return response;
    };
    // A listed handler already built the entire JSON page. Bound collection
    // by that page's exact length so field types never depend on page size.
    let limit = usize::try_from(size).unwrap_or(usize::MAX);
    let (mut parts, body) = response.into_parts();
    let Ok(bytes) = to_bytes(body, limit).await else {
        // The body was already consumed, so the original cannot be sent any more.
        ta_say::say!(
            Error,
            "web.main",
            "v10 shape: a listed response body could not be read"
        );
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            axum::Json(serde_json::json!({"detail": "Internal server error"})),
        )
            .into_response();
    };
    let Ok(mut value) = serde_json::from_slice::<serde_json::Value>(&bytes) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    let outcome = convert::apply(&mut value, fields, zone);
    crate::report("response", &outcome);
    if !outcome.changed {
        return Response::from_parts(parts, Body::from(bytes));
    }
    let Ok(out) = serde_json::to_vec(&value) else {
        return Response::from_parts(parts, Body::from(bytes));
    };
    if parts.headers.contains_key(header::CONTENT_LENGTH) {
        parts
            .headers
            .insert(header::CONTENT_LENGTH, HeaderValue::from(out.len()));
    }
    Response::from_parts(parts, Body::from(out))
}
