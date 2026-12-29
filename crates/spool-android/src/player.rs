//! In-app native media player wrapper gated cleanly for non-Android hosts.

use std::fmt;
use std::path::Path;

use rune::Waker;
use spool_protocol::{ClipId, MediaId};

/// Selectable playback speeds cycled by the inline player speed pill.
pub(crate) const PLAYBACK_RATES: &[f32] = &[0.75, 1.0, 1.25, 1.5, 2.0];

/// Identifies whether the inline player is currently playing a full media item or a saved clip.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum InlinePlayerTarget {
    Media(MediaId),
    Clip {
        clip_id: ClipId,
        media_id: MediaId,
        start_secs: f64,
    },
}

/// Thin state wrapper around `rune::Player` on Android and a pure state model elsewhere.
pub(crate) struct InlinePlayer {
    pub(crate) media_id: Option<String>,
    pub(crate) target: Option<InlinePlayerTarget>,
    pub(crate) title: String,
    pub(crate) is_audio: bool,
    pub(crate) playing: bool,
    pub(crate) position_secs: f64,
    pub(crate) duration_secs: Option<f64>,
    pub(crate) rate: f32,
    pub(crate) fullscreen: bool,
    pub(crate) preview_end_secs: Option<f64>,
    pub(crate) error: Option<String>,
    pub(crate) loading: bool,
    pub(crate) ended: bool,
    waker: Option<Waker>,
    #[cfg(target_os = "android")]
    handle: Option<rune::Player>,
}

impl fmt::Debug for InlinePlayer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut s = f.debug_struct("InlinePlayer");
        s.field("media_id", &self.media_id)
            .field("target", &self.target)
            .field("title", &self.title)
            .field("is_audio", &self.is_audio)
            .field("playing", &self.playing)
            .field("position_secs", &self.position_secs)
            .field("duration_secs", &self.duration_secs)
            .field("rate", &self.rate)
            .field("fullscreen", &self.fullscreen)
            .field("preview_end_secs", &self.preview_end_secs)
            .field("error", &self.error)
            .field("loading", &self.loading)
            .field("ended", &self.ended);
        #[cfg(target_os = "android")]
        s.field("has_handle", &self.handle.is_some());
        s.finish()
    }
}

impl Default for InlinePlayer {
    fn default() -> Self {
        Self {
            media_id: None,
            target: None,
            title: String::new(),
            is_audio: false,
            playing: false,
            position_secs: 0.0,
            duration_secs: None,
            rate: 1.0,
            fullscreen: false,
            preview_end_secs: None,
            error: None,
            loading: false,
            ended: false,
            waker: None,
            #[cfg(target_os = "android")]
            handle: None,
        }
    }
}

/// Parameters for opening a media item or saved clip inside [`InlinePlayer`].
pub(crate) struct OpenMediaArgs<'a> {
    pub(crate) media_id: String,
    pub(crate) target: Option<InlinePlayerTarget>,
    pub(crate) title: String,
    pub(crate) is_audio: bool,
    pub(crate) duration_hint_secs: Option<f64>,
    pub(crate) local_path: Option<&'a Path>,
    pub(crate) stream_url: &'a str,
    pub(crate) bearer_token: Option<&'a str>,
    pub(crate) auto_play: bool,
}

#[cfg(target_os = "android")]
fn reap_player_off_ui(handle: rune::Player) {
    use std::sync::OnceLock;
    use std::sync::mpsc::{self, Sender};

    static REAPER_TX: OnceLock<Sender<rune::Player>> = OnceLock::new();
    let tx = REAPER_TX.get_or_init(|| {
        let (sender, receiver) = mpsc::channel::<rune::Player>();
        let spawned = std::thread::Builder::new()
            .name("spool-player-reaper".to_owned())
            .spawn(move || {
                while let Ok(player) = receiver.recv() {
                    player.pause();
                    drop(player);
                }
            });
        drop(spawned);
        sender
    });
    if let Err(err) = tx.send(handle) {
        let fallback = err.0;
        fallback.pause();
        drop(fallback);
    }
}

impl InlinePlayer {
    /// Stores the UI waker applied to any subsequently opened native `rune::Player`.
    pub(crate) fn set_waker(&mut self, waker: Waker) {
        self.waker = Some(waker);
    }

    /// Returns `true` when any media item or clip is currently loaded.
    #[must_use]
    pub(crate) const fn is_loaded(&self) -> bool {
        self.media_id.is_some()
    }

    /// Returns `true` when this player is currently loaded for `key`.
    #[must_use]
    pub(crate) fn is_loaded_for(&self, key: &str) -> bool {
        self.media_id.as_deref() == Some(key)
    }

    /// Returns the playhead position translated into the parent media item's timeline.
    #[must_use]
    pub(crate) fn source_position_secs(&self) -> f64 {
        match &self.target {
            Some(InlinePlayerTarget::Clip { start_secs, .. }) => {
                (*start_secs + self.position_secs).max(0.0)
            }
            Some(InlinePlayerTarget::Media(_)) | None => self.position_secs.max(0.0),
        }
    }

    /// Returns `true` while playback or initial buffering needs periodic UI wakes.
    #[must_use]
    pub(crate) const fn is_active_ticking(&self) -> bool {
        self.media_id.is_some() && (self.playing || self.loading)
    }

    /// Returns a borrowed handle to the underlying `rune::Player` on Android.
    #[cfg(target_os = "android")]
    #[must_use]
    pub(crate) const fn native_handle(&self) -> Option<&rune::Player> {
        self.handle.as_ref()
    }

    /// Opens a local cached file when present on disk, otherwise streams from `stream_url`.
    pub(crate) fn open_media(&mut self, args: OpenMediaArgs<'_>) {
        let rate = self.rate;
        self.stop();
        self.rate = rate;
        self.media_id = Some(args.media_id);
        self.target = args.target;
        self.title = args.title;
        self.is_audio = args.is_audio;
        self.duration_secs = args
            .duration_hint_secs
            .filter(|d| d.is_finite() && *d >= 0.0);
        self.position_secs = 0.0;
        self.preview_end_secs = None;
        self.error = None;
        self.ended = false;
        self.fullscreen = false;

        #[cfg(target_os = "android")]
        {
            let player = if let Some(path) = args.local_path.filter(|p| p.is_file()) {
                if args.is_audio {
                    rune::Player::audio(path)
                } else {
                    rune::Player::file(path)
                }
            } else {
                let mut req = rune::Player::request(args.stream_url);
                if let Some(token) = args.bearer_token.filter(|t| !t.trim().is_empty()) {
                    req = req.header("Authorization", format!("Bearer {token}"));
                }
                if args.is_audio {
                    req.audio()
                } else {
                    req.video()
                }
            };
            // Rune video players start muted by default; unmute so inline playback has sound.
            if !args.is_audio {
                player.set_muted(false);
            }
            player.set_rate(self.rate);
            if let Some(w) = self.waker.clone() {
                player.set_waker(w);
            }
            self.loading = true;
            self.playing = args.auto_play;
            if args.auto_play {
                player.play();
            }
            self.handle = Some(player);
        }

        #[cfg(not(target_os = "android"))]
        {
            let _: (Option<&Path>, &str, Option<&str>) =
                (args.local_path, args.stream_url, args.bearer_token);
            self.loading = false;
            self.playing = args.auto_play;
        }
    }

    /// Synchronises position, duration, buffering, completion, and errors from `rune::Player`.
    /// Also enforces `preview_end_secs` auto-pause.
    ///
    /// Returns `true` only when a visible playback field changed.
    pub(crate) fn sync_from_native(&mut self) -> bool {
        let mut changed = false;
        #[cfg(target_os = "android")]
        let prev_sec = self.position_secs.floor() as u64;
        #[cfg(target_os = "android")]
        let prev_dur_sec = self.duration_secs.map(|d| d.floor() as u64);
        #[cfg(target_os = "android")]
        let prev_bucket = (self.progress_ratio() * 100.0).round() as u32;

        #[cfg(target_os = "android")]
        {
            if let Some(handle) = &self.handle {
                let next_pos = handle.time();
                if next_pos.is_finite()
                    && next_pos >= 0.0
                    && (next_pos - self.position_secs).abs() > 0.01
                {
                    self.position_secs = next_pos;
                }
                if let Some(dur) = handle.duration()
                    && dur.is_finite()
                    && dur >= 0.0
                    && self
                        .duration_secs
                        .is_none_or(|prev| (prev - dur).abs() > 0.05)
                {
                    self.duration_secs = Some(dur);
                }
                let next_sec = self.position_secs.floor() as u64;
                let next_dur_sec = self.duration_secs.map(|d| d.floor() as u64);
                let next_bucket = (self.progress_ratio() * 100.0).round() as u32;
                if next_sec != prev_sec
                    || next_dur_sec != prev_dur_sec
                    || next_bucket != prev_bucket
                {
                    changed = true;
                }
                let native_playing = handle.is_playing();
                match handle.state() {
                    rune::PlayerState::Loading => {
                        if !self.loading || self.playing != native_playing || self.error.is_some() {
                            self.loading = true;
                            self.playing = native_playing;
                            self.ended = false;
                            self.error = None;
                            changed = true;
                        }
                    }
                    rune::PlayerState::Ready => {
                        if self.loading || self.playing || self.ended || self.error.is_some() {
                            self.loading = false;
                            self.playing = false;
                            self.ended = false;
                            self.error = None;
                            changed = true;
                        }
                    }
                    rune::PlayerState::Playing => {
                        if self.loading || !self.playing || self.ended || self.error.is_some() {
                            self.loading = false;
                            self.playing = true;
                            self.ended = false;
                            self.error = None;
                            changed = true;
                        }
                    }
                    rune::PlayerState::Ended => {
                        if self.loading || self.playing || !self.ended {
                            self.loading = false;
                            self.playing = false;
                            self.ended = true;
                            self.preview_end_secs = None;
                            changed = true;
                        }
                    }
                    rune::PlayerState::Failed(msg) => {
                        if self.loading
                            || self.playing
                            || self.error.as_deref() != Some(msg.as_str())
                        {
                            self.loading = false;
                            self.playing = false;
                            self.preview_end_secs = None;
                            self.error = Some(msg);
                            changed = true;
                        }
                    }
                    _ => {}
                }
            }
        }

        if let Some(end) = self.preview_end_secs
            && self.playing
            && self.position_secs >= end
        {
            self.pause();
            self.seek(end);
            self.preview_end_secs = None;
            changed = true;
        }

        changed
    }

    pub(crate) fn play(&mut self) {
        if self.media_id.is_none() {
            return;
        }
        if self.ended {
            self.ended = false;
            self.position_secs = 0.0;
            #[cfg(target_os = "android")]
            if let Some(handle) = &self.handle {
                handle.seek(0.0);
            }
        }
        self.error = None;
        self.playing = true;
        #[cfg(target_os = "android")]
        if let Some(handle) = &self.handle {
            handle.play();
        }
    }

    #[cfg_attr(
        not(target_os = "android"),
        expect(
            clippy::missing_const_for_fn,
            reason = "Android build calls non-const rune::Player::pause"
        )
    )]
    pub(crate) fn pause(&mut self) {
        self.playing = false;
        #[cfg(target_os = "android")]
        if let Some(handle) = &self.handle {
            handle.pause();
        }
    }

    pub(crate) fn toggle_play(&mut self) {
        if self.playing {
            self.pause();
        } else {
            self.play();
        }
    }

    pub(crate) fn seek(&mut self, secs: f64) {
        if self.media_id.is_none() {
            return;
        }
        let max_dur = self.duration_secs.unwrap_or(f64::MAX);
        let clamped = if secs.is_finite() {
            secs.clamp(0.0, max_dur)
        } else {
            0.0
        };
        self.position_secs = clamped;
        if self.duration_secs.is_none_or(|d| clamped < d) {
            self.ended = false;
        }
        #[cfg(target_os = "android")]
        if let Some(handle) = &self.handle {
            handle.seek(clamped);
        }
    }

    pub(crate) fn seek_relative(&mut self, delta: f64) {
        self.seek(self.position_secs + delta);
    }

    pub(crate) fn set_rate(&mut self, rate: f32) {
        if !rate.is_finite() || rate <= 0.0 {
            return;
        }
        self.rate = rate;
        #[cfg(target_os = "android")]
        if let Some(handle) = &self.handle {
            handle.set_rate(rate);
        }
    }

    pub(crate) fn cycle_rate(&mut self) -> f32 {
        let idx = PLAYBACK_RATES
            .iter()
            .position(|&r| (r - self.rate).abs() < 0.01)
            .map_or(1, |pos| (pos + 1) % PLAYBACK_RATES.len());
        let next = PLAYBACK_RATES[idx];
        self.set_rate(next);
        next
    }

    /// Seeks to `start_secs`, optionally stops automatically at `end_secs`, and begins playing.
    pub(crate) fn play_range(&mut self, start_secs: f64, end_secs: Option<f64>) {
        if self.media_id.is_none() {
            return;
        }
        let start = if start_secs.is_finite() {
            start_secs.max(0.0)
        } else {
            0.0
        };
        self.preview_end_secs = end_secs.filter(|end| end.is_finite() && *end > start);
        self.ended = false;
        self.seek(start);
        self.play();
    }

    pub(crate) const fn toggle_fullscreen(&mut self) {
        if !self.is_audio && self.media_id.is_some() {
            self.fullscreen = !self.fullscreen;
        }
    }

    /// Stops playback and detaches the underlying `rune::Player` immediately in O(1),
    /// releasing native Android `MediaCodec`/`AudioTrack` handles on a reaper thread off the UI thread.
    pub(crate) fn stop(&mut self) {
        #[cfg(target_os = "android")]
        {
            if let Some(handle) = self.handle.take() {
                reap_player_off_ui(handle);
            }
        }
        self.media_id = None;
        self.target = None;
        self.title.clear();
        self.is_audio = false;
        self.playing = false;
        self.position_secs = 0.0;
        self.duration_secs = None;
        self.fullscreen = false;
        self.preview_end_secs = None;
        self.error = None;
        self.loading = false;
        self.ended = false;
    }

    /// Progress ratio in `0.0..=1.0`.
    #[must_use]
    pub(crate) fn progress_ratio(&self) -> f32 {
        let Some(dur) = self.duration_secs.filter(|d| *d > 0.0 && d.is_finite()) else {
            return 0.0;
        };
        (self.position_secs / dur).clamp(0.0, 1.0) as f32
    }

    /// Formatted playback speed label such as `"1x"` or `"1.25x"`.
    #[must_use]
    pub(crate) fn rate_label(&self) -> String {
        if (self.rate - self.rate.round()).abs() < 0.01 {
            format!("{}x", self.rate.round() as u32)
        } else {
            let formatted = format!("{:.2}", self.rate);
            format!("{}x", formatted.trim_end_matches('0').trim_end_matches('.'))
        }
    }
}

/// Formats milliseconds as a compact clip timestamp (`MM:SS` or `H:MM:SS`).
#[must_use]
pub(crate) fn format_clip_timestamp(ms: u64) -> String {
    format_player_time((ms as f64) / 1_000.0)
}

/// Formats seconds as `MM:SS` or `H:MM:SS`.
#[must_use]
pub(crate) fn format_player_time(secs: f64) -> String {
    let total = if secs.is_finite() && secs > 0.0 {
        secs.floor() as u64
    } else {
        0
    };
    let hrs = total / 3_600;
    let mins = (total % 3_600) / 60;
    let rem = total % 60;
    if hrs > 0 {
        format!("{hrs}:{mins:02}:{rem:02}")
    } else {
        format!("{mins:02}:{rem:02}")
    }
}
