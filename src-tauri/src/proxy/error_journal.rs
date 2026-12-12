use super::{codex_error_capture::redact, error::ProxyError, hyper_client::ProxyResponse};
use bytes::Bytes;
use futures::{Stream, StreamExt};
use serde_json::{json, Value};
use std::{
    io::Write,
    path::Path,
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, LazyLock,
    },
};

const BODY_LIMIT: usize = 64 * 1024;
const FILE_LIMIT: u64 = 2 * 1024 * 1024;

/// A frame larger than the buffer can be inspected before its closing brace
/// arrives. Only an anchored first `type` field counts: terminal-looking text
/// inside a model payload must never be mistaken for SSE event metadata.
fn has_anchored_terminal_type(data: &str) -> bool {
    let mut rest = data.trim_start();
    if !rest.starts_with('{') {
        return false;
    }
    rest = rest[1..].trim_start();
    let prefix = rest.chars().take(64).collect::<String>();
    let compact = prefix
        .chars()
        .filter(|character| !character.is_ascii_whitespace())
        .collect::<String>();
    [
        "\"type\":\"message_stop\"",
        "\"type\":\"response.completed\"",
        "\"type\":\"response.done\"",
        "\"type\":\"response.incomplete\"",
    ]
    .iter()
    .any(|marker| compact.starts_with(marker))
}

fn oversized_frame_has_terminal_data(buffer: &str) -> bool {
    for line in buffer.lines() {
        let Some(data) = super::sse::strip_sse_field(line, "data") else {
            continue;
        };
        let data = data.trim();
        if data == "[DONE]" {
            return true;
        }
        // Inspect the whole bounded frame as JSON rather than substring-matching
        // raw payload text. A long answer can legitimately print a terminal-looking
        // JSON literal, and a real terminal marker can appear after the first few
        // kilobytes of a single data frame. The buffered body is already bounded,
        // so this parse stays bounded per oversized frame.
        let Ok(value) = serde_json::from_str::<Value>(data) else {
            if has_anchored_terminal_type(data) {
                return true;
            }
            continue;
        };
        if value
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|event| {
                matches!(
                    event,
                    "message_stop" | "response.completed" | "response.done" | "response.incomplete"
                )
            })
        {
            return true;
        }
    }
    false
}

#[derive(Clone)]
pub(crate) struct Context(Value);

impl Context {
    pub(crate) fn new(target: &str, headers: &http::HeaderMap) -> Self {
        let target = url::Url::parse(target)
            .ok()
            .filter(|url| matches!(url.scheme(), "http" | "https"))
            .map(|url| url.origin().ascii_serialization())
            .unwrap_or_else(|| redact(target, 256));
        let session = ["session-id", "x-session-id", "conversation_id"]
            .iter()
            .find_map(|name| headers.get(*name).and_then(|value| value.to_str().ok()))
            .and_then(|value| uuid::Uuid::parse_str(value).ok());
        Self(json!({"attempt_id":uuid::Uuid::new_v4(), "target":target, "session_id":session}))
    }

    fn event(&self, kind: &str, payload: Value) -> Value {
        json!({"timestamp":chrono::Utc::now().to_rfc3339(),"kind":kind,"context":self.0,"detail":payload,
            "notice":"Bounded, redacted diagnostic evidence; not a complete response. Review before sharing."})
    }

    pub(crate) fn failed(&self, error: &ProxyError) {
        if let ProxyError::UpstreamError { status, body } = error {
            record(self.event(
                "upstream_error_returned",
                json!({"http_status":status,"body_excerpt":body.as_deref().map(safe_excerpt)}),
            ));
            return;
        }
        record(self.event(
            "request_failure",
            json!({"response_body":null,"error":redact(&error.to_string(), 4000)}),
        ));
    }

    pub(crate) fn observe(self, response: ProxyResponse) -> ProxyResponse {
        let status = response.status();
        let headers = response.headers().clone();
        let observer = Observer::new(self, status.as_u16(), &headers);
        ProxyResponse::streamed(
            status,
            headers,
            observe_stream(response.bytes_stream(), observer),
        )
    }
}

fn record(mut record: Value) {
    if cfg!(test) {
        return;
    }
    static DROPPED: AtomicU64 = AtomicU64::new(0);
    static WRITER: LazyLock<Option<mpsc::SyncSender<Value>>> = LazyLock::new(|| {
        let (sender, receiver) = mpsc::sync_channel(128);
        std::thread::Builder::new()
            .name("proxy-error-journal".into())
            .spawn(move || {
                let root = crate::config::get_app_config_dir().join("logs");
                for record in receiver {
                    if let Err(error) = write_record(&root, &record, FILE_LIMIT) {
                        DROPPED.fetch_add(1, Ordering::Relaxed);
                        log::warn!("[ErrorJournal] diagnostic write failed: {error}");
                    }
                }
            })
            .ok()
            .map(|_| sender)
    });
    let lost = DROPPED.swap(0, Ordering::Relaxed);
    record["previous_records_lost"] = json!(lost);
    if WRITER
        .as_ref()
        .is_none_or(|sender| sender.try_send(record).is_err())
    {
        DROPPED.fetch_add(lost.saturating_add(1), Ordering::Relaxed);
    }
}

fn write_record(root: &Path, record: &Value, limit: u64) -> std::io::Result<()> {
    std::fs::create_dir_all(root)?;
    let path = root.join("proxy-errors.jsonl");
    let mut bytes = serde_json::to_vec(record)?;
    bytes.push(b'\n');
    if path.metadata().map(|meta| meta.len()).unwrap_or(0) + bytes.len() as u64 > limit {
        crate::rotation::rotate_with_backups(
            &root.join("proxy-errors.jsonl"),
            2,
            crate::rotation::jsonl_backup_path,
        )?;
    }
    let mut options = std::fs::OpenOptions::new();
    options.append(true).create(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)?.write_all(&bytes)
}

fn selected_error(payload: &Value) -> Option<Value> {
    if matches!(
        payload.get("status").and_then(Value::as_str),
        Some("failed" | "cancelled")
    ) {
        let fields: serde_json::Map<String, Value> =
            ["id", "model", "status", "error", "incomplete_details"]
                .into_iter()
                .filter_map(|name| {
                    payload
                        .get(name)
                        .map(|value| (name.to_string(), value.clone()))
                })
                .collect();
        return Some(Value::Object(fields));
    }
    if payload
        .pointer("/promptFeedback/blockReason")
        .and_then(Value::as_str)
        .is_some_and(|reason| !reason.is_empty() && reason != "BLOCK_REASON_UNSPECIFIED")
    {
        return payload.get("promptFeedback").cloned();
    }
    if let Some(candidate) = payload
        .get("candidates")
        .and_then(Value::as_array)
        .and_then(|candidates| {
            candidates.iter().find(|candidate| {
                matches!(
                    candidate.get("finishReason").and_then(Value::as_str),
                    Some(
                        "SAFETY"
                            | "RECITATION"
                            | "BLOCKLIST"
                            | "PROHIBITED_CONTENT"
                            | "SPII"
                            | "MALFORMED_FUNCTION_CALL"
                            | "UNEXPECTED_TOOL_CALL"
                    )
                )
            })
        })
    {
        return Some(
            json!({"finishReason":candidate.get("finishReason"),"safetyRatings":candidate.get("safetyRatings")}),
        );
    }
    if let Some(error) = payload
        .pointer("/response/error")
        .or_else(|| payload.get("error"))
        .filter(|value| !value.is_null())
    {
        return Some(error.clone());
    }
    matches!(
        payload.get("type").and_then(Value::as_str),
        Some("error" | "response.error" | "response.failed")
    )
    .then(|| payload.clone())
}

fn safe_excerpt(body: &str) -> String {
    fn scrub(value: &mut Value) {
        match value {
            Value::Object(fields) => {
                for (key, value) in fields {
                    let key = key.to_ascii_lowercase().replace(['-', '_'], "");
                    if [
                        "token",
                        "password",
                        "secret",
                        "apikey",
                        "authorization",
                        "cookie",
                    ]
                    .iter()
                    .any(|name| key.contains(name))
                        || matches!(
                            key.as_str(),
                            "request"
                                | "headers"
                                | "messages"
                                | "prompt"
                                | "input"
                                | "output"
                                | "content"
                        )
                    {
                        *value = json!("[redacted]");
                    } else {
                        scrub(value);
                    }
                }
            }
            Value::Array(values) => values.iter_mut().for_each(scrub),
            _ => {}
        }
    }
    if let Ok(mut value) = serde_json::from_str::<Value>(body) {
        scrub(&mut value);
        redact(&value.to_string(), 8000)
    } else if body.trim_start().starts_with(['{', '[']) {
        "[malformed or truncated JSON omitted]".to_string()
    } else {
        redact(body, 8000)
    }
}

struct Observer {
    context: Context,
    status: u16,
    headers: Value,
    encoding: Option<String>,
    sse: bool,
    buffer: String,
    #[cfg(test)]
    delimiter_search_bytes: usize,
    #[cfg(test)]
    classification_json_parse_calls: usize,
    #[cfg(test)]
    classification_json_parse_bytes: usize,
    remainder: Vec<u8>,
    body: Vec<u8>,
    total: usize,
    terminal: bool,
    skipping: bool,
    skipped_terminal_event: bool,
    finished: bool,
}

impl Observer {
    fn new(context: Context, status: u16, headers: &http::HeaderMap) -> Self {
        let safe_headers: serde_json::Map<String, Value> = [
            "content-type",
            "content-encoding",
            "x-request-id",
            "request-id",
            "cf-ray",
            "retry-after",
        ]
        .into_iter()
        .filter_map(|name| {
            headers
                .get(name)
                .and_then(|value| value.to_str().ok())
                .map(|value| (name.to_string(), json!(redact(value, 256))))
        })
        .collect();
        Self {
            context,
            status,
            headers: Value::Object(safe_headers),
            encoding: super::content_encoding::get_content_encoding(headers),
            sse: headers
                .get("content-type")
                .and_then(|value| value.to_str().ok())
                .is_some_and(|value| value.contains("text/event-stream")),
            buffer: String::new(),
            #[cfg(test)]
            delimiter_search_bytes: 0,
            #[cfg(test)]
            classification_json_parse_calls: 0,
            #[cfg(test)]
            classification_json_parse_bytes: 0,
            remainder: Vec::new(),
            body: Vec::new(),
            total: 0,
            terminal: false,
            skipping: false,
            skipped_terminal_event: false,
            finished: false,
        }
    }

    fn evidence(&self, kind: &str, detail: Value) -> Value {
        self.context.event(kind, json!({"http_status":self.status,"headers":self.headers,"bytes_seen":self.total,"evidence":detail}))
    }

    fn feed(&mut self, bytes: &[u8]) -> Vec<Value> {
        self.total = self.total.saturating_add(bytes.len());
        let mut events = Vec::new();
        if !self.sse || self.encoding.is_some() || !(200..300).contains(&self.status) {
            let remaining = BODY_LIMIT.saturating_sub(self.body.len());
            self.body
                .extend_from_slice(&bytes[..remaining.min(bytes.len())]);
            return events;
        }
        let mut buffer = std::mem::take(&mut self.buffer);
        for chunk in bytes.chunks(8192) {
            let previous_len = buffer.len();
            super::sse::append_utf8_safe(&mut buffer, &mut self.remainder, chunk);
            let appended = &buffer[previous_len..];
            #[cfg(test)]
            {
                self.delimiter_search_bytes += appended.len();
            }
            let mut frame_start = 0;
            // Only a newly appended LF can finish a block. Check its suffix
            // against the retained text so split delimiters still match.
            for (offset, _) in appended.match_indices('\n') {
                let end = previous_len + offset + 1;
                let frame = &buffer[frame_start..end];
                let Some(block) = frame
                    .strip_suffix("\n\n")
                    .or_else(|| frame.strip_suffix("\r\n\r\n"))
                else {
                    continue;
                };
                frame_start = end;
                if self.skipping {
                    self.skipping = false;
                    // The event name is bounded metadata, not a parsed response.
                    // Match the existing named-terminal semantics, but only once
                    // the complete block delimiter has actually arrived.
                    self.terminal |= self.skipped_terminal_event;
                    self.skipped_terminal_event = false;
                    continue;
                }
                let data = block
                    .lines()
                    .filter_map(|line| super::sse::strip_sse_field(line, "data"))
                    .collect::<Vec<_>>()
                    .join("\n");
                let event = block
                    .lines()
                    .find_map(|line| super::sse::strip_sse_field(line, "event"))
                    .unwrap_or("");
                if data.trim() == "[DONE]"
                    || matches!(
                        event,
                        "message_stop"
                            | "response.completed"
                            | "response.done"
                            | "response.incomplete"
                    )
                {
                    self.terminal = true;
                }
                if data.is_empty() {
                    continue;
                }
                match serde_json::from_str::<Value>(&data) {
                    Ok(payload) => {
                        if matches!(
                            payload.get("type").and_then(Value::as_str),
                            Some(
                                "message_stop"
                                    | "response.completed"
                                    | "response.done"
                                    | "response.incomplete"
                            )
                        ) || payload
                            .pointer("/choices/0/finish_reason")
                            .is_some_and(|value| !value.is_null())
                            || payload.pointer("/candidates/0/finishReason").is_some()
                        {
                            self.terminal = true;
                        }
                        if let Some(error) = selected_error(&payload).or_else(|| {
                            matches!(event, "error" | "response.error" | "response.failed")
                                .then(|| payload.clone())
                        }) {
                            self.terminal = true;
                            events.push(self.evidence("upstream_sse_error", json!({"event":redact(event,128),"error":safe_excerpt(&error.to_string())})));
                        }
                    }
                    Err(_) if data.trim() != "[DONE]" => events.push(
                        self.evidence("sse_parse_error", json!({"excerpt":safe_excerpt(&data)})),
                    ),
                    _ => {}
                }
            }
            if frame_start > 0 {
                buffer.drain(..frame_start);
            }
            if self.skipping || buffer.len() > BODY_LIMIT {
                if !self.skipping {
                    self.skipped_terminal_event = buffer
                        .lines()
                        .find_map(|line| super::sse::strip_sse_field(line, "event"))
                        .is_some_and(|event| {
                            matches!(
                                event,
                                "message_stop"
                                    | "response.completed"
                                    | "response.done"
                                    | "response.incomplete"
                            )
                        })
                        || oversized_frame_has_terminal_data(&buffer);
                    self.skipping = true;
                    // A bounded inspector hitting its limit on a successful
                    // stream is normal, not a proxy error. Discard the oversized
                    // frame without journaling a notice: a fixed `body:null`
                    // record added for every long answer drowns out real errors.
                }
                // Discard this event without repeatedly journaling its body
                // chunks. Keep only a possible delimiter prefix so a split
                // LF/CRLF boundary cannot swallow the following real error.
                let delimiter_prefix = ["\r\n\r", "\r\n", "\n", "\r"]
                    .into_iter()
                    .find(|prefix| buffer.ends_with(*prefix))
                    .unwrap_or("");
                buffer.clear();
                buffer.push_str(delimiter_prefix);
                self.remainder.clear();
            }
        }
        self.buffer = buffer;
        events
    }

    // Classification shares one parsed body between JSON validity and semantic
    // error checks. These counters intentionally exclude diagnostic redaction,
    // which runs only when an error record actually needs to be emitted.
    fn parse_classification_json(&mut self, text: &str) -> Result<Value, serde_json::Error> {
        #[cfg(test)]
        {
            self.classification_json_parse_calls += 1;
            self.classification_json_parse_bytes += text.len();
        }
        serde_json::from_str(text)
    }

    fn finish(&mut self, transport_error: Option<&str>) -> Vec<Value> {
        self.finish_with_transport_error(transport_error, true)
    }

    /// Finish inspection while optionally suppressing the transport diagnostic.
    ///
    /// Encoded SSE is inspected by a nested observer after the outer observer
    /// has already recorded the wire-level transport result. The nested pass
    /// must retain EOF/terminal semantics, but must not emit the same transport
    /// failure a second time.
    fn finish_with_transport_error(
        &mut self,
        transport_error: Option<&str>,
        emit_transport_error: bool,
    ) -> Vec<Value> {
        self.finished = true;
        let mut events = Vec::new();
        if emit_transport_error {
            if let Some(error) = transport_error {
                events.push(self.evidence(
                    "stream_transport_error",
                    json!({"error":redact(error,4000)}),
                ));
            }
        }
        if self.sse && (200..300).contains(&self.status) && self.encoding.is_none() {
            if !self.terminal && transport_error.is_none() {
                events.push(self.evidence(
                    "sse_eof_without_terminal",
                    json!({"pending_bytes":self.buffer.len(),"body":null}),
                ));
            }
            return events;
        }
        let decoded = match self.encoding.as_deref() {
            Some(encoding) => super::content_encoding::decompress_body_with_limit(
                encoding, &self.body, BODY_LIMIT,
            )
            .ok()
            .flatten(),
            None => Some(self.body.clone()),
        };
        let text = decoded
            .as_deref()
            .and_then(|body| std::str::from_utf8(body).ok());
        let content_type = self
            .headers
            .get("content-type")
            .and_then(Value::as_str)
            .unwrap_or("");
        let is_html = content_type.contains("text/html");
        let is_json = content_type.contains("application/json") || content_type.contains("+json");
        let mut parsed_body = None;
        let unexpected_body = (200..300).contains(&self.status)
            && self.total == self.body.len()
            && (is_html
                || is_json
                    && text.is_some_and(|text| {
                        let parsed = self.parse_classification_json(text);
                        let invalid = parsed.is_err();
                        parsed_body = Some(parsed);
                        invalid
                    }));
        if self.sse && (200..300).contains(&self.status) && self.encoding.is_some() {
            if let Some(decoded) = decoded.as_deref() {
                let mut headers = http::HeaderMap::new();
                headers.insert(
                    "content-type",
                    http::HeaderValue::from_static("text/event-stream"),
                );
                let mut inspection = Self::new(self.context.clone(), self.status, &headers);
                inspection.headers = self.headers.clone();
                events.extend(inspection.feed(decoded));
                events.extend(inspection.finish_with_transport_error(transport_error, false));
            } else {
                events.push(self.evidence(
                    "encoded_sse_inspection_unavailable",
                    json!({"body":null,"captured_bytes":self.body.len(),"limit":BODY_LIMIT}),
                ));
            }
            return events;
        }
        if unexpected_body
            || !(200..300).contains(&self.status)
            || text.is_some_and(|text| {
                parsed_body
                    .get_or_insert_with(|| self.parse_classification_json(text))
                    .as_ref()
                    .ok()
                    .and_then(selected_error)
                    .is_some()
            })
        {
            use sha2::{Digest, Sha256};
            events.push(self.evidence(if unexpected_body { "unexpected_response_body" } else { "upstream_http_error" }, json!({"body_excerpt":text.map(safe_excerpt),"captured_prefix_sha256":hex::encode(Sha256::digest(&self.body)),"captured_bytes":self.body.len(),"truncated":self.total>self.body.len(),"complete":transport_error.is_none(),"decode_available":text.is_some()})));
        } else if self.sse && self.encoding.is_some() && transport_error.is_some() {
            events.push(self.evidence("encoded_sse_uninspected", json!({"body":null})));
        }
        events
    }
}

impl Drop for Observer {
    fn drop(&mut self) {
        if !self.finished && !self.terminal {
            if !(200..300).contains(&self.status) && !self.body.is_empty() {
                for event in self.finish(Some("consumer stopped before full response")) {
                    if event["kind"] != "stream_transport_error" {
                        record(event);
                    }
                }
            }
            record(self.evidence("response_consumption_stopped", json!({"body":null,"meaning":"Consumer stopped reading; not proof of an upstream failure."})));
        }
    }
}

fn observe_stream<S>(
    stream: S,
    mut observer: Observer,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send
where
    S: Stream<Item = Result<Bytes, std::io::Error>> + Send + 'static,
{
    async_stream::stream! {
        futures::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            match &item {
                Ok(bytes) => for event in observer.feed(bytes) { record(event); },
                Err(error) => for event in observer.finish(Some(&super::error::error_chain_message(error))) { record(event); },
            }
            yield item;
        }
        if !observer.finished {
            for event in observer.finish(None) { record(event); }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn journal_keeps_safe_upstream_origin() {
        let context = Context::new(
            "https://username:password@api.example.com/path?token=secret",
            &http::HeaderMap::new(),
        );
        assert_eq!(context.0["target"], "https://api.example.com");
    }

    #[test]
    fn journal_detects_status_only_and_gemini_rejections() {
        for payload in [
            json!({"id":"resp-x","status":"failed","error":null}),
            json!({"status":"cancelled"}),
            json!({"promptFeedback":{"blockReason":"SAFETY"}}),
            json!({"candidates":[{"finishReason":"SAFETY","content":{"parts":[{"text":"private"}]}}]}),
        ] {
            assert!(selected_error(&payload).is_some(), "{payload}");
        }
        assert!(selected_error(&json!({"candidates":[{"finishReason":"STOP"}]})).is_none());
    }

    #[test]
    fn journal_records_one_transport_fault_without_exposing_success_bodies() {
        let sse = b"event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"private_success_text\"}\n\n";
        for (content_type, encoding, body) in [
            ("text/event-stream", None, sse.to_vec()),
            ("text/event-stream", Some("gzip"), {
                let mut encoded =
                    flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
                encoded.write_all(sse).unwrap();
                encoded.finish().unwrap()
            }),
            (
                "application/json",
                None,
                br#"{"message":"private_success_text"}"#.to_vec(),
            ),
        ] {
            let mut observer = observer(200, content_type);
            observer.encoding = encoding.map(str::to_string);
            let mut events = observer.feed(&body);
            events.extend(observer.finish(Some("fixture transport interrupted")));
            assert_eq!(
                events.len(),
                1,
                "one wire transport fault must have one diagnostic: {content_type}, {encoding:?}"
            );
            assert_eq!(events[0]["kind"], "stream_transport_error");
            assert!(events[0]
                .to_string()
                .contains("fixture transport interrupted"));
            assert!(!events[0].to_string().contains("private_success_text"));
        }
    }

    #[test]
    fn journal_success_json_classification_parses_body_once() {
        for size in [32, BODY_LIMIT - 128] {
            let body = json!({"id":"fixture-success","output_text":"x".repeat(size)}).to_string();
            for content_type in ["application/json", "application/problem+json", "text/plain"] {
                for compressed in [false, true] {
                    let wire = if compressed {
                        let mut encoded = flate2::write::GzEncoder::new(
                            Vec::new(),
                            flate2::Compression::default(),
                        );
                        encoded.write_all(body.as_bytes()).unwrap();
                        encoded.finish().unwrap()
                    } else {
                        body.as_bytes().to_vec()
                    };
                    for chunk_size in [1, 97, BODY_LIMIT] {
                        let mut observer = observer(200, content_type);
                        observer.encoding = compressed.then(|| "gzip".to_string());
                        for chunk in wire.chunks(chunk_size) {
                            assert!(observer.feed(chunk).is_empty());
                            assert_eq!(observer.classification_json_parse_calls, 0);
                        }
                        assert!(observer.finish(None).is_empty());
                        assert_eq!(observer.classification_json_parse_calls, 1);
                        assert_eq!(observer.classification_json_parse_bytes, body.len());
                        assert!(observer.body.len() <= BODY_LIMIT);
                    }
                }
            }
        }
    }

    #[test]
    fn journal_reused_json_classification_preserves_errors_and_redaction() {
        for (content_type, body, expected_kind) in [
            (
                "application/json",
                r#"{"error":{"message":"fixture capacity","password":"fixture-secret"},"request":{"input":"fixture-private"}}"#,
                "upstream_http_error",
            ),
            (
                "application/problem+json",
                r#"{"error":{"message":"fixture capacity","password":"fixture-secret"},"request":{"input":"fixture-private"}}"#,
                "upstream_http_error",
            ),
            (
                "application/json",
                r#"{"password":"fixture-secret","input":"fixture-private","broken":}"#,
                "unexpected_response_body",
            ),
        ] {
            let mut observer = observer(200, content_type);
            assert!(observer.feed(body.as_bytes()).is_empty());
            let events = observer.finish(None);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["kind"], expected_kind);
            assert_eq!(observer.classification_json_parse_calls, 1);
            assert_eq!(observer.classification_json_parse_bytes, body.len());
            let serialized = events[0].to_string();
            assert!(!serialized.contains("fixture-secret"));
            assert!(!serialized.contains("fixture-private"));
            if expected_kind == "upstream_http_error" {
                assert!(serialized.contains("fixture capacity"));
            } else {
                assert!(serialized.contains("malformed or truncated JSON omitted"));
            }
        }
    }

    #[test]
    fn journal_inspects_bounded_gzip_errors_and_unexpected_html() {
        let mut encoded = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
        encoded
            .write_all(b"data: {\"error\":{\"message\":\"real compressed cause\"}}\n\n")
            .unwrap();
        let mut observer = observer(200, "text/event-stream");
        observer.encoding = Some("gzip".into());
        observer.feed(&encoded.finish().unwrap());
        let events = observer.finish(None);
        assert_eq!(events.len(), 1);
        assert!(events[0].to_string().contains("real compressed cause"));
        let mut html = self::observer(200, "text/html");
        html.feed(b"<html>reverse proxy unavailable</html>");
        assert_eq!(html.finish(None)[0]["kind"], "unexpected_response_body");
    }

    fn observer(status: u16, content_type: &str) -> Observer {
        let mut headers = http::HeaderMap::new();
        headers.insert("content-type", content_type.parse().unwrap());
        Observer::new(Context::new("test", &headers), status, &headers)
    }

    #[test]
    fn journal_records_http_statuses_and_real_error_bodies() {
        for status in [400, 401, 403, 429, 500, 502, 503] {
            let mut observer = observer(status, "application/json");
            observer.feed(br#"{"error":{"message":"real upstream cause","code":"overloaded"}}"#);
            let events = observer.finish(None);
            assert_eq!(events.len(), 1);
            assert_eq!(events[0]["detail"]["http_status"], status);
            assert!(events[0].to_string().contains("real upstream cause"));
        }
        let mut observer = observer(502, "text/html");
        observer.feed(b"<html>Bad gateway. Bearer supersecret</html>");
        let events = observer.finish(None);
        assert!(events[0].to_string().contains("Bad gateway"));
        assert!(!events[0].to_string().contains("supersecret"));
    }

    #[test]
    fn journal_collects_multiline_sse_in_arbitrary_chunks() {
        let body = b"event: error\r\ndata: {\"type\":\"error\",\r\ndata: \"error\":{\"message\":\"overloaded\"}}\r\n\r\n";
        let mut observer = observer(200, "text/event-stream");
        let mut records = Vec::new();
        for chunk in body.chunks(3) {
            records.extend(observer.feed(chunk));
        }
        records.extend(observer.finish(None));
        assert_eq!(records.len(), 1);
        assert!(records[0].to_string().contains("overloaded"));
    }

    #[test]
    fn journal_success_is_not_persisted_and_eof_is_explicit() {
        let mut successful = observer(200, "text/event-stream");
        assert!(successful.feed(b"data: {\"type\":\"response.output_text.delta\",\"delta\":\"private\"}\n\ndata: {\"type\":\"response.completed\"}\n\n").is_empty());
        assert!(successful.finish(None).is_empty());
        let mut interrupted = observer(200, "text/event-stream");
        interrupted.feed(b"data: {\"delta\":\"private\"}\n\n");
        let records = interrupted.finish(None);
        assert_eq!(records[0]["kind"], "sse_eof_without_terminal");
        assert!(!records[0].to_string().contains("private"));
    }

    #[tokio::test]
    async fn journal_observation_preserves_bytes_and_transport_errors() {
        let source = futures::stream::iter(vec![
            Ok(Bytes::from_static(b"data: [DONE]\n\n")),
            Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "original timeout",
            )),
        ]);
        let output = observe_stream(source, observer(200, "text/event-stream"))
            .collect::<Vec<_>>()
            .await;
        assert_eq!(
            output[0].as_ref().unwrap(),
            &Bytes::from_static(b"data: [DONE]\n\n")
        );
        assert_eq!(
            output[1].as_ref().unwrap_err().kind(),
            std::io::ErrorKind::TimedOut
        );
        assert_eq!(output.len(), 2);
    }

    #[test]
    fn journal_discards_oversized_events_without_a_limit_notice_and_keeps_scanning() {
        let mut observer = observer(200, "text/event-stream");
        let oversized = format!("data: {{\"delta\":\"{}\"}}\n\n", "x".repeat(BODY_LIMIT * 4));
        let mut records = Vec::new();
        for bytes in oversized.as_bytes().chunks(8192) {
            records.extend(observer.feed(bytes));
            assert!(observer.buffer.len() <= BODY_LIMIT);
        }
        // Before the fix this produced `sse_inspection_limit` records for every
        // oversized successful answer, which made up ~84% of the error journal.
        assert!(
            records.is_empty(),
            "bounded inspection must not journal a non-error notice: {records:?}"
        );
        records.extend(observer.feed(oversized.as_bytes()));
        assert!(
            records.is_empty(),
            "a second oversized event must stay silent too: {records:?}"
        );
        records.extend(
            observer
                .feed(b"event: error\ndata: {\"error\":{\"message\":\"capacity exhausted\"}}\n\n"),
        );
        assert_eq!(records.last().unwrap()["kind"], "upstream_sse_error");
        assert!(observer.finish(None).is_empty());
    }

    #[test]
    fn journal_scan_work_is_independent_of_fragment_count() {
        for size in [512, BODY_LIMIT - 128] {
            let wire = format!(
                "data: {{\"delta\":\"{}café\"}}\r\n\r\nevent: response.completed\ndata: {{\"type\":\"response.completed\"}}\n\n",
                "x".repeat(size)
            );
            for chunk_size in [1, 97, 8192] {
                let mut observer = observer(200, "text/event-stream");
                for chunk in wire.as_bytes().chunks(chunk_size) {
                    assert!(observer.feed(chunk).is_empty());
                }
                assert_eq!(observer.delimiter_search_bytes, wire.len());
                assert!(observer.finish(None).is_empty());
            }
        }
    }

    #[test]
    fn journal_searches_each_fragment_once_and_recovers_after_an_oversized_frame() {
        let mut observer = observer(200, "text/event-stream");
        let oversized = format!("data: {{\"delta\":\"{}\"}}", "x".repeat(1024 * 1024));
        let mut records = Vec::new();
        for fragment in oversized.as_bytes().chunks(64) {
            records.extend(observer.feed(fragment));
        }
        let tail = "\r\n\r\nevent: error\ndata: {\"error\":{\"message\":\"café\",\"password\":\"fixture-secret\"}}\n\n";
        for fragment in tail.as_bytes().chunks(1) {
            records.extend(observer.feed(fragment));
        }
        records.extend(observer.finish(None));
        assert_eq!(
            observer.delimiter_search_bytes,
            oversized.len() + tail.len()
        );
        assert_eq!(records.len(), 1);
        assert_eq!(records[0]["kind"], "upstream_sse_error");
        assert!(records[0].to_string().contains("café"));
        assert!(!records[0].to_string().contains("fixture-secret"));
    }

    #[test]
    fn journal_keeps_split_delimiters_after_oversized_event() {
        for (prefix, suffix) in [
            ("\n", "\n"),
            ("\r\n", "\r\n"),
            ("\r", "\n\r\n"),
            ("\r\n\r", "\n"),
        ] {
            let mut observer = observer(200, "text/event-stream");
            let oversized = format!("data: {}{prefix}", "x".repeat(BODY_LIMIT));
            observer.feed(oversized.as_bytes());
            let next = format!(
                "{suffix}event: error\ndata: {{\"error\":{{\"message\":\"capacity exhausted\"}}}}\n\n"
            );
            let records = observer.feed(next.as_bytes());
            assert!(
                records
                    .iter()
                    .any(|record| record["kind"] == "upstream_sse_error"),
                "lost the event following split delimiter {prefix:?}/{suffix:?}"
            );
            assert!(observer.finish(None).is_empty());
        }
    }

    #[test]
    fn journal_recognizes_only_complete_oversized_named_terminal_events() {
        for event in [
            "response.completed",
            "response.done",
            "response.incomplete",
            "message_stop",
        ] {
            let mut observer = observer(200, "text/event-stream");
            let oversized = format!("event: {event}\ndata: {}", "x".repeat(BODY_LIMIT * 2));
            observer.feed(oversized.as_bytes());
            assert!(
                !observer.terminal,
                "an unfinished event must not prove completion"
            );
            observer.feed(b"\n\n");
            assert!(observer.terminal, "lost complete terminal event {event}");
            assert!(observer.finish(None).is_empty());
        }
        let mut observer = observer(200, "text/event-stream");
        let oversized = format!(
            "event: response.output_text.delta\ndata: {}\n\n",
            "x".repeat(BODY_LIMIT * 2)
        );
        observer.feed(oversized.as_bytes());
        assert!(!observer.terminal);
        assert_eq!(observer.finish(None)[0]["kind"], "sse_eof_without_terminal");
    }

    #[test]
    fn journal_recognizes_oversized_terminal_data_without_an_event_field() {
        let mut observer = observer(200, "text/event-stream");
        let oversized = format!(
            "data: {{\"type\":\"response.completed\",\"output\":\"{}\"}}\n\n",
            "x".repeat(BODY_LIMIT * 2)
        );
        for chunk in oversized.as_bytes().chunks(8192) {
            observer.feed(chunk);
        }
        assert!(observer.terminal);
        assert!(observer.finish(None).is_empty());
    }

    #[test]
    fn oversized_delta_text_does_not_prove_a_terminal_event() {
        let mut observer = observer(200, "text/event-stream");
        let oversized = format!(
            "data: {{\"type\":\"response.output_text.delta\",\"delta\":\"{}\"}}\n\n",
            "the model wrote \\\"type\\\":\\\"response.completed\\\" literally ".repeat(100)
        );
        for chunk in oversized.as_bytes().chunks(8192) {
            observer.feed(chunk);
        }
        assert!(
            !observer.terminal,
            "payload text containing a terminal-looking literal is not an event"
        );
        assert_eq!(observer.finish(None)[0]["kind"], "sse_eof_without_terminal");
    }

    #[test]
    fn oversized_terminal_data_after_the_old_prefix_cutoff_is_still_recognized() {
        let mut observer = observer(200, "text/event-stream");
        let oversized = format!(
            "data: {{\"output\":\"{}\",\"type\":\"response.completed\"}}\n\n",
            "x".repeat(8192)
        );
        for chunk in oversized.as_bytes().chunks(8192) {
            observer.feed(chunk);
        }
        assert!(
            observer.terminal,
            "terminal marker after 4096 characters was missed"
        );
        assert!(observer.finish(None).is_empty());
    }

    #[test]
    fn journal_caps_memory_and_rotates_only_owned_files() {
        let mut observer = observer(500, "text/plain");
        observer.feed(&vec![b'x'; BODY_LIMIT * 2]);
        assert_eq!(observer.body.len(), BODY_LIMIT);
        assert_eq!(
            observer.finish(None)[0]["detail"]["evidence"]["truncated"],
            true
        );
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("unrelated.log"), "keep").unwrap();
        for index in 0..10 {
            write_record(root.path(), &json!({"index":index,"message":"test"}), 50).unwrap();
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 4);
        assert_eq!(
            std::fs::read_to_string(root.path().join("unrelated.log")).unwrap(),
            "keep"
        );
        for name in [
            "proxy-errors.jsonl",
            "proxy-errors.1.jsonl",
            "proxy-errors.2.jsonl",
        ] {
            for line in std::fs::read_to_string(root.path().join(name))
                .unwrap()
                .lines()
            {
                assert!(serde_json::from_str::<Value>(line).is_ok());
            }
        }
    }

    #[test]
    fn journal_detects_provider_errors_without_recording_success_text() {
        for payload in [
            json!({"error":{"message":"overloaded","type":"overloaded_error"}}),
            json!({"type":"response.failed","response":{"error":{"code":"invalid_request","message":"bad input"}}}),
            json!({"type":"error","message":"bad gateway","code":502}),
        ] {
            assert!(selected_error(&payload).is_some(), "{payload}");
        }
        assert!(selected_error(
            &json!({"type":"response.output_text.delta","delta":"private answer"})
        )
        .is_none());
        assert!(selected_error(&json!({"error":null,"choices":[]})).is_none());
    }

    #[test]
    fn journal_preserves_error_reason_but_removes_credentials_and_request_echoes() {
        let body = json!({"error":{"message":"capacity exhausted","password":"supersecret"},"request":{"messages":[{"content":"private prompt"}]},"access_token":"mytoken","headers":{"Cookie":"session=abc; auth=def"}}).to_string();
        let safe = safe_excerpt(&body);
        assert!(safe.contains("capacity exhausted"));
        for secret in [
            "supersecret",
            "private prompt",
            "mytoken",
            "session=abc",
            "auth=def",
        ] {
            assert!(!safe.contains(secret), "leaked {secret}: {safe}");
        }
        assert!(safe_excerpt(&"x".repeat(100000)).len() < 20000);
    }
}
