//! Transcription for an archive worker and its callback route.
//!
//! Build a [TranscriptionClient] from [ProviderOptions], a base URL, and a
//! separately supplied API key. The options use the archive's provider and
//! preset names. Only options supported by the selected endpoint go on the wire.
//!
//! - A backup calls [drain_transcriptions] with its [Queue] implementation.
//!   The timer calls [drain_if_waiting]. The adapter resolves local file paths,
//!   selects eligible rows, and handles persistence, repair, and notifications.
//! - A listener calls [transcribe_download] for each download. A direct caller can use
//!   [TranscriptionClient::transcribe] or [TranscriptionClient::submit_attempt]
//!   according to [ServerInfo::job_path].
//! - A callback route limits the raw request to [CALLBACK_MAX_BYTES], passes
//!   the three Standard Webhooks headers, raw bytes, and current Unix seconds
//!   to [WebhookKey::callback], then sends any returned data to [apply_job_outcome].
//!
//! Tests use loopback HTTP servers. Media probing and extraction are optional
//! at runtime and use ffprobe and ffmpeg from the worker's executable path.
mod client;
mod contract;
mod languages;
#[cfg(test)]
#[path = "../../ta-say/tests/common/lines.rs"]
mod lines;
mod media;
mod options;
mod providers;
mod queue;
mod store;

pub use client::*;
pub use contract::*;
pub use media::*;
pub use options::*;
pub use providers::result_columns;
pub use queue::*;
pub use store::*;
