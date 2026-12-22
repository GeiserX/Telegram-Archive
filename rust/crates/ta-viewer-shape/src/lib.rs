// SPDX-License-Identifier: GPL-3.0-or-later
//! The v10 API shape: every timestamp in UTC with a `Z`, every boolean as a JSON boolean.
//!
//! The viewer's handlers keep writing the 9.14.2 payloads the parity harness compares.
//! This crate rewrites the listed fields at the two places a payload leaves the viewer:
//! the HTTP response ([`http::layer`]) and the WebSocket frame ([`frame`]). The list is
//! `docs/rust-rewrite/API-10.md`, kept equal to `rust/parity/viewer/v10_shapes.py`.
//!
//! Request parsing, `raw_data`, exports, streams, non-JSON bodies and error responses are
//! never touched. A listed field holding a value v10 has no rule for is sent as it was and
//! reported on standard error by its path only, never by its value.
#![deny(clippy::print_stderr)]
#![cfg_attr(test, allow(clippy::print_stderr))]
pub mod convert;
pub mod http;
pub mod manifest;

pub use convert::{Outcome, apply, canonical};
pub use http::{layer, wrap};

use serde_json::Value;

/// Rewrite one outgoing WebSocket frame in place. Control frames and frame types with no
/// listed field are left as they are. Local times are read in this process's zone (`TZ`),
/// the zone the backup's listener wrote them in.
pub fn frame(value: &mut Value) {
    frame_in(value, &chrono::Local);
}

/// [`frame`] with an explicit backup zone.
pub fn frame_in<Z: chrono::TimeZone>(value: &mut Value, zone: &Z) -> Outcome {
    let kind = value
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let fields = manifest::frame(kind);
    let outcome = apply(value, fields, zone);
    report("frame", &outcome);
    outcome
}

/// Rewrite a route's success payload in place, as the HTTP layer does.
pub fn route_in<Z: chrono::TimeZone>(
    method: &str,
    path: &str,
    value: &mut Value,
    zone: &Z,
) -> Outcome {
    manifest::route(method, path).map_or_else(Outcome::default, |fields| apply(value, fields, zone))
}

pub(crate) fn report(place: &str, outcome: &Outcome) {
    if let Some(first) = outcome.problems.first() {
        ta_say::err!(
            "v10 shape: {} value(s) in a {place} sent unchanged; first at {first}",
            outcome.problems.len()
        );
    }
}

#[cfg(test)]
mod tests;
