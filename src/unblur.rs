//! Unblurring censored tracks by substituting cached audio fetched from
//! community uncensored track registries (`FkCensorData` and `FckCensorData`).
//!
//! Censored uploads on Spotify replace the master audio on the server, so the
//! original vocals are no longer present in the stream. Instead, Spotifast lets
//! the listener mark a track for unblurring: it looks up the track in the open
//! community registries of uncensored Russian studio masters (320 kbps MP3 on
//! GitHub Raw, matching original timing), downloads directly over HTTPS via
//! `reqwest`, decodes via `ffmpeg` to canonical 44.1 kHz stereo PCM WAV in the
//! cache directory, and [`UnblurSink`] swaps the decoded samples in front of
//! `Tapped` so EQ, volume, visualizers, seeking, queue, and Spotify Connect
//! keep working natively.

use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::io::{BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use librespot_playback::audio_backend::{Sink, SinkResult};
use librespot_playback::convert::Converter;
use librespot_playback::decoder::AudioPacket;
use librespot_playback::player::PlayerEvent;
use librespot_playback::{NUM_CHANNELS, SAMPLE_RATE};
use serde::{Deserialize, Serialize};

/// Bytes per stereo 16-bit PCM frame (2 channels × 2 bytes).
const BYTES_PER_FRAME: u64 = (NUM_CHANNELS as u64) * 2;
/// Crossfade duration when switching between Spotify audio and unblurred WAV (~25 ms).
const CROSSFADE_FRAMES: usize = (SAMPLE_RATE as usize) / 40;
/// How much recent mono Spotify audio `UnblurSink` keeps for waveform alignment (~300 ms).
const RECENT_ORIG_FRAMES: usize = (SAMPLE_RATE as usize * 3) / 10;
/// Window of mono audio correlated against the WAV (~200 ms).
const ALIGN_WINDOW_FRAMES: usize = (SAMPLE_RATE as usize) / 5;
/// Search radius around `frame_cursor` when aligning the WAV (±500 ms).
const ALIGN_SEARCH_FRAMES: usize = (SAMPLE_RATE as usize) / 2;
/// How long the cached community registry stays fresh before refreshing.
const REGISTRY_TTL_SECS: u64 = 6 * 60 * 60;

const FKCENSOR_LIST_V2_URL: &str =
    "https://raw.githubusercontent.com/fcensor-data/FkCensorData/main/list_v2.json";
const FKCENSOR_README_URL: &str =
    "https://raw.githubusercontent.com/fcensor-data/FkCensorData/main/README.md";
const HAZZZ_LIST_URL: &str =
    "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/list.json";
const HAZZZ_LIST_V2_URL: &str =
    "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/list_v2.json";
const HAZZZ_README_URL: &str =
    "https://raw.githubusercontent.com/Hazzz895/FckCensorData/main/README.md";

static TEMP_SEQ: AtomicU64 = AtomicU64::new(1);

/// Request to fetch (or re-fetch) an unblurred copy of one Spotify track.
#[derive(Clone, Debug)]
pub struct UnblurRequest {
    pub uri: String,
    pub title: String,
    pub artists: String,
    pub duration_ms: u32,
    /// Explicit direct audio URL supplied by the user, skipping registry lookup.
    pub custom_url: Option<String>,
    /// When true ("Try next match"), the previously selected URL is added to
    /// `rejected_urls` and skipped during lookup.
    pub skip_previous: bool,
}

/// Result emitted back to the UI after a background fetch finishes.
#[derive(Clone, Debug)]
pub struct UnblurOutcome {
    pub uri: String,
    pub title: String,
    pub result: Result<String, String>,
}

/// UI-facing status of one track URI.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UnblurStatus {
    None,
    Fetching,
    Ready {
        source_label: String,
        source_url: String,
        cached: bool,
    },
}

/// Persisted record for a track the user chose to unblur.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct Entry {
    pub title: String,
    pub artists: String,
    #[serde(default)]
    pub duration_ms: u32,
    #[serde(default)]
    pub source_url: Option<String>,
    #[serde(default)]
    pub source_label: Option<String>,
    #[serde(default)]
    pub rejected_urls: Vec<String>,
    /// Learned frame offset (`wav_frame = spotify_frame + offset_frames`) from
    /// waveform cross-correlation so transitions are sample-accurate.
    #[serde(default)]
    pub offset_frames: Option<i64>,
    /// Learned linear gain matching the Spotify stream's loudness.
    #[serde(default)]
    pub matched_scale: Option<f64>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct RegistryEntry {
    source: String,
    title: String,
    artists: Vec<String>,
    #[serde(default)]
    duration_ms: Option<u32>,
    url: String,
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct RegistryCache {
    fetched_at_secs: u64,
    entries: Vec<RegistryEntry>,
}

#[derive(Default)]
struct StoreState {
    entries: HashMap<String, Entry>,
    disabled: HashSet<String>,
    cached_uris: HashSet<String>,
    fetching: HashSet<String>,
    generation: u64,
}

#[derive(Default)]
struct PlaybackState {
    uri: Option<String>,
    seek_target_ms: u32,
    updated_at: Option<Instant>,
    track_changed_at: Option<Instant>,
    playing: bool,
    seek_seq: u64,
}

/// Snapshot consumed by Soloist's non-realtime PipeWire timer loop.
#[derive(Clone, Debug)]
pub struct SoloistSnapshot {
    pub uri: Option<String>,
    pub position_ms: u32,
    pub seek_seq: u64,
    pub store_gen: u64,
    pub track_changed_at: Option<Instant>,
}

/// Shared state connecting the UI, background fetcher, and audio sinks.
pub struct UnblurStore {
    index_path: PathBuf,
    cache_dir: PathBuf,
    state: Mutex<StoreState>,
    librespot_playback: Mutex<PlaybackState>,
    soloist_playback: Mutex<PlaybackState>,
    registry: Mutex<Option<RegistryCache>>,
}

impl std::fmt::Debug for UnblurStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("UnblurStore")
            .field("index_path", &self.index_path)
            .field("cache_dir", &self.cache_dir)
            .finish()
    }
}

impl UnblurStore {
    /// Loads `unblur.json` and scans which persisted tracks already have their
    /// decoded `.wav` file present in `cache_dir`.
    pub fn load(index_path: PathBuf, cache_dir: PathBuf) -> Arc<Self> {
        let entries: HashMap<String, Entry> = fs::read_to_string(&index_path)
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let disabled: HashSet<String> = fs::read_to_string(disabled_path_for(&index_path))
            .ok()
            .and_then(|text| serde_json::from_str(&text).ok())
            .unwrap_or_default();
        let mut cached_uris = HashSet::new();
        for uri in entries.keys() {
            if audio_path_for(&cache_dir, uri).is_file() {
                cached_uris.insert(uri.clone());
            }
        }
        let registry = fs::read_to_string(registry_cache_path(&cache_dir))
            .ok()
            .and_then(|text| serde_json::from_str::<RegistryCache>(&text).ok());
        Arc::new(Self {
            index_path,
            cache_dir,
            state: Mutex::new(StoreState {
                entries,
                disabled,
                cached_uris,
                fetching: HashSet::new(),
                generation: 1,
            }),
            librespot_playback: Mutex::new(PlaybackState::default()),
            soloist_playback: Mutex::new(PlaybackState::default()),
            registry: Mutex::new(registry),
        })
    }

    /// Returns the track's current unblur state using only in-memory lookup.
    pub fn status(&self, uri: &str) -> UnblurStatus {
        let state = lock(&self.state);
        if state.fetching.contains(uri) {
            return UnblurStatus::Fetching;
        }
        if let Some(entry) = state.entries.get(uri) {
            return UnblurStatus::Ready {
                source_label: entry
                    .source_label
                    .clone()
                    .or_else(|| entry.source_url.clone())
                    .unwrap_or_else(|| "Cached".into()),
                source_url: entry.source_url.clone().unwrap_or_default(),
                cached: state.cached_uris.contains(uri),
            };
        }
        UnblurStatus::None
    }

    /// Preloads or refreshes the community registry in the background so
    /// auto-unblur matching is instant as soon as tracks start playing.
    pub fn ensure_registry_loaded(&self) {
        let now = now_unix_secs();
        let needs_refresh = {
            let reg = lock(&self.registry);
            reg.as_ref().is_none_or(|c| {
                c.entries.is_empty() || now.saturating_sub(c.fetched_at_secs) >= REGISTRY_TTL_SECS
            })
        };
        if !needs_refresh {
            return;
        }
        match fetch_community_registries() {
            Ok(fresh) if !fresh.is_empty() => {
                let new_cache = RegistryCache {
                    fetched_at_secs: now,
                    entries: fresh,
                };
                save_registry_cache(&registry_cache_path(&self.cache_dir), &new_cache);
                *lock(&self.registry) = Some(new_cache);
            }
            Ok(_) => {}
            Err(err) => log::warn!("background unblur registry refresh failed: {err}"),
        }
    }

    /// Fast in-memory check run when a track starts playing:
    /// - Re-fetches remembered tracks whose `.wav` cache file is missing.
    /// - Automatically unblurs any track matching `FkCensorData` / `FckCensorData`
    ///   unless the user explicitly removed unblur for that URI.
    pub fn auto_unblur_request(
        &self,
        uri: &str,
        title: &str,
        artists: &str,
        duration_ms: u32,
    ) -> Option<UnblurRequest> {
        if !uri.starts_with("spotify:track:") {
            return None;
        }
        {
            let state = lock(&self.state);
            if state.fetching.contains(uri) || state.disabled.contains(uri) {
                return None;
            }
            if let Some(entry) = state.entries.get(uri) {
                if state.cached_uris.contains(uri) {
                    return None;
                }
                return Some(UnblurRequest {
                    uri: uri.to_string(),
                    title: if entry.title.is_empty() {
                        title.to_string()
                    } else {
                        entry.title.clone()
                    },
                    artists: if entry.artists.is_empty() {
                        artists.to_string()
                    } else {
                        entry.artists.clone()
                    },
                    duration_ms: if entry.duration_ms > 0 {
                        entry.duration_ms
                    } else {
                        duration_ms
                    },
                    custom_url: entry.source_url.clone(),
                    skip_previous: false,
                });
            }
        }

        let probe = UnblurRequest {
            uri: uri.to_string(),
            title: title.to_string(),
            artists: artists.to_string(),
            duration_ms,
            custom_url: None,
            skip_previous: false,
        };
        let registry = lock(&self.registry);
        let entries = &registry.as_ref()?.entries;
        let has_match = entries
            .iter()
            .any(|entry| score_registry_entry(entry, &probe).is_some());
        has_match.then_some(probe)
    }

    /// Re-enables a track previously opted out via [`Self::remove`].
    pub fn re_enable(&self, uri: &str) {
        let mut state = lock(&self.state);
        if state.disabled.remove(uri) {
            let snapshot = state.disabled.clone();
            drop(state);
            save_disabled(&disabled_path_for(&self.index_path), &snapshot);
        }
    }

    /// Marks `uri` as currently fetching. Returns `false` if already in flight.
    pub fn begin_fetch(&self, uri: &str) -> bool {
        let mut state = lock(&self.state);
        state.fetching.insert(uri.to_string())
    }

    /// Removes a track from the unblur index, opts it out of auto-unblur, and
    /// deletes its cached WAV file.
    pub fn remove(&self, uri: &str) -> bool {
        let removed = {
            let mut state = lock(&self.state);
            state.fetching.remove(uri);
            state.cached_uris.remove(uri);
            let existed = state.entries.remove(uri).is_some();
            let disabled_changed = state.disabled.insert(uri.to_string());
            if existed {
                state.generation = state.generation.wrapping_add(1);
            }
            let entries_snap = existed.then(|| state.entries.clone());
            let disabled_snap = disabled_changed.then(|| state.disabled.clone());
            drop(state);
            if let Some(snap) = entries_snap {
                save_index(&self.index_path, &snap);
            }
            if let Some(snap) = disabled_snap {
                save_disabled(&disabled_path_for(&self.index_path), &snap);
            }
            existed
        };
        let path = audio_path_for(&self.cache_dir, uri);
        let _ = fs::remove_file(path);
        removed
    }

    /// Updates playback state from Soloist protocol messages (`track_changed`,
    /// `playback_state`, `playback_changed`, `position_sync`, etc.).
    pub fn handle_soloist_message(&self, message: &serde_json::Value, delay_ms: u32) {
        let mut playback = lock(&self.soloist_playback);
        let now = Instant::now();
        let kind = message["type"].as_str().unwrap_or_default();
        let status = message["status"].as_str();
        if message["is_active"] == false || status == Some("idle") {
            playback.playing = false;
            if status == Some("idle") {
                playback.uri = None;
                playback.seek_target_ms = 0;
                playback.updated_at = None;
                playback.track_changed_at = Some(now);
                playback.seek_seq = playback.seek_seq.wrapping_add(1);
            }
            return;
        }
        // `track_changed` arrives without `item.uri`; drop the previous track's
        // WAV immediately while `get_state` fetches the new URI (~2 ms).
        if kind == "track_changed"
            && message["item"]["uri"].as_str().is_none()
            && message["track"]["uri"].as_str().is_none()
        {
            playback.track_changed_at = Some(now);
            if playback.uri.take().is_some() {
                playback.seek_target_ms = 0;
                playback.updated_at = None;
                playback.playing = false;
                playback.seek_seq = playback.seek_seq.wrapping_add(1);
            }
            return;
        }

        let pos_obj = &message["position"];
        let speed = pos_obj["speed"].as_f64().map(|s| s.clamp(0.0, 4.0));
        let new_playing = match status {
            Some("playing") => Some(speed.unwrap_or(1.0) > 0.0),
            Some("buffering" | "paused") => Some(false),
            _ => speed.map(|s| s > 0.0),
        };
        let item_uri = message["item"]["uri"]
            .as_str()
            .or_else(|| message["track"]["uri"].as_str())
            .or_else(|| message["uri"].as_str())
            .filter(|u| u.starts_with("spotify:track:"));

        let heard_ms = pos_obj["position_ms"].as_u64().map(|position_ms| {
            let at = pos_obj["timestamp_ms"].as_u64().unwrap_or(0);
            let s = speed.unwrap_or(0.0);
            let now_ms = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis()
                .min(u64::MAX as u128) as u64;
            let elapsed = if at == 0 {
                0
            } else {
                now_ms.saturating_sub(at)
            };
            let advanced = position_ms.saturating_add((elapsed as f64 * s) as u64);
            let heard = if s > 0.0 {
                advanced.saturating_sub(u64::from(delay_ms))
            } else {
                advanced
            };
            heard.min(u32::MAX as u64) as u32
        });

        let track_changed = item_uri.is_some_and(|u| playback.uri.as_deref() != Some(u));
        if let Some(uri) = item_uri
            && track_changed
        {
            if playback.uri.is_some()
                || playback
                    .track_changed_at
                    .is_none_or(|at| now.duration_since(at) > Duration::from_secs(2))
            {
                playback.track_changed_at = Some(now);
            }
            playback.uri = Some(uri.to_string());
            playback.seek_target_ms = heard_ms.unwrap_or(0);
            playback.updated_at = Some(now);
            // Don't race the clock during track buffering before Soloist
            // reports `playing` with non-zero speed.
            playback.playing = new_playing.unwrap_or(false);
            playback.seek_seq = playback.seek_seq.wrapping_add(1);
            return;
        }

        if let Some(p) = new_playing
            && p != playback.playing
        {
            playback.seek_target_ms = current_position_ms(&playback, now);
            playback.updated_at = Some(now);
            playback.playing = p;
        }

        if let Some(heard) = heard_ms {
            let est = current_position_ms(&playback, now);
            let drift = est.abs_diff(heard);
            // Only jump on explicit `position_sync` seeks or genuine scrub
            // jumps (> 1.5s), never on startup/buffering jitter.
            let should_seek = (kind == "position_sync" && drift > 500) || drift > 1500;
            if should_seek {
                playback.seek_target_ms = heard;
                playback.updated_at = Some(now);
                playback.seek_seq = playback.seek_seq.wrapping_add(1);
            }
        }
    }

    /// Backup playback sync from `App`'s polled `PlaybackState` when targeting Soloist.
    pub fn update_remote_playback(&self, uri: &str, progress_ms: u32, playing: bool) {
        let mut playback = lock(&self.soloist_playback);
        let now = Instant::now();
        if playback.uri.as_deref() != Some(uri) {
            if playback.uri.is_some()
                || playback
                    .track_changed_at
                    .is_none_or(|at| now.duration_since(at) > Duration::from_secs(2))
            {
                playback.track_changed_at = Some(now);
            }
            playback.uri = Some(uri.to_string());
            playback.seek_target_ms = progress_ms;
            playback.updated_at = Some(now);
            playback.playing = playing;
            playback.seek_seq = playback.seek_seq.wrapping_add(1);
            return;
        }
        if playing != playback.playing {
            playback.seek_target_ms = current_position_ms(&playback, now);
            playback.updated_at = Some(now);
            playback.playing = playing;
        }
        let est = current_position_ms(&playback, now);
        // Polled state can lag by 400-800ms; only re-seek on a real scrub (> 1.5s).
        if est.abs_diff(progress_ms) > 1500 {
            playback.seek_target_ms = progress_ms;
            playback.updated_at = Some(now);
            playback.seek_seq = playback.seek_seq.wrapping_add(1);
        }
    }

    /// Snapshot for Soloist's non-realtime PipeWire timer loop.
    pub fn soloist_snapshot(&self) -> SoloistSnapshot {
        let playback = lock(&self.soloist_playback);
        let state = lock(&self.state);
        SoloistSnapshot {
            uri: playback.uri.clone(),
            position_ms: current_position_ms(&playback, Instant::now()),
            seek_seq: playback.seek_seq,
            store_gen: state.generation,
            track_changed_at: playback.track_changed_at,
        }
    }

    /// Loads the cached 44.1 kHz stereo 16-bit PCM samples into memory for
    /// Soloist's realtime PipeWire callback (called only on non-realtime thread).
    /// Returns `(pcm, scale, offset_frames)`.
    pub fn load_pcm(&self, uri: &str) -> Option<(Arc<Vec<i16>>, f64, i64)> {
        let (path, saved_offset, saved_scale) = {
            let state = lock(&self.state);
            let entry = state.entries.get(uri)?;
            if !state.cached_uris.contains(uri) {
                return None;
            }
            (
                audio_path_for(&self.cache_dir, uri),
                entry.offset_frames.unwrap_or(0),
                entry.matched_scale,
            )
        };
        match read_wav_pcm(&path) {
            Ok((pcm, rms)) => {
                let scale = saved_scale.unwrap_or_else(|| {
                    if rms > 0.01 {
                        (0.20 / rms).clamp(0.15, 1.0)
                    } else {
                        1.0
                    }
                });
                Some((Arc::new(pcm), scale, saved_offset))
            }
            Err(err) => {
                log::warn!("unable to load unblur PCM {}: {err}", path.display());
                None
            }
        }
    }

    /// Feeds `librespot` player events so [`UnblurSink`] tracks the active song
    /// and seeks to the exact sample position on track loads and scrubs.
    pub fn handle_player_event(&self, event: &PlayerEvent) {
        let mut playback = lock(&self.librespot_playback);
        match event {
            PlayerEvent::Loading {
                track_id,
                position_ms,
                ..
            } => {
                playback.uri = Some(track_id.to_uri());
                playback.seek_target_ms = *position_ms;
                playback.seek_seq = playback.seek_seq.wrapping_add(1);
            }
            PlayerEvent::Seeked {
                track_id,
                position_ms,
                ..
            } => {
                playback.uri = Some(track_id.to_uri());
                playback.seek_target_ms = *position_ms;
                playback.seek_seq = playback.seek_seq.wrapping_add(1);
            }
            PlayerEvent::TrackChanged { audio_item } => {
                if playback.uri.as_deref() != Some(audio_item.uri.as_str()) {
                    playback.uri = Some(audio_item.uri.clone());
                    playback.seek_target_ms = 0;
                    playback.seek_seq = playback.seek_seq.wrapping_add(1);
                }
            }
            PlayerEvent::Playing {
                track_id,
                position_ms,
                ..
            } => {
                let uri = track_id.to_uri();
                if playback.uri.as_deref() != Some(uri.as_str()) {
                    playback.uri = Some(uri);
                    playback.seek_target_ms = *position_ms;
                    playback.seek_seq = playback.seek_seq.wrapping_add(1);
                }
            }
            PlayerEvent::Stopped { .. } => {
                playback.uri = None;
                playback.seek_target_ms = 0;
                playback.seek_seq = playback.seek_seq.wrapping_add(1);
            }
            _ => {}
        }
    }

    /// Blocking worker that resolves an uncensored track from the community
    /// registries (`FkCensorData` / `FckCensorData`) or a custom direct URL,
    /// decodes to WAV via `ffmpeg`, updates `unblur.json`, and triggers
    /// [`UnblurSink`] to hot-swap immediately.
    pub fn fetch_blocking(&self, request: UnblurRequest) -> UnblurOutcome {
        let outcome = self.run_fetch(&request);
        match outcome {
            Ok((url, label, rejected)) => {
                let mut state = lock(&self.state);
                state.fetching.remove(&request.uri);
                state.cached_uris.insert(request.uri.clone());
                let entry = state.entries.entry(request.uri.clone()).or_default();
                entry.title = request.title.clone();
                entry.artists = request.artists.clone();
                entry.duration_ms = request.duration_ms;
                entry.source_url = Some(url);
                entry.source_label = Some(label.clone());
                // Reset learned alignment whenever the underlying audio file changes.
                entry.offset_frames = None;
                entry.matched_scale = None;
                for bad in rejected {
                    if !entry.rejected_urls.contains(&bad) {
                        entry.rejected_urls.push(bad);
                    }
                }
                state.generation = state.generation.wrapping_add(1);
                let snapshot = state.entries.clone();
                drop(state);
                save_index(&self.index_path, &snapshot);
                UnblurOutcome {
                    uri: request.uri,
                    title: request.title,
                    result: Ok(label),
                }
            }
            Err(error) => {
                let mut state = lock(&self.state);
                state.fetching.remove(&request.uri);
                UnblurOutcome {
                    uri: request.uri,
                    title: request.title,
                    result: Err(error),
                }
            }
        }
    }

    fn run_fetch(&self, request: &UnblurRequest) -> Result<(String, String, Vec<String>), String> {
        fs::create_dir_all(&self.cache_dir)
            .map_err(|err| format!("Could not create unblur cache folder: {err}"))?;

        let (mut rejected, saved_url, saved_label) = {
            let state = lock(&self.state);
            match state.entries.get(&request.uri) {
                Some(entry) => (
                    entry.rejected_urls.clone(),
                    entry.source_url.clone(),
                    entry.source_label.clone(),
                ),
                None => (Vec::new(), None, None),
            }
        };

        let mut newly_rejected = Vec::new();
        if request.skip_previous
            && let Some(prev) = saved_url.as_ref()
            && !rejected.contains(prev)
        {
            rejected.push(prev.clone());
            newly_rejected.push(prev.clone());
        }

        let target_path = audio_path_for(&self.cache_dir, &request.uri);

        // 1. Explicit direct URL (or saved URL when re-fetching a missing cache file).
        if let Some(url) = request
            .custom_url
            .as_deref()
            .map(str::trim)
            .filter(|u| !u.is_empty())
        {
            let label = saved_label
                .filter(|_| saved_url.as_deref() == Some(url))
                .unwrap_or_else(|| compact_url_label(url));
            match download_direct_and_convert(url, &self.cache_dir, &target_path) {
                Ok(()) => return Ok((url.to_string(), label, newly_rejected)),
                Err(err) => {
                    if saved_url.as_deref() != Some(url) {
                        return Err(err);
                    }
                    log::warn!("saved unblur URL failed ({err}), falling back to registry");
                }
            }
        }

        // 2. Community uncensored registries (FkCensorData + FckCensorData).
        let registry_matches = self.lookup_registry(request, &rejected)?;
        if registry_matches.is_empty() {
            return Err("Track not found in FkCensorData / FckCensorData registries.".into());
        }

        let mut last_error = String::from("Download failed.");
        for candidate in registry_matches.into_iter().take(4) {
            match download_direct_and_convert(&candidate.url, &self.cache_dir, &target_path) {
                Ok(()) => {
                    let label = format!("{} · {}", candidate.source, candidate.title);
                    return Ok((candidate.url, label, newly_rejected));
                }
                Err(err) => {
                    log::warn!(
                        "registry download failed for {} ({}): {err}",
                        candidate.title,
                        candidate.url
                    );
                    last_error = err;
                }
            }
        }

        Err(last_error)
    }

    fn lookup_registry(
        &self,
        request: &UnblurRequest,
        rejected: &[String],
    ) -> Result<Vec<RegistryEntry>, String> {
        let now = now_unix_secs();
        let cached = { lock(&self.registry).clone() };
        let needs_refresh = cached.as_ref().is_none_or(|c| {
            c.entries.is_empty() || now.saturating_sub(c.fetched_at_secs) >= REGISTRY_TTL_SECS
        });

        let entries = if needs_refresh {
            match fetch_community_registries() {
                Ok(fresh) if !fresh.is_empty() => {
                    let new_cache = RegistryCache {
                        fetched_at_secs: now,
                        entries: fresh.clone(),
                    };
                    save_registry_cache(&registry_cache_path(&self.cache_dir), &new_cache);
                    *lock(&self.registry) = Some(new_cache);
                    fresh
                }
                Ok(_) => cached.map(|c| c.entries).unwrap_or_default(),
                Err(err) => {
                    if let Some(prev) = cached.filter(|c| !c.entries.is_empty()) {
                        log::warn!("registry refresh failed ({err}), using cached index");
                        prev.entries
                    } else {
                        return Err(format!("Could not load FckCensorData registry: {err}"));
                    }
                }
            }
        } else {
            cached.map(|c| c.entries).unwrap_or_default()
        };

        let mut scored: Vec<(i32, RegistryEntry)> = entries
            .into_iter()
            .filter(|entry| !rejected.contains(&entry.url))
            .filter_map(|entry| {
                let score = score_registry_entry(&entry, request)?;
                Some((score, entry))
            })
            .collect();

        scored.sort_by(|a, b| b.0.cmp(&a.0));
        Ok(scored.into_iter().map(|(_, e)| e).collect())
    }

    fn librespot_snapshot(&self) -> (Option<String>, u32, u64, u64) {
        let playback = lock(&self.librespot_playback);
        let state = lock(&self.state);
        (
            playback.uri.clone(),
            playback.seek_target_ms,
            playback.seek_seq,
            state.generation,
        )
    }

    fn entry_alignment(&self, uri: &str) -> Option<(Option<i64>, Option<f64>)> {
        let state = lock(&self.state);
        let entry = state.entries.get(uri)?;
        if !state.cached_uris.contains(uri) {
            return None;
        }
        Some((entry.offset_frames, entry.matched_scale))
    }

    fn save_alignment(&self, uri: &str, offset_frames: i64, matched_scale: f64) {
        let snapshot = {
            let mut state = lock(&self.state);
            let Some(entry) = state.entries.get_mut(uri) else {
                return;
            };
            entry.offset_frames = Some(offset_frames);
            entry.matched_scale = Some(matched_scale);
            state.entries.clone()
        };
        save_index(&self.index_path, &snapshot);
    }

    fn cached_wav_path(&self, uri: &str) -> Option<PathBuf> {
        let state = lock(&self.state);
        if state.entries.contains_key(uri) && state.cached_uris.contains(uri) {
            Some(audio_path_for(&self.cache_dir, uri))
        } else {
            None
        }
    }
}

struct ActiveWav {
    reader: WavReader,
    scale: f64,
    /// Crossfade progress (`0..CROSSFADE_FRAMES`) when blending Spotify -> WAV.
    fade_in: usize,
}

struct FadingOutWav {
    reader: WavReader,
    scale: f64,
    /// Crossfade progress (`0..CROSSFADE_FRAMES`) when blending WAV -> Spotify.
    fade_out: usize,
}

/// Sink wrapper that replaces decoded Spotify samples with cached unblurred
/// audio when the current track is present in [`UnblurStore`], aligning the
/// waveform via cross-correlation and crossfading smoothly on transitions.
pub struct UnblurSink {
    inner: Box<dyn Sink>,
    store: Arc<UnblurStore>,
    active_uri: Option<String>,
    last_seek_seq: u64,
    last_store_gen: u64,
    frame_cursor: u64,
    active: Option<ActiveWav>,
    fading_out: Option<FadingOutWav>,
    /// True while waiting for ~200 ms of Spotify audio so a freshly cached track
    /// can be aligned to the exact sample before crossfading in.
    pending_align: bool,
    /// Rolling buffer of recent mono Spotify frames ending at `frame_cursor`.
    recent_orig: std::collections::VecDeque<f32>,
}

impl UnblurSink {
    pub fn new(inner: Box<dyn Sink>, store: Arc<UnblurStore>) -> Self {
        Self {
            inner,
            store,
            active_uri: None,
            last_seek_seq: 0,
            last_store_gen: 0,
            frame_cursor: 0,
            active: None,
            fading_out: None,
            pending_align: false,
            recent_orig: std::collections::VecDeque::with_capacity(RECENT_ORIG_FRAMES + 2048),
        }
    }

    fn sync_reader(&mut self) {
        let (uri, seek_target_ms, seek_seq, store_gen) = self.store.librespot_snapshot();
        if seek_seq != self.last_seek_seq {
            self.last_seek_seq = seek_seq;
            self.last_store_gen = store_gen;
            self.active_uri = uri;
            self.frame_cursor = (u64::from(seek_target_ms) * u64::from(SAMPLE_RATE)) / 1000;
            self.recent_orig.clear();
            self.fading_out = None;
            self.reload_reader(false);
        } else if store_gen != self.last_store_gen {
            self.last_store_gen = store_gen;
            self.reload_reader(true);
        }
    }

    fn reload_reader(&mut self, hot_swap: bool) {
        let Some(uri) = self.active_uri.as_deref().map(str::to_string) else {
            self.active = None;
            self.pending_align = false;
            return;
        };
        let Some(path) = self.store.cached_wav_path(&uri) else {
            // Unblur was removed mid-track: smoothly fade back to Spotify audio.
            if hot_swap && let Some(prev) = self.active.take() {
                self.fading_out = Some(FadingOutWav {
                    reader: prev.reader,
                    scale: prev.scale,
                    fade_out: 0,
                });
            } else {
                self.active = None;
            }
            self.pending_align = false;
            return;
        };

        let (saved_offset, saved_scale) = self
            .store
            .entry_alignment(&uri)
            .unwrap_or((None, None));

        if let (Some(offset), Some(scale)) = (saved_offset, saved_scale) {
            self.pending_align = false;
            self.open_aligned(&uri, &path, offset, scale, hot_swap);
            return;
        }

        // Not aligned yet: try correlating immediately if we already have >= 200 ms
        // of Spotify audio; otherwise wait until `recent_orig` fills up.
        if self.try_align_and_open(&uri, &path, true) {
            self.pending_align = false;
        } else {
            self.active = None;
            self.pending_align = true;
        }
    }

    fn open_aligned(&mut self, uri: &str, path: &Path, offset: i64, scale: f64, crossfade: bool) {
        match WavReader::open(path) {
            Ok(mut reader) => {
                let target_frame = (self.frame_cursor as i64).saturating_add(offset).max(0) as u64;
                let _ = reader.seek_frame(target_frame);
                log::info!(
                    "unblur(librespot): substituting {uri} (offset {:+.1} ms, scale {:.3})",
                    offset as f64 * 1000.0 / f64::from(SAMPLE_RATE),
                    scale
                );
                self.active = Some(ActiveWav {
                    reader,
                    scale,
                    fade_in: if crossfade { 0 } else { CROSSFADE_FRAMES },
                });
                self.fading_out = None;
            }
            Err(err) => {
                log::warn!("unable to open unblur cache {}: {err}", path.display());
                self.active = None;
            }
        }
    }

    fn try_align_and_open(&mut self, uri: &str, path: &Path, crossfade: bool) -> bool {
        if self.recent_orig.len() < ALIGN_WINDOW_FRAMES {
            return false;
        }
        let start = self.recent_orig.len() - ALIGN_WINDOW_FRAMES;
        let orig_win: Vec<f32> = self.recent_orig.iter().skip(start).copied().collect();
        let energy: f64 = orig_win.iter().map(|&s| f64::from(s) * f64::from(s)).sum();
        let rms = (energy / orig_win.len() as f64).sqrt();
        if rms < 0.015 {
            // Still in intro silence; wait a bit longer before correlating.
            return false;
        }

        let Ok(mut reader) = WavReader::open(path) else {
            return false;
        };
        let search_start = self
            .frame_cursor
            .saturating_sub((ALIGN_WINDOW_FRAMES + ALIGN_SEARCH_FRAMES) as u64);
        let search_end = self
            .frame_cursor
            .saturating_add(ALIGN_SEARCH_FRAMES as u64);
        let search_frames = search_end.saturating_sub(search_start) as usize;
        if search_frames <= ALIGN_WINDOW_FRAMES {
            return false;
        }
        let _ = reader.seek_frame(search_start);
        let wav_mono = reader.read_mono(search_frames);

        if let Some((best_start_in_buf, best_r, scale)) = align_waveform(&orig_win, &wav_mono) {
            let best_end_frame = search_start + (best_start_in_buf + ALIGN_WINDOW_FRAMES) as u64;
            let offset = best_end_frame as i64 - self.frame_cursor as i64;
            let scale = scale.clamp(0.25, 1.5);
            log::info!(
                "unblur(librespot): aligned {uri} offset={:+.2} ms (r={best_r:.3}, scale={scale:.3})",
                offset as f64 * 1000.0 / f64::from(SAMPLE_RATE)
            );
            self.store.save_alignment(uri, offset, scale);
            let _ = reader.seek_frame(best_end_frame);
            self.active = Some(ActiveWav {
                reader,
                scale,
                fade_in: if crossfade { 0 } else { CROSSFADE_FRAMES },
            });
            self.fading_out = None;
            return true;
        }

        // If we already played > 3 seconds and correlation didn't exceed threshold,
        // fall back cleanly to 0 ms offset + default scale so unblur still engages.
        if self.frame_cursor > u64::from(SAMPLE_RATE) * 3 {
            let _ = reader.seek_frame(self.frame_cursor);
            log::info!("unblur(librespot): fallback align {uri} at 0 ms");
            self.active = Some(ActiveWav {
                reader,
                scale: 1.0,
                fade_in: if crossfade { 0 } else { CROSSFADE_FRAMES },
            });
            self.fading_out = None;
            return true;
        }

        false
    }
}

impl Sink for UnblurSink {
    fn start(&mut self) -> SinkResult<()> {
        self.inner.start()
    }

    fn stop(&mut self) -> SinkResult<()> {
        self.active = None;
        self.fading_out = None;
        self.pending_align = false;
        self.recent_orig.clear();
        self.inner.stop()
    }

    fn write(&mut self, packet: AudioPacket, converter: &mut Converter) -> SinkResult<()> {
        self.sync_reader();
        let packet = match packet {
            AudioPacket::Samples(samples) => {
                let sample_count = samples.len();
                let frames = sample_count / NUM_CHANNELS as usize;

                // Record recent mono Spotify audio BEFORE advancing cursor / swapping.
                for pair in samples.chunks_exact(NUM_CHANNELS as usize) {
                    self.recent_orig.push_back(((pair[0] + pair[1]) * 0.5) as f32);
                }
                while self.recent_orig.len() > RECENT_ORIG_FRAMES {
                    self.recent_orig.pop_front();
                }

                // If waiting to align a freshly cached track, correlate once we have
                // enough audio (right at the end of the current packet).
                self.frame_cursor = self.frame_cursor.saturating_add(frames as u64);

                let out = if let Some(active) = &mut self.active {
                    let mut repl = active.reader.read_samples(sample_count);
                    for s in &mut repl {
                        *s *= active.scale;
                    }
                    if active.fade_in < CROSSFADE_FRAMES {
                        for frame in 0..frames {
                            let idx = frame * NUM_CHANNELS as usize;
                            if active.fade_in < CROSSFADE_FRAMES {
                                let t = active.fade_in as f64 / CROSSFADE_FRAMES as f64;
                                for ch in 0..NUM_CHANNELS as usize {
                                    repl[idx + ch] =
                                        samples[idx + ch] * (1.0 - t) + repl[idx + ch] * t;
                                }
                                active.fade_in += 1;
                            }
                        }
                    }
                    repl
                } else if let Some(fading) = &mut self.fading_out {
                    let mut out = samples;
                    let repl = fading.reader.read_samples(sample_count);
                    for frame in 0..frames {
                        let idx = frame * NUM_CHANNELS as usize;
                        if fading.fade_out < CROSSFADE_FRAMES {
                            let t = fading.fade_out as f64 / CROSSFADE_FRAMES as f64;
                            for ch in 0..NUM_CHANNELS as usize {
                                out[idx + ch] =
                                    repl[idx + ch] * fading.scale * (1.0 - t) + out[idx + ch] * t;
                            }
                            fading.fade_out += 1;
                        }
                    }
                    if fading.fade_out >= CROSSFADE_FRAMES {
                        self.fading_out = None;
                    }
                    out
                } else {
                    samples
                };

                if self.pending_align
                    && let Some(uri) = self.active_uri.clone()
                    && let Some(path) = self.store.cached_wav_path(&uri)
                    && self.try_align_and_open(&uri, &path, true)
                {
                    self.pending_align = false;
                }

                AudioPacket::Samples(out)
            }
            other => other,
        };
        self.inner.write(packet, converter)
    }
}

/// Minimal streaming reader for canonical 44.1 kHz stereo 16-bit PCM WAV files.
struct WavReader {
    file: BufReader<File>,
    data_offset: u64,
    data_len: u64,
    pos_bytes: u64,
}

impl WavReader {
    fn open(path: &Path) -> Result<Self, String> {
        let mut file = File::open(path).map_err(|err| err.to_string())?;
        let mut header = [0u8; 12];
        file.read_exact(&mut header).map_err(|err| err.to_string())?;
        if &header[0..4] != b"RIFF" || &header[8..12] != b"WAVE" {
            return Err("not a RIFF/WAVE file".into());
        }
        let mut offset = 12u64;
        loop {
            let mut chunk_hdr = [0u8; 8];
            if file.read_exact(&mut chunk_hdr).is_err() {
                return Err("WAV file has no data chunk".into());
            }
            let chunk_size = u64::from(u32::from_le_bytes([
                chunk_hdr[4],
                chunk_hdr[5],
                chunk_hdr[6],
                chunk_hdr[7],
            ]));
            offset += 8;
            if &chunk_hdr[0..4] == b"data" {
                let mut reader = BufReader::with_capacity(64 * 1024, file);
                reader
                    .seek(SeekFrom::Start(offset))
                    .map_err(|err| err.to_string())?;
                return Ok(Self {
                    file: reader,
                    data_offset: offset,
                    data_len: chunk_size,
                    pos_bytes: 0,
                });
            }
            // RIFF chunks are padded to an even byte boundary.
            let skip = chunk_size + (chunk_size & 1);
            offset += skip;
            file.seek(SeekFrom::Start(offset))
                .map_err(|err| err.to_string())?;
        }
    }

    fn seek_frame(&mut self, frame: u64) -> Result<(), String> {
        let target = frame
            .saturating_mul(BYTES_PER_FRAME)
            .min(self.data_len - (self.data_len % BYTES_PER_FRAME));
        self.file
            .seek(SeekFrom::Start(self.data_offset + target))
            .map_err(|err| err.to_string())?;
        self.pos_bytes = target;
        Ok(())
    }

    fn read_samples(&mut self, count: usize) -> Vec<f64> {
        let mut out = vec![0.0f64; count];
        let remaining = self.data_len.saturating_sub(self.pos_bytes);
        let want_bytes = (count as u64).saturating_mul(2).min(remaining) as usize;
        if want_bytes < 2 {
            return out;
        }
        let mut raw = vec![0u8; want_bytes];
        let mut read_total = 0usize;
        while read_total < want_bytes {
            match self.file.read(&mut raw[read_total..]) {
                Ok(0) | Err(_) => break,
                Ok(n) => read_total += n,
            }
        }
        self.pos_bytes = self.pos_bytes.saturating_add(read_total as u64);
        for (dst, pair) in out.iter_mut().zip(raw[..read_total].chunks_exact(2)) {
            let sample = i16::from_le_bytes([pair[0], pair[1]]);
            *dst = f64::from(sample) / 32768.0;
        }
        out
    }

    fn read_mono(&mut self, frames: usize) -> Vec<f32> {
        let stereo = self.read_samples(frames * NUM_CHANNELS as usize);
        let mut mono = Vec::with_capacity(frames);
        for pair in stereo.chunks_exact(NUM_CHANNELS as usize) {
            mono.push(((pair[0] + pair[1]) * 0.5) as f32);
        }
        mono
    }
}

/// Aligns a live mono audio slice (`orig_mono`, at 44.1 kHz) against an
/// in-memory 44.1 kHz stereo `i16` WAV buffer around `around_end_frame`.
/// Returns `(aligned_end_frame, correlation, gain)`.
pub(crate) fn align_waveform_i16(
    orig_mono: &[f32],
    wav_stereo: &[i16],
    around_end_frame: usize,
) -> Option<(usize, f64, f64)> {
    let total_frames = wav_stereo.len() / 2;
    let win = orig_mono.len();
    if win < 64 * 16 || total_frames <= win {
        return None;
    }
    let search_start = around_end_frame.saturating_sub(win + ALIGN_SEARCH_FRAMES);
    let search_end = (around_end_frame + ALIGN_SEARCH_FRAMES).min(total_frames);
    if search_end <= search_start + win {
        return None;
    }
    let mut wav_mono = Vec::with_capacity(search_end - search_start);
    for f in search_start..search_end {
        let l = f32::from(wav_stereo[f * 2]) / 32768.0;
        let r = f32::from(wav_stereo[f * 2 + 1]) / 32768.0;
        wav_mono.push((l + r) * 0.5);
    }
    let (best_start, r, gain) = align_waveform(orig_mono, &wav_mono)?;
    Some((search_start + best_start + win, r, gain))
}

/// Finds the exact sample start index inside `wav_mono` that best matches
/// `orig_mono` via two-stage correlation:
/// 1. Mean-subtracted Pearson correlation on 64-frame (~1.45 ms) RMS envelopes
///    (phase-invariant and immune to MP3/Ogg phase shifts or aliasing).
/// 2. Full 44.1 kHz 1-sample waveform refinement within ±128 frames around the
///    envelope peak to lock exact sample phase and least-squares gain.
///
/// Returns `(start_frame, correlation, gain)`.
fn align_waveform(orig_mono: &[f32], wav_mono: &[f32]) -> Option<(usize, f64, f64)> {
    const HOP: usize = 64;
    if wav_mono.len() < orig_mono.len() || orig_mono.len() < HOP * 16 {
        return None;
    }

    let rms_env = |buf: &[f32]| -> Vec<f64> {
        buf.chunks_exact(HOP)
            .map(|c| {
                let sq: f64 = c.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
                (sq / HOP as f64).sqrt()
            })
            .collect()
    };

    let orig_env = rms_env(orig_mono);
    let wav_env = rms_env(wav_mono);
    let n = orig_env.len();
    if wav_env.len() < n {
        return None;
    }

    let orig_mean = orig_env.iter().sum::<f64>() / n as f64;
    let orig_centered: Vec<f64> = orig_env.iter().map(|&v| v - orig_mean).collect();
    let orig_var: f64 = orig_centered.iter().map(|&v| v * v).sum();

    // Stage 1: envelope correlation (finds exact position within ±1.5 ms).
    let max_lag = wav_env.len() - n;
    let mut best_env_lag = 0usize;
    let mut best_env_r = -1.0f64;
    if orig_var > 1e-8 {
        for lag in 0..=max_lag {
            let slice = &wav_env[lag..lag + n];
            let wav_mean = slice.iter().sum::<f64>() / n as f64;
            let mut dot = 0.0f64;
            let mut wav_var = 0.0f64;
            for i in 0..n {
                let b = slice[i] - wav_mean;
                dot += orig_centered[i] * b;
                wav_var += b * b;
            }
            if wav_var > 1e-8 {
                let r = dot / (orig_var * wav_var).sqrt();
                if r > best_env_r {
                    best_env_r = r;
                    best_env_lag = lag;
                }
            }
        }
    }

    // Stage 2: 1-sample waveform refinement around the envelope peak (±128 frames).
    let full_orig_e: f64 = orig_mono.iter().map(|&x| f64::from(x) * f64::from(x)).sum();
    if full_orig_e < 1e-6 {
        return None;
    }

    let center = best_env_lag * HOP;
    let lo = center.saturating_sub(128);
    let hi = (center + 128).min(wav_mono.len() - orig_mono.len());
    let mut best_idx = lo;
    let mut best_r = -1.0f64;
    let mut best_gain = 1.0f64;
    for start in lo..=hi {
        let slice = &wav_mono[start..start + orig_mono.len()];
        let mut dot = 0.0f64;
        let mut wav_e = 0.0f64;
        for i in 0..orig_mono.len() {
            let a = f64::from(orig_mono[i]);
            let b = f64::from(slice[i]);
            dot += a * b;
            wav_e += b * b;
        }
        if wav_e > 1e-6 {
            let r = dot / (full_orig_e * wav_e).sqrt();
            if r > best_r {
                best_r = r;
                best_idx = start;
                best_gain = dot / wav_e;
            }
        }
    }

    if best_r >= 0.55 && best_gain > 0.05 {
        return Some((best_idx, best_r, best_gain));
    }
    // If LAME MP3 rotated phase slightly so raw waveform r < 0.55, fall back to
    // the envelope peak (±1.5 ms) with exact RMS ratio when envelope correlation is strong.
    if best_env_r >= 0.78 {
        let start = center.min(wav_mono.len() - orig_mono.len());
        let wav_e: f64 = wav_mono[start..start + orig_mono.len()]
            .iter()
            .map(|&x| f64::from(x) * f64::from(x))
            .sum();
        if wav_e > 1e-6 {
            let rms_gain = (full_orig_e / wav_e).sqrt();
            return Some((start, best_env_r, rms_gain));
        }
    }
    None
}

// ---------------------------------------------------------------------------
// Community uncensored track registries (FkCensorData + Hazzz895/FckCensorData)
// ---------------------------------------------------------------------------

#[derive(Deserialize)]
struct ListV2Root {
    #[serde(default)]
    sources: Vec<ListV2Source>,
}

#[derive(Deserialize)]
struct ListV2Source {
    #[serde(default, rename = "tracksStorages")]
    tracks_storages: Vec<ListV2Storage>,
}

#[derive(Deserialize)]
struct ListV2Storage {
    #[serde(default, rename = "urlTemplate")]
    url_template: String,
    #[serde(default, rename = "trackIds")]
    track_ids: Vec<serde_json::Value>,
}

#[derive(Deserialize)]
struct HazzzListV1 {
    #[serde(default)]
    tracks: HashMap<String, String>,
}

fn http_client() -> Result<reqwest::blocking::Client, String> {
    crate::http::build_blocking(
        &crate::settings::ProxyConfig::System,
        Duration::from_secs(45),
    )
}

fn fetch_text_with_retry(client: &reqwest::blocking::Client, url: &str) -> Result<String, String> {
    let mut last_err = String::new();
    for attempt in 0..2 {
        match client.get(url).send() {
            Ok(resp) if resp.status().is_success() => {
                return resp
                    .text()
                    .map_err(|err| format!("Could not read response body: {err}"));
            }
            Ok(resp) => {
                last_err = format!("HTTP {} for {url}", resp.status());
            }
            Err(err) => {
                last_err = format!("HTTP request failed: {err}");
            }
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    Err(last_err)
}

fn fetch_community_registries() -> Result<Vec<RegistryEntry>, String> {
    let client = http_client()?;
    let mut entries = Vec::new();
    let mut seen_urls = HashSet::new();

    if let Ok(fcensor) = fetch_fcensor_registry(&client) {
        for entry in fcensor {
            if seen_urls.insert(entry.url.clone()) {
                entries.push(entry);
            }
        }
    }
    if let Ok(hazzz) = fetch_hazzz_registry(&client) {
        for entry in hazzz {
            if seen_urls.insert(entry.url.clone()) {
                entries.push(entry);
            }
        }
    }

    if entries.is_empty() {
        return Err("Community registries returned no entries.".into());
    }
    log::info!(
        "loaded {} uncensored tracks from community registries",
        entries.len()
    );
    Ok(entries)
}

fn parse_list_v2_urls(json_text: &str) -> HashMap<String, (String, Option<u32>)> {
    let mut map = HashMap::new();
    let Ok(root) = serde_json::from_str::<ListV2Root>(json_text) else {
        return map;
    };
    for source in root.sources {
        for storage in source.tracks_storages {
            if storage.url_template.is_empty() {
                continue;
            }
            for item in storage.track_ids {
                let (id, duration_ms) = match item {
                    serde_json::Value::Number(n) => (n.to_string(), None),
                    serde_json::Value::String(s) => (s, None),
                    serde_json::Value::Object(obj) => {
                        let id = match obj.get("id") {
                            Some(serde_json::Value::Number(n)) => n.to_string(),
                            Some(serde_json::Value::String(s)) => s.clone(),
                            _ => continue,
                        };
                        let dur = obj
                            .get("durationMs")
                            .and_then(serde_json::Value::as_u64)
                            .and_then(|v| u32::try_from(v).ok());
                        (id, dur)
                    }
                    _ => continue,
                };
                let url = normalize_https_url(&storage.url_template.replace("%%", &id));
                map.insert(id, (url, duration_ms));
            }
        }
    }
    map
}

fn fetch_fcensor_registry(
    client: &reqwest::blocking::Client,
) -> Result<Vec<RegistryEntry>, String> {
    let list_json = fetch_text_with_retry(client, FKCENSOR_LIST_V2_URL)?;
    let readme = fetch_text_with_retry(client, FKCENSOR_README_URL)?;
    let urls = parse_list_v2_urls(&list_json);
    let mut out = Vec::new();
    for line in readme.lines() {
        let Some((id, title, artists)) = parse_markdown_track_row(line) else {
            continue;
        };
        let Some((url, duration_ms)) = urls.get(&id) else {
            continue;
        };
        out.push(RegistryEntry {
            source: "FkCensorData".into(),
            title,
            artists,
            duration_ms: *duration_ms,
            url: url.clone(),
        });
    }
    Ok(out)
}

fn fetch_hazzz_registry(
    client: &reqwest::blocking::Client,
) -> Result<Vec<RegistryEntry>, String> {
    let mut urls: HashMap<String, (String, Option<u32>)> = HashMap::new();
    if let Ok(v1_text) = fetch_text_with_retry(client, HAZZZ_LIST_URL)
        && let Ok(v1) = serde_json::from_str::<HazzzListV1>(&v1_text)
    {
        for (id, url) in v1.tracks {
            urls.insert(id, (normalize_https_url(&url), None));
        }
    }
    if let Ok(v2_text) = fetch_text_with_retry(client, HAZZZ_LIST_V2_URL) {
        for (id, (url, dur)) in parse_list_v2_urls(&v2_text) {
            urls.entry(id)
                .and_modify(|e| {
                    if e.1.is_none() {
                        e.1 = dur;
                    }
                })
                .or_insert((url, dur));
        }
    }
    let readme = fetch_text_with_retry(client, HAZZZ_README_URL)?;
    let mut out = Vec::new();
    for (id, title, artists) in parse_html_track_rows(&readme) {
        let Some((url, duration_ms)) = urls.get(&id) else {
            continue;
        };
        out.push(RegistryEntry {
            source: "FckCensorData".into(),
            title,
            artists,
            duration_ms: *duration_ms,
            url: url.clone(),
        });
    }
    Ok(out)
}

/// Parses a `fcensor-data/FkCensorData` README row:
/// `| <img> | [Title](https://music.yandex.ru/track/123) | [Art1](...), [Art2](...) |`
fn parse_markdown_track_row(line: &str) -> Option<(String, String, Vec<String>)> {
    let track_marker = "](https://music.yandex.ru/track/";
    let marker_pos = line.find(track_marker)?;
    let before = &line[..marker_pos];
    let title_start = before.rfind('|')?;
    let title_cell = before[title_start + 1..].trim();
    let title_raw = title_cell.strip_prefix('[')?;
    let title = unescape_markdown(title_raw);

    let after_marker = &line[marker_pos + track_marker.len()..];
    let id_end = after_marker.find(')')?;
    let id = after_marker[..id_end].trim().to_string();
    if id.is_empty() {
        return None;
    }

    let rest = &after_marker[id_end + 1..];
    let artist_sep = rest.find('|')?;
    let artist_cell = rest[artist_sep + 1..].trim_end_matches('|').trim();
    let artists = extract_markdown_link_texts(artist_cell);
    if title.is_empty() || artists.is_empty() {
        return None;
    }
    Some((id, title, artists))
}

fn extract_markdown_link_texts(cell: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut rest = cell;
    while let Some(open) = rest.find('[') {
        rest = &rest[open + 1..];
        let Some(mid) = rest.find("](") else {
            break;
        };
        let label = unescape_markdown(&rest[..mid]);
        if !label.is_empty() {
            out.push(label);
        }
        rest = &rest[mid + 2..];
        if let Some(close) = rest.find(')') {
            rest = &rest[close + 1..];
        } else {
            break;
        }
    }
    out
}

/// Parses `Hazzz895/FckCensorData` README HTML `<tr>` rows containing
/// `<a href="https://music.yandex.ru/track/<id>">Title</a>` and artist links.
fn parse_html_track_rows(html: &str) -> Vec<(String, String, Vec<String>)> {
    let mut out = Vec::new();
    let track_prefix = "music.yandex.ru/track/";
    let artist_prefix = "music.yandex.ru/artist/";
    let mut cursor = html;
    while let Some(pos) = cursor.find(track_prefix) {
        let after_id = &cursor[pos + track_prefix.len()..];
        let id_len = after_id
            .bytes()
            .take_while(|b| b.is_ascii_digit())
            .count();
        if id_len == 0 {
            cursor = after_id;
            continue;
        }
        let id = after_id[..id_len].to_string();
        let Some(gt) = after_id[id_len..].find('>') else {
            break;
        };
        let title_rest = &after_id[id_len + gt + 1..];
        let Some(title_end) = title_rest.find("</a>") else {
            break;
        };
        let title = unescape_html(title_rest[..title_end].trim());

        let after_title = &title_rest[title_end + 4..];
        let row_end = after_title.find("</tr>").unwrap_or(after_title.len());
        let row_tail = &after_title[..row_end];
        let mut artists = Vec::new();
        let mut a_cur = row_tail;
        while let Some(a_pos) = a_cur.find(artist_prefix) {
            let after_a = &a_cur[a_pos + artist_prefix.len()..];
            let Some(a_gt) = after_a.find('>') else {
                break;
            };
            let name_rest = &after_a[a_gt + 1..];
            let Some(a_end) = name_rest.find("</a>") else {
                break;
            };
            let artist = unescape_html(name_rest[..a_end].trim());
            if !artist.is_empty() {
                artists.push(artist);
            }
            a_cur = &name_rest[a_end + 4..];
        }
        if !title.is_empty() && !artists.is_empty() {
            out.push((id, title, artists));
        }
        cursor = &after_title[row_end..];
    }
    out
}

fn score_registry_entry(entry: &RegistryEntry, request: &UnblurRequest) -> Option<i32> {
    let req_title = normalize_text(&request.title);
    let ent_title = normalize_text(&entry.title);
    if req_title.is_empty() || ent_title.is_empty() {
        return None;
    }

    let req_base = normalize_text(&strip_paren_suffix(&request.title));
    let ent_base = normalize_text(&strip_paren_suffix(&entry.title));

    let title_score = if req_title == ent_title {
        120
    } else if !req_base.is_empty() && req_base == ent_base {
        100
    } else if wildcard_star_match(&request.title, &entry.title)
        || wildcard_star_match(&entry.title, &request.title)
    {
        90
    } else {
        return None;
    };

    let req_artists = split_artists(&request.artists);
    let ent_artists: Vec<String> = entry
        .artists
        .iter()
        .map(|a| normalize_text(a))
        .filter(|a| !a.is_empty())
        .collect();

    if req_artists.is_empty() || ent_artists.is_empty() {
        return None;
    }

    let mut matched_artists = 0i32;
    for ra in &req_artists {
        if ent_artists
            .iter()
            .any(|ea| ea == ra || (ra.chars().count() >= 3 && (ea.contains(ra) || ra.contains(ea))))
        {
            matched_artists += 1;
        }
    }
    if matched_artists == 0 {
        return None;
    }

    let mut score = title_score + matched_artists * 40;
    if matched_artists as usize == req_artists.len() && req_artists.len() == ent_artists.len() {
        score += 25;
    }

    if request.duration_ms > 0
        && let Some(ent_dur) = entry.duration_ms
        && ent_dur > 0
    {
        let diff_secs =
            (f64::from(request.duration_ms) - f64::from(ent_dur)).abs() / 1000.0;
        if diff_secs > 45.0 {
            return None;
        }
        if diff_secs <= 3.0 {
            score += 30;
        } else if diff_secs <= 10.0 {
            score += 15;
        }
    }

    Some(score)
}

fn normalize_text(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut prev_space = true;
    for ch in input.to_lowercase().chars() {
        let ch = if ch == 'ё' { 'е' } else { ch };
        if ch.is_alphanumeric() {
            out.push(ch);
            prev_space = false;
        } else if !prev_space {
            out.push(' ');
            prev_space = true;
        }
    }
    out.trim().to_string()
}

fn strip_paren_suffix(title: &str) -> String {
    let mut out = title.to_string();
    for (open, close) in [('(', ')'), ('[', ']')] {
        while let Some(start) = out.rfind(open) {
            if let Some(end) = out[start..].find(close) {
                let inside = out[start + 1..start + end].to_lowercase();
                if inside.contains("feat")
                    || inside.contains("ft.")
                    || inside.contains("prod")
                    || inside.contains("explicit")
                    || inside.contains("clean")
                    || inside.contains("bonus")
                {
                    out.replace_range(start..=start + end, "");
                    continue;
                }
            }
            break;
        }
    }
    out
}

/// Matches censored titles containing `*` (e.g. `С*кси Брюнетка` vs `Секси Брюнетка`).
fn wildcard_star_match(pattern: &str, candidate: &str) -> bool {
    if !pattern.contains('*') {
        return false;
    }
    let pat_parts: Vec<String> = pattern
        .split('*')
        .map(normalize_text)
        .filter(|s| !s.is_empty())
        .collect();
    if pat_parts.is_empty() {
        return false;
    }
    let cand = normalize_text(candidate);
    let mut rest = cand.as_str();
    for part in &pat_parts {
        let Some(idx) = rest.find(part.as_str()) else {
            return false;
        };
        rest = &rest[idx + part.len()..];
    }
    let covered: usize = pat_parts.iter().map(String::len).sum();
    covered * 2 >= cand.len()
}

fn split_artists(artists: &str) -> Vec<String> {
    artists
        .split([',', ';', '&'])
        .map(normalize_text)
        .filter(|s| !s.is_empty())
        .collect()
}

fn unescape_markdown(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\'
            && let Some(&next) = chars.peek()
            && matches!(
                next,
                '\\' | '*' | '_' | '[' | ']' | '(' | ')' | '|' | '~' | '`'
            )
        {
            out.push(next);
            chars.next();
            continue;
        }
        out.push(ch);
    }
    out.trim().to_string()
}

fn unescape_html(input: &str) -> String {
    input
        .replace("&amp;", "&")
        .replace("&quot;", "\"")
        .replace("&#39;", "'")
        .replace("&apos;", "'")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
}

fn normalize_https_url(url: &str) -> String {
    let trimmed = url.trim();
    if trimmed.starts_with("http://") || trimmed.starts_with("https://") {
        trimmed.to_string()
    } else {
        format!("https://{trimmed}")
    }
}

fn download_direct_and_convert(
    url: &str,
    cache_dir: &Path,
    target_wav: &Path,
) -> Result<(), String> {
    let seq = TEMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let tmp_in = cache_dir.join(format!("tmp-{pid}-{seq}.bin"));
    let tmp_wav = cache_dir.join(format!("tmp-{pid}-{seq}.wav"));

    let client = http_client()?;
    let mut last_err = String::new();
    let mut downloaded = false;
    for attempt in 0..2 {
        match client.get(url).send() {
            Ok(mut resp) if resp.status().is_success() => {
                let mut file = File::create(&tmp_in)
                    .map_err(|err| format!("Could not create temp file: {err}"))?;
                match std::io::copy(&mut resp, &mut file) {
                    Ok(_) => {
                        let _ = file.flush();
                        downloaded = true;
                        break;
                    }
                    Err(err) => {
                        last_err = format!("Could not save downloaded audio: {err}");
                    }
                }
            }
            Ok(resp) => {
                last_err = format!("Download failed: HTTP {}", resp.status());
            }
            Err(err) => {
                last_err = format!("Download failed: {err}");
            }
        }
        if attempt == 0 {
            std::thread::sleep(Duration::from_millis(300));
        }
    }
    if !downloaded {
        let _ = fs::remove_file(&tmp_in);
        return Err(last_err);
    }

    let convert = run_ffmpeg(&tmp_in, &tmp_wav);
    let _ = fs::remove_file(&tmp_in);

    if let Err(err) = convert {
        let _ = fs::remove_file(&tmp_wav);
        return Err(err);
    }

    if let Err(err) = WavReader::open(&tmp_wav) {
        let _ = fs::remove_file(&tmp_wav);
        return Err(format!("Decoded audio is invalid: {err}"));
    }

    fs::rename(&tmp_wav, target_wav).map_err(|err| {
        let _ = fs::remove_file(&tmp_wav);
        format!("Could not save unblurred audio to cache: {err}")
    })?;

    Ok(())
}

fn run_ffmpeg(input: &Path, output: &Path) -> Result<(), String> {
    let mut cmd = Command::new("ffmpeg");
    cmd.args(["-y", "-v", "error", "-i"])
        .arg(input)
        .args(["-vn", "-ac", "2", "-ar", "44100", "-f", "wav", "-acodec", "pcm_s16le"])
        .arg(output);

    let out = cmd.output().map_err(|err| {
        if err.kind() == std::io::ErrorKind::NotFound {
            "ffmpeg is not installed or not in PATH.".into()
        } else {
            format!("Failed to run ffmpeg: {err}")
        }
    })?;

    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        let detail = stderr.lines().last().unwrap_or("conversion failed").trim();
        return Err(format!("ffmpeg failed: {detail}"));
    }
    Ok(())
}

fn compact_url_label(url: &str) -> String {
    let trimmed = url
        .trim_start_matches("https://")
        .trim_start_matches("http://")
        .trim_start_matches("www.");
    if trimmed.chars().count() > 48 {
        let short: String = trimmed.chars().take(47).collect();
        format!("{short}…")
    } else {
        trimmed.to_string()
    }
}

fn audio_path_for(cache_dir: &Path, uri: &str) -> PathBuf {
    let id = uri
        .strip_prefix("spotify:track:")
        .unwrap_or(uri)
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect::<String>();
    cache_dir.join(format!("{id}.wav"))
}

fn disabled_path_for(index_path: &Path) -> PathBuf {
    index_path.with_file_name("unblur_disabled.json")
}

fn current_position_ms(playback: &PlaybackState, now: Instant) -> u32 {
    if !playback.playing {
        return playback.seek_target_ms;
    }
    let elapsed_ms = playback
        .updated_at
        .map(|at| now.saturating_duration_since(at).as_millis() as u64)
        .unwrap_or(0);
    (u64::from(playback.seek_target_ms).saturating_add(elapsed_ms)).min(u32::MAX as u64) as u32
}

fn read_wav_pcm(path: &Path) -> Result<(Vec<i16>, f64), String> {
    let mut reader = WavReader::open(path)?;
    let total_bytes = (reader.data_len - (reader.data_len % 2)) as usize;
    let mut raw = vec![0u8; total_bytes];
    reader
        .file
        .read_exact(&mut raw)
        .map_err(|err| err.to_string())?;
    let mut pcm = Vec::with_capacity(total_bytes / 2);
    let mut sq_sum = 0.0f64;
    for pair in raw.chunks_exact(2) {
        let s = i16::from_le_bytes([pair[0], pair[1]]);
        pcm.push(s);
        let f = f64::from(s) / 32768.0;
        sq_sum += f * f;
    }
    let rms = if pcm.is_empty() {
        0.2
    } else {
        (sq_sum / pcm.len() as f64).sqrt()
    };
    Ok((pcm, rms))
}

fn save_disabled(path: &Path, disabled: &HashSet<String>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    let Ok(text) = serde_json::to_string_pretty(disabled) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

fn registry_cache_path(cache_dir: &Path) -> PathBuf {
    cache_dir.join("registry.json")
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn save_index(path: &Path, entries: &HashMap<String, Entry>) {
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(err) = fs::create_dir_all(parent) {
        log::warn!("could not create unblur state folder: {err}");
        return;
    }
    let Ok(text) = serde_json::to_string_pretty(entries) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if let Err(err) = fs::write(&tmp, text) {
        log::warn!("could not write {}: {err}", tmp.display());
        return;
    }
    if let Err(err) = fs::rename(&tmp, path) {
        log::warn!("could not replace {}: {err}", path.display());
        let _ = fs::remove_file(&tmp);
    }
}

fn save_registry_cache(path: &Path, cache: &RegistryCache) {
    let Some(parent) = path.parent() else {
        return;
    };
    if let Err(err) = fs::create_dir_all(parent) {
        log::warn!("could not create unblur cache folder: {err}");
        return;
    }
    let Ok(text) = serde_json::to_string(cache) else {
        return;
    };
    let tmp = path.with_extension("json.tmp");
    if fs::write(&tmp, text).is_ok() {
        let _ = fs::rename(&tmp, path);
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|poison| poison.into_inner())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_markdown_and_html_registry_rows_and_matches_russian_tracks() {
        let md = r#"| <img width="64" src="x"> | [С\*кси Брюнетка](https://music.yandex.ru/track/137804024) | [!nnoluvv](https://music.yandex.ru/artist/23210208) |"#;
        let (id, title, artists) = parse_markdown_track_row(md).unwrap();
        assert_eq!(id, "137804024");
        assert_eq!(title, "С*кси Брюнетка");
        assert_eq!(artists, vec!["!nnoluvv"]);

        let html = r#"
            <tr>
                <td><img src="x"></td>
                <td><a href="https://music.yandex.ru/track/83215345">Холодное оружие</a></td>
                <td><a href="https://music.yandex.ru/artist/9863288">Sqwore</a>, <a href="https://music.yandex.ru/artist/468597">rizza</a></td>
            </tr>
        "#;
        let rows = parse_html_track_rows(html);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, "83215345");
        assert_eq!(rows[0].1, "Холодное оружие");
        assert_eq!(rows[0].2, vec!["Sqwore", "rizza"]);

        let entry = RegistryEntry {
            source: "FckCensorData".into(),
            title: rows[0].1.clone(),
            artists: rows[0].2.clone(),
            duration_ms: Some(134_100),
            url: "https://raw.githubusercontent.com/Hazzz895/FckCensorData/refs/heads/main/tracks/83215345".into(),
        };
        let req = UnblurRequest {
            uri: "spotify:track:test".into(),
            title: "Холодное оружие".into(),
            artists: "Sqwore, rizza".into(),
            duration_ms: 134_000,
            custom_url: None,
            skip_previous: false,
        };
        assert!(score_registry_entry(&entry, &req).is_some());
    }

    #[test]
    fn aligns_shifted_and_scaled_waveform_to_exact_sample() {
        let total = 44_100;
        let mut seed = 0x1234_5678u64;
        let wav: Vec<f32> = (0..total)
            .map(|i| {
                // Realistic non-periodic musical burst envelope + broadband content.
                seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
                let noise = ((seed >> 33) as f32 / (u32::MAX as f32) - 0.5) * 0.4;
                let t = i as f32 / 44_100.0;
                let env = 0.2 + 0.8 * ((t * 5.3 * std::f32::consts::TAU).sin().max(0.0)).powi(2);
                let tone = (t * (180.0 + 90.0 * t) * std::f32::consts::TAU).sin() * 0.6;
                (tone + noise) * env
            })
            .collect();
        let true_start = 15_432;
        let true_scale = 0.62f32;
        let orig: Vec<f32> = wav[true_start..true_start + 8_820]
            .iter()
            .map(|&s| s * true_scale)
            .collect();
        let (found_start, r, gain) = align_waveform(&orig, &wav).expect("alignment found");
        assert!(
            found_start.abs_diff(true_start) <= 1,
            "expected {true_start}, got {found_start}"
        );
        assert!(r > 0.99, "correlation too low: {r}");
        assert!(
            (gain - f64::from(true_scale)).abs() < 0.01,
            "expected gain {true_scale}, got {gain}"
        );
    }
}
