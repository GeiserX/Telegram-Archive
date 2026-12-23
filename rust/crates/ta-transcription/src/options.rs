use reqwest::{
    Url,
    header::{AUTHORIZATION, HeaderMap, HeaderValue},
};
use serde::{Deserialize, Serialize};
use std::time::Duration;
use thiserror::Error;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Provider {
    #[default]
    Auto,
    Akou,
    OpenAi,
    Deepgram,
    ElevenLabs,
    AssemblyAi,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Preset {
    #[default]
    Auto,
    Lite,
    Fast,
    Best,
    Fusion,
}

impl Preset {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Fast => "fast",
            Self::Lite => "lite",
            Self::Fusion => "fusion",
            Self::Best => "best",
        }
    }
}

impl Provider {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Akou => "akou",
            Self::OpenAi => "openai",
            Self::Deepgram => "deepgram",
            Self::ElevenLabs => "elevenlabs",
            Self::AssemblyAi => "assemblyai",
        }
    }
    pub fn sync_source(self) -> Self {
        match self {
            Self::Auto | Self::Akou => Self::OpenAi,
            other => other,
        }
    }
    pub fn default_model(self) -> &'static str {
        match self {
            Self::Deepgram => "nova-3",
            Self::ElevenLabs => "scribe_v2",
            Self::AssemblyAi => "",
            _ => "whisper-1",
        }
    }
    pub(crate) fn headers(self, key: &str) -> Result<HeaderMap, ConfigError> {
        let mut headers = HeaderMap::new();
        if !key.is_empty() {
            let (name, value) = match self {
                Self::Deepgram => (AUTHORIZATION, format!("Token {key}")),
                Self::AssemblyAi => (AUTHORIZATION, key.to_owned()),
                Self::ElevenLabs => ("xi-api-key".parse().unwrap(), key.to_owned()),
                _ => (AUTHORIZATION, format!("Bearer {key}")),
            };
            let mut value = HeaderValue::from_str(&value).map_err(|_| ConfigError::InvalidKey)?;
            value.set_sensitive(true);
            headers.insert(name, value);
        }
        Ok(headers)
    }
}

#[derive(Debug, Error, PartialEq, Eq)]
pub enum ConfigError {
    #[error("invalid transcription URL")]
    InvalidUrl,
    #[error("invalid callback URL")]
    InvalidCallback,
    #[error("invalid API key header")]
    InvalidKey,
    #[error("invalid {0} option")]
    InvalidOption(&'static str),
    #[error("Transcription cannot use the certificate file in SSL_CERT_FILE. Check the file.")]
    Certificates,
    #[error("could not build HTTP client")]
    Client,
}

pub(crate) fn parse_url(raw: &str) -> Option<Url> {
    let raw = raw.trim();
    let (_, authority) = raw.split_once("://")?;
    if authority.starts_with('/') || raw.chars().any(char::is_control) {
        return None;
    }
    let url = Url::parse(raw).ok()?;
    (matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none())
    .then_some(url)
}

/// Common archive settings. Only the fields supported by each endpoint are sent.
/// API keys are passed separately and never serialized with these options.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ProviderOptions {
    pub provider: Provider,
    pub preset: Preset,
    pub model: String,
    pub language: String,
    pub diarize: bool,
    pub hotwords: Vec<String>,
    pub callback_url: Option<String>,
}
impl ProviderOptions {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(url) = &self.callback_url
            && !url.trim().is_empty()
            && parse_url(url).is_none()
        {
            return Err(ConfigError::InvalidCallback);
        }
        for (name, value) in [("language", &self.language), ("model", &self.model)] {
            if value.chars().any(char::is_control) {
                return Err(ConfigError::InvalidOption(name));
            }
        }
        Ok(())
    }
    pub(crate) fn normalize(mut self) -> Result<Self, ConfigError> {
        self.model = self.model.trim().to_owned();
        self.language = self.language.trim().to_owned();
        self.callback_url = self
            .callback_url
            .map(|s| s.trim().to_owned())
            .filter(|s| !s.is_empty());
        self.validate()?;
        if self.model.is_empty() {
            self.model = self.provider.default_model().to_owned()
        }
        Ok(self)
    }
    pub fn prompt(&self) -> String {
        if self.provider.sync_source() != Provider::OpenAi {
            return String::new();
        }
        self.hotwords
            .iter()
            .map(|s| s.trim())
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(", ")
    }
    pub fn job_options(&self) -> JobOptions {
        JobOptions {
            preset: self.preset,
            language: if self.language.is_empty() {
                "auto".into()
            } else {
                self.language.clone()
            },
            diarize: self.diarize,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct JobOptions {
    pub preset: Preset,
    pub language: String,
    pub diarize: bool,
}

#[derive(Clone, Debug)]
pub struct Timing {
    pub backoffs: [Duration; 2],
    pub connect: Duration,
    pub detect: Duration,
    pub upload: Duration,
    pub sync: Duration,
    pub poll: Duration,
    pub interval: Duration,
}
impl Default for Timing {
    fn default() -> Self {
        let secs = Duration::from_secs;
        Self {
            backoffs: [secs(1), secs(4)],
            connect: secs(30),
            detect: secs(15),
            upload: secs(120),
            sync: secs(600),
            poll: secs(60),
            interval: secs(3),
        }
    }
}
