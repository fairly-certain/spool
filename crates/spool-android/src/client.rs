//! Blocking HTTP/1.1 client for `spool serve` `/v1/*` endpoints built on `rune-http`.

use std::fmt;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use rune_http::{BodyReader, Client, ClientConfig, Method, ProxyConfig, Request};
use serde::Serialize;
use serde::de::DeserializeOwned;
use spool_protocol::{
    ApiClearQueueResponse, ApiClipRequest, ApiClipResponse, ApiCookieImportRequest,
    ApiCookieStatusResponse, ApiDeleteResponse, ApiDoctorResponse, ApiDoctorUpdateResponse,
    ApiErrorBody, ApiGrabRequest, ApiHealthResponse, ApiJobResponse, ApiLibraryResponse,
    ApiMediaDetailResponse, ApiPlaylistGrabRequest, ApiPlaylistGrabResponse, ApiProbeRequest,
    ApiQueueResponse, ApiShutdownResponse, ApiTranscriptRequest, ApiTranscriptResponse, ClipId,
    JobId, MediaId, MediaProbe,
};

#[cfg(test)]
pub(crate) use crate::config::percent_encode_query_value;
use crate::config::{SandboxConfig, normalize_endpoint, normalize_token};

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const FAST_TIMEOUT: Duration = Duration::from_secs(15);
const THUMB_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_TIMEOUT: Duration = Duration::from_secs(45);
const SLOW_TIMEOUT: Duration = Duration::from_secs(180);
const UPDATE_TIMEOUT: Duration = Duration::from_secs(300);
const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(600);
const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
const MAX_THUMBNAIL_BYTES: usize = 8 * 1024 * 1024;
const MAX_REMOTE_THUMBNAIL_BYTES: usize = 4 * 1024 * 1024;
const MAX_DOWNLOAD_BYTES: u64 = 512 * 1024 * 1024;
const DOWNLOAD_CHUNK_BYTES: usize = 64 * 1024;
const USER_AGENT: &str = concat!("spool-android/", env!("CARGO_PKG_VERSION"));
static NEXT_EXPORT_TMP_ID: AtomicU64 = AtomicU64::new(1);

/// Structured errors returned by [`SpoolClient`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ClientError {
    InvalidConfig(String),
    Transport(String),
    Api {
        status: u16,
        code: String,
        message: String,
    },
    Decode(String),
}

impl fmt::Display for ClientError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidConfig(msg) | Self::Transport(msg) | Self::Decode(msg) => f.write_str(msg),
            Self::Api {
                status,
                code,
                message,
            } => {
                if code.is_empty() {
                    write!(f, "Server error ({status}): {message}")
                } else {
                    write!(f, "{message} ({status} {code})")
                }
            }
        }
    }
}

/// Thin HTTP client targeting a single `spool serve` base URL.
#[derive(Clone)]
pub(crate) struct SpoolClient {
    base_url: String,
    bearer_token: Option<String>,
    fast: Client,
    thumb: Client,
    probe: Client,
    slow: Client,
    update: Client,
    download: Client,
}

impl fmt::Debug for SpoolClient {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SpoolClient")
            .field("base_url", &self.base_url)
            .field("has_bearer_token", &self.bearer_token.is_some())
            .finish()
    }
}

impl SpoolClient {
    /// Builds a client from `config`, rejecting non-`http://` schemes and invalid tokens.
    pub(crate) fn new(config: &SandboxConfig) -> Result<Self, ClientError> {
        let base_url =
            normalize_endpoint(&config.endpoint_url).map_err(ClientError::InvalidConfig)?;
        let bearer_token = match config.bearer_token.as_deref() {
            Some(token) => normalize_token(token).map_err(ClientError::InvalidConfig)?,
            None => None,
        };
        let fast = Client::with_config(
            ClientConfig::new()
                .connect_timeout(Some(CONNECT_TIMEOUT))
                .header_timeout(Some(FAST_TIMEOUT))
                .timeout(Some(FAST_TIMEOUT))
                .proxy(ProxyConfig::None)
                .user_agent(USER_AGENT),
        );
        let thumb = Client::with_config(
            ClientConfig::new()
                .connect_timeout(Some(THUMB_TIMEOUT))
                .header_timeout(Some(THUMB_TIMEOUT))
                .timeout(Some(THUMB_TIMEOUT))
                .proxy(ProxyConfig::None)
                .user_agent(USER_AGENT),
        );
        let probe = Client::with_config(
            ClientConfig::new()
                .connect_timeout(Some(CONNECT_TIMEOUT))
                .header_timeout(Some(PROBE_TIMEOUT))
                .timeout(Some(PROBE_TIMEOUT))
                .proxy(ProxyConfig::None)
                .user_agent(USER_AGENT),
        );
        let slow = Client::with_config(
            ClientConfig::new()
                .connect_timeout(Some(CONNECT_TIMEOUT))
                .header_timeout(Some(SLOW_TIMEOUT))
                .timeout(Some(SLOW_TIMEOUT))
                .proxy(ProxyConfig::None)
                .user_agent(USER_AGENT),
        );
        let update = Client::with_config(
            ClientConfig::new()
                .connect_timeout(Some(CONNECT_TIMEOUT))
                .header_timeout(Some(UPDATE_TIMEOUT))
                .timeout(Some(UPDATE_TIMEOUT))
                .proxy(ProxyConfig::None)
                .user_agent(USER_AGENT),
        );
        let download = Client::with_config(
            ClientConfig::new()
                .connect_timeout(Some(CONNECT_TIMEOUT))
                .header_timeout(Some(FAST_TIMEOUT))
                .timeout(Some(DOWNLOAD_TIMEOUT))
                .proxy(ProxyConfig::None)
                .user_agent(USER_AGENT),
        );
        Ok(Self {
            base_url,
            bearer_token,
            fast,
            thumb,
            probe,
            slow,
            update,
            download,
        })
    }

    /// Calls `GET /v1/health`.
    pub(crate) fn health(&self) -> Result<ApiHealthResponse, ClientError> {
        self.get_json("/v1/health")
    }

    /// Calls `POST /v1/shutdown`.
    pub(crate) fn shutdown(&self) -> Result<ApiShutdownResponse, ClientError> {
        let req = self.request(Method::Post, "/v1/shutdown");
        Self::send_json(&self.fast, &req)
    }

    /// Calls `GET /v1/doctor`.
    pub(crate) fn doctor(&self) -> Result<ApiDoctorResponse, ClientError> {
        self.get_json("/v1/doctor")
    }

    /// Calls `POST /v1/doctor/update`.
    pub(crate) fn update_doctor(&self) -> Result<ApiDoctorUpdateResponse, ClientError> {
        let req = self.request(Method::Post, "/v1/doctor/update");
        Self::send_json(&self.update, &req)
    }

    /// Calls `GET /v1/queue?limit=...`.
    pub(crate) fn queue(&self, limit: usize) -> Result<ApiQueueResponse, ClientError> {
        let path = format!("/v1/queue?limit={limit}");
        self.get_json(&path)
    }

    /// Calls `POST /v1/probe`.
    pub(crate) fn probe(&self, url: &str) -> Result<MediaProbe, ClientError> {
        let req = ApiProbeRequest {
            url: url.to_owned(),
        };
        self.post_json(&self.probe, "/v1/probe", &req)
    }

    /// Calls `POST /v1/grab`.
    pub(crate) fn grab(&self, req: &ApiGrabRequest) -> Result<ApiJobResponse, ClientError> {
        self.post_json(&self.fast, "/v1/grab", req)
    }

    /// Calls `POST /v1/grab/playlist`.
    pub(crate) fn grab_playlist(
        &self,
        req: &ApiPlaylistGrabRequest,
    ) -> Result<ApiPlaylistGrabResponse, ClientError> {
        self.post_json(&self.slow, "/v1/grab/playlist", req)
    }

    /// Calls `DELETE /v1/library/{id}`.
    pub(crate) fn delete_media(&self, id: MediaId) -> Result<ApiDeleteResponse, ClientError> {
        let path = format!("/v1/library/{id}");
        let req = self.request(Method::Delete, &path);
        Self::send_json(&self.fast, &req)
    }

    /// Calls `DELETE /v1/clips/{id}`.
    pub(crate) fn delete_clip(&self, id: ClipId) -> Result<ApiDeleteResponse, ClientError> {
        let path = format!("/v1/clips/{id}");
        let req = self.request(Method::Delete, &path);
        Self::send_json(&self.fast, &req)
    }

    /// Calls `GET /v1/media/{id}/thumbnail`, bounded to 8 MiB.
    pub(crate) fn fetch_media_thumbnail(&self, id: MediaId) -> Result<Vec<u8>, ClientError> {
        let path = format!("/v1/media/{id}/thumbnail");
        let req = self.request_with_accept(Method::Get, &path, "image/*");
        Self::send_bytes(&self.thumb, &req, MAX_THUMBNAIL_BYTES)
    }

    /// Calls `GET /v1/queue/{id}/thumbnail`, bounded to 8 MiB.
    pub(crate) fn fetch_job_thumbnail(&self, id: JobId) -> Result<Vec<u8>, ClientError> {
        let path = format!("/v1/queue/{id}/thumbnail");
        let req = self.request_with_accept(Method::Get, &path, "image/*");
        Self::send_bytes(&self.thumb, &req, MAX_THUMBNAIL_BYTES)
    }

    /// Fetches a remote probe preview thumbnail over plain `http://` (bounded to 4 MiB, 5s timeout).
    ///
    /// Returns a clean error for `https://` URLs because `rune-http` does not ship a built-in TLS
    /// connector.
    pub(crate) fn fetch_remote_thumbnail(&self, url: &str) -> Result<Vec<u8>, ClientError> {
        let trimmed = url.trim();
        let parsed = url::Url::parse(trimmed)
            .map_err(|err| ClientError::InvalidConfig(format!("Invalid thumbnail URL: {err}")))?;
        match parsed.scheme() {
            "http" => {}
            "https" => {
                return Err(ClientError::InvalidConfig(
                    "Remote HTTPS thumbnails are skipped without a TLS connector.".to_owned(),
                ));
            }
            other => {
                return Err(ClientError::InvalidConfig(format!(
                    "Unsupported thumbnail URL scheme '{other}'."
                )));
            }
        }
        let req = Request::new(Method::Get, trimmed.to_owned()).header("Accept", "image/*");
        Self::send_bytes(&self.thumb, &req, MAX_REMOTE_THUMBNAIL_BYTES)
    }

    /// Calls `POST /v1/queue/{id}/cancel`.
    pub(crate) fn cancel_job(&self, id: JobId) -> Result<ApiJobResponse, ClientError> {
        let path = format!("/v1/queue/{id}/cancel");
        let req = self.request(Method::Post, &path);
        Self::send_json(&self.fast, &req)
    }

    /// Calls `POST /v1/queue/{id}/retry`.
    pub(crate) fn retry_job(&self, id: JobId) -> Result<ApiJobResponse, ClientError> {
        let path = format!("/v1/queue/{id}/retry");
        let req = self.request(Method::Post, &path);
        Self::send_json(&self.fast, &req)
    }

    /// Calls `POST /v1/queue/clear`.
    pub(crate) fn clear_queue(&self) -> Result<ApiClearQueueResponse, ClientError> {
        let req = self.request(Method::Post, "/v1/queue/clear");
        Self::send_json(&self.fast, &req)
    }

    /// Streams `GET /v1/media/{id}/file` atomically into `dest_path`.
    pub(crate) fn download_media_file(
        &self,
        id: MediaId,
        dest_path: &Path,
    ) -> Result<PathBuf, ClientError> {
        let path = format!("/v1/media/{id}/file");
        self.download_to_file(&path, dest_path)
    }

    /// Streams `GET /v1/clips/{id}/file` atomically into `dest_path`.
    pub(crate) fn download_clip_file(
        &self,
        id: ClipId,
        dest_path: &Path,
    ) -> Result<PathBuf, ClientError> {
        let path = format!("/v1/clips/{id}/file");
        self.download_to_file(&path, dest_path)
    }

    /// Calls `GET /v1/library?q=...&limit=...` with proper query percent-encoding.
    pub(crate) fn library(
        &self,
        query: Option<&str>,
        limit: usize,
    ) -> Result<ApiLibraryResponse, ClientError> {
        let path = query.map(str::trim).filter(|q| !q.is_empty()).map_or_else(
            || format!("/v1/library?limit={limit}"),
            |q| {
                let encoded = crate::config::percent_encode_query_value(q);
                format!("/v1/library?q={encoded}&limit={limit}")
            },
        );
        self.get_json(&path)
    }

    /// Calls `GET /v1/library/{id}`.
    pub(crate) fn media_detail(&self, id: MediaId) -> Result<ApiMediaDetailResponse, ClientError> {
        let path = format!("/v1/library/{id}");
        self.get_json(&path)
    }

    /// Calls `POST /v1/library/{id}/transcript`.
    pub(crate) fn fetch_transcript(
        &self,
        id: MediaId,
        req: &ApiTranscriptRequest,
    ) -> Result<ApiTranscriptResponse, ClientError> {
        let path = format!("/v1/library/{id}/transcript");
        self.post_json(&self.slow, &path, req)
    }

    /// Calls `GET /v1/cookies`.
    pub(crate) fn cookies_status(&self) -> Result<ApiCookieStatusResponse, ClientError> {
        self.get_json("/v1/cookies")
    }

    /// Calls `POST /v1/cookies/import`.
    pub(crate) fn import_cookies(
        &self,
        cookies_txt: &str,
    ) -> Result<ApiCookieStatusResponse, ClientError> {
        let req = ApiCookieImportRequest {
            cookies_txt: cookies_txt.to_owned(),
        };
        self.post_json(&self.fast, "/v1/cookies/import", &req)
    }

    /// Calls `DELETE /v1/cookies`.
    pub(crate) fn clear_cookies(&self) -> Result<ApiCookieStatusResponse, ClientError> {
        let req = self.request(Method::Delete, "/v1/cookies");
        Self::send_json(&self.fast, &req)
    }

    /// Calls `POST /v1/library/{id}/clip`.
    pub(crate) fn create_clip(
        &self,
        id: MediaId,
        req: &ApiClipRequest,
    ) -> Result<ApiClipResponse, ClientError> {
        let path = format!("/v1/library/{id}/clip");
        self.post_json(&self.slow, &path, req)
    }

    fn get_json<T: DeserializeOwned>(&self, path: &str) -> Result<T, ClientError> {
        let req = self.request(Method::Get, path);
        Self::send_json(&self.fast, &req)
    }

    fn post_json<B: Serialize, T: DeserializeOwned>(
        &self,
        client: &Client,
        path: &str,
        body: &B,
    ) -> Result<T, ClientError> {
        let encoded = serde_json::to_vec(body)
            .map_err(|err| ClientError::Decode(format!("Failed to encode request JSON: {err}")))?;
        let req = self
            .request(Method::Post, path)
            .header("Content-Type", "application/json")
            .body(encoded);
        Self::send_json(client, &req)
    }

    fn request(&self, method: Method, path: &str) -> Request {
        self.request_with_accept(method, path, "application/json")
    }

    fn request_with_accept(&self, method: Method, path: &str, accept: &str) -> Request {
        let url = format!("{}{path}", self.base_url);
        let mut req = Request::new(method, url).header("Accept", accept);
        if let Some(token) = &self.bearer_token {
            req = req.header("Authorization", format!("Bearer {token}"));
        }
        req
    }

    fn download_to_file(&self, path: &str, dest_path: &Path) -> Result<PathBuf, ClientError> {
        let req = self.request_with_accept(Method::Get, path, "*/*");
        let mut response = self
            .download
            .send(&req)
            .map_err(|err| ClientError::Transport(err.to_string()))?;
        let status = response.status();
        let reason = response.reason().to_owned();
        if status != 200 {
            let body = response
                .read_to_end_limited(MAX_RESPONSE_BYTES)
                .map_err(|err| ClientError::Transport(err.to_string()))?;
            return Err(decode_api_error(status, &reason, &body));
        }
        if let Some(len) = response.content_length()
            && len > MAX_DOWNLOAD_BYTES
        {
            return Err(ClientError::Transport(format!(
                "Download exceeds {MAX_DOWNLOAD_BYTES} byte limit ({len} bytes)."
            )));
        }
        stream_body_to_file(response.body(), dest_path)?;
        Ok(dest_path.to_path_buf())
    }

    fn send_json<T: DeserializeOwned>(client: &Client, req: &Request) -> Result<T, ClientError> {
        let response = client
            .send(req)
            .map_err(|err| ClientError::Transport(err.to_string()))?;
        let status = response.status();
        let reason = response.reason().to_owned();
        let body = response
            .read_to_end_limited(MAX_RESPONSE_BYTES)
            .map_err(|err| ClientError::Transport(err.to_string()))?;

        if !(200..300).contains(&status) {
            return Err(decode_api_error(status, &reason, &body));
        }

        serde_json::from_slice(&body)
            .map_err(|err| ClientError::Decode(format!("Invalid JSON from server: {err}")))
    }

    fn send_bytes(
        client: &Client,
        req: &Request,
        max_bytes: usize,
    ) -> Result<Vec<u8>, ClientError> {
        let response = client
            .send(req)
            .map_err(|err| ClientError::Transport(err.to_string()))?;
        let status = response.status();
        let reason = response.reason().to_owned();
        if let Some(len) = response.content_length()
            && len > max_bytes as u64
        {
            return Err(ClientError::Transport(format!(
                "Thumbnail exceeds {max_bytes} byte limit ({len} bytes)."
            )));
        }
        let body = response
            .read_to_end_limited(max_bytes)
            .map_err(|err| ClientError::Transport(err.to_string()))?;
        if !(200..300).contains(&status) {
            return Err(decode_api_error(status, &reason, &body));
        }
        Ok(body)
    }
}

fn decode_api_error(status: u16, reason: &str, body: &[u8]) -> ClientError {
    if let Ok(err_body) = serde_json::from_slice::<ApiErrorBody>(body) {
        return ClientError::Api {
            status,
            code: err_body.code,
            message: err_body.error,
        };
    }
    let snippet = String::from_utf8_lossy(body);
    let trimmed = snippet.trim();
    let message = if trimmed.is_empty() {
        if reason.is_empty() {
            format!("HTTP {status}")
        } else {
            reason.to_owned()
        }
    } else {
        trimmed.chars().take(240).collect()
    };
    ClientError::Api {
        status,
        code: String::new(),
        message,
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "home(android-export): bounded atomic media/clip file export"
)]
fn stream_body_to_file(reader: &mut BodyReader, dest_path: &Path) -> Result<(), ClientError> {
    let Some(parent) = dest_path.parent() else {
        return Err(ClientError::Transport(
            "Export path has no parent directory.".to_owned(),
        ));
    };
    if !parent.as_os_str().is_empty() {
        std::fs::create_dir_all(parent)
            .map_err(|err| ClientError::Transport(format!("Failed to create export dir: {err}")))?;
    }
    let file_name = dest_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("export.mp4");
    let seq = NEXT_EXPORT_TMP_ID.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{file_name}.{}.{seq}.tmp", std::process::id()));

    let result = (|| -> Result<(), ClientError> {
        let mut file = std::fs::File::create(&tmp_path).map_err(|err| {
            ClientError::Transport(format!("Failed to create temp export file: {err}"))
        })?;
        let mut buf = vec![0u8; DOWNLOAD_CHUNK_BYTES];
        let mut written = 0u64;
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    let next = written.checked_add(n as u64).ok_or_else(|| {
                        ClientError::Transport("Download size overflow.".to_owned())
                    })?;
                    if next > MAX_DOWNLOAD_BYTES {
                        return Err(ClientError::Transport(format!(
                            "Download exceeds {MAX_DOWNLOAD_BYTES} byte limit."
                        )));
                    }
                    file.write_all(&buf[..n]).map_err(|err| {
                        ClientError::Transport(format!("Failed to write export chunk: {err}"))
                    })?;
                    written = next;
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
                Err(err) => {
                    return Err(ClientError::Transport(format!(
                        "Failed to read download stream: {err}"
                    )));
                }
            }
        }
        file.flush()
            .map_err(|err| ClientError::Transport(format!("Failed to flush export file: {err}")))?;
        drop(file);
        std::fs::rename(&tmp_path, dest_path)
            .map_err(|err| ClientError::Transport(format!("Failed to finalize export file: {err}")))
    })();

    if result.is_err() {
        drop(std::fs::remove_file(&tmp_path));
    }
    result
}
