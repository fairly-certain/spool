//! Local `0600` Unix notification socket (`spool.sock`), push fan-out hub, and JSON codec.

#[cfg(unix)]
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver, Sender, SyncSender};
#[cfg(unix)]
use std::thread::JoinHandle;
use std::time::Duration;

use spool_protocol::{EventKind, PushFrame, SpoolEvent};
use spool_store::{EventFilter, SpoolStore};

use crate::{BackendCommand, SharedLog, log_line};
#[cfg(unix)]
use crate::{ensure_private_dir, reap_finished_threads, send_coord, spawn_bg_thread};

#[cfg(unix)]
const SOCKET_READ_TIMEOUT: Duration = Duration::from_millis(500);
#[cfg(unix)]
const SOCKET_WRITE_TIMEOUT: Duration = Duration::from_millis(50);
#[cfg(unix)]
const SOCKET_SUB_RECV_TIMEOUT: Duration = Duration::from_millis(200);
#[cfg(unix)]
const SOCKET_MAX_READ_BYTES: usize = 4096;
const MAX_SUBSCRIBERS: usize = 16;
const SUBSCRIBER_CHANNEL_CAPACITY: usize = 64;
const PUSH_REPLAY_LIMIT: usize = 256;
const MAX_TRANSCRIPT_MISSING_REASON_CHARS: usize = 512;

/// Parsed client subscription filter received over `spool.sock`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WireSubscribeFilter {
    pub(crate) after_seq: Option<i64>,
    pub(crate) boot_epoch: Option<u64>,
    pub(crate) kind: Option<EventKind>,
    pub(crate) source: Option<String>,
    pub(crate) job_id: Option<String>,
    pub(crate) media_id: Option<String>,
    pub(crate) label: Option<String>,
}

impl WireSubscribeFilter {
    fn matches(&self, event: &SpoolEvent) -> bool {
        if self.kind.is_some_and(|k| event.kind != k) {
            return false;
        }
        if self
            .source
            .as_deref()
            .is_some_and(|src| event.source.as_deref() != Some(src))
        {
            return false;
        }
        if let Some(ref want_job) = self.job_id
            && !event
                .job_id
                .is_some_and(|id| id.to_string().eq_ignore_ascii_case(want_job))
        {
            return false;
        }
        if let Some(ref want_media) = self.media_id
            && !event
                .media_id
                .is_some_and(|id| id.to_string().eq_ignore_ascii_case(want_media))
        {
            return false;
        }
        true
    }
}

struct SubscriberEntry {
    id: u64,
    filter: WireSubscribeFilter,
    tx: SyncSender<PushFrame>,
}

/// Bounded fan-out hub for reactive `spool.sock` push subscribers.
///
/// Stalled or disconnected subscribers are dropped immediately via `try_send` so external
/// listeners can never block the desktop UI or workers.
pub(crate) struct EventPushHub {
    subscribers: std::sync::Mutex<Vec<SubscriberEntry>>,
    next_id: AtomicU64,
    /// Serializes `events_after` queries and broadcasts so live delivery stays strictly monotonic.
    last_broadcast_seq: std::sync::Mutex<i64>,
}

impl EventPushHub {
    pub(crate) const fn new(initial_seq: i64) -> Self {
        Self {
            subscribers: std::sync::Mutex::new(Vec::new()),
            next_id: AtomicU64::new(1),
            last_broadcast_seq: std::sync::Mutex::new(initial_seq),
        }
    }

    pub(crate) fn sync_initial_seq(&self, seq: i64) {
        let mut last = self
            .last_broadcast_seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if seq > *last {
            *last = seq;
        }
    }

    fn subscriber_count(&self) -> usize {
        self.subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    #[cfg(unix)]
    fn try_subscribe(&self, filter: WireSubscribeFilter) -> Option<(u64, Receiver<PushFrame>)> {
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if subs.len() >= MAX_SUBSCRIBERS {
            return None;
        }
        let (tx, rx) = mpsc::sync_channel(SUBSCRIBER_CHANNEL_CAPACITY);
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        subs.push(SubscriberEntry { id, filter, tx });
        drop(subs);
        Some((id, rx))
    }

    #[cfg(unix)]
    fn unsubscribe(&self, id: u64) {
        self.subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .retain(|entry| entry.id != id);
    }

    pub(crate) fn close_all(&self) {
        self.subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
    }

    fn broadcast(&self, events: &[SpoolEvent]) {
        if events.is_empty() {
            return;
        }
        let mut subs = self
            .subscribers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        subs.retain(|entry| {
            for event in events {
                if !entry.filter.matches(event) {
                    continue;
                }
                if entry
                    .tx
                    .try_send(PushFrame::Item {
                        event: event.clone(),
                    })
                    .is_err()
                {
                    return false;
                }
            }
            true
        });
    }

    pub(crate) fn broadcast_new_from_store(
        &self,
        store: &SpoolStore,
        log: &SharedLog,
    ) -> Vec<SpoolEvent> {
        let mut last_seq = self
            .last_broadcast_seq
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let filter = EventFilter::default();
        let mut emitted = Vec::new();
        loop {
            let batch = match store.events_after(*last_seq, &filter, PUSH_REPLAY_LIMIT) {
                Ok(events) => events,
                Err(err) => {
                    log_line(
                        log,
                        format_args!(
                            "spool-desktop: failed to read new events for push hub: {err}"
                        ),
                    );
                    break;
                }
            };
            let Some(last) = batch.last() else {
                break;
            };
            *last_seq = last.seq;
            let more = batch.len() == PUSH_REPLAY_LIMIT;
            if self.subscriber_count() > 0 {
                self.broadcast(&batch);
            }
            emitted.extend(batch);
            if !more {
                break;
            }
        }
        emitted
    }
}

#[cfg(unix)]
struct SubscriberGuard<'a> {
    hub: &'a EventPushHub,
    id: u64,
}

#[cfg(unix)]
impl Drop for SubscriberGuard<'_> {
    fn drop(&mut self) {
        self.hub.unsubscribe(self.id);
    }
}

#[cfg(unix)]
pub(crate) fn wake_notify_socket(socket_path: &Path, log: &SharedLog) {
    use std::os::unix::net::UnixStream;
    if let Err(err) = UnixStream::connect(socket_path)
        && !matches!(
            err.kind(),
            std::io::ErrorKind::NotFound | std::io::ErrorKind::ConnectionRefused
        )
    {
        log_line(
            log,
            format_args!(
                "spool-desktop: failed to wake notify socket '{}': {err}",
                socket_path.display()
            ),
        );
    }
}

#[cfg(not(unix))]
pub(crate) fn wake_notify_socket(_socket_path: &Path, _log: &SharedLog) {}

fn push_json_str(out: &mut String, s: &str) {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\u{08}' => out.push_str("\\b"),
            '\u{0C}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                let code = c as usize;
                out.push_str("\\u00");
                out.push(char::from(HEX[(code >> 4) & 0x0f]));
                out.push(char::from(HEX[code & 0x0f]));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn push_json_opt_str_field(out: &mut String, key: &str, value: Option<&str>) {
    if let Some(v) = value {
        out.push(',');
        push_json_str(out, key);
        out.push(':');
        push_json_str(out, v);
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> &str {
    match text.char_indices().nth(max_chars) {
        Some((idx, _)) => text.get(..idx).unwrap_or(text),
        None => text,
    }
}

pub(crate) fn encode_transcript_missing_detail(
    file_path: &str,
    url: &str,
    language: &str,
    reason: &str,
) -> String {
    let reason = truncate_chars(reason, MAX_TRANSCRIPT_MISSING_REASON_CHARS);
    let mut out =
        String::with_capacity(file_path.len() + url.len() + language.len() + reason.len() + 64);
    out.push_str("{\"file_path\":");
    push_json_str(&mut out, file_path);
    out.push_str(",\"url\":");
    push_json_str(&mut out, url);
    out.push_str(",\"language\":");
    push_json_str(&mut out, language);
    out.push_str(",\"reason\":");
    push_json_str(&mut out, reason);
    out.push('}');
    out
}

pub(crate) fn encode_spool_event(out: &mut String, event: &SpoolEvent) {
    use std::fmt::Write;
    if write!(out, "{{\"seq\":{},\"event_id\":", event.seq).is_err() {
        return;
    }
    push_json_str(out, &event.event_id);
    if write!(out, ",\"at_ms\":{},\"kind\":", event.at_ms).is_err() {
        return;
    }
    push_json_str(out, event.kind.as_str());
    let job_id_str = event.job_id.map(|id| id.to_string());
    let media_id_str = event.media_id.map(|id| id.to_string());
    let clip_id_str = event.clip_id.map(|id| id.to_string());
    push_json_opt_str_field(out, "job_id", job_id_str.as_deref());
    push_json_opt_str_field(out, "media_id", media_id_str.as_deref());
    push_json_opt_str_field(out, "clip_id", clip_id_str.as_deref());
    push_json_opt_str_field(out, "source", event.source.as_deref());
    push_json_opt_str_field(out, "actor_name", event.actor_name.as_deref());
    push_json_opt_str_field(out, "detail", event.detail.as_deref());
    out.push('}');
}

#[cfg(any(unix, test))]
pub(crate) fn encode_push_frame(frame: &PushFrame) -> String {
    use std::fmt::Write;
    let mut out = String::with_capacity(128);
    match frame {
        PushFrame::Ready {
            current_seq,
            boot_epoch,
        } => {
            if write!(
                out,
                "{{\"type\":\"ready\",\"current_seq\":{current_seq},\"boot_epoch\":{boot_epoch}}}"
            )
            .is_err()
            {
                return String::new();
            }
        }
        PushFrame::Lagged {
            earliest_seq,
            boot_epoch,
        } => {
            if write!(
                out,
                "{{\"type\":\"lagged\",\"earliest_seq\":{earliest_seq},\"boot_epoch\":{boot_epoch}}}"
            )
            .is_err()
            {
                return String::new();
            }
        }
        PushFrame::Item { event } => {
            out.push_str("{\"type\":\"item\",\"event\":");
            encode_spool_event(&mut out, event);
            out.push('}');
        }
    }
    out
}

pub(crate) struct JsonCursor<'a> {
    bytes: &'a [u8],
    pos: usize,
}

impl<'a> JsonCursor<'a> {
    pub(crate) const fn new(input: &'a str) -> Self {
        Self {
            bytes: input.as_bytes(),
            pos: 0,
        }
    }

    fn skip_ws(&mut self) {
        while let Some(&b) = self.bytes.get(self.pos) {
            if matches!(b, b' ' | b'\t' | b'\r' | b'\n') {
                self.pos += 1;
            } else {
                break;
            }
        }
    }

    fn peek(&mut self) -> Option<u8> {
        self.skip_ws();
        self.bytes.get(self.pos).copied()
    }

    fn consume_byte(&mut self, expected: u8) -> Option<()> {
        if self.peek() == Some(expected) {
            self.pos += 1;
            Some(())
        } else {
            None
        }
    }

    fn consume_literal(&mut self, lit: &[u8]) -> Option<()> {
        self.skip_ws();
        if self.bytes.get(self.pos..)?.starts_with(lit) {
            self.pos += lit.len();
            Some(())
        } else {
            None
        }
    }

    fn parse_hex4(&mut self) -> Option<u16> {
        let slice = self.bytes.get(self.pos..self.pos + 4)?;
        let hex = std::str::from_utf8(slice).ok()?;
        let val = u16::from_str_radix(hex, 16).ok()?;
        self.pos += 4;
        Some(val)
    }

    fn parse_string(&mut self) -> Option<String> {
        self.consume_byte(b'"')?;
        let mut out = String::new();
        while self.pos < self.bytes.len() {
            let b = self.bytes[self.pos];
            if b == b'"' {
                self.pos += 1;
                return Some(out);
            }
            if b == b'\\' {
                self.pos += 1;
                let esc = *self.bytes.get(self.pos)?;
                self.pos += 1;
                match esc {
                    b'"' => out.push('"'),
                    b'\\' => out.push('\\'),
                    b'/' => out.push('/'),
                    b'b' => out.push('\u{08}'),
                    b'f' => out.push('\u{0C}'),
                    b'n' => out.push('\n'),
                    b'r' => out.push('\r'),
                    b't' => out.push('\t'),
                    b'u' => {
                        let first = self.parse_hex4()?;
                        let codepoint = if (0xD800..=0xDBFF).contains(&first) {
                            if self.bytes.get(self.pos..self.pos + 2)? != b"\\u" {
                                return None;
                            }
                            self.pos += 2;
                            let low = self.parse_hex4()?;
                            if !(0xDC00..=0xDFFF).contains(&low) {
                                return None;
                            }
                            0x1_0000
                                + ((u32::from(first) - 0xD800) << 10)
                                + (u32::from(low) - 0xDC00)
                        } else if (0xDC00..=0xDFFF).contains(&first) {
                            return None;
                        } else {
                            u32::from(first)
                        };
                        out.push(char::from_u32(codepoint)?);
                    }
                    _ => return None,
                }
            } else if b < 0x20 {
                return None;
            } else {
                let rest = std::str::from_utf8(self.bytes.get(self.pos..)?).ok()?;
                let ch = rest.chars().next()?;
                out.push(ch);
                self.pos += ch.len_utf8();
            }
        }
        None
    }

    fn parse_number_token(&mut self) -> Option<&'a str> {
        self.skip_ws();
        let start = self.pos;
        if self.bytes.get(self.pos) == Some(&b'-') {
            self.pos += 1;
        }
        let digits_start = self.pos;
        while let Some(&b) = self.bytes.get(self.pos) {
            if b.is_ascii_digit() {
                self.pos += 1;
            } else {
                break;
            }
        }
        if self.pos == digits_start {
            return None;
        }
        std::str::from_utf8(self.bytes.get(start..self.pos)?).ok()
    }

    fn parse_opt_i64(&mut self) -> Option<Option<i64>> {
        if self.peek() == Some(b'n') {
            self.consume_literal(b"null")?;
            return Some(None);
        }
        let token = self.parse_number_token()?;
        let val = token.parse::<i64>().ok()?;
        Some(Some(val))
    }

    fn parse_opt_u64(&mut self) -> Option<Option<u64>> {
        if self.peek() == Some(b'n') {
            self.consume_literal(b"null")?;
            return Some(None);
        }
        let token = self.parse_number_token()?;
        let val = token.parse::<u64>().ok()?;
        Some(Some(val))
    }

    fn parse_opt_string(&mut self) -> Option<Option<String>> {
        if self.peek() == Some(b'n') {
            self.consume_literal(b"null")?;
            return Some(None);
        }
        self.parse_string().map(Some)
    }

    fn skip_value(&mut self) -> Option<()> {
        match self.peek()? {
            b'"' => {
                self.parse_string()?;
                Some(())
            }
            b'{' => {
                self.pos += 1;
                if self.peek() == Some(b'}') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.parse_string()?;
                    self.consume_byte(b':')?;
                    self.skip_value()?;
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b'}' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b'[' => {
                self.pos += 1;
                if self.peek() == Some(b']') {
                    self.pos += 1;
                    return Some(());
                }
                loop {
                    self.skip_value()?;
                    match self.peek()? {
                        b',' => self.pos += 1,
                        b']' => {
                            self.pos += 1;
                            return Some(());
                        }
                        _ => return None,
                    }
                }
            }
            b't' => self.consume_literal(b"true"),
            b'f' => self.consume_literal(b"false"),
            b'n' => self.consume_literal(b"null"),
            b'-' | b'0'..=b'9' => {
                self.parse_number_token()?;
                if self.bytes.get(self.pos) == Some(&b'.') {
                    self.pos += 1;
                    let frac_start = self.pos;
                    while let Some(&b) = self.bytes.get(self.pos) {
                        if b.is_ascii_digit() {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    if self.pos == frac_start {
                        return None;
                    }
                }
                if matches!(self.bytes.get(self.pos), Some(b'e' | b'E')) {
                    self.pos += 1;
                    if matches!(self.bytes.get(self.pos), Some(b'+' | b'-')) {
                        self.pos += 1;
                    }
                    let exp_start = self.pos;
                    while let Some(&b) = self.bytes.get(self.pos) {
                        if b.is_ascii_digit() {
                            self.pos += 1;
                        } else {
                            break;
                        }
                    }
                    if self.pos == exp_start {
                        return None;
                    }
                }
                Some(())
            }
            _ => None,
        }
    }

    pub(crate) fn parse_text_field(&mut self) -> Option<String> {
        self.consume_byte(b'{')?;
        if self.peek() == Some(b'}') {
            return None;
        }
        let mut found: Option<String> = None;
        loop {
            let key = self.parse_string()?;
            self.consume_byte(b':')?;
            if key == "text" {
                found = self.parse_opt_string()?;
            } else {
                self.skip_value()?;
            }
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    break;
                }
                _ => return None,
            }
        }
        found
    }

    fn parse_subscribe_object(&mut self) -> Option<WireSubscribeFilter> {
        self.consume_byte(b'{')?;
        let mut filter = WireSubscribeFilter::default();
        if self.peek() == Some(b'}') {
            self.pos += 1;
            return Some(filter);
        }
        loop {
            let key = self.parse_string()?;
            self.consume_byte(b':')?;
            match key.as_str() {
                "after_seq" => filter.after_seq = self.parse_opt_i64()?,
                "boot_epoch" => filter.boot_epoch = self.parse_opt_u64()?,
                "kind" => {
                    filter.kind = match self.parse_opt_string()? {
                        Some(raw) => Some(raw.parse::<EventKind>().ok()?),
                        None => None,
                    };
                }
                "source" => filter.source = self.parse_opt_string()?,
                "job_id" => filter.job_id = self.parse_opt_string()?,
                "media_id" => filter.media_id = self.parse_opt_string()?,
                "label" => filter.label = self.parse_opt_string()?,
                _ => self.skip_value()?,
            }
            match self.peek()? {
                b',' => self.pos += 1,
                b'}' => {
                    self.pos += 1;
                    return Some(filter);
                }
                _ => return None,
            }
        }
    }
}

#[cfg(any(unix, test))]
pub(crate) fn parse_wire_subscribe(input: &str) -> Option<WireSubscribeFilter> {
    let mut cursor = JsonCursor::new(input);
    cursor.consume_byte(b'{')?;
    if cursor.peek() == Some(b'}') {
        return None;
    }
    let mut subscribe: Option<WireSubscribeFilter> = None;
    loop {
        let key = cursor.parse_string()?;
        cursor.consume_byte(b':')?;
        if key == "subscribe" {
            subscribe = Some(cursor.parse_subscribe_object()?);
        } else {
            cursor.skip_value()?;
        }
        match cursor.peek()? {
            b',' => cursor.pos += 1,
            b'}' => {
                cursor.pos += 1;
                break;
            }
            _ => return None,
        }
    }
    if cursor.peek().is_some() {
        return None;
    }
    subscribe
}

#[cfg(unix)]
fn write_push_frame(stream: &mut std::os::unix::net::UnixStream, frame: &PushFrame) -> bool {
    let mut line = encode_push_frame(frame);
    line.insert(0, '>');
    line.push('\n');
    stream.write_all(line.as_bytes()).is_ok()
}

#[cfg(unix)]
fn read_first_line(
    stream: &mut std::os::unix::net::UnixStream,
    max_bytes: usize,
    log: &SharedLog,
) -> Vec<u8> {
    let mut out = Vec::with_capacity(128);
    let mut chunk = [0_u8; 256];
    while out.len() < max_bytes {
        let remaining = max_bytes - out.len();
        let to_read = remaining.min(chunk.len());
        match stream.read(&mut chunk[..to_read]) {
            Ok(0) => break,
            Ok(n) => {
                if let Some(pos) = chunk[..n].iter().position(|&b| b == b'\n') {
                    out.extend_from_slice(&chunk[..=pos]);
                    break;
                }
                out.extend_from_slice(&chunk[..n]);
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                break;
            }
            Err(err) => {
                log_line(
                    log,
                    format_args!("spool-desktop: notify socket read error: {err}"),
                );
                break;
            }
        }
    }
    out
}

#[cfg(unix)]
#[expect(
    clippy::too_many_arguments,
    reason = "push subscriber receives accepted stream, DB path, hub, subscription slot, filter, logger, and shutdown flag"
)]
fn run_push_subscriber(
    mut stream: std::os::unix::net::UnixStream,
    db_path: &Path,
    push_hub: &EventPushHub,
    sub_id: u64,
    sub_rx: &Receiver<PushFrame>,
    filter: &WireSubscribeFilter,
    log: &SharedLog,
    shutdown: &AtomicBool,
) {
    let _guard = SubscriberGuard {
        hub: push_hub,
        id: sub_id,
    };
    if let Err(err) = stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT)) {
        log_line(
            log,
            format_args!("spool-desktop: failed to set subscriber write timeout: {err}"),
        );
    }

    let store = match SpoolStore::open(db_path) {
        Ok(store) => store,
        Err(err) => {
            log_line(
                log,
                format_args!("spool-desktop: push subscriber failed to open database: {err}"),
            );
            return;
        }
    };

    let (boot_epoch, current_seq, purged_before_seq, earliest_seq) = match (
        store.event_boot_epoch(),
        store.latest_event_seq(),
        store.purged_before_seq(),
        store.earliest_event_seq(),
    ) {
        (Ok(epoch), Ok(latest), Ok(purged), Ok(earliest)) => {
            (epoch, latest, purged, earliest.unwrap_or(latest))
        }
        (Err(err), _, _, _) | (_, Err(err), _, _) | (_, _, Err(err), _) | (_, _, _, Err(err)) => {
            log_line(
                log,
                format_args!("spool-desktop: push subscriber failed to read event metadata: {err}"),
            );
            return;
        }
    };

    if filter.boot_epoch.is_some_and(|e| e != boot_epoch)
        || filter.after_seq.is_some_and(|s| s < purged_before_seq)
    {
        if write_push_frame(
            &mut stream,
            &PushFrame::Lagged {
                earliest_seq,
                boot_epoch,
            },
        ) {
            drop(stream.flush());
        }
        return;
    }

    if !write_push_frame(
        &mut stream,
        &PushFrame::Ready {
            current_seq,
            boot_epoch,
        },
    ) || stream.flush().is_err()
    {
        return;
    }

    let mut last_sent_seq = filter.after_seq.unwrap_or(current_seq);
    if let Some(after_seq) = filter.after_seq {
        let replay_filter = EventFilter {
            kind: filter.kind,
            source: filter.source.clone(),
            job_id: None,
            media_id: None,
        };
        match store.events_after(after_seq, &replay_filter, PUSH_REPLAY_LIMIT) {
            Ok(events) => {
                for event in events {
                    if event.seq > last_sent_seq && filter.matches(&event) {
                        if !write_push_frame(
                            &mut stream,
                            &PushFrame::Item {
                                event: event.clone(),
                            },
                        ) {
                            return;
                        }
                        last_sent_seq = event.seq;
                    }
                }
                if stream.flush().is_err() {
                    return;
                }
            }
            Err(err) => {
                log_line(
                    log,
                    format_args!("spool-desktop: push subscriber failed to replay events: {err}"),
                );
                return;
            }
        }
    }

    // Release SQLite handle before waiting on the live channel.
    drop(store);

    loop {
        if shutdown.load(Ordering::Acquire) {
            return;
        }
        match sub_rx.recv_timeout(SOCKET_SUB_RECV_TIMEOUT) {
            Ok(frame) => {
                if let PushFrame::Item { ref event } = frame {
                    if event.seq <= last_sent_seq {
                        continue;
                    }
                    last_sent_seq = event.seq;
                }
                if !write_push_frame(&mut stream, &frame) || stream.flush().is_err() {
                    return;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        }
    }
}

#[cfg(unix)]
pub(crate) fn run_notify_socket(
    socket_path: &Path,
    db_path: &Path,
    push_hub: &Arc<EventPushHub>,
    cmd_tx: &Sender<BackendCommand>,
    log: &SharedLog,
    shutdown: &Arc<AtomicBool>,
) {
    use std::os::unix::fs::PermissionsExt;
    use std::os::unix::net::UnixListener;

    if let Some(parent) = socket_path.parent()
        && let Err(err) = ensure_private_dir(parent)
    {
        log_line(
            log,
            format_args!(
                "spool-desktop: failed to prepare socket dir '{}': {err}",
                parent.display()
            ),
        );
        return;
    }

    if let Err(err) = std::fs::remove_file(socket_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log_line(
            log,
            format_args!(
                "spool-desktop: failed to remove stale socket '{}': {err}",
                socket_path.display()
            ),
        );
    }

    let listener = match UnixListener::bind(socket_path) {
        Ok(listener) => listener,
        Err(err) => {
            log_line(
                log,
                format_args!(
                    "spool-desktop: failed to bind notify socket '{}': {err}",
                    socket_path.display()
                ),
            );
            return;
        }
    };

    if let Err(err) = std::fs::set_permissions(socket_path, std::fs::Permissions::from_mode(0o600))
    {
        log_line(
            log,
            format_args!(
                "spool-desktop: failed to set 0600 mode on socket '{}': {err}",
                socket_path.display()
            ),
        );
    }

    let mut sub_threads: Vec<JoinHandle<()>> = Vec::new();

    while !shutdown.load(Ordering::Acquire) {
        reap_finished_threads(&mut sub_threads, log);
        match listener.accept() {
            Ok((mut stream, _)) => {
                if shutdown.load(Ordering::Acquire) {
                    break;
                }
                if let Err(err) = stream.set_read_timeout(Some(SOCKET_READ_TIMEOUT)) {
                    log_line(
                        log,
                        format_args!("spool-desktop: failed to set socket read timeout: {err}"),
                    );
                }
                let line = read_first_line(&mut stream, SOCKET_MAX_READ_BYTES, log);
                if line.is_empty() || shutdown.load(Ordering::Acquire) {
                    continue;
                }
                if let Ok(text) = std::str::from_utf8(&line)
                    && let Some(filter) = parse_wire_subscribe(text.trim())
                {
                    let Some((sub_id, sub_rx)) = push_hub.try_subscribe(filter.clone()) else {
                        log_line(
                            log,
                            format_args!(
                                "spool-desktop: rejected push subscriber; reached limit of {MAX_SUBSCRIBERS}"
                            ),
                        );
                        continue;
                    };
                    let sub_db = db_path.to_path_buf();
                    let sub_hub = Arc::clone(push_hub);
                    let sub_log = Arc::clone(log);
                    let sub_shutdown = Arc::clone(shutdown);
                    match spawn_bg_thread("spool-push-sub", move || {
                        run_push_subscriber(
                            stream,
                            &sub_db,
                            &sub_hub,
                            sub_id,
                            &sub_rx,
                            &filter,
                            &sub_log,
                            &sub_shutdown,
                        );
                    }) {
                        Ok(handle) => sub_threads.push(handle),
                        Err(err) => {
                            push_hub.unsubscribe(sub_id);
                            log_line(
                                log,
                                format_args!(
                                    "spool-desktop: failed to spawn push subscriber thread: {err}"
                                ),
                            );
                        }
                    }
                } else {
                    drop(stream.set_write_timeout(Some(SOCKET_WRITE_TIMEOUT)));
                    drop(stream.write_all(b"+\n"));
                    drop(stream.flush());
                    send_coord(cmd_tx, shutdown, BackendCommand::ReloadAll, log);
                }
            }
            Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
            Err(err) => {
                if !shutdown.load(Ordering::Acquire) {
                    log_line(
                        log,
                        format_args!("spool-desktop: notify socket accept error: {err}"),
                    );
                }
                break;
            }
        }
    }

    push_hub.close_all();
    for handle in sub_threads {
        if handle.join().is_err() {
            log_line(
                log,
                format_args!("spool-desktop: push subscriber thread panicked on shutdown"),
            );
        }
    }

    if let Err(err) = std::fs::remove_file(socket_path)
        && err.kind() != std::io::ErrorKind::NotFound
    {
        log_line(
            log,
            format_args!(
                "spool-desktop: failed to remove socket '{}' on exit: {err}",
                socket_path.display()
            ),
        );
    }
}

#[cfg(not(unix))]
pub(crate) fn run_notify_socket(
    _socket_path: &Path,
    _db_path: &Path,
    _push_hub: &Arc<EventPushHub>,
    _cmd_tx: &Sender<BackendCommand>,
    _log: &SharedLog,
    _shutdown: &Arc<AtomicBool>,
) {
}
