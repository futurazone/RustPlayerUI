//! Cliente HTTP para la API del servidor MPD (blocking, se usa desde threads).
//!
//! Endpoints: /list (biblioteca), /playlists, /status (polling), /play,
//! /queue, /pause, /shuffle, /repeat, /seek/fwd, /seek/back.

use std::time::Duration;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Deserialize, Default)]
pub struct Track {
    pub track_id: String,
    pub title: String,
    #[serde(alias = "artist_name")]
    pub artist: Option<String>,
    pub duration: Option<f32>,
    pub track_number: Option<i32>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct Album {
    pub title: String,
    pub album_artist: Option<String>,
    pub cover: Option<String>,
    pub cover_thumb: Option<String>,
    pub tracks: Option<Vec<Track>>,
}

pub fn play_track(api_url: &str, track_id: &str) -> Result<(), Box<dyn std::error::Error>> {
    log::info!("API: Playing track {} at {}", track_id, api_url);
    let _ = reqwest::blocking::get(format!("{}/play/?track_id={}", api_url, track_id))?;
    Ok(())
}

#[derive(Debug, Clone, Deserialize)]
pub struct Playlist {
    pub id: Option<String>,
    pub name: String,
    pub track_count: i32,
    pub cover: Option<String>,
    pub covers: Option<Vec<String>>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct LibraryResponse {
    pub albums: Vec<Album>,
}

#[derive(Debug, Clone, Copy, PartialEq, Deserialize)]
pub enum BrowserMode {
    Albums,
    Playlists,
}

pub fn fetch_real_albums(api_url: &str) -> Result<Vec<Album>, Box<dyn std::error::Error>> {
    log::info!("API: Fetching REAL albums from {}/list", api_url);
    let resp = reqwest::blocking::get(format!("{}/list", api_url))?;
    let lib: LibraryResponse = resp.json()?;
    log::info!("API: Loaded {} albums", lib.albums.len());
    Ok(lib.albums)
}

pub fn fetch_real_playlists(api_url: &str) -> Result<Vec<Playlist>, Box<dyn std::error::Error>> {
    log::info!("API: Fetching REAL playlists from {}/playlists", api_url);
    let resp = reqwest::blocking::get(format!("{}/playlists", api_url))?;
    let playlists: Vec<Playlist> = resp.json()?;
    log::info!("API: Loaded {} playlists", playlists.len());
    Ok(playlists)
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AudioStatus {
    #[serde(rename = "type")]
    pub kind: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct PlayerStatus {
    pub title: Option<String>,
    pub artist: Option<String>,
    pub artist_name: Option<String>,
    pub album_artist: Option<String>,
    pub album: Option<String>,
    pub paused: Option<bool>,
    pub position: Option<f32>,
    pub duration: Option<f32>,
    pub shuffle: Option<bool>,
    pub repeat: Option<bool>,
    pub state: Option<String>, // "play", "pause", "stop"
    pub track_id: Option<String>,
    pub cover: Option<String>,
    pub cover_thumb: Option<String>,
    /// Salida de audio actual: `status.audio.type` ("streaming", "usb", "bluetooth"...).
    pub audio: Option<AudioStatus>,
}

impl PlayerStatus {
    pub fn audio_type(&self) -> Option<&str> {
        self.audio.as_ref().and_then(|audio| audio.kind.as_deref())
    }

    pub fn is_streaming_audio(&self) -> bool {
        self.audio_type()
            .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("streaming"))
    }
}

/// Salida de audio tal y como la devuelve `/audio/status`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct AudioSink {
    pub name: Option<String>,
    pub description: Option<String>,
    #[serde(rename = "type")]
    pub kind: Option<String>,
    pub state: Option<String>,
    #[serde(default)]
    pub is_default: bool,
}

impl AudioSink {
    pub fn name(&self) -> &str {
        self.name.as_deref().unwrap_or("")
    }

    pub fn kind(&self) -> &str {
        self.kind.as_deref().unwrap_or("")
    }

    fn search_text(&self) -> String {
        format!(
            "{} {}",
            self.name().to_ascii_lowercase(),
            self.description
                .as_deref()
                .unwrap_or("")
                .to_ascii_lowercase()
        )
    }

    pub fn matches(&self, needle: &str) -> bool {
        self.search_text().contains(needle)
    }

    /// El sink virtual que usa el móvil para "Este dispositivo".
    pub fn is_streaming(&self) -> bool {
        self.name().eq_ignore_ascii_case("streaming")
            || self.kind().eq_ignore_ascii_case("streaming")
            || self.matches("streaming")
    }

    pub fn is_running(&self) -> bool {
        self.state
            .as_deref()
            .is_some_and(|state| state.eq_ignore_ascii_case("running"))
    }
}

#[derive(Debug, Clone, Deserialize, Default)]
pub struct AudioOutputs {
    #[serde(default)]
    pub sinks: Vec<AudioSink>,
    pub current: Option<AudioSink>,
}

/// Lista las salidas disponibles y la activa. Se usa al despertar del modo
/// espera para cambiar de "streaming" a una salida física si es posible.
pub fn fetch_audio_outputs(api_url: &str) -> Result<AudioOutputs, Box<dyn std::error::Error>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(3))
        .build()?;
    let resp = client
        .get(format!("{}/audio/status", api_url))
        .send()?
        .error_for_status()?;
    Ok(resp.json()?)
}

#[derive(Serialize)]
struct AudioSelectRequest<'a> {
    name: &'a str,
}

/// Cambia la salida de audio activa en el backend.
pub fn select_audio_output(api_url: &str, name: &str) -> Result<(), Box<dyn std::error::Error>> {
    let client = reqwest::blocking::Client::builder()
        .timeout(Duration::from_secs(5))
        .build()?;
    let _response = client
        .post(format!("{}/audio/select", api_url))
        .json(&AudioSelectRequest { name })
        .send()?
        .error_for_status()?;
    Ok(())
}

pub fn get_real_status(api_url: &str) -> Result<PlayerStatus, Box<dyn std::error::Error>> {
    let resp = reqwest::blocking::get(format!("{}/status", api_url))?;
    let text = resp.text()?; 
    let status: PlayerStatus = serde_json::from_str(&text)?;
    Ok(status)
}

pub fn send_player_command_get(api_url: &str, command: &str) -> Result<(), Box<dyn std::error::Error>> {
    log::info!("API: Sending GET command {} to {}", command, api_url);
    let _ = reqwest::blocking::get(format!("{}/{}", api_url, command))?;
    Ok(())
}

pub fn send_player_command_post(api_url: &str, command: &str) -> Result<(), Box<dyn std::error::Error>> {
    log::info!("API: Sending POST command {} to {}", command, api_url);
    let client = reqwest::blocking::Client::new();
    let _ = client.post(format!("{}/{}", api_url, command)).send()?;
    Ok(())
}

#[derive(Serialize)]
struct QueueRequest<'a> {
    tracks: &'a Vec<String>,
}

pub fn fetch_playlist_tracks(api_url: &str, playlist_id: &str) -> Result<Vec<String>, Box<dyn std::error::Error>> {
    log::info!("API: Fetching tracks for playlist {} from {}/playlists/{}", playlist_id, api_url, playlist_id);
    let resp = reqwest::blocking::get(format!("{}/playlists/{}", api_url, playlist_id))?;
    
    // Usamos una estructura local para deserializar solo lo necesario
    #[derive(Deserialize)]
    struct LocalTrack {
        track_id: String,
    }
    #[derive(Deserialize)]
    struct LocalPlaylistDetail {
        tracks: Vec<LocalTrack>,
    }
    
    let detail: LocalPlaylistDetail = resp.json()?;
    let ids = detail.tracks.into_iter().map(|t| t.track_id).collect();
    Ok(ids)
}

pub fn send_queue(api_url: &str, track_ids: Vec<String>) -> Result<(), Box<dyn std::error::Error>> {
    log::info!(
        "API: Sending queue with {} tracks to {}",
        track_ids.len(),
        api_url
    );
    let client = reqwest::blocking::Client::new();
    let payload = QueueRequest { tracks: &track_ids };
    let _ = client
        .post(format!("{}/queue", api_url))
        .json(&payload)
        .send()?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_streaming_audio_status() {
        let json = r#"{
            "track_id": "abc",
            "state": "play",
            "audio": { "name": "streaming", "type": "streaming" }
        }"#;
        let status: PlayerStatus = serde_json::from_str(json).unwrap();
        assert_eq!(status.audio_type(), Some("streaming"));
        assert!(status.is_streaming_audio());
    }

    #[test]
    fn parses_audio_output_list() {
        let json = r#"{
            "sinks": [
                {
                    "id": "0",
                    "state": "SUSPENDED",
                    "name": "alsa_output.platform-hdmi",
                    "description": "Built-in Audio Digital Stereo (HDMI)",
                    "is_default": false,
                    "type": "internal"
                },
                {
                    "id": "1",
                    "state": "RUNNING",
                    "name": "streaming",
                    "description": "Streaming",
                    "is_default": true,
                    "type": "streaming"
                }
            ],
            "current": {
                "id": "1",
                "state": "RUNNING",
                "name": "streaming",
                "description": "Streaming",
                "is_default": true,
                "type": "streaming"
            }
        }"#;
        let outputs: AudioOutputs = serde_json::from_str(json).unwrap();
        assert_eq!(outputs.sinks.len(), 2);
        assert_eq!(outputs.current.as_ref().unwrap().name(), "streaming");
        assert!(outputs.current.as_ref().unwrap().is_streaming());
        assert!(outputs.sinks.iter().any(|sink| sink.is_default));
    }
}
