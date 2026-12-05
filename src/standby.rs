//! Modo de bajo consumo para salida de audio "streaming".
//!
//! Cuando el backend informa `status.audio.type == "streaming"`:
//! - se muestra el logo sobre fondo negro (modo espera),
//! - el tick principal pasa de ~60 fps a 4 fps (solo eventos/status),
//! - el polling de `/status` baja a 5 s (ver `services::playback`),
//! - no se cargan portadas ni se refrescan modelos del carrusel.
//!
//! Al tocar la pantalla o usar el encoder se sale del modo espera, se abre el
//! selector normal y, si seguimos en streaming, se intenta cambiar la salida a
//! la mejor conexión física: EDIFIER/USB > Bluetooth > HDMI > cualquier otra.
//! Si la salida cambia sola (por ejemplo desde el móvil), la UI también
//! despierta, pero sin tocar la conexión que el usuario acaba de elegir.
//!
//! Tras un despertar manual no se vuelve a espera mientras la misma salida siga
//! siendo "streaming"; solo se repetirá si la salida cambia y vuelve a entrar
//! en streaming.

use std::sync::atomic::Ordering;
use std::time::Instant;

use crate::api;
use crate::app::state::AppState;
use crate::{AppWindow, ScreenState};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WakeSource {
    Touch,
    Encoder,
    AudioOutput,
}

impl WakeSource {
    fn is_manual(self) -> bool {
        matches!(self, Self::Touch | Self::Encoder)
    }

    fn label(self) -> &'static str {
        match self {
            Self::Touch => "touch",
            Self::Encoder => "encoder",
            Self::AudioOutput => "cambio de salida",
        }
    }
}

pub fn is_standby(state: &AppState) -> bool {
    *state.power.standby.borrow()
}

fn is_streaming(state: &AppState) -> bool {
    state
        .playback
        .audio_type
        .borrow()
        .as_deref()
        .is_some_and(|kind| kind.eq_ignore_ascii_case("streaming"))
}

fn is_busy(state: &AppState) -> bool {
    let touch_active = state
        .interaction
        .touch
        .try_borrow()
        .map(|touch| touch.active)
        .unwrap_or(true);
    let swiper_moving = state
        .interaction
        .swiper
        .try_borrow()
        .map(|swiper| swiper.is_moving)
        .unwrap_or(true);
    let track_moving = state
        .interaction
        .track_physics
        .try_borrow()
        .map(|physics| physics.is_moving)
        .unwrap_or(true);
    let warping = state
        .interaction
        .warp
        .try_borrow()
        .map(|warp| *warp != crate::warp::WarpState::None)
        .unwrap_or(true);
    touch_active || swiper_moving || track_moving || warping
}

/// Entra en modo espera mostrando el logo (sin ocultar la UI).
pub fn enter(state: &AppState, ui: &AppWindow) {
    if is_standby(state) {
        return;
    }

    *state.power.standby.borrow_mut() = true;
    *state.power.manual_override.borrow_mut() = false;
    state.power.low_power.store(true, Ordering::Relaxed);

    // Cancelar cualquier gesto en curso y ocultar el botón de apagado.
    if let Ok(mut touch) = state.interaction.touch.try_borrow_mut() {
        touch.active = false;
        touch.is_alphabet = false;
    }
    ui.set_shutdown_visible(false);

    // El logo es estático: no merece la pena seguir decodificando portadas.
    // Vaciamos la precarga pendiente y liberamos sus marcas de `loading` para
    // que se puedan volver a pedir al despertar.
    let dropped = state.library.loader.clear_pending();
    if !dropped.is_empty() {
        if let Ok(mut img_s) = state.library.image_state.try_borrow_mut() {
            for path in &dropped {
                img_s.loading.remove(path);
            }
        }
        log::info!(
            "Standby: {} precargas de portada descartadas",
            dropped.len()
        );
    }

    ui.set_current_screen(ScreenState::Standby);

    log::info!("Standby: salida streaming -> logo a pantalla completa");
}

/// Sale del modo espera y deja el selector normal con las portadas.
/// Devuelve true si despertó.
pub fn wake(state: &AppState, ui: &AppWindow, source: WakeSource) -> bool {
    if !is_standby(state) {
        return false;
    }

    let keep_awake = is_streaming(state);
    *state.power.standby.borrow_mut() = false;
    state.power.low_power.store(false, Ordering::Relaxed);
    // Dar margen al selector: sin esto, el watchdog de inactividad podría
    // saltar al Player en el mismo tick si la música ya estaba sonando.
    *state.interaction.last_interaction.borrow_mut() = Instant::now();
    // Si seguimos en streaming, mantener la UI despierta hasta que la salida
    // cambie; si ya cambió, el override se limpia para la próxima vez.
    *state.power.manual_override.borrow_mut() = keep_awake;

    // Aplicar el último status conocido antes de mostrar la pantalla normal,
    // para que metadata, botones y progreso no queden obsoletos. Clonamos
    // fuera del `if let`: el préstamo del RefCell debe soltarse antes de que
    // `process_status_update` vuelva a escribir en `last_status`.
    let last_status = state.playback.last_status.borrow().clone();
    if let Some(status) = last_status {
        crate::player_sync::process_status_update(&status, state, ui);
    }
    crate::player_sync::refresh_cover_from_cache(state, ui);
    crate::ui_utils::refresh_visible_models(state, ui);

    ui.set_current_screen(ScreenState::Selector);

    // Despertar a mano mientras el móvil sigue con "Este dispositivo":
    // devolvemos el audio a la Pi por la mejor salida física disponible.
    if source.is_manual() && keep_awake {
        switch_to_physical_output(state.api_url.clone());
    }

    log::info!("Standby: UI normal por {} (selector)", source.label());
    true
}

/// Elige EDIFIER/USB, luego Bluetooth, luego HDMI y, como último recurso,
/// cualquier salida que no sea el sink virtual de streaming.
fn choose_physical_sink(sinks: &[api::AudioSink]) -> Option<&api::AudioSink> {
    fn prefer_running<'a>(candidates: Vec<&'a api::AudioSink>) -> Option<&'a api::AudioSink> {
        candidates
            .iter()
            .copied()
            .find(|sink| sink.is_running())
            .or_else(|| candidates.first().copied())
    }

    let edifier: Vec<_> = sinks
        .iter()
        .filter(|sink| !sink.is_streaming() && sink.matches("edifier"))
        .collect();
    if let Some(sink) = prefer_running(edifier) {
        return Some(sink);
    }

    let usb: Vec<_> = sinks
        .iter()
        .filter(|sink| {
            !sink.is_streaming() && (sink.kind().eq_ignore_ascii_case("usb") || sink.matches("usb"))
        })
        .collect();
    if let Some(sink) = prefer_running(usb) {
        return Some(sink);
    }

    let bluetooth: Vec<_> = sinks
        .iter()
        .filter(|sink| {
            !sink.is_streaming()
                && (sink.kind().eq_ignore_ascii_case("bluetooth")
                    || sink.matches("bluez")
                    || sink.matches("a2dp")
                    || sink.matches("bluetooth"))
        })
        .collect();
    if let Some(sink) = prefer_running(bluetooth) {
        return Some(sink);
    }

    let hdmi: Vec<_> = sinks
        .iter()
        .filter(|sink| !sink.is_streaming() && sink.matches("hdmi"))
        .collect();
    if let Some(sink) = prefer_running(hdmi) {
        return Some(sink);
    }

    prefer_running(sinks.iter().filter(|sink| !sink.is_streaming()).collect())
}

/// Consulta las salidas y cambia a la mejor física. Se ejecuta en un hilo
/// aparte para no bloquear el hilo de la UI con peticiones HTTP.
fn switch_to_physical_output(api_url: String) {
    std::thread::spawn(move || {
        let outputs = match api::fetch_audio_outputs(&api_url) {
            Ok(outputs) => outputs,
            Err(error) => {
                log::warn!("Standby: no se pudieron consultar las salidas: {}", error);
                return;
            }
        };

        // Si otra persona ya cambió a una salida física, no la pisamos.
        let current = outputs
            .current
            .as_ref()
            .or_else(|| outputs.sinks.iter().find(|sink| sink.is_default));
        if let Some(current) = current {
            if !current.is_streaming() {
                log::info!(
                    "Standby: la salida ya es '{}', no se cambia",
                    current.name()
                );
                return;
            }
        }

        let Some(sink) = choose_physical_sink(&outputs.sinks) else {
            log::warn!("Standby: no hay salida física disponible; sigo en streaming");
            return;
        };
        let name = sink.name().to_string();
        if name.is_empty() {
            log::warn!("Standby: la salida elegida no tiene nombre");
            return;
        }

        match api::select_audio_output(&api_url, &name) {
            Ok(()) => log::info!(
                "Standby: salida cambiada a '{}' ({})",
                sink.description.as_deref().unwrap_or(&name),
                name
            ),
            Err(error) => log::warn!(
                "Standby: no se pudo cambiar la salida a {}: {}",
                name,
                error
            ),
        }
    });
}

/// Máquina de estados llamada desde el tick principal.
/// `app_ready` evita entrar en espera antes de terminar el splash de arranque.
pub fn tick(state: &AppState, ui: &AppWindow, app_ready: bool) {
    if !app_ready {
        return;
    }

    if is_streaming(state) {
        if is_standby(state) || *state.power.manual_override.borrow() || is_busy(state) {
            return;
        }
        enter(state, ui);
    } else {
        *state.power.manual_override.borrow_mut() = false;
        if is_standby(state) {
            wake(state, ui, WakeSource::AudioOutput);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sink(name: &str, description: &str, kind: &str, state: &str) -> api::AudioSink {
        api::AudioSink {
            name: Some(name.to_string()),
            description: Some(description.to_string()),
            kind: Some(kind.to_string()),
            state: Some(state.to_string()),
            is_default: false,
        }
    }

    #[test]
    fn edifier_has_priority_over_other_physical_outputs() {
        let sinks = vec![
            sink(
                "alsa_output.platform-hdmi",
                "Built-in Audio Digital Stereo (HDMI)",
                "internal",
                "SUSPENDED",
            ),
            sink(
                "bluez_output.edifier",
                "EDIFIER M60",
                "bluetooth",
                "RUNNING",
            ),
            sink("alsa_output.usb-dac", "USB DAC", "usb", "SUSPENDED"),
        ];
        assert_eq!(
            choose_physical_sink(&sinks).unwrap().name(),
            "bluez_output.edifier"
        );
    }

    #[test]
    fn bluetooth_is_used_when_there_is_no_edifier() {
        let sinks = vec![
            sink(
                "alsa_output.platform-hdmi",
                "Built-in Audio Digital Stereo (HDMI)",
                "internal",
                "SUSPENDED",
            ),
            sink("bluez_output.airpods", "AirPods", "bluetooth", "RUNNING"),
            sink("streaming", "Streaming", "streaming", "RUNNING"),
        ];
        assert_eq!(
            choose_physical_sink(&sinks).unwrap().name(),
            "bluez_output.airpods"
        );
    }

    #[test]
    fn hdmi_is_the_last_physical_fallback() {
        let sinks = vec![
            sink("streaming", "Streaming", "streaming", "RUNNING"),
            sink(
                "alsa_output.platform-hdmi",
                "Built-in Audio Digital Stereo (HDMI)",
                "internal",
                "SUSPENDED",
            ),
        ];
        assert_eq!(
            choose_physical_sink(&sinks).unwrap().name(),
            "alsa_output.platform-hdmi"
        );
    }

    #[test]
    fn streaming_only_has_no_physical_output() {
        let sinks = vec![sink("streaming", "Streaming", "streaming", "RUNNING")];
        assert!(choose_physical_sink(&sinks).is_none());
    }

    #[test]
    fn last_status_borrow_is_released_before_storing_it_again() {
        let (state, _img_rx) = AppState::new("http://localhost:8000".into());
        let status = api::PlayerStatus {
            state: Some("play".into()),
            audio: Some(api::AudioStatus {
                kind: Some("streaming".into()),
            }),
            ..Default::default()
        };
        *state.playback.last_status.borrow_mut() = Some(status.clone());

        // Mismo patrón que standby::wake: el clon debe soltar el RefCell antes
        // de que store_status vuelva a pedir borrow_mut.
        let last_status = state.playback.last_status.borrow().clone();
        if let Some(status) = last_status {
            crate::player_sync::store_status(&status, &state);
        }

        assert_eq!(*state.playback.playback_state.borrow(), "play");
        assert_eq!(
            state.playback.audio_type.borrow().as_deref(),
            Some("streaming")
        );
    }
}
