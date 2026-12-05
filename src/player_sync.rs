//! Sincronización del estado del reproductor con el servidor MPD.
//!
//! - `process_status_update`: procesa cada poll de status (1 s normal, 5 s en
//!   streaming) → actualiza metadata, botones (con check optimista), progress
//!   sync, portada y watchdog auto-play
//! - `interpolate_progress`: entre polls, interpola la posición local para que
//!   la barra de progreso avance suavemente (~60fps)
//! - `check_inactivity_watchdog`: vuelve al Selector si el Player lleva 30s
//!   parado sin interacción del usuario

use std::time::Instant;

use crate::api;
use crate::app::state::AppState;
use crate::ScreenState;

/// Guarda la parte "de estado" de un poll sin tocar la UI.
pub fn store_status(status: &api::PlayerStatus, state: &AppState) {
    let audio_type = status
        .audio_type()
        .map(|kind| kind.trim().to_ascii_lowercase());
    {
        let mut current = state.playback.audio_type.borrow_mut();
        if *current != audio_type {
            log::info!(
                "Audio: salida -> {}",
                audio_type.as_deref().unwrap_or("desconocida")
            );
            *current = audio_type;
        }
    }

    *state.playback.last_status.borrow_mut() = Some(status.clone());
    *state.playback.playback_state.borrow_mut() =
        status.state.clone().unwrap_or_else(|| "stop".into());
}

/// Procesa una actualización de estado del reproductor desde el hilo de polling.
/// También carga la portada de la canción actual si es nueva.
pub fn process_status_update(status: &api::PlayerStatus, state: &AppState, ui: &crate::AppWindow) {
    // El watchdog necesita el estado anterior antes de guardar el nuevo.
    let old_state = state.playback.playback_state.borrow().clone();
    let old_cover = state
        .playback
        .last_status
        .borrow()
        .as_ref()
        .and_then(|status| status.cover_thumb.as_ref().or(status.cover.as_ref()))
        .cloned();
    store_status(status, state);

    // Update Metadata
    ui.set_current_track_title(
        status
            .title
            .clone()
            .unwrap_or_else(|| "---".into())
            .into(),
    );
    ui.set_current_track_artist(
        status
            .artist
            .as_ref()
            .or(status.artist_name.as_ref())
            .or(status.album_artist.as_ref())
            .cloned()
            .unwrap_or_else(|| "---".into())
            .into(),
    );
    ui.set_current_track_album(
        status
            .album
            .clone()
            .unwrap_or_else(|| "---".into())
            .into(),
    );

    // Update Buttons (Optimistic Check)
    let is_playing_now = status.state.as_deref() == Some("play");
    ui.set_is_playing(is_playing_now);

    if state.playback.opt_lock.borrow().elapsed().as_secs_f32() > 2.0 {
        let sh = status.shuffle.unwrap_or(false);
        let rep = status.repeat.unwrap_or(false);
        *state.playback.opt_shuffle.borrow_mut() = sh;
        *state.playback.opt_repeat.borrow_mut() = rep;
        ui.set_shuffle_on(sh);
        ui.set_repeat_on(rep);
    }

    // Update Progress Sync
    let pos = status.position.unwrap_or(0.0);
    let dur = status.duration.unwrap_or(0.0).max(1.0); // Evitar división por cero
    
    // Si ha cambiado la canción, reseteamos progreso visual inmediatamente
    let new_track_id = status.track_id.clone();
    let new_cover = status
        .cover_thumb
        .as_ref()
        .or(status.cover.as_ref())
        .cloned();
    let track_changed = {
        let mut last_id = state.playback.last_track_id.borrow_mut();
        if new_track_id != *last_id {
            *last_id = new_track_id;
            true
        } else {
            false
        }
    };

    if track_changed {
        log::info!("Sync: New track detected, resetting progress bar and loading cover");
        ui.set_progress_pos(0.0);
        ui.set_time_label("0:00".into());
    }

    // Cargar la portada si cambió la pista o la propia ruta (el backend puede
    // rellenar cover/cover_thumb después del primer status de la canción).
    if let Some(path) = new_cover {
        if track_changed
            || old_cover.as_deref() != Some(path.as_str())
            || ui.get_player_cover().size().width == 0
        {
            apply_cover(&path, state, ui);
        }
    }

    *state.playback.last_sync_pos.borrow_mut() = pos;
    *state.playback.last_sync_dur.borrow_mut() = dur;
    *state.playback.last_sync_time.borrow_mut() = Instant::now();

    // Actualización inmediata si no estamos interpolando (o si acabamos de recibir el status)
    ui.set_progress_pos((pos / dur).clamp(0.0, 1.0));
    let mins = (pos as i32) / 60;
    let secs = (pos as i32) % 60;
    ui.set_time_label(slint::format!("{}:{:02}", mins, secs));

    // Watchdog: Automático a Player si empieza la música
    let new_status_state = status.state.clone().unwrap_or_else(|| "stop".into());

    if new_status_state == "play" && old_state != "play" {
        if ui.get_current_screen() == ScreenState::Selector {
            log::info!("Watchdog: Música detectada, saltando a Player");
            ui.set_current_screen(ScreenState::Player);
        }
    }

    if new_status_state != "play" && old_state == "play" {
        *state.playback.last_stop_time.borrow_mut() = Some(Instant::now());
    } else if new_status_state == "play" {
        *state.playback.last_stop_time.borrow_mut() = None;
    }

    *state.playback.playback_state.borrow_mut() = new_status_state;
}

/// Aplica una portada ya cacheada o la encola para cargarla, respetando que
/// el fondo fullscreen no se cambie a mitad de un gesto.
fn apply_cover(path: &str, state: &AppState, ui: &crate::AppWindow) {
    let moving = state
        .interaction
        .swiper
        .try_borrow()
        .map(|swiper| swiper.is_moving)
        .unwrap_or(false)
        || state
            .interaction
            .touch
            .try_borrow()
            .map(|touch| touch.active)
            .unwrap_or(false);

    if let Ok(mut img_s) = state.library.image_state.try_borrow_mut() {
        if let Some(cached) = img_s.cache.get(path).cloned() {
            ui.set_player_cover(cached.clone());
            if !moving {
                ui.set_bg_cover(cached);
            }
        } else if !img_s.loading.contains(path) {
            img_s.loading.insert(path.to_string());
            state.library.loader.enqueue_front(path.to_string());
        }
    }
}

/// Portadas candidatas para la pista actual. Primero la del último status
/// (streaming puede no estar en la biblioteca local) y después la del índice
/// `track_id -> portada` de la librería.
pub fn cover_candidates(state: &AppState) -> Vec<String> {
    let mut covers = Vec::new();

    if let Some(path) = state
        .playback
        .last_status
        .borrow()
        .as_ref()
        .and_then(|status| status.cover_thumb.as_ref().or(status.cover.as_ref()))
    {
        covers.push(path.clone());
    }

    if let Some(path) = state
        .playback
        .last_track_id
        .borrow()
        .as_ref()
        .and_then(|track_id| {
            state
                .library
                .track_cover_by_id
                .borrow()
                .get(track_id)
                .cloned()
        })
    {
        if !covers.contains(&path) {
            covers.push(path);
        }
    }

    covers
}

/// Reaplica la portada actual desde la caché (p. ej. al despertar de standby).
/// Si aún no está cargada, la encola y devuelve `false`.
pub fn refresh_cover_from_cache(state: &AppState, ui: &crate::AppWindow) -> bool {
    let covers = cover_candidates(state);
    let Some(preferred) = covers.first().cloned() else {
        return false;
    };

    let cached = state
        .library
        .image_state
        .try_borrow()
        .ok()
        .and_then(|img_s| {
            covers
                .iter()
                .find_map(|path| img_s.cache.get(path).cloned())
        });
    let Some(cover) = cached else {
        if let Ok(mut img_s) = state.library.image_state.try_borrow_mut() {
            if !img_s.loading.contains(&preferred) {
                img_s.loading.insert(preferred.clone());
                state.library.loader.enqueue_front(preferred);
            }
        }
        return false;
    };

    ui.set_player_cover(cover.clone());
    let moving = state
        .interaction
        .swiper
        .try_borrow()
        .map(|s| s.is_moving)
        .unwrap_or(false)
        || state
            .interaction
            .touch
            .try_borrow()
            .map(|t| t.active)
            .unwrap_or(false);
    if !moving {
        ui.set_bg_cover(cover);
    }
    true
}

/// Comprueba la inactividad y vuelve al selector si corresponde (30s timeout).
pub fn check_inactivity_watchdog(state: &AppState, ui: &crate::AppWindow) {
    let now = Instant::now();
    let inactive_duration = now.duration_since(*state.interaction.last_interaction.borrow());
    let ps = state.playback.playback_state.borrow().clone();
    let current_screen = ui.get_current_screen();

    if ps == "play" && current_screen != ScreenState::Player {
        if inactive_duration.as_secs() > 30 {
            log::info!("Watchdog: 30s de inactividad mientras suena la música, volviendo al Player");
            // Restaurar fondo con la portada de la canción actual desde caché
            if let Some(track_id) = state.playback.last_track_id.borrow().as_ref() {
                if let Some(cover_path) = state.library.track_cover_by_id.borrow().get(track_id) {
                    if let Ok(img_s) = state.library.image_state.try_borrow() {
                        if let Some(cover) = img_s.cache.get(cover_path) {
                            ui.set_bg_cover(cover.clone());
                        }
                    }
                }
            }
            ui.set_current_screen(ScreenState::Player);
        }
    } else if current_screen == ScreenState::Player {
        if ps == "stop" {
            // 2. Si está en el Player en STOP, a los 30s vuelve al swiper
            if inactive_duration.as_secs() > 30 {
                log::info!("Watchdog: 30s de inactividad en STOP, volviendo al Selector");
                ui.set_current_screen(ScreenState::Selector);
            }
        } else if ps == "pause" {
            // 3. Si está en PAUSE (en el Player), a los 10 minutos (600s) pasa a STOP
            if inactive_duration.as_secs() > 600 {
                log::info!("Watchdog: 10 mins de inactividad en PAUSE, enviando comando STOP");
                let api = state.api_url.clone();
                std::thread::spawn(move || {
                    let _ = crate::api::send_player_command_get(&api, "stop");
                });
                
                // Actualizamos localmente para no repetir el comando y reiniciar el reloj de inactividad
                // Así tendrá otros 30s en STOP antes de volver al swiper.
                *state.playback.playback_state.borrow_mut() = "stop".to_string();
                *state.interaction.last_interaction.borrow_mut() = Instant::now();
            }
        }
    }
}

/// Interpola la posición de reproducción entre updates del servidor.
pub fn interpolate_progress(state: &AppState, ui: &crate::AppWindow) {
    if *state.playback.playback_state.borrow() == "play" {
        let elapsed = state.playback.last_sync_time.borrow().elapsed().as_secs_f32();
        let current_pos = *state.playback.last_sync_pos.borrow() + elapsed;
        let dur = *state.playback.last_sync_dur.borrow();
        ui.set_progress_pos(if dur > 0.0 {
            (current_pos / dur).clamp(0.0, 1.0)
        } else {
            0.0
        });
        let mins = (current_pos as i32) / 60;
        let secs = (current_pos as i32) % 60;
        ui.set_time_label(slint::format!("{}:{:02}", mins, secs));
    }
}
