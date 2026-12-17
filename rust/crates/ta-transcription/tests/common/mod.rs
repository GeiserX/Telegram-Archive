use serde_json::Value;
use std::time::Duration;
use ta_transcription::*;
use wiremock::{
    Mock, MockServer, ResponseTemplate,
    matchers::{method, path},
};

pub fn client(server: &MockServer, options: Value) -> TranscriptionClient {
    TranscriptionClient::with_timing(
        &format!("{}/base/?discard=yes#fragment", server.uri()),
        "synthetic",
        serde_json::from_value(options).unwrap(),
        Timing {
            interval: Duration::ZERO,
            backoffs: [Duration::ZERO; 2],
            ..Timing::default()
        },
    )
    .unwrap()
}
pub async fn reply(server: &MockServer, verb: &str, route: &str, status: u16, body: Value) {
    Mock::given(method(verb))
        .and(path(format!("/base{route}")))
        .respond_with(ResponseTemplate::new(status).set_body_json(body))
        .up_to_n_times(1)
        .expect(1)
        .mount(server)
        .await;
}
