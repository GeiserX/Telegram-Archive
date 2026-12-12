use crate::{
    Provider, Segment, ServerInfo, Transcript, TranscriptionClient, TranscriptionError, Upload,
    Word,
    client::Payload,
    contract::{objects, string},
    language_tag,
};
use serde_json::{Value, json};

type Result<T> = std::result::Result<T, TranscriptionError>;

impl TranscriptionClient {
    /// Execute a synchronous adapter. Auto-detected akou in app mode uses the
    /// OpenAI endpoint with the preset as model. Job servers use submit_job.
    pub async fn transcribe(
        &mut self,
        server: &ServerInfo,
        upload: &Upload,
        filename: &str,
    ) -> Result<Transcript> {
        if server.job_path() || self.options.provider == Provider::Akou {
            return Err(TranscriptionError::new("requires_job_path"));
        }
        let model = self.sync_model(server).to_owned();
        match self.options.provider {
            Provider::Deepgram => self.deepgram(upload, filename, &model).await,
            Provider::ElevenLabs => self.elevenlabs(upload, filename, &model).await,
            Provider::AssemblyAi => {
                tokio::time::timeout(self.timing.sync, self.assemblyai(upload, &model))
                    .await
                    .unwrap_or_else(|_| Err(TranscriptionError::timeout()))
            }
            _ => {
                let payload = match self.openai(upload, filename, &model, self.verbose).await {
                    Err(e) if self.verbose && e.status == Some(400) => {
                        let plain = self.openai(upload, filename, &model, false).await?;
                        self.verbose = false;
                        plain
                    }
                    result => result?,
                };
                Ok(result_columns(&payload, &model))
            }
        }
    }

    async fn openai(
        &self,
        upload: &Upload,
        filename: &str,
        model: &str,
        verbose: bool,
    ) -> Result<Value> {
        let mut fields = vec![("model", model.to_owned())];
        if verbose {
            fields.extend([
                ("response_format", "verbose_json".into()),
                ("timestamp_granularities[]", "word".into()),
                ("timestamp_granularities[]", "segment".into()),
            ]);
        } else {
            fields.push(("response_format", "json".into()))
        }
        if !self.options.language.is_empty() {
            fields.push(("language", self.options.language.clone()))
        }
        let prompt = self.options.prompt();
        if !prompt.is_empty() {
            fields.push(("prompt", prompt))
        }
        self.request(
            self.url("/v1/audio/transcriptions"),
            Payload::Multipart {
                upload,
                filename,
                fields,
            },
            self.timing.sync,
            None,
        )
        .await
    }

    async fn deepgram(&self, upload: &Upload, filename: &str, model: &str) -> Result<Transcript> {
        let mut url = self.url("/v1/listen");
        {
            let mut query = url.query_pairs_mut();
            query
                .append_pair("model", model)
                .append_pair("smart_format", "true");
            if self.options.language.is_empty() {
                query.append_pair("detect_language", "true");
            } else {
                query.append_pair("language", &self.options.language);
            }
            if self.options.diarize {
                query.append_pair("diarize_model", "latest");
            }
        }
        let mime = mime_guess::from_path(filename)
            .first_or_octet_stream()
            .to_string();
        let payload = self
            .request(url, Payload::Raw(upload, mime), self.timing.sync, None)
            .await?;
        let channel = objects(&payload["results"]["channels"])
            .next()
            .unwrap_or(&Value::Null);
        let best = objects(&channel["alternatives"])
            .next()
            .unwrap_or(&Value::Null);
        let (words, segments) = speaker_runs(objects(&best["words"]).map(|w| {
            let word = Word {
                w: string(&w["punctuated_word"]).or_else(|| string(&w["word"])),
                s: w["start"].as_f64(),
                e: w["end"].as_f64(),
                c: w["confidence"].as_f64(),
            };
            (word, &w["speaker"])
        }));
        Ok(Transcript {
            text: string(&best["transcript"]).unwrap_or_default(),
            words,
            segments,
            language: channel["detected_language"]
                .as_str()
                .and_then(language_tag)
                .or_else(|| language_tag(&self.options.language)),
            language_confidence: channel["language_confidence"].as_f64(),
            confidence: best["confidence"].as_f64(),
            duration_s: payload["metadata"]["duration"].as_f64(),
            models: vec![model.into()],
        })
    }

    async fn elevenlabs(&self, upload: &Upload, filename: &str, model: &str) -> Result<Transcript> {
        let mut fields = vec![
            ("model_id", model.to_owned()),
            ("timestamps_granularity", "word".into()),
            ("diarize", self.options.diarize.to_string()),
        ];
        if !self.options.language.is_empty() {
            fields.push(("language_code", self.options.language.clone()))
        }
        let data = self
            .request(
                self.url("/v1/speech-to-text"),
                Payload::Multipart {
                    upload,
                    filename,
                    fields,
                },
                self.timing.sync,
                None,
            )
            .await?;
        let (words, segments) = speaker_runs(
            objects(&data["words"])
                .filter(|w| w.get("type").is_none() || w["type"] == "word")
                .map(|w| {
                    (
                        Word {
                            w: string(&w["text"]),
                            s: w["start"].as_f64(),
                            e: w["end"].as_f64(),
                            c: None,
                        },
                        &w["speaker_id"],
                    )
                }),
        );
        Ok(Transcript {
            text: string(&data["text"]).unwrap_or_default(),
            words,
            segments,
            language: data["language_code"].as_str().and_then(language_tag),
            language_confidence: data["language_probability"].as_f64(),
            duration_s: data["audio_duration_secs"].as_f64(),
            models: vec![model.into()],
            confidence: None,
        })
    }

    async fn assemblyai(&self, upload: &Upload, model: &str) -> Result<Transcript> {
        let uploaded = self
            .request(
                self.url("/v2/upload"),
                Payload::Raw(upload, "application/octet-stream".into()),
                self.timing.sync,
                None,
            )
            .await?;
        let required = |v: &Value| {
            string(v)
                .filter(|s| !s.is_empty())
                .ok_or_else(|| TranscriptionError::new("invalid_json"))
        };
        let mut request = json!({
            "audio_url": required(&uploaded["upload_url"])?,
            "speaker_labels": self.options.diarize,
        });
        if self.options.language.is_empty() {
            request["language_detection"] = json!(true)
        } else {
            request["language_code"] = json!(self.options.language)
        }
        if !model.is_empty() {
            request["speech_models"] = json!([model])
        }
        let mut job = self
            .request(
                self.url("/v2/transcript"),
                Payload::Json(request),
                self.timing.poll,
                None,
            )
            .await?;
        let path = self.job_url("/v2/transcript", &required(&job["id"])?)?;
        loop {
            match job["status"].as_str() {
                Some("completed") => break,
                Some("error") => return Err(TranscriptionError::new("failed")),
                _ => {
                    tokio::time::sleep(self.timing.interval).await;
                    job = self
                        .request(path.clone(), Payload::Get, self.timing.poll, None)
                        .await?;
                }
            }
        }
        let seconds = |v: &Value| v.as_f64().map(|n| n / 1000.);
        Ok(Transcript {
            text: string(&job["text"]).unwrap_or_default(),
            language: job["language_code"]
                .as_str()
                .and_then(|s| language_tag(&s.replace('_', "-"))),
            language_confidence: job["language_confidence"].as_f64(),
            confidence: job["confidence"].as_f64(),
            duration_s: job["audio_duration"].as_f64(),
            words: objects(&job["words"])
                .map(|w| Word {
                    w: string(&w["text"]),
                    s: seconds(&w["start"]),
                    e: seconds(&w["end"]),
                    c: w["confidence"].as_f64(),
                })
                .collect(),
            segments: objects(&job["utterances"])
                .map(|s| Segment {
                    s: seconds(&s["start"]),
                    e: seconds(&s["end"]),
                    text: string(&s["text"]).unwrap_or_default(),
                    speaker: string(&s["speaker"]),
                })
                .collect(),
            models: if model.is_empty() {
                vec![]
            } else {
                vec![model.into()]
            },
        })
    }
}

fn speaker_runs<'a>(items: impl Iterator<Item = (Word, &'a Value)>) -> (Vec<Word>, Vec<Segment>) {
    let mut words = vec![];
    let mut segments: Vec<Segment> = vec![];
    for (word, label) in items {
        let speaker = match label {
            Value::String(s) => Some(s.clone()),
            Value::Number(n) => Some(n.to_string()),
            _ => None,
        };
        let text = word.w.as_deref().unwrap_or_default();
        if let Some(last) = segments.last_mut()
            && last.speaker == speaker
        {
            last.e = word.e;
            if !last.text.is_empty() && !text.is_empty() {
                last.text.push(' ')
            }
            last.text.push_str(text);
        } else {
            segments.push(Segment {
                s: word.s,
                e: word.e,
                text: text.into(),
                speaker,
            });
        }
        words.push(word);
    }
    if segments.iter().all(|s| s.speaker.is_none()) {
        segments.clear()
    }
    (words, segments)
}

/// Normalize OpenAI verbose JSON, including nested whisper.cpp words and
/// the speaker_id field used by Mistral.
pub fn result_columns(data: &Value, model: &str) -> Transcript {
    let mut raw: Vec<_> = objects(&data["words"]).collect();
    if raw.is_empty() {
        raw.extend(objects(&data["segments"]).flat_map(|s| objects(&s["words"])))
    }
    Transcript {
        text: string(&data["text"]).unwrap_or_default(),
        language: data["language"].as_str().and_then(language_tag),
        language_confidence: data["detected_language_probability"].as_f64(),
        duration_s: data["duration"].as_f64(),
        words: raw
            .into_iter()
            .map(|w| Word {
                w: string(&w["word"]),
                s: w["start"].as_f64(),
                e: w["end"].as_f64(),
                c: w["probability"].as_f64(),
            })
            .collect(),
        segments: objects(&data["segments"])
            .map(|s| Segment {
                s: s["start"].as_f64(),
                e: s["end"].as_f64(),
                text: string(&s["text"]).unwrap_or_default(),
                speaker: string(&s["speaker"]).or_else(|| string(&s["speaker_id"])),
            })
            .collect(),
        models: vec![model.into()],
        confidence: None,
    }
}
