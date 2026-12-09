//! Voice transcription: provider HTTP clients, the akou job path, transcript
//! rows, drain/backfill helpers and the web-visible status helpers.
//!
//! Behaviour follows `telegram_archive/transcription.py`,
//! `transcription_contract.py` and `transcription_providers/*.py`. PII rule:
//! no URL, bearer key, media id, file name or transcript text is logged:
//! counts, reasons and error types only.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::NaiveDateTime;
use serde::Serialize;
use serde_json::{Map, Value, json};

use crate::config::Config;
use crate::db::{Bind, Database};
use crate::telegram::notify::{self, NotificationType};
use crate::util;

pub use crate::message_utils::is_transcribable;

pub const SOURCE_SYNC: &str = "openai";
pub const SOURCE_AKOU: &str = "akou";
pub const DEFAULT_SYNC_MODEL: &str = "whisper-1";
pub const DEFAULT_RETAIN_DAYS: i64 = 7;
pub const STALE_QUEUED_MINUTES: i64 = 10;
pub const OPENAI_UPLOAD_MB: i64 = 25;
pub const DEFAULT_UPLOAD_MB: i64 = 500;
pub const PROBE_WAIT_HOURS: i64 = 1;
pub const MAX_EVENT_PAGES: usize = 20;
pub const PROVIDER_POLL_SECONDS: u64 = 3;
pub const OPTIONS_MISMATCH: &str = "options_mismatch";
pub const NO_AUDIO_TRACK: &str = "no_audio_track";
pub const TOO_LARGE: &str = "too_large";
pub const UPLOAD_TOO_LARGE: &str = "upload_too_large";

pub const TRANSCRIPT_STATUS_RANK: &[(&str, i64)] = &[
    ("queued", 0),
    ("running", 1),
    ("done", 2),
    ("failed", 2),
    ("skipped", 2),
];
pub const TRANSCRIPT_OPEN_STATUSES: &[&str] = &["queued", "running"];
pub const TRANSCRIPT_TERMINAL_STATUSES: &[&str] = &["done", "failed", "skipped"];
pub const TRANSCRIPT_FILE_ERRORS: &[&str] = &["file_missing", "file_unreadable"];
pub const TRANSCRIPT_SERVER_ERRORS: &[&str] = &[
    "engine_unavailable",
    "models_missing",
    "model_download_failed",
    "not_found",
    "expired",
    "invalid_job",
    "invalid_json",
];
pub const TRANSCRIPT_MAX_FAILED_ROWS: i64 = 3;
pub const TRANSCRIPT_MAX_ANY_FAILED_ROWS: i64 = 10;

pub const TRANSCRIPTION_EVENTS_CURSOR_KEY: &str = "transcription.events_cursor";
pub const TRANSCRIPTION_SERVER_KEY: &str = "transcription.server";

const SENT_AS_STORED: &[&str] = &["voice", "audio"];
const CONFIG_REFUSALS: &[&str] = &["preset_unavailable", "callback_not_allowed"];

// ---------------------------------------------------------------------------
// Errors and server description
// ---------------------------------------------------------------------------

/// A transcription request that failed. `reason` is safe to store and log.
#[derive(Debug, Clone)]
pub struct TranscriptionError {
    pub reason: String,
    pub transient: bool,
    pub stalled: bool,
    pub status: Option<u16>,
}

impl TranscriptionError {
    pub fn new(reason: impl Into<String>) -> Self {
        Self {
            reason: reason.into(),
            transient: false,
            stalled: false,
            status: None,
        }
    }

    pub fn transient(reason: impl Into<String>, stalled: bool) -> Self {
        Self {
            reason: reason.into(),
            transient: true,
            stalled,
            status: None,
        }
    }

    pub fn with_status(reason: impl Into<String>, status: u16) -> Self {
        Self {
            reason: reason.into(),
            transient: false,
            stalled: false,
            status: Some(status),
        }
    }

    fn is_server_refusal(&self) -> bool {
        matches!(self.status, Some(401 | 402 | 403 | 429))
            || CONFIG_REFUSALS.contains(&self.reason.as_str())
    }

    fn is_server_failure(&self) -> bool {
        self.status.map(|status| status >= 500).unwrap_or(false)
    }
}

impl std::fmt::Display for TranscriptionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.reason)
    }
}

impl std::error::Error for TranscriptionError {}

pub type TranscriptionResult<T> = std::result::Result<T, TranscriptionError>;

/// What `GET /v1/server` said. An empty name means "not akou; synchronous".
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub jobs: bool,
    pub retain_days: i64,
}

impl Default for ServerInfo {
    fn default() -> Self {
        Self {
            name: String::new(),
            version: String::new(),
            jobs: false,
            retain_days: DEFAULT_RETAIN_DAYS,
        }
    }
}

impl ServerInfo {
    pub fn job_path(&self) -> bool {
        self.name == SOURCE_AKOU && self.jobs
    }
}

/// The HTTP client's provider selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProviderKind {
    OpenAi,
    AssemblyAi,
    Deepgram,
    ElevenLabs,
}

impl ProviderKind {
    pub fn name(self) -> &'static str {
        match self {
            ProviderKind::OpenAi => "openai",
            ProviderKind::AssemblyAi => "assemblyai",
            ProviderKind::Deepgram => "deepgram",
            ProviderKind::ElevenLabs => "elevenlabs",
        }
    }

    pub fn parse(name: &str) -> ProviderKind {
        match name {
            "assemblyai" => ProviderKind::AssemblyAi,
            "deepgram" => ProviderKind::Deepgram,
            "elevenlabs" => ProviderKind::ElevenLabs,
            _ => ProviderKind::OpenAi,
        }
    }

    pub fn default_model(self) -> &'static str {
        match self {
            ProviderKind::OpenAi => DEFAULT_SYNC_MODEL,
            ProviderKind::AssemblyAi => "",
            ProviderKind::Deepgram => "nova-3",
            ProviderKind::ElevenLabs => "scribe_v2",
        }
    }

    pub fn diarizes(self) -> bool {
        matches!(
            self,
            ProviderKind::AssemblyAi | ProviderKind::Deepgram | ProviderKind::ElevenLabs
        )
    }

    pub fn auth_headers(self, key: &str) -> Vec<(String, String)> {
        match self {
            ProviderKind::OpenAi => vec![("Authorization".to_string(), format!("Bearer {key}"))],
            ProviderKind::AssemblyAi => vec![("Authorization".to_string(), key.to_string())],
            ProviderKind::Deepgram => vec![("Authorization".to_string(), format!("Token {key}"))],
            ProviderKind::ElevenLabs => vec![("xi-api-key".to_string(), key.to_string())],
        }
    }
}

pub fn is_native_provider(name: &str) -> bool {
    matches!(name, "assemblyai" | "deepgram" | "elevenlabs")
}

// ---------------------------------------------------------------------------
// HTTP plumbing
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct UploadSpec {
    path: PathBuf,
    filename: String,
    mime: String,
}

#[derive(Debug, Clone)]
enum RequestBody {
    None,
    Json(Value),
    Raw(UploadSpec),
    Multipart {
        fields: Vec<(String, String)>,
        file: Option<UploadSpec>,
    },
}

#[derive(Debug, Clone)]
struct RequestSpec {
    method: reqwest::Method,
    path: String,
    timeout: Duration,
    query: Vec<(String, String)>,
    headers: Vec<(String, String)>,
    body: RequestBody,
}

impl RequestSpec {
    fn new(method: reqwest::Method, path: &str, timeout: Duration) -> Self {
        Self {
            method,
            path: path.to_string(),
            timeout,
            query: Vec::new(),
            headers: Vec::new(),
            body: RequestBody::None,
        }
    }

    fn query(mut self, query: Vec<(String, String)>) -> Self {
        self.query = query;
        self
    }

    fn header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    fn json(mut self, value: Value) -> Self {
        self.body = RequestBody::Json(value);
        self
    }

    fn raw(mut self, upload: UploadSpec) -> Self {
        self.body = RequestBody::Raw(upload);
        self
    }

    fn multipart(mut self, fields: Vec<(String, String)>, file: Option<UploadSpec>) -> Self {
        self.body = RequestBody::Multipart { fields, file };
        self
    }
}

fn base_url(raw: &str) -> Option<String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }
    let parsed = url::Url::parse(raw).ok()?;
    if parsed.scheme() != "http" && parsed.scheme() != "https" {
        return None;
    }
    let host = parsed.host_str()?;
    let port = parsed
        .port()
        .map(|port| format!(":{port}"))
        .unwrap_or_default();
    let path = parsed.path().trim_end_matches('/');
    Some(format!("{}://{}{}{}", parsed.scheme(), host, port, path))
}

fn safe_code(value: &str) -> bool {
    let bytes = value.as_bytes();
    if bytes.is_empty() || bytes.len() > 64 || !bytes[0].is_ascii_lowercase() {
        return false;
    }
    bytes
        .iter()
        .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit() || *byte == b'_')
}

fn error_code(body: &str, status: u16) -> String {
    let Ok(payload) = serde_json::from_str::<Value>(body) else {
        return format!("HTTP {status}");
    };
    let mut value = payload.get("error");
    if let Some(Value::Object(map)) = value {
        value = map.get("code");
    }
    match value.and_then(Value::as_str) {
        Some(code) if safe_code(code) => code.to_string(),
        _ => format!("HTTP {status}"),
    }
}

fn map_reqwest_error(error: &reqwest::Error) -> TranscriptionError {
    if error.is_connect() {
        TranscriptionError::transient("ConnectError", false)
    } else if error.is_timeout() {
        TranscriptionError::transient("TimeoutException", true)
    } else {
        TranscriptionError::transient("TransportError", true)
    }
}

/// The HTTP client: bounded attempts, no redirects, per-call timeouts.
pub struct TranscriptionClient {
    base_url: String,
    pub provider_name: String,
    pub provider: ProviderKind,
    pub headers: Vec<(String, String)>,
    pub model: String,
    pub preset: String,
    pub language: String,
    pub diarize: bool,
    pub verbose: bool,
    pub answered: bool,
    pub file_refusals: i64,
    http: reqwest::Client,
}

impl TranscriptionClient {
    pub const ATTEMPTS: usize = 3;
    pub const BACKOFFS: [u64; 2] = [1, 4];
    pub const DETECT_TIMEOUT_SECONDS: u64 = 15;
    pub const CONNECT_TIMEOUT_SECONDS: u64 = 30;
    pub const UPLOAD_TIMEOUT_SECONDS: u64 = 120;
    pub const SYNC_RESPONSE_TIMEOUT_SECONDS: u64 = 600;
    pub const POLL_TIMEOUT_SECONDS: u64 = 60;

    pub fn new(config: &Config) -> Self {
        let base = base_url(&config.transcription_url).unwrap_or_default();
        let provider_name = if config.transcription_provider.trim().is_empty() {
            "auto".to_string()
        } else {
            config.transcription_provider.clone()
        };
        let provider = ProviderKind::parse(&provider_name);
        let mut headers = Vec::new();
        if !config.transcription_api_key.is_empty() {
            headers = provider.auth_headers(&config.transcription_api_key);
        }
        let model = if config.transcription_model.is_empty() {
            provider.default_model().to_string()
        } else {
            config.transcription_model.clone()
        };
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(Self::CONNECT_TIMEOUT_SECONDS))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_else(|_| reqwest::Client::new());
        Self {
            base_url: base,
            provider_name,
            provider,
            headers,
            model,
            preset: config.transcription_preset.clone(),
            language: config.transcription_language.clone(),
            diarize: config.transcription_diarize,
            verbose: true,
            answered: false,
            file_refusals: 0,
            http,
        }
    }

    pub fn configured(&self) -> bool {
        !self.base_url.is_empty()
    }

    pub fn sync_source(&self) -> String {
        if is_native_provider(&self.provider_name) {
            self.provider_name.clone()
        } else {
            SOURCE_SYNC.to_string()
        }
    }

    pub fn answer_source(&self, server: &ServerInfo) -> String {
        if server.job_path() {
            SOURCE_AKOU.to_string()
        } else {
            self.sync_source()
        }
    }

    pub fn diarizes(&self, server: &ServerInfo) -> bool {
        server.job_path() || (is_native_provider(&self.provider_name) && self.provider.diarizes())
    }

    pub fn job_options(&self) -> Value {
        json!({
            "preset": if self.preset.is_empty() { "auto" } else { self.preset.as_str() },
            "language": if self.language.is_empty() { "auto" } else { self.language.as_str() },
            "diarize": self.diarize,
        })
    }

    pub fn request_options(&self, server: &ServerInfo, config: &Config) -> Value {
        if server.job_path() {
            return self.job_options();
        }
        let mut map = Map::new();
        map.insert(
            "provider".to_string(),
            Value::String(self.provider_name.clone()),
        );
        map.insert("model".to_string(), Value::String(self.sync_model(server)));
        map.insert(
            "language".to_string(),
            Value::String(if self.language.is_empty() {
                "auto".to_string()
            } else {
                self.language.clone()
            }),
        );
        map.insert(
            "diarize".to_string(),
            Value::Bool(self.diarize && self.diarizes(server)),
        );
        let prompt = if is_native_provider(&self.provider_name) {
            String::new()
        } else {
            prompt_for(config).unwrap_or_default()
        };
        map.insert("prompt".to_string(), Value::String(prompt));
        let host = self
            .base_url
            .split("://")
            .nth(1)
            .unwrap_or("")
            .split('/')
            .next()
            .unwrap_or("")
            .to_ascii_lowercase();
        map.insert("host".to_string(), Value::String(host));
        Value::Object(map)
    }

    pub fn sync_model(&self, server: &ServerInfo) -> String {
        if server.name == SOURCE_AKOU && !self.preset.is_empty() {
            return self.preset.clone();
        }
        self.model.clone()
    }

    fn sync_timeout(&self) -> Duration {
        Duration::from_secs(Self::SYNC_RESPONSE_TIMEOUT_SECONDS)
    }

    fn poll_timeout(&self) -> Duration {
        Duration::from_secs(Self::POLL_TIMEOUT_SECONDS)
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    fn apply_common_headers(
        &self,
        mut request: reqwest::RequestBuilder,
    ) -> reqwest::RequestBuilder {
        for (name, value) in &self.headers {
            request = request.header(name.as_str(), value.as_str());
        }
        request
    }

    async fn send_once(&self, spec: &RequestSpec) -> TranscriptionResult<reqwest::Response> {
        let mut builder = self
            .http
            .request(spec.method.clone(), self.url(&spec.path))
            .timeout(spec.timeout);
        for (name, value) in &spec.headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        if !spec.query.is_empty() {
            builder = builder.query(&spec.query);
        }
        builder = self.apply_common_headers(builder);
        builder = match &spec.body {
            RequestBody::None => builder,
            RequestBody::Json(value) => builder.json(value),
            RequestBody::Raw(upload) => {
                let metadata = std::fs::metadata(&upload.path)
                    .map_err(|_| TranscriptionError::new("file_missing"))?;
                let file = std::fs::File::open(&upload.path)
                    .map_err(|_| TranscriptionError::new("file_unreadable"))?;
                builder
                    .header("Content-Type", upload.mime.as_str())
                    .header("Content-Length", metadata.len().to_string())
                    .body(reqwest::Body::from(tokio::fs::File::from_std(file)))
            }
            RequestBody::Multipart { fields, file } => {
                let mut form = reqwest::multipart::Form::new();
                for (name, value) in fields {
                    form = form.text(name.clone(), value.clone());
                }
                if let Some(upload) = file {
                    let metadata = std::fs::metadata(&upload.path)
                        .map_err(|_| TranscriptionError::new("file_missing"))?;
                    let file = std::fs::File::open(&upload.path)
                        .map_err(|_| TranscriptionError::new("file_unreadable"))?;
                    let part = reqwest::multipart::Part::stream_with_length(
                        reqwest::Body::from(tokio::fs::File::from_std(file)),
                        metadata.len(),
                    )
                    .file_name(upload.filename.clone());
                    let part = if reqwest::header::HeaderValue::from_str(&upload.mime).is_ok() {
                        part.mime_str(&upload.mime)
                            .map_err(|_| TranscriptionError::new("invalid_mime"))?
                    } else {
                        part
                    };
                    form = form.part("file", part);
                }
                builder.multipart(form)
            }
        };
        builder
            .send()
            .await
            .map_err(|error| map_reqwest_error(&error))
    }

    /// One request with bounded attempts; the first answer not 429/5xx.
    async fn send(&self, spec: &RequestSpec) -> TranscriptionResult<reqwest::Response> {
        let mut reason = "unknown".to_string();
        let mut transient = false;
        let mut stalled = false;
        let mut status: Option<u16> = None;
        for attempt in 0..Self::ATTEMPTS {
            match self.send_once(spec).await {
                Ok(response) => {
                    transient = false;
                    stalled = false;
                    let code = response.status().as_u16();
                    if code != 429 && code < 500 {
                        return Ok(response);
                    }
                    status = Some(code);
                    reason = format!("HTTP {code}");
                }
                Err(error) => {
                    reason = error.reason;
                    transient = error.transient;
                    stalled = error.stalled;
                    status = error.status;
                    if stalled && spec.method == reqwest::Method::POST {
                        break;
                    }
                }
            }
            if attempt + 1 < Self::ATTEMPTS {
                let seconds = Self::BACKOFFS[attempt.min(Self::BACKOFFS.len() - 1)];
                tokio::time::sleep(Duration::from_secs(seconds)).await;
            }
        }
        Err(TranscriptionError {
            reason,
            transient,
            stalled,
            status,
        })
    }

    async fn request_json_spec(&self, spec: &RequestSpec) -> TranscriptionResult<Value> {
        let response = self.send(spec).await?;
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        if status >= 300 {
            return Err(TranscriptionError::with_status(
                error_code(&body, status),
                status,
            ));
        }
        let payload: Value =
            serde_json::from_str(&body).map_err(|_| TranscriptionError::new("invalid_json"))?;
        if !payload.is_object() {
            return Err(TranscriptionError::new("invalid_json"));
        }
        Ok(payload)
    }

    async fn get_json(
        &self,
        path: &str,
        query: Vec<(String, String)>,
    ) -> TranscriptionResult<Value> {
        let spec = RequestSpec::new(reqwest::Method::GET, path, self.poll_timeout()).query(query);
        let response = self.send(&spec).await?;
        let status = response.status().as_u16();
        let body = response.text().await.unwrap_or_default();
        if status == 404 {
            return Err(TranscriptionError::with_status("not_found", 404));
        }
        if status >= 300 {
            return Err(TranscriptionError::with_status(
                error_code(&body, status),
                status,
            ));
        }
        let payload: Value =
            serde_json::from_str(&body).map_err(|_| TranscriptionError::new("invalid_json"))?;
        if !payload.is_object() {
            return Err(TranscriptionError::new("invalid_json"));
        }
        Ok(payload)
    }
}

// ---------------------------------------------------------------------------
// Provider request construction
// ---------------------------------------------------------------------------

fn mime_for(filename: &str) -> String {
    mime_guess::from_path(filename)
        .first_or_octet_stream()
        .to_string()
}

fn upload_spec(path: &Path, filename: &str) -> UploadSpec {
    UploadSpec {
        path: path.to_path_buf(),
        filename: filename.to_string(),
        mime: mime_for(filename),
    }
}

impl TranscriptionClient {
    /// `GET /v1/server` once per run. Native providers never ask.
    pub async fn detect_server(&self) -> TranscriptionResult<ServerInfo> {
        if is_native_provider(&self.provider_name) {
            return Ok(ServerInfo {
                name: self.provider_name.clone(),
                ..ServerInfo::default()
            });
        }
        if self.provider_name == "openai" {
            return Ok(ServerInfo::default());
        }
        let spec = RequestSpec::new(
            reqwest::Method::GET,
            "/v1/server",
            Duration::from_secs(Self::DETECT_TIMEOUT_SECONDS),
        );
        let response = self.send(&spec).await?;
        if response.status().as_u16() != 200 {
            return Ok(ServerInfo::default());
        }
        let Ok(payload) = response.json::<Value>().await else {
            return Ok(ServerInfo::default());
        };
        if !payload.is_object() {
            return Ok(ServerInfo::default());
        }
        let name = payload.get("name").and_then(Value::as_str).unwrap_or("");
        let version = payload
            .get("version")
            .map(|value| match value {
                Value::String(text) => text.clone(),
                Value::Number(number) => number.to_string(),
                _ => String::new(),
            })
            .unwrap_or_default();
        let jobs = payload
            .get("capabilities")
            .and_then(|value| value.get("jobs"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        let retain_days = payload
            .get("retain_days")
            .and_then(Value::as_i64)
            .filter(|days| *days >= 1)
            .unwrap_or(DEFAULT_RETAIN_DAYS);
        Ok(ServerInfo {
            name: name.to_string(),
            version,
            jobs,
            retain_days,
        })
    }

    /// `POST /v1/audio/transcriptions` with `verbose_json`, as the OpenAI adapter.
    async fn openai_transcribe(
        &mut self,
        upload: &Path,
        filename: &str,
        model: &str,
        prompt: Option<&str>,
        verbose: bool,
    ) -> TranscriptionResult<Value> {
        let mut fields = vec![
            ("model".to_string(), model.to_string()),
            (
                "response_format".to_string(),
                if verbose { "verbose_json" } else { "json" }.to_string(),
            ),
        ];
        if verbose {
            fields.push(("timestamp_granularities[]".to_string(), "word".to_string()));
            fields.push((
                "timestamp_granularities[]".to_string(),
                "segment".to_string(),
            ));
        }
        if !self.language.is_empty() {
            fields.push(("language".to_string(), self.language.clone()));
        }
        if let Some(prompt) = prompt.filter(|value| !value.is_empty()) {
            fields.push(("prompt".to_string(), prompt.to_string()));
        }
        let spec = RequestSpec::new(
            reqwest::Method::POST,
            "/v1/audio/transcriptions",
            self.sync_timeout(),
        )
        .multipart(fields, Some(upload_spec(upload, filename)));
        self.request_json_spec(&spec).await
    }
}

impl TranscriptionClient {
    /// The provider's synchronous transcription request (`POST` and parse).
    async fn provider_transcribe(
        &mut self,
        upload: &Path,
        filename: &str,
        model: &str,
        prompt: Option<&str>,
    ) -> TranscriptionResult<TranscriptColumns> {
        match self.provider {
            ProviderKind::OpenAi => {
                let verbose = self.verbose;
                match self
                    .openai_transcribe(upload, filename, model, prompt, verbose)
                    .await
                {
                    Ok(payload) => Ok(result_columns(&payload, model)),
                    Err(error) if error.status == Some(400) && verbose => {
                        let payload = self
                            .openai_transcribe(upload, filename, model, prompt, false)
                            .await?;
                        self.verbose = false;
                        Ok(result_columns(&payload, model))
                    }
                    Err(error) => Err(error),
                }
            }
            ProviderKind::ElevenLabs => self.elevenlabs_transcribe(upload, filename, model).await,
            ProviderKind::Deepgram => self.deepgram_transcribe(upload, filename, model).await,
            ProviderKind::AssemblyAi => self.assemblyai_transcribe(upload, model).await,
        }
    }

    async fn elevenlabs_transcribe(
        &self,
        upload: &Path,
        filename: &str,
        model: &str,
    ) -> TranscriptionResult<TranscriptColumns> {
        let mut fields = vec![
            ("model_id".to_string(), model.to_string()),
            ("timestamps_granularity".to_string(), "word".to_string()),
            (
                "diarize".to_string(),
                if self.diarize { "true" } else { "false" }.to_string(),
            ),
        ];
        if !self.language.is_empty() {
            fields.push(("language_code".to_string(), self.language.clone()));
        }
        let spec = RequestSpec::new(
            reqwest::Method::POST,
            "/v1/speech-to-text",
            self.sync_timeout(),
        )
        .multipart(fields, Some(upload_spec(upload, filename)));
        let payload = self.request_json_spec(&spec).await?;
        let raw_words: Vec<Value> = dicts(payload.get("words"))
            .into_iter()
            .filter(|word| word.get("type").and_then(Value::as_str).unwrap_or("word") == "word")
            .collect();
        let words: Vec<Value> = raw_words
            .iter()
            .map(|word| {
                json!({
                    "w": word.get("text").cloned().unwrap_or(Value::Null),
                    "s": number_from_value(word.get("start")),
                    "e": number_from_value(word.get("end")),
                    "c": Value::Null,
                })
            })
            .collect();
        let speakers: Vec<Option<String>> = raw_words
            .iter()
            .map(|word| {
                word.get("speaker_id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .collect();
        let segments = segments_from_words(&words, &speakers);
        Ok(TranscriptColumns {
            text: payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            language: language_tag(payload.get("language_code").and_then(Value::as_str)),
            language_confidence: number_from_value(payload.get("language_probability")),
            duration_s: number_from_value(payload.get("audio_duration_secs")),
            confidence: None,
            words,
            segments,
            models: vec![model.to_string()],
        })
    }

    async fn deepgram_transcribe(
        &self,
        upload: &Path,
        filename: &str,
        model: &str,
    ) -> TranscriptionResult<TranscriptColumns> {
        let mut query = vec![
            ("model".to_string(), model.to_string()),
            ("smart_format".to_string(), "true".to_string()),
        ];
        if !self.language.is_empty() {
            query.push(("language".to_string(), self.language.clone()));
        } else {
            query.push(("detect_language".to_string(), "true".to_string()));
        }
        if self.diarize {
            query.push(("diarize_model".to_string(), "latest".to_string()));
        }
        let spec = RequestSpec::new(reqwest::Method::POST, "/v1/listen", self.sync_timeout())
            .query(query)
            .raw(upload_spec(upload, filename));
        let payload = self.request_json_spec(&spec).await?;
        let results = payload
            .get("results")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let channels = dicts(results.get("channels"));
        let channel = channels
            .first()
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let alternatives = dicts(channel.get("alternatives"));
        let best = alternatives
            .first()
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let raw_words = dicts(best.get("words"));
        let words: Vec<Value> = raw_words
            .iter()
            .map(|word| {
                let punctuated = word.get("punctuated_word").and_then(Value::as_str);
                json!({
                    "w": punctuated.map(Value::from).unwrap_or_else(|| word.get("word").cloned().unwrap_or(Value::Null)),
                    "s": number_from_value(word.get("start")),
                    "e": number_from_value(word.get("end")),
                    "c": number_from_value(word.get("confidence")),
                })
            })
            .collect();
        let speakers: Vec<Option<String>> = raw_words
            .iter()
            .map(|word| {
                word.get("speaker")
                    .and_then(|value| match value {
                        Value::Number(number) => Some(number.to_string()),
                        Value::String(text) => Some(text.clone()),
                        _ => None,
                    })
                    .or_else(|| {
                        word.get("speaker")
                            .and_then(Value::as_i64)
                            .map(|value| value.to_string())
                    })
            })
            .collect();
        let metadata = payload
            .get("metadata")
            .filter(|value| value.is_object())
            .cloned()
            .unwrap_or_else(|| Value::Object(Map::new()));
        let detected = channel.get("detected_language").and_then(Value::as_str);
        let language = language_tag(detected).or_else(|| {
            if self.language.is_empty() {
                None
            } else {
                language_tag(Some(&self.language))
            }
        });
        let segments = segments_from_words(&words, &speakers);
        Ok(TranscriptColumns {
            text: best
                .get("transcript")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_string(),
            language,
            language_confidence: number_from_value(channel.get("language_confidence")),
            duration_s: number_from_value(metadata.get("duration")),
            confidence: number_from_value(best.get("confidence")),
            segments,
            words,
            models: vec![model.to_string()],
        })
    }

    async fn assemblyai_transcribe(
        &mut self,
        upload: &Path,
        model: &str,
    ) -> TranscriptionResult<TranscriptColumns> {
        let work = async {
            let filename = upload
                .file_name()
                .and_then(|value| value.to_str())
                .unwrap_or("audio");
            let spec = RequestSpec::new(reqwest::Method::POST, "/v2/upload", self.sync_timeout())
                .raw(UploadSpec {
                    path: upload.to_path_buf(),
                    filename: filename.to_string(),
                    mime: "application/octet-stream".to_string(),
                });
            let uploaded = self.request_json_spec(&spec).await?;
            let audio_url = uploaded
                .get("upload_url")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| TranscriptionError::new("invalid_json"))?;
            let mut request = json!({
                "audio_url": audio_url,
                "speaker_labels": self.diarize,
            });
            if let Some(object) = request.as_object_mut() {
                if !self.language.is_empty() {
                    object.insert(
                        "language_code".to_string(),
                        Value::String(self.language.clone()),
                    );
                } else {
                    object.insert("language_detection".to_string(), Value::Bool(true));
                }
                if !model.is_empty() {
                    object.insert("speech_models".to_string(), json!([model]));
                }
            }
            let spec =
                RequestSpec::new(reqwest::Method::POST, "/v2/transcript", self.poll_timeout())
                    .json(request);
            let mut job = self.request_json_spec(&spec).await?;
            let job_id = job
                .get("id")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| TranscriptionError::new("invalid_json"))?
                .to_string();
            let path = format!("/v2/transcript/{}", urlencoding::encode(&job_id));
            loop {
                match job.get("status").and_then(Value::as_str) {
                    Some("completed") | Some("error") => break,
                    _ => {}
                }
                tokio::time::sleep(Duration::from_secs(PROVIDER_POLL_SECONDS)).await;
                job = self.get_json(&path, Vec::new()).await?;
            }
            if job.get("status").and_then(Value::as_str) == Some("error") {
                return Err(TranscriptionError::new("failed"));
            }
            Ok(assemblyai_columns(&job, model))
        };
        match tokio::time::timeout(
            Duration::from_secs(Self::SYNC_RESPONSE_TIMEOUT_SECONDS),
            work,
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(TranscriptionError::transient("timeout", true)),
        }
    }
}

fn assemblyai_seconds(value: Option<&Value>) -> Option<f64> {
    number_from_value(value).map(|millis| millis / 1000.0)
}

fn assemblyai_columns(job: &Value, model: &str) -> TranscriptColumns {
    let words: Vec<Value> = dicts(job.get("words"))
        .into_iter()
        .map(|word| {
            json!({
                "w": word.get("text").cloned().unwrap_or(Value::Null),
                "s": assemblyai_seconds(word.get("start")),
                "e": assemblyai_seconds(word.get("end")),
                "c": number_from_value(word.get("confidence")),
            })
        })
        .collect();
    let segments: Vec<Value> = dicts(job.get("utterances"))
        .into_iter()
        .map(|utterance| {
            json!({
                "s": assemblyai_seconds(utterance.get("start")),
                "e": assemblyai_seconds(utterance.get("end")),
                "text": utterance.get("text").and_then(Value::as_str).unwrap_or_default(),
                "speaker": utterance.get("speaker").filter(|value| value.is_string()).cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    let language = job
        .get("language_code")
        .and_then(Value::as_str)
        .map(|code| code.replace('_', "-"));
    TranscriptColumns {
        text: job
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        language: language_tag(language.as_deref()),
        language_confidence: number_from_value(job.get("language_confidence")),
        duration_s: number_from_value(job.get("audio_duration")),
        confidence: number_from_value(job.get("confidence")),
        words,
        segments,
        models: if model.is_empty() {
            Vec::new()
        } else {
            vec![model.to_string()]
        },
    }
}

// ---------------------------------------------------------------------------
// Result parsing / contract helpers
// ---------------------------------------------------------------------------

fn number_from_value(value: Option<&Value>) -> Option<f64> {
    match value? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse::<f64>().ok(),
        _ => None,
    }
}

fn dicts(value: Option<&Value>) -> Vec<Value> {
    value
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .cloned()
                .collect()
        })
        .unwrap_or_default()
}

fn json_number(value: Option<f64>) -> Value {
    value
        .and_then(serde_json::Number::from_f64)
        .map(Value::Number)
        .unwrap_or(Value::Null)
}

/// A provider's answer in the row's column shape.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct TranscriptColumns {
    pub text: String,
    pub language: Option<String>,
    pub language_confidence: Option<f64>,
    pub duration_s: Option<f64>,
    pub confidence: Option<f64>,
    pub words: Vec<Value>,
    pub segments: Vec<Value>,
    pub models: Vec<String>,
}

fn speaker_of(segment: &Value) -> Option<String> {
    for key in ["speaker", "speaker_id"] {
        if let Some(value) = segment.get(key).and_then(Value::as_str) {
            return Some(value.to_string());
        }
    }
    None
}

/// Map a `verbose_json` answer onto the row's columns.
pub fn result_columns(payload: &Value, model: &str) -> TranscriptColumns {
    let mut raw_words = dicts(payload.get("words"));
    if raw_words.is_empty() {
        for segment in dicts(payload.get("segments")) {
            raw_words.extend(dicts(segment.get("words")));
        }
    }
    let words: Vec<Value> = raw_words
        .iter()
        .map(|word| {
            json!({
                "w": word.get("word").cloned().unwrap_or(Value::Null),
                "s": json_number(number_from_value(word.get("start"))),
                "e": json_number(number_from_value(word.get("end"))),
                "c": json_number(number_from_value(word.get("probability"))),
            })
        })
        .collect();
    let segments: Vec<Value> = dicts(payload.get("segments"))
        .into_iter()
        .map(|segment| {
            json!({
                "s": json_number(number_from_value(segment.get("start"))),
                "e": json_number(number_from_value(segment.get("end"))),
                "text": segment.get("text").and_then(Value::as_str).unwrap_or_default(),
                "speaker": speaker_of(&segment).map(Value::from).unwrap_or(Value::Null),
            })
        })
        .collect();
    TranscriptColumns {
        text: payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
        language: language_tag(payload.get("language").and_then(Value::as_str)),
        language_confidence: number_from_value(payload.get("detected_language_probability")),
        duration_s: number_from_value(payload.get("duration")),
        confidence: None,
        words,
        segments,
        models: vec![model.to_string()],
    }
}

/// One segment per run of the same speaker; empty when no word names one.
pub fn segments_from_words(words: &[Value], speakers: &[Option<String>]) -> Vec<Value> {
    if !speakers.iter().any(|speaker| speaker.is_some()) {
        return Vec::new();
    }
    let mut segments: Vec<Value> = Vec::new();
    for (word, speaker) in words.iter().zip(speakers.iter()) {
        let label = speaker.clone().unwrap_or_default();
        let text = word.get("w").and_then(Value::as_str).unwrap_or_default();
        if let Some(last) = segments.last_mut() {
            if last.get("speaker").and_then(Value::as_str).unwrap_or("") == label.as_str() {
                last["e"] = word.get("e").cloned().unwrap_or(Value::Null);
                let previous = last.get("text").and_then(Value::as_str).unwrap_or("");
                let joined = if previous.is_empty() {
                    text.to_string()
                } else {
                    format!("{previous} {text}")
                };
                last["text"] = Value::String(joined.trim().to_string());
                continue;
            }
        }
        segments.push(json!({
            "s": word.get("s").cloned().unwrap_or(Value::Null),
            "e": word.get("e").cloned().unwrap_or(Value::Null),
            "text": text,
            "speaker": if speaker.is_some() { Value::String(label) } else { Value::Null },
        }));
    }
    segments
}

/// A job answer in the flat shape of the result route and webhook `data`.
pub fn flat_job(job: &Value) -> Value {
    let mut flat = job
        .get("result")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    if let Some(map) = flat.as_object_mut() {
        let job_id = job
            .get("id")
            .and_then(Value::as_str)
            .map(Value::from)
            .or_else(|| job.get("job_id").cloned())
            .unwrap_or(Value::Null);
        map.insert("job_id".to_string(), job_id);
        map.insert(
            "status".to_string(),
            job.get("status").cloned().unwrap_or(Value::Null),
        );
        for name in ["error", "metadata"] {
            if let Some(value) = job.get(name) {
                if !map.contains_key(name) {
                    map.insert(name.to_string(), value.clone());
                }
            }
        }
    }
    flat
}

fn failure_reason(data: &Value) -> String {
    let mut error = data.get("error");
    if let Some(Value::Object(map)) = error {
        error = map.get("code");
    }
    match error.and_then(Value::as_str) {
        Some(code) if safe_code(code) => code.to_string(),
        _ => "failed".to_string(),
    }
}

/// A job's flat result/event data as `(status, columns)`; `None` while open.
pub fn job_outcome(data: &Value, engine_version: Option<&str>) -> Option<(String, TranscriptFill)> {
    match data.get("status").and_then(Value::as_str) {
        Some("failed") => {
            return Some((
                "failed".to_string(),
                TranscriptFill {
                    error: Some(failure_reason(data)),
                    source: Some(SOURCE_AKOU.to_string()),
                    ..TranscriptFill::default()
                },
            ));
        }
        Some("cancelled") => {
            return Some((
                "failed".to_string(),
                TranscriptFill {
                    error: Some("cancelled".to_string()),
                    source: Some(SOURCE_AKOU.to_string()),
                    ..TranscriptFill::default()
                },
            ));
        }
        Some("done") => {}
        _ => return None,
    }
    let text = data.get("text").and_then(Value::as_str)?;
    let engine = data
        .get("engine")
        .filter(|value| value.is_object())
        .cloned()
        .unwrap_or_else(|| Value::Object(Map::new()));
    let models: Vec<String> = engine
        .get("models")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter_map(Value::as_str)
                .map(ToString::to_string)
                .collect()
        })
        .unwrap_or_default();
    let words: Vec<Value> = dicts(data.get("words"))
        .into_iter()
        .map(|word| {
            json!({
                "w": word.get("w").cloned().unwrap_or(Value::Null),
                "s": json_number(number_from_value(word.get("s"))),
                "e": json_number(number_from_value(word.get("e"))),
                "c": json_number(number_from_value(word.get("c"))),
            })
        })
        .collect();
    let segments: Vec<Value> = dicts(data.get("segments"))
        .into_iter()
        .map(|segment| {
            json!({
                "s": json_number(number_from_value(segment.get("s"))),
                "e": json_number(number_from_value(segment.get("e"))),
                "text": segment.get("text").and_then(Value::as_str).unwrap_or_default(),
                "speaker": segment.get("speaker").filter(|value| value.is_string()).cloned().unwrap_or(Value::Null),
            })
        })
        .collect();
    Some((
        "done".to_string(),
        TranscriptFill {
            text: Some(text.to_string()),
            language: language_tag(data.get("language").and_then(Value::as_str)),
            language_confidence: number_from_value(data.get("language_confidence")),
            duration_s: number_from_value(data.get("duration_s")),
            confidence: number_from_value(data.get("confidence")),
            words: Some(Value::Array(words)),
            segments: Some(Value::Array(segments)),
            models: Some(Value::Array(
                models.into_iter().map(Value::String).collect(),
            )),
            source: Some(SOURCE_AKOU.to_string()),
            engine_name: Some(SOURCE_AKOU.to_string()),
            engine_version: engine_version.map(ToString::to_string),
            ..TranscriptFill::default()
        },
    ))
}

/// An event's `data` with the status its type implies.
pub fn event_data(event: &Value) -> Option<Value> {
    let event_type = event.get("type").and_then(Value::as_str)?;
    let status = match event_type {
        "transcription.completed" => "done",
        "transcription.failed" => "failed",
        "transcription.cancelled" => "cancelled",
        _ => return None,
    };
    let data = event.get("data")?;
    if !data.is_object() || data.get("deleted").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    let mut data = data.clone();
    if let Some(map) = data.as_object_mut() {
        map.insert("status".to_string(), Value::String(status.to_string()));
    }
    Some(data)
}

fn int_cursor(value: Option<&Value>) -> Option<String> {
    match value? {
        Value::Number(number) => number
            .as_i64()
            .filter(|value| *value >= 0)
            .map(|value| value.to_string()),
        Value::String(text)
            if !text.is_empty() && text.bytes().all(|byte| byte.is_ascii_digit()) =>
        {
            Some(text.clone())
        }
        _ => None,
    }
}

/// One page of `GET /v1/events`: the events and the next cursor.
pub fn parse_events_page(payload: &Value) -> (Vec<Value>, Option<String>) {
    let events: Vec<Value> = payload
        .get("events")
        .and_then(Value::as_array)
        .map(|items| {
            items
                .iter()
                .filter(|item| item.is_object())
                .cloned()
                .collect()
        })
        .unwrap_or_default();
    let cursor = int_cursor(payload.get("cursor")).or_else(|| {
        events
            .last()
            .and_then(|event| int_cursor(event.get("cursor")))
    });
    (events, cursor)
}

/// `data.metadata.content_hash`: the audio's SHA-256 sent with the job.
pub fn metadata_hash(data: &Value) -> Option<String> {
    data.get("metadata")
        .and_then(|metadata| metadata.get("content_hash"))
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(ToString::to_string)
}

fn canonical_json(value: &Value) -> String {
    match value {
        Value::Null => "null".to_string(),
        Value::Bool(flag) => flag.to_string(),
        Value::Number(number) => number.to_string(),
        Value::String(text) => serde_json::to_string(text).unwrap_or_else(|_| "\"\"".to_string()),
        Value::Array(items) => {
            let parts: Vec<String> = items.iter().map(canonical_json).collect();
            format!("[{}]", parts.join(","))
        }
        Value::Object(map) => {
            let mut keys: Vec<&String> = map.keys().collect();
            keys.sort();
            let parts: Vec<String> = keys
                .into_iter()
                .map(|key| {
                    format!(
                        "{}:{}",
                        serde_json::to_string(key).unwrap_or_else(|_| "\"\"".to_string()),
                        canonical_json(map.get(key.as_str()).unwrap_or(&Value::Null))
                    )
                })
                .collect();
            format!("{{{}}}", parts.join(","))
        }
    }
}

/// 12 hex characters naming a request's options in canonical form.
pub fn options_tag(options: &Value) -> String {
    util::sha256_hex(canonical_json(options).as_bytes())[..12].to_string()
}

/// The per-attempt `Idempotency-Key`: `<hash>.<options>`, then `.<n>`.
pub fn attempt_key(content_hash: &str, earlier_attempts: i64, options: Option<&Value>) -> String {
    let base = match options {
        Some(options) => format!("{content_hash}.{}", options_tag(options)),
        None => content_hash.to_string(),
    };
    if earlier_attempts <= 0 {
        base
    } else {
        format!("{base}.{earlier_attempts}")
    }
}

fn prompt_for(config: &Config) -> Option<String> {
    let words: Vec<&str> = config
        .transcription_hotwords
        .split(',')
        .map(str::trim)
        .filter(|word| !word.is_empty())
        .collect();
    if words.is_empty() {
        None
    } else {
        Some(words.join(", "))
    }
}

/// A BCP-47 tag for an answer's language field, or `None`.
pub fn language_tag(value: Option<&str>) -> Option<String> {
    let value = value?;
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return None;
    }
    if let Some(code) = whisper_language_code(&trimmed.to_ascii_lowercase()) {
        return Some(code.to_string());
    }
    if trimmed.len() > 16 {
        return None;
    }
    let primary = trimmed.split('-').next().unwrap_or(trimmed);
    if primary.is_empty() {
        return None;
    }
    let letters = primary.len();
    if !(2..=3).contains(&letters) || !primary.bytes().all(|byte| byte.is_ascii_alphabetic()) {
        return None;
    }
    let rest = trimmed
        .strip_prefix(primary)
        .unwrap_or("")
        .trim_start_matches('-');
    if !rest.is_empty() {
        for part in rest.split('-') {
            if part.is_empty()
                || part.len() > 8
                || !part.bytes().all(|byte| byte.is_ascii_alphanumeric())
            {
                return None;
            }
        }
    }
    if letters == 3 {
        if let Some(two) = three_letter_language_code(&primary.to_ascii_lowercase()) {
            return if rest.is_empty() {
                Some(two.to_string())
            } else {
                Some(format!("{two}-{rest}"))
            };
        }
    }
    Some(trimmed.to_string())
}

fn whisper_language_code(name: &str) -> Option<&'static str> {
    Some(match name {
        "english" => "en",
        "chinese" => "zh",
        "german" => "de",
        "spanish" => "es",
        "russian" => "ru",
        "korean" => "ko",
        "french" => "fr",
        "japanese" => "ja",
        "portuguese" => "pt",
        "turkish" => "tr",
        "polish" => "pl",
        "catalan" => "ca",
        "dutch" => "nl",
        "arabic" => "ar",
        "swedish" => "sv",
        "italian" => "it",
        "indonesian" => "id",
        "hindi" => "hi",
        "finnish" => "fi",
        "vietnamese" => "vi",
        "hebrew" => "he",
        "ukrainian" => "uk",
        "greek" => "el",
        "malay" => "ms",
        "czech" => "cs",
        "romanian" => "ro",
        "danish" => "da",
        "hungarian" => "hu",
        "tamil" => "ta",
        "norwegian" => "no",
        "thai" => "th",
        "urdu" => "ur",
        "croatian" => "hr",
        "bulgarian" => "bg",
        "lithuanian" => "lt",
        "latin" => "la",
        "maori" => "mi",
        "malayalam" => "ml",
        "welsh" => "cy",
        "slovak" => "sk",
        "telugu" => "te",
        "persian" => "fa",
        "latvian" => "lv",
        "bengali" => "bn",
        "serbian" => "sr",
        "azerbaijani" => "az",
        "slovenian" => "sl",
        "kannada" => "kn",
        "estonian" => "et",
        "macedonian" => "mk",
        "breton" => "br",
        "basque" => "eu",
        "icelandic" => "is",
        "armenian" => "hy",
        "nepali" => "ne",
        "mongolian" => "mn",
        "bosnian" => "bs",
        "kazakh" => "kk",
        "albanian" => "sq",
        "swahili" => "sw",
        "galician" => "gl",
        "marathi" => "mr",
        "punjabi" => "pa",
        "sinhala" => "si",
        "khmer" => "km",
        "shona" => "sn",
        "yoruba" => "yo",
        "somali" => "so",
        "afrikaans" => "af",
        "occitan" => "oc",
        "georgian" => "ka",
        "belarusian" => "be",
        "tajik" => "tg",
        "sindhi" => "sd",
        "gujarati" => "gu",
        "amharic" => "am",
        "yiddish" => "yi",
        "lao" => "lo",
        "uzbek" => "uz",
        "faroese" => "fo",
        "haitian creole" => "ht",
        "pashto" => "ps",
        "turkmen" => "tk",
        "nynorsk" => "nn",
        "maltese" => "mt",
        "sanskrit" => "sa",
        "luxembourgish" => "lb",
        "myanmar" => "my",
        "tibetan" => "bo",
        "tagalog" => "tl",
        "malagasy" => "mg",
        "assamese" => "as",
        "tatar" => "tt",
        "hawaiian" => "haw",
        "lingala" => "ln",
        "hausa" => "ha",
        "bashkir" => "ba",
        "javanese" => "jv",
        "sundanese" => "su",
        "cantonese" => "yue",
        "burmese" => "my",
        "valencian" => "ca",
        "flemish" => "nl",
        "haitian" => "ht",
        "letzeburgesch" => "lb",
        "pushto" => "ps",
        "panjabi" => "pa",
        "moldavian" => "ro",
        "moldovan" => "ro",
        "sinhalese" => "si",
        "castilian" => "es",
        "mandarin" => "zh",
        _ => return None,
    })
}

fn three_letter_language_code(code: &str) -> Option<&'static str> {
    Some(match code {
        "eng" => "en",
        "zho" | "cmn" => "zh",
        "deu" | "ger" => "de",
        "spa" => "es",
        "rus" => "ru",
        "kor" => "ko",
        "fra" | "fre" => "fr",
        "jpn" => "ja",
        "por" => "pt",
        "tur" => "tr",
        "pol" => "pl",
        "cat" => "ca",
        "nld" | "dut" => "nl",
        "ara" => "ar",
        "swe" => "sv",
        "ita" => "it",
        "ind" => "id",
        "hin" => "hi",
        "fin" => "fi",
        "vie" => "vi",
        "heb" => "he",
        "ukr" => "uk",
        "ell" | "gre" => "el",
        "msa" | "may" | "zsm" => "ms",
        "ces" | "cze" => "cs",
        "ron" | "rum" => "ro",
        "dan" => "da",
        "hun" => "hu",
        "tam" => "ta",
        "nor" => "no",
        "nob" => "nb",
        "nno" => "nn",
        "tha" => "th",
        "urd" => "ur",
        "hrv" => "hr",
        "bul" => "bg",
        "lit" => "lt",
        "lat" => "la",
        "mri" | "mao" => "mi",
        "mal" => "ml",
        "cym" | "wel" => "cy",
        "slk" | "slo" => "sk",
        "tel" => "te",
        "fas" | "per" | "pes" => "fa",
        "lav" => "lv",
        "ben" => "bn",
        "srp" => "sr",
        "aze" => "az",
        "slv" => "sl",
        "kan" => "kn",
        "est" => "et",
        "mkd" | "mac" => "mk",
        "bre" => "br",
        "eus" | "baq" => "eu",
        "isl" | "ice" => "is",
        "hye" | "arm" => "hy",
        "nep" => "ne",
        "mon" => "mn",
        "bos" => "bs",
        "kaz" => "kk",
        "sqi" | "alb" => "sq",
        "swa" => "sw",
        "glg" => "gl",
        "mar" => "mr",
        "pan" => "pa",
        "sin" => "si",
        "khm" => "km",
        "sna" => "sn",
        "yor" => "yo",
        "som" => "so",
        "afr" => "af",
        "oci" => "oc",
        "kat" | "geo" => "ka",
        "bel" => "be",
        "tgk" => "tg",
        "snd" => "sd",
        "guj" => "gu",
        "amh" => "am",
        "yid" => "yi",
        "lao" => "lo",
        "uzb" => "uz",
        "fao" => "fo",
        "hat" => "ht",
        "pus" => "ps",
        "tuk" => "tk",
        "mlt" => "mt",
        "san" => "sa",
        "ltz" => "lb",
        "mya" | "bur" => "my",
        "bod" | "tib" => "bo",
        "tgl" => "tl",
        "mlg" => "mg",
        "asm" => "as",
        "tat" => "tt",
        "lin" => "ln",
        "hau" => "ha",
        "bak" => "ba",
        "jav" => "jv",
        "sun" => "su",
        _ => return None,
    })
}

/// A speaker label that names somebody, or None for `unknown`/`s?`/blank.
pub fn real_speaker_label(label: Option<&str>) -> Option<String> {
    let label = label?.trim();
    if label.is_empty() || label.contains('?') {
        return None;
    }
    if matches!(
        label.to_ascii_lowercase().as_str(),
        "unknown" | "none" | "null"
    ) {
        return None;
    }
    Some(label.to_string())
}

// ---------------------------------------------------------------------------
// Transcript rows: the narrow database surface the backup needs
// ---------------------------------------------------------------------------

/// Every fillable `media_transcripts` column. Values land only where NULL.
#[derive(Debug, Clone, Default)]
pub struct TranscriptFill {
    pub content_hash: Option<String>,
    pub idempotency_key: Option<String>,
    pub source: Option<String>,
    pub engine_name: Option<String>,
    pub engine_version: Option<String>,
    pub preset: Option<String>,
    pub models: Option<Value>,
    pub language: Option<String>,
    pub language_confidence: Option<f64>,
    pub text: Option<String>,
    pub words: Option<Value>,
    pub segments: Option<Value>,
    pub confidence: Option<f64>,
    pub duration_s: Option<f64>,
    pub job_id: Option<String>,
    pub error: Option<String>,
    pub completed_at: Option<NaiveDateTime>,
    pub copied_from_id: Option<i64>,
    pub diarize: Option<bool>,
    pub options_tag: Option<String>,
}

fn json_column(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        other => serde_json::to_string(other).unwrap_or_else(|_| "[]".to_string()),
    }
}

impl TranscriptFill {
    fn column_binds(&self) -> Vec<(&'static str, Bind)> {
        let mut out: Vec<(&'static str, Bind)> = Vec::new();
        if let Some(value) = &self.content_hash {
            out.push(("content_hash", Bind::text(value.clone())));
        }
        if let Some(value) = &self.idempotency_key {
            out.push(("idempotency_key", Bind::text(value.clone())));
        }
        if let Some(value) = &self.source {
            out.push(("source", Bind::text(value.clone())));
        }
        if let Some(value) = &self.engine_name {
            out.push(("engine_name", Bind::text(value.clone())));
        }
        if let Some(value) = &self.engine_version {
            out.push(("engine_version", Bind::text(value.clone())));
        }
        if let Some(value) = &self.preset {
            out.push(("preset", Bind::text(value.clone())));
        }
        if let Some(value) = &self.models {
            out.push(("models", Bind::text(json_column(value))));
        }
        if let Some(value) = &self.language {
            out.push(("language", Bind::text(value.clone())));
        }
        if let Some(value) = self.language_confidence {
            out.push(("language_confidence", Bind::F64(value)));
        }
        if let Some(value) = &self.text {
            out.push(("text", Bind::text(value.clone())));
        }
        if let Some(value) = &self.words {
            out.push(("words", Bind::text(json_column(value))));
        }
        if let Some(value) = &self.segments {
            out.push(("segments", Bind::text(json_column(value))));
        }
        if let Some(value) = self.confidence {
            out.push(("confidence", Bind::F64(value)));
        }
        if let Some(value) = self.duration_s {
            out.push(("duration_s", Bind::F64(value)));
        }
        if let Some(value) = &self.job_id {
            out.push(("job_id", Bind::text(value.clone())));
        }
        if let Some(value) = &self.error {
            out.push(("error", Bind::text(value.clone())));
        }
        if let Some(value) = self.completed_at {
            out.push(("completed_at", Bind::Date(value)));
        }
        if let Some(value) = self.copied_from_id {
            out.push(("copied_from_id", Bind::I64(value)));
        }
        if let Some(value) = self.diarize {
            out.push(("diarize", Bind::Bool(value)));
        }
        if let Some(value) = &self.options_tag {
            out.push(("options_tag", Bind::text(value.clone())));
        }
        out
    }
}

fn status_rank(status: &str) -> Option<i64> {
    TRANSCRIPT_STATUS_RANK
        .iter()
        .find(|(name, _)| *name == status)
        .map(|(_, rank)| *rank)
}

fn is_terminal(status: &str) -> bool {
    TRANSCRIPT_TERMINAL_STATUSES.contains(&status)
}

fn is_open(status: &str) -> bool {
    TRANSCRIPT_OPEN_STATUSES.contains(&status)
}

/// Advance one row's status and fill its empty columns. True when it changed.
pub async fn fill_media_transcript(
    database: &Database,
    transcript_id: i64,
    status: &str,
    account_id: Option<i64>,
    fill: &TranscriptFill,
) -> anyhow::Result<bool> {
    if status_rank(status).is_none() {
        anyhow::bail!("unknown transcript status: {status}");
    }
    let now = util::now_naive();
    let mut sets: Vec<String> = vec!["status = ?".to_string()];
    let mut binds: Vec<Bind> = vec![Bind::text(status)];
    let mut has_job = false;
    for (name, bind) in fill.column_binds() {
        if name == "completed_at" {
            // Added below only when the caller did not pass a value.
            continue;
        }
        if name == "job_id" {
            has_job = true;
        }
        sets.push(format!("{name} = COALESCE({name}, ?)"));
        binds.push(bind);
    }
    if is_terminal(status) && fill.completed_at.is_none() {
        sets.push("completed_at = COALESCE(completed_at, ?)".to_string());
        binds.push(Bind::Date(now));
    } else if let Some(value) = fill.completed_at {
        sets.push("completed_at = COALESCE(completed_at, ?)".to_string());
        binds.push(Bind::Date(value));
    }
    if has_job {
        sets.push(
            "job_stored_at = CASE WHEN job_id IS NULL THEN ? ELSE job_stored_at END".to_string(),
        );
        binds.push(Bind::Date(now));
    }
    let allowed = if status == "queued" {
        "status IN ('queued')"
    } else {
        "status IN ('queued', 'running')"
    };
    let mut sql = format!(
        "UPDATE media_transcripts SET {} WHERE id = ? AND {}",
        sets.join(", "),
        allowed
    );
    binds.push(Bind::I64(transcript_id));
    if let Some(account_id) = account_id {
        sql.push_str(" AND account_id = ?");
        binds.push(Bind::I64(account_id));
    }
    let changed = database.execute(&sql, &binds).await?;
    Ok(changed > 0)
}

/// The newest transcript row of one media, whatever its status.
pub async fn get_newest_media_transcript(
    database: &Database,
    media_id: &str,
    account_id: i64,
) -> anyhow::Result<Option<Value>> {
    database
        .fetch_one(
            "SELECT * FROM media_transcripts WHERE account_id = ? AND media_id = ? \
             ORDER BY id DESC LIMIT 1",
            &[Bind::I64(account_id), Bind::text(media_id)],
        )
        .await
}

/// Insert-if-absent a `queued` row for one media; the open row or `None`.
pub async fn enqueue_media_transcript(
    database: &Database,
    media_id: &str,
    account_id: i64,
    content_hash: Option<&str>,
    idempotency_key: Option<&str>,
    preset: Option<&str>,
    source: Option<&str>,
    force: bool,
) -> anyhow::Result<Option<Value>> {
    if let Some(newest) = get_newest_media_transcript(database, media_id, account_id).await? {
        if let Some(status) = newest.get("status").and_then(Value::as_str) {
            if is_open(status) {
                return Ok(Some(newest));
            }
            if (status == "done" || status == "skipped") && !force {
                return Ok(None);
            }
        }
    }
    let now = util::now_naive();
    let insert = database
        .execute(
            "INSERT INTO media_transcripts \
             (account_id, media_id, content_hash, idempotency_key, preset, source, status, requested_at, created_at) \
             VALUES (?, ?, ?, ?, ?, ?, 'queued', ?, ?)",
            &[
                Bind::I64(account_id),
                Bind::text(media_id),
                Bind::opt_text(content_hash),
                Bind::opt_text(idempotency_key),
                Bind::opt_text(preset),
                Bind::opt_text(source),
                Bind::Date(now),
                Bind::Date(now),
            ],
        )
        .await;
    if let Err(error) = insert {
        // The partial unique index on open rows means a racing process won.
        if let Some(newest) = get_newest_media_transcript(database, media_id, account_id).await? {
            return Ok(Some(newest));
        }
        return Err(error);
    }
    let row = get_newest_media_transcript(database, media_id, account_id).await?;
    if row.is_none() {
        anyhow::bail!("transcript row vanished after insert");
    }
    Ok(row)
}

/// Count viewer ask-now rows still waiting for the backup.
pub async fn count_waiting_transcript_asks(
    database: &Database,
    since: NaiveDateTime,
) -> anyhow::Result<i64> {
    database
        .scalar_i64(
            "SELECT count(*) FROM media_transcripts t JOIN media m \
             ON m.account_id = t.account_id AND m.id = t.media_id \
             WHERE t.status = 'queued' AND t.job_id IS NULL AND t.preset IS NULL \
             AND t.requested_at >= ? AND m.downloaded = 1",
            &[Bind::Date(since)],
        )
        .await
}

/// Record that a media is not sent (e.g. too long); the `skipped` row.
pub async fn mark_media_transcript_skipped(
    database: &Database,
    media_id: &str,
    account_id: i64,
    reason: &str,
    content_hash: Option<&str>,
    duration_s: Option<f64>,
) -> anyhow::Result<Option<Value>> {
    if let Some(newest) = get_newest_media_transcript(database, media_id, account_id).await? {
        if let Some(status) = newest.get("status").and_then(Value::as_str) {
            if is_open(status) {
                let Some(id) = transcript_row_id(&newest) else {
                    return Ok(None);
                };
                let fill = TranscriptFill {
                    error: Some(reason.to_string()),
                    content_hash: content_hash.map(ToString::to_string),
                    duration_s,
                    ..TranscriptFill::default()
                };
                fill_media_transcript(database, id, "skipped", Some(account_id), &fill).await?;
                return get_media_transcript(database, id, Some(account_id)).await;
            }
            if status == "skipped" {
                return Ok(Some(newest));
            }
        }
    }
    let now = util::now_naive();
    database
        .execute(
            "INSERT INTO media_transcripts \
             (account_id, media_id, content_hash, duration_s, status, error, requested_at, completed_at, created_at) \
             VALUES (?, ?, ?, ?, 'skipped', ?, ?, ?, ?)",
            &[
                Bind::I64(account_id),
                Bind::text(media_id),
                Bind::opt_text(content_hash),
                duration_s.map(Bind::F64).unwrap_or(Bind::NullF64),
                Bind::text(reason),
                Bind::Date(now),
                Bind::Date(now),
                Bind::Date(now),
            ],
        )
        .await?;
    get_newest_media_transcript(database, media_id, account_id).await
}

fn transcript_row_id(row: &Value) -> Option<i64> {
    row.get("id").and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
    })
}

/// One transcript row by id.
pub async fn get_media_transcript(
    database: &Database,
    transcript_id: i64,
    account_id: Option<i64>,
) -> anyhow::Result<Option<Value>> {
    if let Some(account_id) = account_id {
        database
            .fetch_one(
                "SELECT * FROM media_transcripts WHERE id = ? AND account_id = ?",
                &[Bind::I64(transcript_id), Bind::I64(account_id)],
            )
            .await
    } else {
        database
            .fetch_one(
                "SELECT * FROM media_transcripts WHERE id = ?",
                &[Bind::I64(transcript_id)],
            )
            .await
    }
}

/// Every transcript row for one media, newest first.
pub async fn list_media_transcripts(
    database: &Database,
    media_id: &str,
    account_id: i64,
) -> anyhow::Result<Vec<Value>> {
    database
        .fetch_all(
            "SELECT * FROM media_transcripts WHERE account_id = ? AND media_id = ? ORDER BY id DESC",
            &[Bind::I64(account_id), Bind::text(media_id)],
        )
        .await
}

/// Every transcript row for a page of media ids, newest first per media.
///
/// `with_twins` also shows a media with no rows of its own the done rows of
/// another media holding the same `content_hash` (the viewer's read path).
pub async fn list_transcripts_for_media_ids(
    database: &Database,
    media_ids: &[String],
    account_id: i64,
    with_twins: bool,
) -> anyhow::Result<HashMap<String, Vec<Value>>> {
    let wanted: Vec<String> = media_ids
        .iter()
        .filter(|id| !id.is_empty())
        .cloned()
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let mut by_media: HashMap<String, Vec<Value>> = HashMap::new();
    if wanted.is_empty() {
        return Ok(by_media);
    }
    for chunk in wanted.chunks(200) {
        let placeholders = placeholders(chunk.len());
        let mut binds: Vec<Bind> = vec![Bind::I64(account_id)];
        for id in chunk {
            binds.push(Bind::text(id.clone()));
        }
        let rows = database
            .fetch_all(
                &format!(
                    "SELECT * FROM media_transcripts WHERE account_id = ? AND media_id IN ({placeholders}) \
                     ORDER BY id DESC"
                ),
                &binds,
            )
            .await?;
        for row in rows {
            if let Some(media_id) = row.get("media_id").and_then(Value::as_str) {
                by_media.entry(media_id.to_string()).or_default().push(row);
            }
        }
    }
    if !with_twins {
        return Ok(by_media);
    }
    let missing: Vec<String> = wanted
        .into_iter()
        .filter(|id| !by_media.contains_key(id))
        .collect();
    if missing.is_empty() {
        return Ok(by_media);
    }
    let mut hashes: HashMap<String, Vec<String>> = HashMap::new();
    for chunk in missing.chunks(200) {
        let placeholders = placeholders(chunk.len());
        let mut binds: Vec<Bind> = vec![Bind::I64(account_id)];
        for id in chunk {
            binds.push(Bind::text(id.clone()));
        }
        let rows = database
            .fetch_all(
                &format!(
                    "SELECT id, content_hash FROM media WHERE account_id = ? AND id IN ({placeholders}) \
                     AND content_hash IS NOT NULL"
                ),
                &binds,
            )
            .await?;
        for row in rows {
            if let (Some(media_id), Some(hash)) = (
                row.get("id").and_then(Value::as_str),
                row.get("content_hash").and_then(Value::as_str),
            ) {
                hashes
                    .entry(hash.to_string())
                    .or_default()
                    .push(media_id.to_string());
            }
        }
    }
    if hashes.is_empty() {
        return Ok(by_media);
    }
    for chunk in hashes.keys().cloned().collect::<Vec<_>>().chunks(200) {
        let placeholders = placeholders(chunk.len());
        let mut binds: Vec<Bind> = vec![Bind::I64(account_id)];
        for hash in chunk {
            binds.push(Bind::text(hash.clone()));
        }
        let rows = database
            .fetch_all(
                &format!(
                    "SELECT * FROM media_transcripts WHERE account_id = ? AND status = 'done' \
                     AND idempotency_key IN ({placeholders}) ORDER BY id DESC"
                ),
                &binds,
            )
            .await?;
        for row in rows {
            if let Some(hash) = row.get("idempotency_key").and_then(Value::as_str) {
                if let Some(targets) = hashes.get(hash) {
                    for target in targets {
                        by_media
                            .entry(target.clone())
                            .or_default()
                            .push(row.clone());
                    }
                }
            }
        }
    }
    Ok(by_media)
}

/// The copy rule's query: a done row of the same audio this server would repeat.
pub struct CopyableQuery<'a> {
    pub content_hash: &'a str,
    pub preset: &'a str,
    pub account_id: i64,
    pub media_id: &'a str,
    pub diarize: bool,
    pub source: Option<&'a str>,
    pub engine_name: Option<&'a str>,
    pub options_tag: Option<&'a str>,
    pub tagged_only: bool,
}

pub async fn find_copyable_transcript(
    database: &Database,
    query: CopyableQuery<'_>,
) -> anyhow::Result<Option<Value>> {
    if query.content_hash.is_empty() || query.preset.is_empty() {
        return Ok(None);
    }
    let mut sql = "SELECT * FROM media_transcripts WHERE idempotency_key = ? AND status = 'done' AND preset = ?"
        .to_string();
    let mut binds: Vec<Bind> = vec![Bind::text(query.content_hash), Bind::text(query.preset)];
    if query.diarize {
        sql.push_str(" AND diarize = ?");
        binds.push(Bind::Bool(true));
    } else {
        sql.push_str(" AND (diarize IS NULL OR diarize = ?)");
        binds.push(Bind::Bool(false));
    }
    sql.push_str(" AND NOT (account_id = ? AND media_id = ?)");
    binds.push(Bind::I64(query.account_id));
    binds.push(Bind::text(query.media_id));
    if let Some(source) = query.source {
        sql.push_str(" AND source = ?");
        binds.push(Bind::text(source));
    }
    if let Some(engine_name) = query.engine_name {
        sql.push_str(" AND engine_name = ?");
        binds.push(Bind::text(engine_name));
    }
    if let Some(options_tag) = query.options_tag {
        sql.push_str(" AND options_tag = ?");
        binds.push(Bind::text(options_tag));
    } else if query.tagged_only {
        sql.push_str(" AND options_tag IS NOT NULL");
    }
    sql.push_str(" ORDER BY id DESC LIMIT 1");
    database.fetch_one(&sql, &binds).await
}

/// Write one job outcome into every open row for the same audio; rows filled.
pub async fn fill_open_transcripts_by_key(
    database: &Database,
    idempotency_key: &str,
    job_id: Option<&str>,
    status: &str,
    fill: &TranscriptFill,
) -> anyhow::Result<Vec<Value>> {
    if idempotency_key.is_empty() {
        return Ok(Vec::new());
    }
    if let Some(job_id) = job_id {
        let applied = database
            .scalar_i64(
                "SELECT count(*) FROM media_transcripts WHERE job_id = ? \
                 AND status IN ('done', 'failed', 'skipped')",
                &[Bind::text(job_id)],
            )
            .await?;
        if applied > 0 {
            return Ok(Vec::new());
        }
    }
    let rows = if let Some(job_id) = job_id {
        database
            .fetch_all(
                "SELECT id, account_id, media_id FROM media_transcripts \
                 WHERE idempotency_key = ? AND status IN ('queued', 'running') \
                 AND (job_id IS NULL OR job_id = ?) ORDER BY id",
                &[Bind::text(idempotency_key), Bind::text(job_id)],
            )
            .await?
    } else {
        database
            .fetch_all(
                "SELECT id, account_id, media_id FROM media_transcripts \
                 WHERE idempotency_key = ? AND status IN ('queued', 'running') \
                 AND job_id IS NULL ORDER BY id",
                &[Bind::text(idempotency_key)],
            )
            .await?
    };
    let mut filled = Vec::new();
    for row in rows {
        let Some(id) = transcript_row_id(&row) else {
            continue;
        };
        let Some(account_id) = row.get("account_id").and_then(Value::as_i64) else {
            continue;
        };
        let mut columns = fill.clone();
        if let Some(job_id) = job_id {
            columns.job_id = Some(job_id.to_string());
        }
        if fill_media_transcript(database, id, status, Some(account_id), &columns).await? {
            filled.push(json!({
                "id": id,
                "account_id": account_id,
                "media_id": row.get("media_id").cloned().unwrap_or(Value::Null),
                "status": status,
            }));
        }
    }
    Ok(filled)
}

/// Open rows of one account that hold a job id; optionally only stragglers.
pub async fn get_open_job_transcripts(
    database: &Database,
    account_id: i64,
    stored_before: Option<NaiveDateTime>,
) -> anyhow::Result<Vec<Value>> {
    let sql = if stored_before.is_some() {
        "SELECT * FROM media_transcripts WHERE account_id = ? AND status IN ('queued', 'running') \
         AND job_id IS NOT NULL AND COALESCE(job_stored_at, requested_at) < ? ORDER BY id"
    } else {
        "SELECT * FROM media_transcripts WHERE account_id = ? AND status IN ('queued', 'running') \
         AND job_id IS NOT NULL ORDER BY id"
    };
    let binds = match stored_before {
        Some(before) => vec![Bind::I64(account_id), Bind::Date(before)],
        None => vec![Bind::I64(account_id)],
    };
    database.fetch_all(sql, &binds).await
}

/// Store one job outcome in every open row for its audio.
pub async fn apply_job_outcome(
    database: &Database,
    data: &Value,
    content_hash: Option<&str>,
    engine_version: Option<&str>,
) -> anyhow::Result<Vec<Value>> {
    let Some((status, columns)) = job_outcome(data, engine_version) else {
        return Ok(Vec::new());
    };
    let key = content_hash
        .map(ToString::to_string)
        .or_else(|| metadata_hash(data));
    let Some(key) = key else {
        return Ok(Vec::new());
    };
    let job_id = data.get("job_id").and_then(Value::as_str);
    fill_open_transcripts_by_key(database, &key, job_id, &status, &columns).await
}

// ---------------------------------------------------------------------------
// app_settings helpers (status endpoint support)
// ---------------------------------------------------------------------------

pub async fn set_app_setting(database: &Database, key: &str, value: &str) -> anyhow::Result<()> {
    let now = util::now_naive();
    let updated = database
        .execute(
            "UPDATE app_settings SET value = ?, updated_at = ? WHERE \"key\" = ?",
            &[Bind::text(value), Bind::Date(now), Bind::text(key)],
        )
        .await?;
    if updated == 0 {
        database
            .execute(
                "INSERT INTO app_settings (\"key\", value, updated_at) VALUES (?, ?, ?)",
                &[Bind::text(key), Bind::text(value), Bind::Date(now)],
            )
            .await?;
    }
    Ok(())
}

pub async fn get_app_setting(database: &Database, key: &str) -> anyhow::Result<Option<String>> {
    let row = database
        .fetch_one(
            "SELECT value FROM app_settings WHERE \"key\" = ?",
            &[Bind::text(key)],
        )
        .await?;
    Ok(row.and_then(|row| {
        row.get("value")
            .and_then(Value::as_str)
            .map(ToString::to_string)
    }))
}

pub async fn get_transcription_events_cursor(
    database: &Database,
) -> anyhow::Result<Option<String>> {
    get_app_setting(database, TRANSCRIPTION_EVENTS_CURSOR_KEY).await
}

pub async fn set_transcription_events_cursor(
    database: &Database,
    cursor: &str,
) -> anyhow::Result<()> {
    set_app_setting(database, TRANSCRIPTION_EVENTS_CURSOR_KEY, cursor).await
}

/// `{"name", "version"}` of the server the backup last detected, or None.
pub async fn get_transcription_server(database: &Database) -> anyhow::Result<Option<Value>> {
    let Some(raw) = get_app_setting(database, TRANSCRIPTION_SERVER_KEY).await? else {
        return Ok(None);
    };
    let Ok(parsed) = serde_json::from_str::<Value>(&raw) else {
        return Ok(None);
    };
    if !parsed.is_object() {
        return Ok(None);
    }
    Ok(Some(json!({
        "name": parsed.get("name").and_then(Value::as_str).unwrap_or_default(),
        "version": match parsed.get("version") {
            Some(Value::String(text)) => text.clone(),
            Some(Value::Number(number)) => number.to_string(),
            _ => String::new(),
        },
    })))
}

pub async fn set_transcription_server(
    database: &Database,
    name: &str,
    version: &str,
) -> anyhow::Result<()> {
    let value = serde_json::to_string(&json!({ "name": name, "version": version }))
        .unwrap_or_else(|_| "{}".to_string());
    set_app_setting(database, TRANSCRIPTION_SERVER_KEY, &value).await
}

/// What the web `/api/transcription/status` endpoint returns.
pub async fn transcription_status(config: &Config, database: &Database) -> Value {
    let enabled = config.transcription_enabled;
    let configured = enabled && !config.transcription_url.trim().is_empty();
    let server = if configured {
        get_transcription_server(database).await.ok().flatten()
    } else {
        None
    };
    json!({
        "enabled": enabled,
        "configured": configured,
        "server_name": server.as_ref().and_then(|row| row.get("name")).and_then(Value::as_str).filter(|value| !value.is_empty()),
        "server_version": server.as_ref().and_then(|row| row.get("version")).and_then(Value::as_str).filter(|value| !value.is_empty()),
    })
}

// ---------------------------------------------------------------------------
// The drain query
// ---------------------------------------------------------------------------

fn placeholders(count: usize) -> String {
    vec!["?"; count].join(", ")
}

fn date_value(row: &Value, key: &str) -> Option<NaiveDateTime> {
    row.get(key)
        .and_then(Value::as_str)
        .and_then(util::parse_naive)
}

fn count_value(row: &Value, key: &str) -> i64 {
    row.get(key)
        .and_then(|value| {
            value
                .as_i64()
                .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
        })
        .unwrap_or(0)
}

fn transcript_json(row: &Value) -> Value {
    json!({
        "id": row.get("transcript_id").cloned().unwrap_or(Value::Null),
        "status": row.get("transcript_status").cloned().unwrap_or(Value::Null),
        "job_id": row.get("transcript_job_id").cloned().unwrap_or(Value::Null),
        "error": row.get("transcript_error").cloned().unwrap_or(Value::Null),
    })
}

fn with_transcript(mut row: Value) -> Value {
    let transcript = transcript_json(&row);
    if let Some(map) = row.as_object_mut() {
        for key in [
            "transcript_id",
            "transcript_status",
            "transcript_job_id",
            "transcript_error",
            "transcript_requested_at",
            "transcript_completed_at",
            "failed_rows",
            "counted_rows",
        ] {
            map.remove(key);
        }
        map.insert("transcript".to_string(), transcript);
    }
    row
}

/// Media that still need a transcript: pressed rows, retries and file checks.
pub async fn get_media_awaiting_transcription(
    database: &Database,
    account_id: i64,
    types: &BTreeSet<String>,
    per_run: i64,
    stale_before: NaiveDateTime,
    priority_chat_ids: &[i64],
) -> anyhow::Result<Vec<Value>> {
    let wanted: Vec<String> = types
        .iter()
        .filter(|kind| crate::message_utils::TRANSCRIBABLE_TYPES.contains(&kind.as_str()))
        .cloned()
        .collect();
    if wanted.is_empty() || per_run <= 0 {
        return Ok(Vec::new());
    }
    let type_ph = placeholders(wanted.len());
    let asked_rows = database
        .fetch_all(
            "SELECT m.id, m.account_id, m.message_id, m.chat_id, m.type, m.file_path, m.file_name, \
                 m.file_size, m.mime_type, m.duration, m.content_hash, \
                 t.id AS transcript_id, t.status AS transcript_status, t.job_id AS transcript_job_id, \
                 t.error AS transcript_error \
                 FROM media m JOIN media_transcripts t \
                 ON t.account_id = m.account_id AND t.media_id = m.id \
                 WHERE t.account_id = ? AND t.status = 'queued' AND t.job_id IS NULL \
                 AND (t.preset IS NULL OR t.requested_at < ?) AND m.downloaded = 1 \
                 AND t.id = (SELECT MAX(t2.id) FROM media_transcripts t2 \
                             WHERE t2.account_id = m.account_id AND t2.media_id = m.id) \
                 ORDER BY CASE WHEN m.download_date IS NULL THEN 1 ELSE 0 END, \
                 m.download_date DESC, m.id DESC LIMIT ?",
            &[Bind::I64(account_id), Bind::Date(stale_before), Bind::I64(per_run)],
        )
        .await?;
    let environment: Vec<&str> = TRANSCRIPT_FILE_ERRORS
        .iter()
        .chain(TRANSCRIPT_SERVER_ERRORS.iter())
        .copied()
        .collect();
    let env_ph = placeholders(environment.len());
    let mut main_binds: Vec<Bind> = Vec::new();
    for error in &environment {
        main_binds.push(Bind::text(*error));
    }
    main_binds.push(Bind::I64(account_id));
    for kind in &wanted {
        main_binds.push(Bind::text(kind.clone()));
    }
    let mut main_sql = format!(
        "SELECT m.id, m.account_id, m.message_id, m.chat_id, m.type, m.file_path, m.file_name, \
         m.file_size, m.mime_type, m.duration, m.content_hash, \
         t.id AS transcript_id, t.status AS transcript_status, t.job_id AS transcript_job_id, \
         t.error AS transcript_error, t.requested_at AS transcript_requested_at, \
         t.completed_at AS transcript_completed_at, \
         (SELECT count(*) FROM media_transcripts f \
          WHERE f.account_id = m.account_id AND f.media_id = m.id AND f.status = 'failed') AS failed_rows, \
         (SELECT count(*) FROM media_transcripts f \
          WHERE f.account_id = m.account_id AND f.media_id = m.id AND f.status = 'failed' \
          AND (f.error IS NULL OR f.error NOT IN ({env_ph})) \
          AND ((f.content_hash IS NULL AND f.idempotency_key IS NULL) OR m.content_hash IS NULL \
               OR COALESCE(f.content_hash, f.idempotency_key) = m.content_hash)) AS counted_rows \
         FROM media m LEFT JOIN media_transcripts t ON t.id = \
          (SELECT MAX(t2.id) FROM media_transcripts t2 \
           WHERE t2.account_id = m.account_id AND t2.media_id = m.id) \
         WHERE m.account_id = ? AND m.downloaded = 1 AND m.type IN ({type_ph}) \
         AND (m.type <> 'document' OR lower(m.mime_type) LIKE 'audio/%' OR lower(m.mime_type) LIKE 'video/%')"
    );
    let mut rank_map: HashMap<i64, i64> = HashMap::new();
    for (index, chat_id) in priority_chat_ids.iter().enumerate() {
        rank_map.entry(*chat_id).or_insert(index as i64);
    }
    if !priority_chat_ids.is_empty() {
        let mut cases = String::new();
        for (index, chat_id) in priority_chat_ids.iter().enumerate() {
            if index > 0 {
                cases.push(' ');
            }
            cases.push_str(&format!("WHEN ? THEN {index}"));
            main_binds.push(Bind::I64(*chat_id));
        }
        main_sql.push_str(&format!(
            " ORDER BY CASE m.chat_id {cases} ELSE {} END, \
             CASE WHEN m.download_date IS NULL THEN 1 ELSE 0 END, m.download_date DESC, m.id DESC",
            priority_chat_ids.len()
        ));
    } else {
        main_sql.push_str(
            " ORDER BY CASE WHEN m.download_date IS NULL THEN 1 ELSE 0 END, \
             m.download_date DESC, m.id DESC",
        );
    }
    let main_rows = database.fetch_all(&main_sql, &main_binds).await?;
    let last_done: Option<NaiveDateTime> = database
        .fetch_one(
            "SELECT MAX(completed_at) AS last_done FROM media_transcripts \
             WHERE account_id = ? AND status = 'done' AND copied_from_id IS NULL",
            &[Bind::I64(account_id)],
        )
        .await?
        .and_then(|row| date_value(&row, "last_done"));
    let now = util::now_naive();
    let mut seen: HashSet<String> = HashSet::new();
    let mut asked: Vec<Value> = Vec::new();
    for row in asked_rows {
        if let Some(id) = row.get("id").and_then(Value::as_str) {
            seen.insert(id.to_string());
        }
        asked.push(with_transcript(row));
    }
    let stale = stale_before;
    let mut main: Vec<(i64, bool, usize, Value)> = Vec::new();
    let mut waiting: Vec<(i64, bool, usize, Value)> = Vec::new();
    let mut probes: Vec<(i64, Option<NaiveDateTime>, i64, Value)> = Vec::new();
    for (index, row) in main_rows.into_iter().enumerate() {
        let Some(media_id) = row
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string)
        else {
            continue;
        };
        if seen.contains(&media_id) {
            continue;
        }
        let chat_id = row.get("chat_id").and_then(Value::as_i64).unwrap_or(0);
        let rank = rank_map
            .get(&chat_id)
            .copied()
            .unwrap_or(rank_map.len() as i64);
        let status = row
            .get("transcript_status")
            .and_then(Value::as_str)
            .unwrap_or("");
        let job_id = row.get("transcript_job_id").and_then(Value::as_str);
        let error = row.get("transcript_error").and_then(Value::as_str);
        let requested_at = date_value(&row, "transcript_requested_at");
        if status.is_empty() {
            seen.insert(media_id);
            main.push((rank, false, index, with_transcript(row)));
            continue;
        }
        if status == "queued" {
            if job_id.is_none() && requested_at.map(|time| time < stale).unwrap_or(false) {
                seen.insert(media_id);
                main.push((rank, false, index, with_transcript(row)));
            }
            continue;
        }
        if status != "failed" {
            continue;
        }
        let failed_rows = count_value(&row, "failed_rows");
        let counted_rows = count_value(&row, "counted_rows");
        let retryable = counted_rows < TRANSCRIPT_MAX_FAILED_ROWS
            && failed_rows < TRANSCRIPT_MAX_ANY_FAILED_ROWS;
        if !retryable {
            continue;
        }
        let failed_at = date_value(&row, "transcript_completed_at")
            .or(requested_at)
            .unwrap_or(now);
        let is_file_failure = error
            .map(|reason| TRANSCRIPT_FILE_ERRORS.contains(&reason))
            .unwrap_or(false);
        let is_server_failure = error
            .map(|reason| TRANSCRIPT_SERVER_ERRORS.contains(&reason))
            .unwrap_or(false);
        if is_file_failure {
            seen.insert(media_id);
            waiting.push((rank, true, index, with_transcript(row)));
            continue;
        }
        if is_server_failure {
            let server_retry = last_done.map(|done| done > failed_at).unwrap_or(false);
            if server_retry {
                seen.insert(media_id);
                main.push((rank, false, index, with_transcript(row)));
            } else {
                let transcript_id = row
                    .get("transcript_id")
                    .and_then(Value::as_i64)
                    .unwrap_or(0);
                probes.push((rank, Some(failed_at), transcript_id, with_transcript(row)));
            }
            continue;
        }
        seen.insert(media_id);
        main.push((rank, false, index, with_transcript(row)));
    }
    main.truncate(per_run.max(1) as usize);
    waiting.truncate(per_run.max(1) as usize);
    let mut combined = main;
    combined.extend(waiting);
    combined.sort_by_key(|(rank, is_file, index, _)| (*rank, *is_file, *index));
    let probes_needed = (asked.len() as i64
        + combined.iter().filter(|(_, file, _, _)| !*file).count() as i64)
        < per_run;
    let probe = if probes_needed {
        probes.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then_with(|| a.1.cmp(&b.1))
                .then_with(|| a.2.cmp(&b.2))
        });
        probes.into_iter().find_map(|(_, failed_at, _, row)| {
            let failed_rows = count_value(&row, "failed_rows");
            let cutoff = if failed_rows >= 2 {
                let exponent = (failed_rows - 2).min(8) as u32;
                now - chrono::Duration::hours(PROBE_WAIT_HOURS * (1i64 << exponent))
            } else {
                now
            };
            if failed_at.map(|time| time <= cutoff).unwrap_or(true) {
                Some(row)
            } else {
                None
            }
        })
    } else {
        None
    };
    let mut result = asked;
    for (_, _, _, row) in combined {
        result.push(row);
    }
    if let Some(probe) = probe {
        result.push(probe);
    }
    Ok(result)
}

// ---------------------------------------------------------------------------
// Language/row small helpers shared by the flow
// ---------------------------------------------------------------------------

fn row_str<'a>(row: &'a Value, key: &str) -> Option<&'a str> {
    row.get(key)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
}

#[allow(dead_code)]
fn row_i64(row: &Value, key: &str) -> Option<i64> {
    row.get(key).and_then(|value| {
        value
            .as_i64()
            .or_else(|| value.as_str().and_then(|text| text.parse::<i64>().ok()))
    })
}

fn row_f64(row: &Value, key: &str) -> Option<f64> {
    row.get(key).and_then(|value| {
        value
            .as_f64()
            .or_else(|| value.as_str().and_then(|text| text.parse::<f64>().ok()))
    })
}

fn row_bool(row: &Value, key: &str) -> bool {
    match row.get(key) {
        Some(Value::Bool(flag)) => *flag,
        Some(Value::Number(number)) => number.as_i64().unwrap_or(0) != 0,
        Some(Value::String(text)) => text == "1" || text.eq_ignore_ascii_case("true"),
        _ => false,
    }
}

fn parse_list_column(row: &Value, key: &str) -> Option<Value> {
    match row.get(key)? {
        Value::String(text) if !text.is_empty() => serde_json::from_str::<Value>(text)
            .ok()
            .filter(|value| value.is_array()),
        Value::Array(items) => Some(Value::Array(items.clone())),
        _ => None,
    }
}

fn transcript_row_columns(row: &Value) -> TranscriptFill {
    TranscriptFill {
        content_hash: row_str(row, "content_hash").map(ToString::to_string),
        idempotency_key: row_str(row, "idempotency_key").map(ToString::to_string),
        source: row_str(row, "source").map(ToString::to_string),
        engine_name: row_str(row, "engine_name").map(ToString::to_string),
        engine_version: row_str(row, "engine_version").map(ToString::to_string),
        preset: row_str(row, "preset").map(ToString::to_string),
        models: parse_list_column(row, "models"),
        language: row_str(row, "language").map(ToString::to_string),
        language_confidence: row_f64(row, "language_confidence"),
        text: row_str(row, "text").map(ToString::to_string),
        words: parse_list_column(row, "words"),
        segments: parse_list_column(row, "segments"),
        confidence: row_f64(row, "confidence"),
        duration_s: row_f64(row, "duration_s"),
        diarize: row.get("diarize").and_then(|value| match value {
            Value::Bool(flag) => Some(*flag),
            Value::Number(number) => number.as_i64().map(|number| number != 0),
            _ => None,
        }),
        options_tag: row_str(row, "options_tag").map(ToString::to_string),
        ..TranscriptFill::default()
    }
}

fn result_fill(
    columns: &TranscriptColumns,
    source: String,
    engine_name: Option<String>,
    engine_version: Option<String>,
    preset: Option<String>,
) -> TranscriptFill {
    TranscriptFill {
        text: Some(columns.text.clone()),
        language: columns.language.clone(),
        language_confidence: columns.language_confidence,
        duration_s: columns.duration_s,
        confidence: columns.confidence,
        words: Some(Value::Array(columns.words.clone())),
        segments: Some(Value::Array(columns.segments.clone())),
        models: Some(Value::Array(
            columns.models.iter().cloned().map(Value::String).collect(),
        )),
        source: Some(source),
        engine_name,
        engine_version,
        preset,
        ..TranscriptFill::default()
    }
}

fn in_flight() -> &'static Mutex<HashSet<(i64, String)>> {
    static IN_FLIGHT: OnceLock<Mutex<HashSet<(i64, String)>>> = OnceLock::new();
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

fn drain_lock() -> &'static tokio::sync::Mutex<()> {
    static LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

fn warned_tools() -> &'static Mutex<HashSet<String>> {
    static WARNED: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    WARNED.get_or_init(|| Mutex::new(HashSet::new()))
}

fn warn_once(tool: &str, message: &str) {
    let first = warned_tools()
        .lock()
        .map(|mut warned| warned.insert(tool.to_string()))
        .unwrap_or(true);
    if first {
        tracing::warn!("{message}");
    } else {
        tracing::debug!("{message}");
    }
}

// ---------------------------------------------------------------------------
// ffprobe / ffmpeg
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct AudioProbe {
    has_audio: bool,
    duration: Option<f64>,
}

async fn probe_audio(path: &Path) -> Option<AudioProbe> {
    let mut command = tokio::process::Command::new("ffprobe");
    command
        .arg("-v")
        .arg("error")
        .arg("-show_entries")
        .arg("stream=codec_type:format=duration")
        .arg("-of")
        .arg("json")
        .arg("-i")
        .arg(path)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let result = tokio::time::timeout(Duration::from_secs(30), command.output()).await;
    let probe = match result {
        Ok(Ok(output)) if output.status.success() => {
            let payload: Value = serde_json::from_slice(&output.stdout)
                .unwrap_or_else(|_| Value::Object(Map::new()));
            let streams = dicts(payload.get("streams"));
            if payload.get("streams").and_then(Value::as_array).is_none() {
                None
            } else {
                let duration = payload
                    .get("format")
                    .and_then(|format| format.get("duration"))
                    .and_then(Value::as_str)
                    .and_then(|text| text.parse::<f64>().ok())
                    .filter(|value| *value > 0.0);
                Some(AudioProbe {
                    has_audio: streams.iter().any(|stream| {
                        stream.get("codec_type").and_then(Value::as_str) == Some("audio")
                    }),
                    duration,
                })
            }
        }
        Ok(Ok(_)) => None,
        Ok(Err(_)) | Err(_) => None,
    };
    if probe.is_none() {
        warn_once(
            "ffprobe",
            "Transcription: ffprobe failed; sending the file without the audio check",
        );
    }
    probe
}

async fn extract_audio(path: &Path) -> Option<PathBuf> {
    let destination = std::env::temp_dir().join(format!(
        "transcription-{}-{}.ogg",
        std::process::id(),
        rand::random::<u64>()
    ));
    let mut command = tokio::process::Command::new("ffmpeg");
    command
        .arg("-nostdin")
        .arg("-v")
        .arg("error")
        .arg("-y")
        .arg("-i")
        .arg(path)
        .arg("-vn")
        .arg("-sn")
        .arg("-dn")
        .arg("-ac")
        .arg("1")
        .arg("-ar")
        .arg("16000")
        .arg("-c:a")
        .arg("libopus")
        .arg("-fflags")
        .arg("+bitexact")
        .arg("-flags:a")
        .arg("+bitexact")
        .arg("-f")
        .arg("ogg")
        .arg(&destination)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true);
    let result = tokio::time::timeout(Duration::from_secs(900), command.output()).await;
    let ok = matches!(
        result,
        Ok(Ok(output))
            if output.status.success()
                && std::fs::metadata(&destination)
                    .map(|metadata| metadata.len() > 0)
                    .unwrap_or(false)
    );
    if ok {
        return Some(destination);
    }
    let _ = std::fs::remove_file(&destination);
    warn_once(
        "ffmpeg",
        "Transcription: ffmpeg failed; sending the stored file instead of its audio track",
    );
    None
}

fn remove_file(path: Option<&Path>) {
    if let Some(path) = path {
        let _ = std::fs::remove_file(path);
    }
}

// ---------------------------------------------------------------------------
// Transcript copy / skip helpers
// ---------------------------------------------------------------------------

async fn copy_transcript(
    config: &Config,
    database: &Database,
    media: &Value,
    content_hash: &str,
    account_id: i64,
    client: &mut TranscriptionClient,
    server: Option<&ServerInfo>,
) -> anyhow::Result<Option<String>> {
    let media_id = match row_str(media, "id") {
        Some(id) => id,
        None => return Ok(None),
    };
    let mut server_owned = server.cloned();
    if server_owned.is_none() {
        let loose = find_copyable_transcript(
            database,
            CopyableQuery {
                content_hash,
                preset: &client.preset,
                account_id,
                media_id,
                diarize: client.diarize,
                source: None,
                engine_name: None,
                options_tag: None,
                tagged_only: true,
            },
        )
        .await?;
        if loose.is_none() {
            return Ok(None);
        }
        match client.detect_server().await {
            Ok(detected) => server_owned = Some(detected),
            Err(_) => return Ok(None),
        }
    }
    let server = match server_owned.as_ref() {
        Some(server) => server,
        None => return Ok(None),
    };
    let (source, engine_name) = if server.job_path() {
        (SOURCE_AKOU.to_string(), SOURCE_AKOU.to_string())
    } else {
        (
            client.answer_source(server),
            if server.name.is_empty() {
                SOURCE_SYNC.to_string()
            } else {
                server.name.clone()
            },
        )
    };
    let options = client.request_options(server, config);
    let options_digest = options_tag(&options);
    let found = find_copyable_transcript(
        database,
        CopyableQuery {
            content_hash,
            preset: &client.preset,
            account_id,
            media_id,
            diarize: client.diarize && client.diarizes(server),
            source: Some(&source),
            engine_name: Some(&engine_name),
            options_tag: Some(&options_digest),
            tagged_only: false,
        },
    )
    .await?;
    let Some(found) = found else {
        return Ok(None);
    };
    if row_bool(&found, "diarize") {
        let segments = parse_list_column(&found, "segments").unwrap_or(Value::Array(Vec::new()));
        let has_real_speaker = segments
            .as_array()
            .map(|items| {
                items.iter().any(|segment| {
                    real_speaker_label(segment.get("speaker").and_then(Value::as_str)).is_some()
                })
            })
            .unwrap_or(false);
        if !has_real_speaker {
            return Ok(None);
        }
    }
    if list_media_transcripts(database, media_id, account_id)
        .await?
        .iter()
        .any(|row| row.get("status").and_then(Value::as_str) == Some("done"))
    {
        return Ok(None);
    }
    let row = enqueue_media_transcript(
        database,
        media_id,
        account_id,
        Some(content_hash),
        Some(content_hash),
        Some(&client.preset),
        None,
        false,
    )
    .await?;
    let Some(row) = row else {
        return Ok(Some("noop".to_string()));
    };
    if row.get("status").and_then(Value::as_str) != Some("queued")
        || row.get("job_id").and_then(Value::as_str).is_some()
    {
        return Ok(Some("noop".to_string()));
    }
    let Some(row_id) = transcript_row_id(&row) else {
        return Ok(Some("noop".to_string()));
    };
    let mut columns = transcript_row_columns(&found);
    columns.copied_from_id = row_str(&found, "id").and_then(|id| id.parse::<i64>().ok());
    columns.preset = Some(client.preset.clone());
    columns.content_hash = Some(content_hash.to_string());
    columns.idempotency_key = Some(content_hash.to_string());
    fill_media_transcript(database, row_id, "done", Some(account_id), &columns).await?;
    notify_transcript(database, media, row_id, "done", account_id).await;
    Ok(Some("copied".to_string()))
}

async fn skip_media(
    database: &Database,
    media: &Value,
    account_id: i64,
    reason: &str,
) -> anyhow::Result<String> {
    let Some(media_id) = row_str(media, "id") else {
        return Ok("skipped".to_string());
    };
    let duration = row_f64(media, "duration");
    let content_hash = row_str(media, "content_hash");
    if let Some(row) = mark_media_transcript_skipped(
        database,
        media_id,
        account_id,
        reason,
        content_hash,
        duration,
    )
    .await?
    {
        if let Some(row_id) = transcript_row_id(&row) {
            notify_transcript(database, media, row_id, "skipped", account_id).await;
        }
    }
    Ok("skipped".to_string())
}

/// Push ids and status only, mirroring Python's `_notify`: the browser fetches
/// the rows itself. `media` must carry `id`, `chat_id` and `message_id`.
async fn notify_transcript(
    database: &Database,
    media: &Value,
    transcript_id: i64,
    status: &str,
    account_id: i64,
) {
    let Some(chat_id) = media.get("chat_id").and_then(Value::as_i64) else {
        return;
    };
    let data = notify::transcript_data(
        account_id,
        chat_id,
        media.get("message_id").cloned().unwrap_or(Value::Null),
        media.get("id").cloned().unwrap_or(Value::Null),
        transcript_id,
        status,
    );
    notify::notify(
        database,
        NotificationType::Transcript,
        chat_id,
        data,
        Some(account_id),
    )
    .await;
}

/// The media row a notification needs, by id (Python's `_notify_rows` lookup).
async fn notify_media_row(
    database: &Database,
    media_id: &str,
    account_id: i64,
) -> anyhow::Result<Option<Value>> {
    database
        .fetch_one(
            "SELECT id, chat_id, message_id FROM media \
             WHERE account_id = ? AND id = ? LIMIT 1",
            &[Bind::I64(account_id), Bind::text(media_id)],
        )
        .await
}

/// Push each filled transcript row, like Python's `_notify_rows`.
async fn notify_transcript_rows(database: &Database, rows: &[Value]) {
    for row in rows {
        let Some(transcript_id) = transcript_row_id(row) else {
            continue;
        };
        let Some(account_id) = row.get("account_id").and_then(Value::as_i64) else {
            continue;
        };
        let Some(media_id) = row_str(row, "media_id") else {
            continue;
        };
        let Some(status) = row.get("status").and_then(Value::as_str) else {
            continue;
        };
        match notify_media_row(database, media_id, account_id).await {
            Ok(Some(media)) => {
                notify_transcript(database, &media, transcript_id, status, account_id).await
            }
            Ok(None) => {}
            Err(error) => tracing::debug!("Transcript notification media lookup failed: {error}"),
        }
    }
}

async fn store_failed(
    database: &Database,
    media: &Value,
    row_id: i64,
    account_id: i64,
    error: &str,
    source: &str,
    engine_name: Option<&str>,
    engine_version: Option<&str>,
) -> anyhow::Result<()> {
    let fill = TranscriptFill {
        error: Some(error.to_string()),
        source: Some(source.to_string()),
        engine_name: engine_name.map(ToString::to_string),
        engine_version: engine_version.map(ToString::to_string),
        ..TranscriptFill::default()
    };
    fill_media_transcript(database, row_id, "failed", Some(account_id), &fill).await?;
    notify_transcript(database, media, row_id, "failed", account_id).await;
    Ok(())
}

// ---------------------------------------------------------------------------
// One media to the server
// ---------------------------------------------------------------------------

/// One media to the server, constructing a client for the call.
pub async fn transcribe_media(
    config: &Config,
    database: &Database,
    media: &Value,
    account_id: i64,
    refetch: bool,
) -> anyhow::Result<String> {
    let mut client = TranscriptionClient::new(config);
    transcribe_media_with_client(
        config,
        database,
        media,
        account_id,
        &mut client,
        None,
        refetch,
    )
    .await
}

/// The listener's convenience call: repair/refetch is on.
pub async fn transcribe_media_now(
    config: &Config,
    database: &Database,
    media: &Value,
    account_id: i64,
) -> anyhow::Result<String> {
    transcribe_media(config, database, media, account_id, true).await
}

/// One media to the server, sharing the caller's client and server detection.
pub async fn transcribe_media_with_client(
    config: &Config,
    database: &Database,
    media: &Value,
    account_id: i64,
    client: &mut TranscriptionClient,
    server: Option<&ServerInfo>,
    refetch: bool,
) -> anyhow::Result<String> {
    if !client.configured() {
        return Ok("noop".to_string());
    }
    let Some(media_id) = row_str(media, "id").map(ToString::to_string) else {
        return Ok("noop".to_string());
    };
    let key = (account_id, media_id);
    let already = in_flight()
        .lock()
        .map(|mut set| !set.insert(key.clone()))
        .unwrap_or(true);
    if already {
        return Ok("noop".to_string());
    }
    let outcome =
        transcribe_one(config, database, media, account_id, client, server, refetch).await;
    if let Ok(mut set) = in_flight().lock() {
        set.remove(&key);
    }
    outcome
}

async fn transcribe_one(
    config: &Config,
    database: &Database,
    media: &Value,
    account_id: i64,
    client: &mut TranscriptionClient,
    server: Option<&ServerInfo>,
    refetch: bool,
) -> anyhow::Result<String> {
    let media_id = row_str(media, "id").unwrap_or_default().to_string();
    let content_hash = row_str(media, "content_hash").map(ToString::to_string);
    let media_root = &config.media_path;
    let mut path = crate::media::resolve_stored_media_path(row_str(media, "file_path"), media_root);
    let mut exists = path.as_ref().map(|path| path.is_file()).unwrap_or(false);
    if !exists {
        let repaired =
            crate::media::repair_media_row(database, media, media_root, account_id, refetch).await;
        if repaired == crate::media::STATE_REFETCH {
            return Ok("refetch".to_string());
        }
        path = crate::media::resolve_stored_media_path(row_str(media, "file_path"), media_root);
        exists = path.as_ref().map(|path| path.is_file()).unwrap_or(false);
    }
    if let Some(hash) = &content_hash {
        if let Some(outcome) =
            copy_transcript(config, database, media, hash, account_id, client, server).await?
        {
            return Ok(outcome);
        }
    }
    let max_seconds = config.transcription_max_seconds;
    if let Some(duration) = row_f64(media, "duration") {
        // Python compares unconditionally (`duration > max_seconds`), so an
        // explicit 0 or negative skips every file with a known duration
        // instead of meaning "unlimited".
        if duration > max_seconds as f64 {
            let reason = format!("longer than the {max_seconds} second limit");
            return skip_media(database, media, account_id, &reason).await;
        }
    }
    let media_type = row_str(media, "type").unwrap_or("");
    let mut duration = row_f64(media, "duration");
    let known_voice = media_type == "voice" && duration.is_some();
    if let Some(path) = &path {
        if path.is_file() && !known_voice {
            if let Some(probe) = probe_audio(path).await {
                if duration.is_none() {
                    duration = probe.duration;
                }
                if !probe.has_audio {
                    return skip_media(database, media, account_id, NO_AUDIO_TRACK).await;
                }
                if let Some(duration) = duration {
                    if duration > max_seconds as f64 {
                        let reason = format!("longer than the {max_seconds} second limit");
                        return skip_media(database, media, account_id, &reason).await;
                    }
                }
            }
        }
    }
    let newest = media.get("transcript").cloned().unwrap_or(Value::Null);
    if newest.get("status").and_then(Value::as_str) == Some("failed") {
        match newest.get("error").and_then(Value::as_str) {
            Some("file_missing") if !exists => return Ok("noop".to_string()),
            Some("file_unreadable") if exists => {
                if let Some(path) = &path {
                    let readable_path = path.clone();
                    let readable = tokio::task::spawn_blocking(move || {
                        crate::media::compute_file_hash(&readable_path).is_some()
                    })
                    .await
                    .unwrap_or(false);
                    if !readable {
                        return Ok("noop".to_string());
                    }
                }
            }
            _ => {}
        }
    }
    let source = server.map(|server| client.answer_source(server));
    let row = enqueue_media_transcript(
        database,
        &media_id,
        account_id,
        content_hash.as_deref(),
        content_hash.as_deref(),
        Some(&client.preset),
        source.as_deref(),
        false,
    )
    .await?;
    let Some(row) = row else {
        return Ok("noop".to_string());
    };
    if row.get("status").and_then(Value::as_str) != Some("queued")
        || row.get("job_id").and_then(Value::as_str).is_some()
    {
        return Ok("noop".to_string());
    }
    let Some(row_id) = transcript_row_id(&row) else {
        return Ok("noop".to_string());
    };
    if row_str(&row, "preset").is_none() {
        let fill = TranscriptFill {
            preset: Some(client.preset.clone()),
            content_hash: content_hash.clone(),
            ..TranscriptFill::default()
        };
        fill_media_transcript(database, row_id, "queued", Some(account_id), &fill).await?;
    }
    let source_label = source.clone().unwrap_or_else(|| client.sync_source());
    let Some(path) = path.filter(|path| path.is_file()) else {
        store_failed(
            database,
            media,
            row_id,
            account_id,
            "file_missing",
            &source_label,
            None,
            None,
        )
        .await?;
        return Ok("failed".to_string());
    };
    let idempotency_key = match content_hash.clone() {
        Some(hash) => hash,
        None => {
            let hash_path = path.clone();
            match tokio::task::spawn_blocking(move || crate::media::compute_file_hash(&hash_path))
                .await
            {
                Ok(Some(hash)) => hash,
                _ => {
                    store_failed(
                        database,
                        media,
                        row_id,
                        account_id,
                        "file_unreadable",
                        &source_label,
                        None,
                        None,
                    )
                    .await?;
                    return Ok("failed".to_string());
                }
            }
        }
    };
    if row_str(&row, "idempotency_key").is_none() {
        let fill = TranscriptFill {
            idempotency_key: Some(idempotency_key.clone()),
            ..TranscriptFill::default()
        };
        fill_media_transcript(database, row_id, "queued", Some(account_id), &fill).await?;
    }
    let (limit, _limit_mb) = upload_limit_bytes(config, &client.provider_name);
    let over_limit = limit
        .map(|limit| {
            std::fs::metadata(&path)
                .map(|meta| meta.len() > limit)
                .unwrap_or(true)
        })
        .unwrap_or(false);
    let extract = !SENT_AS_STORED.contains(&media_type) || over_limit;
    let mut extracted = if extract {
        extract_audio(&path).await
    } else {
        None
    };
    let outcome = send_track(
        config,
        database,
        media,
        row_id,
        account_id,
        client,
        server,
        &path,
        &idempotency_key,
        extracted.as_deref(),
        limit,
    )
    .await;
    let mut outcome = match outcome {
        Ok(outcome) => outcome,
        Err(error) => {
            remove_file(extracted.as_deref());
            return Err(error);
        }
    };
    if outcome == UPLOAD_TOO_LARGE && extracted.is_none() {
        extracted = extract_audio(&path).await;
        if extracted.is_some() {
            outcome = send_track(
                config,
                database,
                media,
                row_id,
                account_id,
                client,
                server,
                &path,
                &idempotency_key,
                extracted.as_deref(),
                limit,
            )
            .await?;
        }
    }
    remove_file(extracted.as_deref());
    if outcome == UPLOAD_TOO_LARGE {
        client.file_refusals += 1;
        tracing::warn!(
            "Transcription server refused a file as too large (HTTP 413) even as its audio track; skipped"
        );
        return skip_media(database, media, account_id, TOO_LARGE).await;
    }
    Ok(outcome)
}

#[allow(clippy::too_many_arguments)]
async fn send_track(
    config: &Config,
    database: &Database,
    media: &Value,
    row_id: i64,
    account_id: i64,
    client: &mut TranscriptionClient,
    server: Option<&ServerInfo>,
    path: &Path,
    idempotency_key: &str,
    track: Option<&Path>,
    limit: Option<u64>,
) -> anyhow::Result<String> {
    let upload_path = track.unwrap_or(path);
    if let Some(limit) = limit {
        if std::fs::metadata(upload_path)
            .map(|metadata| metadata.len() > limit)
            .unwrap_or(true)
        {
            return skip_media(database, media, account_id, TOO_LARGE).await;
        }
    }
    let upload_key = match track {
        Some(track) => {
            let hash_path = track.to_path_buf();
            tokio::task::spawn_blocking(move || crate::media::compute_file_hash(&hash_path))
                .await
                .ok()
                .flatten()
        }
        None => None,
    };
    let filename = match track {
        Some(_) => path
            .file_stem()
            .and_then(|value| value.to_str())
            .map(|stem| format!("{stem}.ogg"))
            .unwrap_or_else(|| "audio.ogg".to_string()),
        None => path
            .file_name()
            .and_then(|value| value.to_str())
            .unwrap_or("audio")
            .to_string(),
    };
    send_to_server(
        config,
        database,
        media,
        row_id,
        account_id,
        client,
        server,
        upload_path,
        &filename,
        idempotency_key,
        upload_key.as_deref(),
    )
    .await
}

fn upload_limit_bytes(config: &Config, provider_name: &str) -> (Option<u64>, i64) {
    let explicit = std::env::var("TRANSCRIPTION_MAX_UPLOAD_MB")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .is_some();
    let max_mb = if explicit {
        config.transcription_max_upload_mb
    } else if provider_name == "openai" {
        OPENAI_UPLOAD_MB
    } else {
        DEFAULT_UPLOAD_MB
    };
    let limit = if max_mb > 0 {
        Some((max_mb as u64) * 1024 * 1024)
    } else {
        None
    };
    (limit, max_mb)
}

impl TranscriptionClient {
    pub async fn get_job(&self, job_id: &str) -> TranscriptionResult<Value> {
        self.get_json(
            &format!("/v1/jobs/{}", urlencoding::encode(job_id)),
            Vec::new(),
        )
        .await
    }

    pub async fn get_result(&self, job_id: &str) -> TranscriptionResult<Value> {
        self.get_json(
            &format!("/v1/jobs/{}/result", urlencoding::encode(job_id)),
            Vec::new(),
        )
        .await
    }

    pub async fn get_events(
        &self,
        cursor: Option<&str>,
    ) -> TranscriptionResult<(Vec<Value>, Option<String>)> {
        let query = cursor
            .map(|value| vec![("after".to_string(), value.to_string())])
            .unwrap_or_default();
        let payload = self.get_json("/v1/events", query).await?;
        Ok(parse_events_page(&payload))
    }
}

async fn send_to_server(
    config: &Config,
    database: &Database,
    media: &Value,
    row_id: i64,
    account_id: i64,
    client: &mut TranscriptionClient,
    server: Option<&ServerInfo>,
    upload_path: &Path,
    filename: &str,
    idempotency_key: &str,
    upload_key: Option<&str>,
) -> anyhow::Result<String> {
    let mut server_owned = server.cloned();
    if server_owned.is_none() {
        match client.detect_server().await {
            Ok(detected) => server_owned = Some(detected),
            Err(error) => {
                tracing::warn!(
                    "Transcription server unreachable ({}); the media stays queued",
                    error.reason
                );
                return Ok("unreachable".to_string());
            }
        }
    }
    let Some(server) = server_owned.as_ref() else {
        return Ok("unreachable".to_string());
    };
    if client.provider_name == SOURCE_AKOU && !server.job_path() {
        tracing::warn!(
            "Transcription: TRANSCRIPTION_PROVIDER=akou but the server did not answer as akou with jobs; nothing sent, the media stays queued"
        );
        return Ok("refused".to_string());
    }
    let diarize = client.diarize && client.diarizes(server);
    let options = client.request_options(server, config);
    let fill = TranscriptFill {
        diarize: Some(diarize),
        options_tag: Some(options_tag(&options)),
        ..TranscriptFill::default()
    };
    fill_media_transcript(database, row_id, "queued", Some(account_id), &fill).await?;
    if server.job_path() {
        return submit_job(
            config,
            database,
            media,
            row_id,
            account_id,
            client,
            server,
            upload_path,
            filename,
            idempotency_key,
            upload_key,
        )
        .await;
    }
    let model = client.sync_model(server);
    let prompt = prompt_for(config);
    let result = client
        .provider_transcribe(upload_path, filename, &model, prompt.as_deref())
        .await;
    match result {
        Ok(columns) => {
            client.answered = true;
            let fill = result_fill(
                &columns,
                client.answer_source(server),
                Some(if server.name.is_empty() {
                    SOURCE_SYNC.to_string()
                } else {
                    server.name.clone()
                }),
                if server.version.is_empty() {
                    None
                } else {
                    Some(server.version.clone())
                },
                Some(client.preset.clone()),
            );
            fill_media_transcript(database, row_id, "done", Some(account_id), &fill).await?;
            notify_transcript(database, media, row_id, "done", account_id).await;
            Ok("done".to_string())
        }
        Err(error) => {
            if error.transient && !error.stalled {
                tracing::warn!(
                    "Transcription server unreachable ({}); the media stays queued",
                    error.reason
                );
                return Ok("unreachable".to_string());
            }
            if error.is_server_refusal() || error.status == Some(404) {
                tracing::warn!(
                    "Transcription server refused the request ({}); the media stays queued",
                    error.reason
                );
                return Ok("refused".to_string());
            }
            if error.status == Some(413) {
                return Ok(UPLOAD_TOO_LARGE.to_string());
            }
            if error
                .status
                .map(|status| (400..500).contains(&status))
                .unwrap_or(false)
            {
                client.file_refusals += 1;
            }
            let source = client.answer_source(server);
            store_failed(
                database,
                media,
                row_id,
                account_id,
                &error.reason,
                &source,
                if server.name.is_empty() {
                    None
                } else {
                    Some(server.name.as_str())
                },
                if server.version.is_empty() {
                    None
                } else {
                    Some(server.version.as_str())
                },
            )
            .await?;
            let outcome = if error.stalled || error.is_server_failure() {
                "stalled"
            } else {
                "failed"
            };
            Ok(outcome.to_string())
        }
    }
}

fn options_disagree(job: &Value, sent: &Value) -> bool {
    if let Some(answered) = job.get("diarize").and_then(Value::as_bool) {
        if Some(answered) != sent.get("diarize").and_then(Value::as_bool) {
            return true;
        }
    }
    let sent_preset = sent.get("preset").and_then(Value::as_str).unwrap_or("auto");
    if sent_preset != "auto" {
        if let Some(preset) = job.get("preset").and_then(Value::as_str) {
            if preset != sent_preset {
                return true;
            }
        }
    }
    false
}

async fn free_job_id(
    database: &Database,
    media_id: &str,
    account_id: i64,
    row_id: i64,
    job_id: Option<&str>,
) -> anyhow::Result<Option<String>> {
    let Some(job_id) = job_id else {
        return Ok(None);
    };
    let siblings = list_media_transcripts(database, media_id, account_id).await?;
    let taken = siblings.iter().any(|row| {
        transcript_row_id(row)
            .map(|id| id != row_id)
            .unwrap_or(false)
            && row.get("job_id").and_then(Value::as_str) == Some(job_id)
    });
    Ok(if taken {
        None
    } else {
        Some(job_id.to_string())
    })
}

#[allow(clippy::too_many_arguments)]
async fn submit_job(
    config: &Config,
    database: &Database,
    media: &Value,
    row_id: i64,
    account_id: i64,
    client: &mut TranscriptionClient,
    server: &ServerInfo,
    upload_path: &Path,
    filename: &str,
    idempotency_key: &str,
    upload_key: Option<&str>,
) -> anyhow::Result<String> {
    let media_id = row_str(media, "id").unwrap_or_default();
    let earlier = list_media_transcripts(database, media_id, account_id)
        .await?
        .into_iter()
        .filter(|row| {
            transcript_row_id(row)
                .map(|id| id != row_id)
                .unwrap_or(false)
                && matches!(
                    row.get("status").and_then(Value::as_str),
                    Some("done" | "failed")
                )
        })
        .count() as i64;
    let callback = if config.transcription_callback_url.is_empty() {
        None
    } else {
        Some(config.transcription_callback_url.as_str())
    };
    let options = client.job_options();
    let key = attempt_key(
        upload_key.unwrap_or(idempotency_key),
        earlier,
        Some(&options),
    );
    let mut fields = vec![
        (
            "preset".to_string(),
            options
                .get("preset")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .to_string(),
        ),
        (
            "language".to_string(),
            options
                .get("language")
                .and_then(Value::as_str)
                .unwrap_or("auto")
                .to_string(),
        ),
        (
            "metadata".to_string(),
            serde_json::to_string(&json!({ "content_hash": idempotency_key }))
                .unwrap_or_else(|_| "{}".to_string()),
        ),
        (
            "diarize".to_string(),
            if client.diarize { "true" } else { "false" }.to_string(),
        ),
    ];
    if let Some(callback) = callback {
        fields.push(("callback_url".to_string(), callback.to_string()));
    }
    let spec = RequestSpec::new(
        reqwest::Method::POST,
        "/v1/jobs",
        Duration::from_secs(TranscriptionClient::UPLOAD_TIMEOUT_SECONDS),
    )
    .header("Idempotency-Key", &key)
    .multipart(fields, Some(upload_spec(upload_path, filename)));
    let job = match client.request_json_spec(&spec).await {
        Ok(job) => job,
        Err(error) => {
            if error.transient {
                tracing::warn!(
                    "Transcription server unreachable ({}); the media stays queued",
                    error.reason
                );
                return Ok("unreachable".to_string());
            }
            if error.status == Some(413) {
                return Ok(UPLOAD_TOO_LARGE.to_string());
            }
            if error.is_server_refusal() || error.is_server_failure() {
                if error.reason == "callback_not_allowed" {
                    tracing::warn!(
                        "Transcription: akou refused TRANSCRIPTION_CALLBACK_URL (callback_not_allowed); add its host to the key's callback-host allowlist or unset it. Ending this run"
                    );
                } else {
                    tracing::warn!(
                        "Transcription server refused the job ({}); the media stays queued",
                        error.reason
                    );
                }
                return Ok("refused".to_string());
            }
            if error
                .status
                .map(|status| (400..500).contains(&status))
                .unwrap_or(false)
            {
                client.file_refusals += 1;
            }
            store_failed(
                database,
                media,
                row_id,
                account_id,
                &error.reason,
                SOURCE_AKOU,
                None,
                None,
            )
            .await?;
            return Ok("failed".to_string());
        }
    };
    client.answered = true;
    let data = flat_job(&job);
    let Some(job_id) = data
        .get("job_id")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
    else {
        store_failed(
            database,
            media,
            row_id,
            account_id,
            "invalid_job",
            SOURCE_AKOU,
            None,
            None,
        )
        .await?;
        return Ok("failed".to_string());
    };
    let job_id = job_id.to_string();
    if options_disagree(&job, &client.job_options()) {
        store_failed(
            database,
            media,
            row_id,
            account_id,
            OPTIONS_MISMATCH,
            SOURCE_AKOU,
            None,
            None,
        )
        .await?;
        return Ok("failed".to_string());
    }
    let mut data = data;
    let status = data
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    if status == "done" && data.get("text").and_then(Value::as_str).is_none() {
        match client.get_result(&job_id).await {
            Ok(result) => data = result,
            Err(error) => {
                tracing::warn!("Transcription result not read yet ({})", error.reason);
                if let Some(free) =
                    free_job_id(database, media_id, account_id, row_id, Some(&job_id)).await?
                {
                    let fill = TranscriptFill {
                        job_id: Some(free),
                        source: Some(SOURCE_AKOU.to_string()),
                        ..TranscriptFill::default()
                    };
                    fill_media_transcript(database, row_id, "running", Some(account_id), &fill)
                        .await?;
                }
                return Ok("submitted".to_string());
            }
        };
    }
    if let Some(map) = data.as_object_mut() {
        map.insert("job_id".to_string(), Value::String(job_id.clone()));
    }
    let outcome = job_outcome(
        &data,
        if server.version.is_empty() {
            None
        } else {
            Some(&server.version)
        },
    );
    let Some((outcome_status, _columns)) = outcome else {
        if let Some(free) =
            free_job_id(database, media_id, account_id, row_id, Some(&job_id)).await?
        {
            let mut fill = columns_or_empty(&data, server);
            fill.job_id = Some(free);
            let target_status = if status == "running" {
                "running"
            } else {
                "queued"
            };
            fill_media_transcript(database, row_id, target_status, Some(account_id), &fill).await?;
        }
        return Ok("submitted".to_string());
    };
    let filled = store_job_outcome(
        database,
        media,
        row_id,
        account_id,
        &data,
        idempotency_key,
        server,
    )
    .await?;
    notify_transcript_rows(database, &filled).await;
    Ok(outcome_status)
}

fn columns_or_empty(data: &Value, server: &ServerInfo) -> TranscriptFill {
    job_outcome(
        data,
        if server.version.is_empty() {
            None
        } else {
            Some(&server.version)
        },
    )
    .map(|(_, columns)| columns)
    .unwrap_or_else(|| TranscriptFill {
        source: Some(SOURCE_AKOU.to_string()),
        ..TranscriptFill::default()
    })
}

async fn store_job_outcome(
    database: &Database,
    media: &Value,
    row_id: i64,
    account_id: i64,
    data: &Value,
    idempotency_key: &str,
    server: &ServerInfo,
) -> anyhow::Result<Vec<Value>> {
    let media_id = row_str(media, "id").unwrap_or_default();
    let engine_version = if server.version.is_empty() {
        None
    } else {
        Some(server.version.as_str())
    };
    let Some((status, columns)) = job_outcome(data, engine_version) else {
        return Ok(Vec::new());
    };
    let filled = apply_job_outcome(database, data, Some(idempotency_key), engine_version).await?;
    if filled
        .iter()
        .any(|row| transcript_row_id(row) == Some(row_id))
    {
        return Ok(filled);
    }
    let job_id = data.get("job_id").and_then(Value::as_str);
    let free = free_job_id(database, media_id, account_id, row_id, job_id).await?;
    let mut columns = columns;
    columns.job_id = free;
    if fill_media_transcript(database, row_id, &status, Some(account_id), &columns).await? {
        return Ok(vec![json!({
            "id": row_id,
            "account_id": account_id,
            "media_id": media_id,
            "status": status,
        })]);
    }
    Ok(filled)
}

async fn reconcile_events(
    database: &Database,
    client: &TranscriptionClient,
    server: &ServerInfo,
) -> anyhow::Result<usize> {
    let mut cursor = get_transcription_events_cursor(database).await?;
    let mut filled_total = 0usize;
    for _ in 0..MAX_EVENT_PAGES {
        let (events, next_cursor) = client.get_events(cursor.as_deref()).await?;
        for event in &events {
            let Some(mut data) = event_data(event) else {
                continue;
            };
            if data.get("status").and_then(Value::as_str) == Some("done")
                && data.get("text").and_then(Value::as_str).is_none()
            {
                if let Some(job_id) = data.get("job_id").and_then(Value::as_str) {
                    match client.get_result(job_id).await {
                        Ok(result) => {
                            let metadata = result
                                .get("metadata")
                                .cloned()
                                .or_else(|| data.get("metadata").cloned());
                            data = result;
                            if let Some(map) = data.as_object_mut() {
                                map.insert("status".to_string(), Value::String("done".to_string()));
                                if let Some(metadata) = metadata {
                                    map.insert("metadata".to_string(), metadata);
                                }
                            }
                        }
                        Err(error) => {
                            if error.transient
                                || error.is_server_refusal()
                                || error.is_server_failure()
                            {
                                return Err(error.into());
                            }
                            continue;
                        }
                    }
                }
            }
            let engine_version = if server.version.is_empty() {
                None
            } else {
                Some(server.version.as_str())
            };
            let filled = apply_job_outcome(database, &data, None, engine_version).await?;
            filled_total += filled.len();
            notify_transcript_rows(database, &filled).await;
        }
        if next_cursor.is_none() || next_cursor == cursor {
            break;
        }
        if let Some(next) = &next_cursor {
            set_transcription_events_cursor(database, next).await?;
        }
        cursor = next_cursor;
        if events.is_empty() {
            break;
        }
    }
    Ok(filled_total)
}

async fn poll_stragglers(
    database: &Database,
    client: &TranscriptionClient,
    server: &ServerInfo,
    account_id: i64,
) -> anyhow::Result<usize> {
    let now = util::now_naive();
    let stale_before = now - chrono::Duration::minutes(STALE_QUEUED_MINUTES);
    let expired_before = now - chrono::Duration::days(server.retain_days.max(1));
    let mut finished = 0usize;
    for row in get_open_job_transcripts(database, account_id, Some(stale_before)).await? {
        let Some(row_id) = transcript_row_id(&row) else {
            continue;
        };
        let stored_at = date_value(&row, "job_stored_at")
            .or_else(|| date_value(&row, "requested_at"))
            .unwrap_or(now);
        if stored_at < expired_before {
            if fill_media_transcript(
                database,
                row_id,
                "failed",
                Some(account_id),
                &TranscriptFill {
                    error: Some("expired".to_string()),
                    ..TranscriptFill::default()
                },
            )
            .await?
            {
                finished += 1;
                notify_transcript_rows(
                    database,
                    &[json!({
                        "id": row_id,
                        "account_id": account_id,
                        "media_id": row.get("media_id").cloned().unwrap_or(Value::Null),
                        "status": "failed",
                    })],
                )
                .await;
            }
            continue;
        }
        let Some(job_id) = row.get("job_id").and_then(Value::as_str) else {
            continue;
        };
        let job = match client.get_job(job_id).await {
            Ok(job) => job,
            Err(error) => {
                if error.transient || error.is_server_refusal() || error.is_server_failure() {
                    return Err(error.into());
                }
                if error.reason == "not_found"
                    && fill_media_transcript(
                        database,
                        row_id,
                        "failed",
                        Some(account_id),
                        &TranscriptFill {
                            error: Some("not_found".to_string()),
                            ..TranscriptFill::default()
                        },
                    )
                    .await?
                {
                    finished += 1;
                    notify_transcript_rows(
                        database,
                        &[json!({
                            "id": row_id,
                            "account_id": account_id,
                            "media_id": row.get("media_id").cloned().unwrap_or(Value::Null),
                            "status": "failed",
                        })],
                    )
                    .await;
                }
                continue;
            }
        };
        let mut data = flat_job(&job);
        if data.get("status").and_then(Value::as_str) == Some("done")
            && data.get("text").and_then(Value::as_str).is_none()
        {
            match client.get_result(job_id).await {
                Ok(result) => data = result,
                Err(error) => {
                    if error.transient || error.is_server_refusal() || error.is_server_failure() {
                        return Err(error.into());
                    }
                    continue;
                }
            }
        }
        if data.get("status").and_then(Value::as_str) == Some("running")
            && row.get("status").and_then(Value::as_str) == Some("queued")
        {
            fill_media_transcript(
                database,
                row_id,
                "running",
                Some(account_id),
                &TranscriptFill::default(),
            )
            .await?;
            continue;
        }
        let Some(map) = data.as_object_mut() else {
            continue;
        };
        map.insert("job_id".to_string(), Value::String(job_id.to_string()));
        let media_id = row_str(&row, "media_id").unwrap_or_default().to_string();
        let media = json!({ "id": media_id });
        let idempotency = row_str(&row, "idempotency_key")
            .unwrap_or_default()
            .to_string();
        let filled = store_job_outcome(
            database,
            &media,
            row_id,
            account_id,
            &data,
            &idempotency,
            server,
        )
        .await?;
        finished += filled.len();
        notify_transcript_rows(database, &filled).await;
    }
    Ok(finished)
}

// ---------------------------------------------------------------------------
// Drain
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Default, Serialize)]
pub struct DrainStats {
    pub done: i64,
    pub failed: i64,
    pub skipped: i64,
    pub submitted: i64,
    pub refused: i64,
    pub unreachable: i64,
    pub stalled: i64,
    pub noop: i64,
    pub reconciled: i64,
    pub polled: i64,
    pub copied: i64,
    pub refetch: i64,
    pub file_refusals: i64,
}

impl DrainStats {
    fn bump(&mut self, outcome: &str) {
        match outcome {
            "done" => self.done += 1,
            "failed" => self.failed += 1,
            "skipped" => self.skipped += 1,
            "submitted" => self.submitted += 1,
            "refused" => self.refused += 1,
            "unreachable" => self.unreachable += 1,
            "stalled" => self.stalled += 1,
            "copied" => self.copied += 1,
            "refetch" => self.refetch += 1,
            _ => self.noop += 1,
        }
    }
}

fn drain_settings(config: &Config) -> (BTreeSet<String>, i64, Vec<i64>) {
    let types = if config.transcription_types.is_empty() {
        let mut set = BTreeSet::new();
        set.insert("voice".to_string());
        set
    } else {
        config.transcription_types.clone()
    };
    let per_run = config.transcription_backfill_per_run.max(1);
    let priority = config.transcription_priority_chat_ids.clone();
    (types, per_run, priority)
}

fn is_file_check(media: &Value) -> bool {
    let transcript = media.get("transcript").cloned().unwrap_or(Value::Null);
    transcript.get("status").and_then(Value::as_str) == Some("failed")
        && transcript
            .get("error")
            .and_then(Value::as_str)
            .map(|reason| TRANSCRIPT_FILE_ERRORS.contains(&reason))
            .unwrap_or(false)
}

/// Whether a drain of this account has work, read from the database alone.
pub async fn transcription_waiting(
    config: &Config,
    database: &Database,
    account_id: i64,
) -> anyhow::Result<bool> {
    if !get_open_job_transcripts(database, account_id, None)
        .await?
        .is_empty()
    {
        return Ok(true);
    }
    let (types, _, priority) = drain_settings(config);
    let sending: HashSet<String> = in_flight()
        .lock()
        .map(|set| {
            set.iter()
                .filter(|(owner, _)| *owner == account_id)
                .map(|(_, media_id)| media_id.clone())
                .collect()
        })
        .unwrap_or_default();
    let per_run = 1 + sending.len() as i64;
    let stale = util::now_naive() - chrono::Duration::minutes(STALE_QUEUED_MINUTES);
    let rows =
        get_media_awaiting_transcription(database, account_id, &types, per_run, stale, &priority)
            .await?;
    Ok(rows
        .iter()
        .any(|media| !is_file_check(media) && !media_id_is_sending(media, &sending)))
}

fn media_id_is_sending(media: &Value, sending: &HashSet<String>) -> bool {
    row_str(media, "id")
        .map(|id| sending.contains(id))
        .unwrap_or(false)
}

/// The timer's drain: one drain when this account has work, else nothing.
pub async fn drain_if_waiting(
    config: &Config,
    database: &Database,
    account_id: i64,
) -> anyhow::Result<Option<DrainStats>> {
    if !config.transcription_enabled {
        return Ok(None);
    }
    let mut client = TranscriptionClient::new(config);
    if !client.configured() {
        return Ok(None);
    }
    let guard = match drain_lock().try_lock() {
        Ok(guard) => guard,
        Err(_) => {
            tracing::debug!("Transcription: a drain is already running; the timer skips this tick");
            return Ok(None);
        }
    };
    let _guard = guard;
    if !transcription_waiting(config, database, account_id).await? {
        return Ok(None);
    }
    let mut stats = drain_inner(config, database, account_id, &mut client, false).await?;
    stats.file_refusals = client.file_refusals;
    Ok(Some(stats))
}

/// One drain, after any drain already running in this process ends.
pub async fn drain_transcriptions(
    config: &Config,
    database: &Database,
    account_id: i64,
) -> anyhow::Result<DrainStats> {
    let mut client = TranscriptionClient::new(config);
    let _guard = drain_lock().lock().await;
    let mut stats = drain_inner(config, database, account_id, &mut client, true).await?;
    stats.file_refusals = client.file_refusals;
    Ok(stats)
}

async fn drain_inner(
    config: &Config,
    database: &Database,
    account_id: i64,
    client: &mut TranscriptionClient,
    refetch: bool,
) -> anyhow::Result<DrainStats> {
    let mut stats = DrainStats::default();
    if !config.transcription_enabled {
        return Ok(stats);
    }
    if !client.configured() {
        tracing::debug!("Transcription: no server configured, nothing to drain");
        return Ok(stats);
    }
    let server = match client.detect_server().await {
        Ok(server) => server,
        Err(error) => {
            tracing::warn!(
                "Transcription server unreachable ({}); skipping this run",
                error.reason
            );
            return Ok(stats);
        }
    };
    if client.provider_name == SOURCE_AKOU && !server.job_path() {
        tracing::warn!(
            "Transcription: TRANSCRIPTION_PROVIDER=akou but the server did not answer as akou with jobs; nothing sent, the media stays queued"
        );
        return Ok(stats);
    }
    let server_name = if server.name.is_empty() {
        SOURCE_SYNC
    } else {
        server.name.as_str()
    };
    if let Err(error) = set_transcription_server(database, server_name, &server.version).await {
        tracing::debug!("Could not record the transcription server: {error}");
    }
    if server.job_path() {
        match reconcile_events(database, client, &server).await {
            Ok(filled) => stats.reconciled = filled as i64,
            Err(error) => {
                let transcription_error = error.downcast_ref::<TranscriptionError>().cloned();
                if let Some(error) = transcription_error {
                    if error.transient {
                        tracing::warn!(
                            "Transcription server unreachable ({}); skipping this run",
                            error.reason
                        );
                        return Ok(stats);
                    }
                    if error.is_server_refusal() || error.is_server_failure() {
                        tracing::warn!(
                            "Transcription server refused the feed ({}) ; skipping this run",
                            error.reason
                        );
                        return Ok(stats);
                    }
                }
                tracing::warn!("Transcription reconcile stopped; the submit step still runs");
            }
        }
        match poll_stragglers(database, client, &server, account_id).await {
            Ok(filled) => stats.polled = filled as i64,
            Err(error) => {
                let transcription_error = error.downcast_ref::<TranscriptionError>().cloned();
                if let Some(error) = transcription_error {
                    if error.transient {
                        tracing::warn!(
                            "Transcription server unreachable ({}); skipping this run",
                            error.reason
                        );
                        return Ok(stats);
                    }
                    if error.is_server_refusal() || error.is_server_failure() {
                        tracing::warn!(
                            "Transcription server refused the poll ({}); skipping this run",
                            error.reason
                        );
                        return Ok(stats);
                    }
                }
                tracing::warn!("Transcription poll stopped; the submit step still runs");
            }
        }
    }
    let (types, mut per_run, priority) = drain_settings(config);
    if server.job_path() {
        per_run -= get_open_job_transcripts(database, account_id, None)
            .await?
            .len() as i64;
    }
    let stale = util::now_naive() - chrono::Duration::minutes(STALE_QUEUED_MINUTES);
    let media_rows =
        get_media_awaiting_transcription(database, account_id, &types, per_run, stale, &priority)
            .await?;
    if media_rows.is_empty() {
        log_drain_summary(&stats, 0);
        return Ok(stats);
    }
    let mut handled = 0i64;
    for media in &media_rows {
        if handled >= per_run {
            break;
        }
        let outcome = transcribe_media_with_client(
            config,
            database,
            media,
            account_id,
            client,
            Some(&server),
            refetch,
        )
        .await?;
        stats.bump(&outcome);
        if outcome != "noop" {
            handled += 1;
        }
        if !client.answered && client.file_refusals >= 2 {
            tracing::warn!(
                "Transcription server refused {} files and answered none this run; ending the run. Check TRANSCRIPTION_MODEL and TRANSCRIPTION_LANGUAGE",
                client.file_refusals
            );
            break;
        }
        if matches!(outcome.as_str(), "unreachable" | "stalled" | "refused") {
            break;
        }
    }
    log_drain_summary(&stats, media_rows.len());
    Ok(stats)
}

fn log_drain_summary(stats: &DrainStats, media_count: usize) {
    let did_work = stats.done
        + stats.copied
        + stats.failed
        + stats.skipped
        + stats.submitted
        + stats.refused
        + stats.unreachable
        + stats.stalled
        + stats.refetch
        + stats.reconciled
        + stats.polled
        > 0;
    if did_work {
        tracing::info!(
            "Transcription drain: {} done, {} copied, {} failed, {} skipped, {} submitted, {} refused, {} unreachable, {} sent back to download of {} media; {} filled from the event feed, {} from the poll",
            stats.done,
            stats.copied,
            stats.failed + stats.stalled,
            stats.skipped,
            stats.submitted,
            stats.refused,
            stats.unreachable,
            stats.refetch,
            media_count,
            stats.reconciled,
            stats.polled
        );
    } else {
        tracing::debug!(
            "Transcription drain looked at {} media and changed nothing",
            media_count
        );
    }
}

/// Enqueue queued rows for downloaded media that has no transcript row yet.
pub async fn backfill_transcriptions(
    config: &Config,
    database: &Database,
    account_id: i64,
    limit: i64,
) -> anyhow::Result<i64> {
    let (types, _, priority) = drain_settings(config);
    let wanted: Vec<String> = types
        .iter()
        .filter(|kind| crate::message_utils::TRANSCRIBABLE_TYPES.contains(&kind.as_str()))
        .cloned()
        .collect();
    if wanted.is_empty() || limit <= 0 {
        return Ok(0);
    }
    let type_ph = placeholders(wanted.len());
    let mut binds: Vec<Bind> = vec![Bind::I64(account_id)];
    for kind in &wanted {
        binds.push(Bind::text(kind.clone()));
    }
    binds.push(Bind::I64(limit));
    let rows = database
        .fetch_all(
            &format!(
                "SELECT m.id FROM media m WHERE m.account_id = ? AND m.downloaded = 1 \
                 AND m.type IN ({type_ph}) \
                 AND (m.type <> 'document' OR lower(m.mime_type) LIKE 'audio/%' OR lower(m.mime_type) LIKE 'video/%') \
                 AND NOT EXISTS (SELECT 1 FROM media_transcripts t \
                                 WHERE t.account_id = m.account_id AND t.media_id = m.id) \
                 ORDER BY CASE WHEN m.download_date IS NULL THEN 1 ELSE 0 END, \
                 m.download_date DESC, m.id DESC LIMIT ?"
            ),
            &binds,
        )
        .await?;
    let mut queued = 0i64;
    for row in rows {
        let Some(media_id) = row.get("id").and_then(Value::as_str) else {
            continue;
        };
        let row = enqueue_media_transcript(
            database,
            media_id,
            account_id,
            None,
            None,
            Some(&config.transcription_preset),
            None,
            false,
        )
        .await?;
        if row.is_some() {
            queued += 1;
        }
    }
    let _ = priority;
    Ok(queued)
}

// ---------------------------------------------------------------------------
// Web-facing transcript views
// ---------------------------------------------------------------------------

/// The text as speaker turns when the segments name more than one speaker.
pub fn speaker_turns(segments: &Value) -> Option<Vec<Value>> {
    let segments = match segments {
        Value::String(text) => serde_json::from_str::<Value>(text).ok()?,
        Value::Array(items) => Value::Array(items.clone()),
        _ => return None,
    };
    let items = segments.as_array()?;
    let mut numbers: HashMap<String, i64> = HashMap::new();
    let mut turns: Vec<Value> = Vec::new();
    let mut leading: Vec<String> = Vec::new();
    for segment in items {
        let Some(text) = segment.get("text").and_then(Value::as_str) else {
            continue;
        };
        let text = text.trim();
        if text.is_empty() {
            continue;
        }
        match real_speaker_label(segment.get("speaker").and_then(Value::as_str)) {
            None => {
                if let Some(last) = turns.last_mut() {
                    if let Some(previous) = last.get("text").and_then(Value::as_str) {
                        let joined = format!("{previous} {text}");
                        last["text"] = Value::String(joined);
                    }
                } else {
                    leading.push(text.to_string());
                }
            }
            Some(speaker) => {
                let number = match numbers.get(&speaker) {
                    Some(number) => *number,
                    None => {
                        let number = numbers.len() as i64 + 1;
                        numbers.insert(speaker.clone(), number);
                        number
                    }
                };
                let append = turns
                    .last()
                    .and_then(|turn| turn.get("speaker").and_then(Value::as_i64))
                    == Some(number);
                if append {
                    if let Some(last) = turns.last_mut() {
                        let previous = last.get("text").and_then(Value::as_str).unwrap_or("");
                        last["text"] = Value::String(format!("{previous} {text}"));
                    }
                } else {
                    let mut text_parts = leading.clone();
                    text_parts.push(text.to_string());
                    leading.clear();
                    turns.push(json!({
                        "speaker": number,
                        "text": text_parts.join(" "),
                    }));
                }
            }
        }
    }
    if numbers.len() > 1 { Some(turns) } else { None }
}

fn parse_models(row: &Value) -> Value {
    match row.get("models") {
        Some(Value::String(text)) if !text.is_empty() => {
            serde_json::from_str::<Value>(text).unwrap_or(Value::Null)
        }
        Some(Value::Array(items)) => Value::Array(items.clone()),
        _ => Value::Null,
    }
}

/// One transcript row as a bubble needs it, plus its speaker turns.
pub fn transcript_view(row: &Value) -> Value {
    let mut view = Map::new();
    for field in [
        "id",
        "status",
        "error",
        "text",
        "language",
        "source",
        "engine_name",
        "engine_version",
        "preset",
        "confidence",
        "duration_s",
        "requested_at",
        "completed_at",
    ] {
        view.insert(
            field.to_string(),
            row.get(field).cloned().unwrap_or(Value::Null),
        );
    }
    view.insert("models".to_string(), parse_models(row));
    let turns = row
        .get("segments")
        .and_then(speaker_turns)
        .map(Value::Array)
        .unwrap_or(Value::Null);
    view.insert("turns".to_string(), turns);
    Value::Object(view)
}

/// Alias for the web handlers' naming (`_transcript_payload`).
pub fn transcript_payload(row: &Value) -> Value {
    transcript_view(row)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn language_names_and_three_letter_codes_map() {
        assert_eq!(language_tag(Some("Spanish")), Some("es".to_string()));
        assert_eq!(language_tag(Some("eng")), Some("en".to_string()));
        assert_eq!(language_tag(Some("pt-BR")), Some("pt-BR".to_string()));
        assert_eq!(language_tag(Some("unknown")), None);
    }

    #[test]
    fn options_tag_is_canonical_and_stable() {
        let left = json!({"preset": "fast", "language": "es", "diarize": false});
        let right = json!({"diarize": false, "language": "es", "preset": "fast"});
        assert_eq!(options_tag(&left), options_tag(&right));
    }

    #[test]
    fn speaker_turns_merge_runs() {
        let segments = json!([
            {"text": "hola", "speaker": "s0"},
            {"text": "que tal", "speaker": "s0"},
            {"text": "bien", "speaker": "s1"}
        ]);
        let turns = speaker_turns(&segments).unwrap();
        assert_eq!(turns.len(), 2);
        assert_eq!(turns[0]["text"].as_str(), Some("hola que tal"));
    }
}
