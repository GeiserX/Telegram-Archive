use crate::{
    ConfigError, EventsPage, Provider, ProviderOptions, Timing, contract::safe_code,
    options::parse_url, parse_events_page,
};
use bytes::Bytes;
use reqwest::{
    Body, Client, RequestBuilder, Url,
    header::{CONTENT_LENGTH, CONTENT_TYPE},
    multipart::{Form, Part},
};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{path::PathBuf, sync::Arc, time::Duration};
use tokio::{fs::File, sync::Notify, time::timeout};
use tokio_util::io::{InspectReader, ReaderStream};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerInfo {
    pub name: String,
    pub version: String,
    pub jobs: bool,
    pub retain_days: u64,
}
impl Default for ServerInfo {
    fn default() -> Self {
        Self {
            name: String::new(),
            version: String::new(),
            jobs: false,
            retain_days: 7,
        }
    }
}
impl ServerInfo {
    pub fn job_path(&self) -> bool {
        self.name == "akou" && self.jobs
    }
    pub fn engine(&self) -> &str {
        if self.name.is_empty() {
            "openai"
        } else {
            &self.name
        }
    }
    pub fn version(&self) -> Option<&str> {
        (!self.version.is_empty()).then_some(&self.version)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{reason}")]
pub struct TranscriptionError {
    pub reason: String,
    pub status: Option<u16>,
    pub transient: bool,
    pub stalled: bool,
}
impl TranscriptionError {
    pub(crate) fn new(reason: &str) -> Self {
        Self {
            reason: reason.into(),
            status: None,
            transient: false,
            stalled: false,
        }
    }
    pub(crate) fn timeout() -> Self {
        Self {
            transient: true,
            stalled: true,
            ..Self::new("timeout")
        }
    }
    fn transport(e: reqwest::Error) -> Self {
        if e.is_builder() {
            return Self::new("invalid_request");
        }
        let reason = if e.is_timeout() {
            "timeout"
        } else if e.is_connect() {
            "connect_error"
        } else {
            "transport_error"
        };
        Self {
            transient: true,
            stalled: !e.is_connect(),
            ..Self::new(reason)
        }
    }
    pub fn refused(&self) -> bool {
        matches!(self.status, Some(401 | 402 | 403 | 429))
            || matches!(
                self.reason.as_str(),
                "callback_not_allowed" | "preset_unavailable"
            )
    }
    pub fn server_failed(&self) -> bool {
        self.status.is_some_and(|s| s >= 500)
    }
    pub fn stops_reconciliation(&self) -> bool {
        self.transient || self.refused() || self.server_failed()
    }
}

/// A job id must fit one URL path segment that the server can be polled at.
pub(crate) fn valid_job_id(id: &str) -> bool {
    !matches!(id, "" | "." | "..")
}

/// Bytes for small inputs or a disk path reopened on each upload attempt.
pub enum Upload {
    Bytes(Bytes),
    File(PathBuf),
}
impl Upload {
    /// `progress` hears of each piece of a file that goes out.
    async fn body(&self, progress: &Arc<Notify>) -> Result<(Body, u64), TranscriptionError> {
        match self {
            Self::Bytes(b) => Ok((Body::from(b.clone()), b.len() as u64)),
            Self::File(path) => {
                let unreadable = |_| TranscriptionError::new("file_unreadable");
                let file = File::open(path).await.map_err(unreadable)?;
                let len = file.metadata().await.map_err(unreadable)?.len();
                let progress = progress.clone();
                let file = InspectReader::new(file, move |_| progress.notify_one());
                Ok((Body::wrap_stream(ReaderStream::new(file)), len))
            }
        }
    }
}

pub(crate) enum Payload<'a> {
    Get,
    Json(Value),
    Raw(&'a Upload, String),
    Multipart {
        upload: &'a Upload,
        filename: &'a str,
        fields: Vec<(&'static str, String)>,
    },
}
impl Payload<'_> {
    async fn attach(
        &self,
        request: RequestBuilder,
        progress: &Arc<Notify>,
    ) -> Result<RequestBuilder, TranscriptionError> {
        Ok(match self {
            Self::Get => request,
            Self::Json(data) => request.json(data),
            Self::Raw(upload, mime) => {
                let (body, len) = upload.body(progress).await?;
                request
                    .header(CONTENT_TYPE, mime)
                    .header(CONTENT_LENGTH, len)
                    .body(body)
            }
            Self::Multipart {
                upload,
                filename,
                fields,
            } => {
                let (body, len) = upload.body(progress).await?;
                let file = Part::stream_with_length(body, len)
                    .file_name(filename.to_string())
                    .mime_str("application/octet-stream")
                    .unwrap();
                let mut form = Form::new().percent_encode_noop();
                for (key, value) in fields {
                    form = form.text(*key, value.clone());
                }
                request.multipart(form.part("file", file))
            }
        })
    }
}

/// A pooled HTTP client for one configured provider. Redirects and implicit
/// retries are disabled. Only the explicit retry loop may replay an upload.
pub struct TranscriptionClient {
    http: Client,
    base: Url,
    option_host: String,
    pub(crate) options: ProviderOptions,
    pub(crate) timing: Timing,
    pub(crate) verbose: bool,
}
impl TranscriptionClient {
    pub fn new(url: &str, key: &str, options: ProviderOptions) -> Result<Self, ConfigError> {
        Self::with_timing(url, key, options, Timing::default())
    }
    pub fn with_timing(
        url: &str,
        key: &str,
        options: ProviderOptions,
        timing: Timing,
    ) -> Result<Self, ConfigError> {
        let mut base = parse_url(url).ok_or(ConfigError::InvalidUrl)?;
        // Match Python's lowercased urlsplit().netloc in stored options tags.
        // Url normalizes explicit default ports away, changing the copy key.
        let option_host = url
            .trim()
            .split_once("://")
            .and_then(|(_, rest)| rest.split(['/', '?', '#']).next())
            .ok_or(ConfigError::InvalidUrl)?
            .to_lowercase();
        base.set_query(None);
        base.set_fragment(None);
        let options = options.normalize()?;
        // As in 9.x, a file that cannot be used is an error, for a plain http URL too.
        let ca = ta_config::environment::var_os("SSL_CERT_FILE").filter(|v| !v.is_empty());
        let tls = ta_http::tls_config(ca.as_deref().map(std::path::Path::new));
        let http = Client::builder()
            .tls_backend_preconfigured(tls.ok_or(ConfigError::Certificates)?)
            .user_agent(ta_http::USER_AGENT)
            .default_headers(options.provider.headers(key)?)
            .connect_timeout(timing.connect)
            .redirect(reqwest::redirect::Policy::none())
            .retry(reqwest::retry::never())
            .build()
            .map_err(|_| ConfigError::Client)?;
        Ok(Self {
            http,
            base,
            option_host,
            options,
            timing,
            verbose: true,
        })
    }
    pub fn options(&self) -> &ProviderOptions {
        &self.options
    }
    pub fn answer_source(&self, server: &ServerInfo) -> Provider {
        if server.job_path() {
            Provider::Akou
        } else {
            self.options.provider.sync_source()
        }
    }
    pub fn sync_model(&self, server: &ServerInfo) -> &str {
        if server.name == "akou" {
            self.options.preset.as_str()
        } else {
            &self.options.model
        }
    }
    pub fn diarizes(&self, server: &ServerInfo) -> bool {
        server.job_path() || self.options.provider.sync_source() != Provider::OpenAi
    }
    pub fn request_options(&self, server: &ServerInfo) -> Value {
        let job = self.options.job_options();
        if server.job_path() {
            return json!(job);
        }
        json!({
            "provider": self.options.provider.sync_source(),
            "model": self.sync_model(server),
            "language": job.language,
            "diarize": job.diarize && self.diarizes(server),
            "prompt": self.options.prompt(),
            "host": self.option_host,
        })
    }
    pub(crate) fn url(&self, path: &str) -> Url {
        Url::parse(&format!(
            "{}{path}",
            self.base.as_str().trim_end_matches('/')
        ))
        .unwrap()
    }
    pub(crate) fn job_url(&self, path: &str, id: &str) -> Result<Url, TranscriptionError> {
        if !valid_job_id(id) {
            return Err(TranscriptionError::new("invalid_job"));
        }
        let mut url = self.url(path);
        url.path_segments_mut().unwrap().push(id);
        Ok(url)
    }
    /// Probe once for auto or akou. Explicit synchronous providers require no probe.
    pub async fn detect_server(&self) -> Result<ServerInfo, TranscriptionError> {
        match self.options.provider {
            Provider::Auto | Provider::Akou => {}
            Provider::OpenAi => return Ok(ServerInfo::default()),
            native => {
                return Ok(ServerInfo {
                    name: native.as_str().into(),
                    ..ServerInfo::default()
                });
            }
        }
        let response = self
            .http
            .get(self.url("/v1/server"))
            .timeout(self.timing.detect)
            .send()
            .await
            .map_err(TranscriptionError::transport)?;
        if response.status() != 200 {
            return Ok(ServerInfo::default());
        }
        let bytes = response
            .bytes()
            .await
            .map_err(TranscriptionError::transport)?;
        let v: Value = serde_json::from_slice(&bytes).unwrap_or_default();
        Ok(ServerInfo {
            name: v["name"].as_str().unwrap_or_default().to_owned(),
            version: match &v["version"] {
                Value::String(s) => s.clone(),
                Value::Number(n) => n.to_string(),
                _ => String::new(),
            },
            jobs: v["capabilities"]["jobs"] == true,
            retain_days: v["retain_days"].as_u64().filter(|&n| n > 0).unwrap_or(7),
        })
    }

    /// `limit` is the time without progress, as in 9.x: a large file on a slow
    /// line can take longer.
    pub(crate) async fn request(
        &self,
        url: Url,
        payload: Payload<'_>,
        limit: Duration,
        key: Option<&str>,
    ) -> Result<Value, TranscriptionError> {
        let get = matches!(payload, Payload::Get);
        let mut backoffs = self.timing.backoffs.into_iter();
        loop {
            let mut request = if get {
                self.http.get(url.clone())
            } else {
                self.http.post(url.clone())
            };
            if let Some(key) = key {
                request = request.header("Idempotency-Key", key)
            }
            // A consumed multipart body cannot be reused. Rebuild from the
            // original bytes or reopen the file, including after HTTP 429.
            let progress = Arc::new(Notify::new());
            let request = payload.attach(request, &progress).await?;
            let answer = async {
                let response = request.send().await?;
                progress.notify_one();
                Ok::<_, reqwest::Error>((response.status().as_u16(), response.bytes().await?))
            };
            let stalled = async { while timeout(limit, progress.notified()).await.is_ok() {} };
            let result = tokio::select! {
                biased;
                answer = answer => answer.map_err(TranscriptionError::transport),
                () = stalled => Err(TranscriptionError::timeout()),
            };
            let error = match result {
                Err(e) => e,
                Ok((status, body)) => {
                    let data: Value = serde_json::from_slice(&body).unwrap_or_default();
                    if status < 300 {
                        return if data.is_object() {
                            Ok(data)
                        } else {
                            Err(TranscriptionError::new("invalid_json"))
                        };
                    }
                    let reason = if status == 429 || status >= 500 {
                        None
                    } else {
                        safe_code(&data["error"])
                    };
                    TranscriptionError {
                        status: Some(status),
                        ..TranscriptionError::new(
                            &reason
                                .map(str::to_owned)
                                .unwrap_or_else(|| format!("HTTP {status}")),
                        )
                    }
                }
            };
            let retry = error.server_failed()
                || error.status == Some(429)
                || (error.transient && (get || !error.stalled));
            match backoffs.next() {
                Some(delay) if retry => tokio::time::sleep(delay).await,
                _ => return Err(error),
            }
        }
    }

    /// Raw job request. Use [Self::submit_attempt] for archive key generation,
    /// response validation, and resolution of an already completed job.
    pub async fn submit_job(
        &self,
        upload: &Upload,
        filename: &str,
        content_hash: &str,
        key: Option<&str>,
    ) -> Result<Value, TranscriptionError> {
        let options = self.options.job_options();
        let mut fields = vec![
            ("preset", options.preset.as_str().into()),
            ("language", options.language),
            ("metadata", json!({"content_hash":content_hash}).to_string()),
            ("diarize", options.diarize.to_string()),
        ];
        if let Some(callback) = &self.options.callback_url {
            fields.push(("callback_url", callback.clone()));
        }
        self.request(
            self.url("/v1/jobs"),
            Payload::Multipart {
                upload,
                filename,
                fields,
            },
            self.timing.upload,
            Some(key.filter(|s| !s.is_empty()).unwrap_or(content_hash)),
        )
        .await
    }
    async fn get(&self, url: Url) -> Result<Value, TranscriptionError> {
        self.request(url, Payload::Get, self.timing.poll, None)
            .await
            .map_err(|mut e| {
                if e.status == Some(404) {
                    e.reason = "not_found".into()
                }
                e
            })
    }
    pub async fn get_job(&self, id: &str) -> Result<Value, TranscriptionError> {
        self.get(self.job_url("/v1/jobs", id)?).await
    }
    pub async fn get_result(&self, id: &str) -> Result<Value, TranscriptionError> {
        let mut url = self.job_url("/v1/jobs", id)?;
        url.path_segments_mut().unwrap().push("result");
        self.get(url).await
    }
    pub async fn get_events(&self, cursor: Option<&str>) -> Result<EventsPage, TranscriptionError> {
        let mut url = self.url("/v1/events");
        if let Some(after) = cursor.filter(|s| !s.is_empty()) {
            url.query_pairs_mut().append_pair("after", after);
        }
        Ok(parse_events_page(&self.get(url).await?))
    }
}
