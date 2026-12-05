//! Encoder rotativo + pulsador por GPIO (solo Raspberry Pi).
//!
//! Cableado (numeración BCM): CLK=GPIO5 (físico 29), DT=GPIO6 (físico 31),
//! SW=GPIO13 (físico 33), común a GND (físico 30/34/39).
//! Todo con pull-ups internas, activo en bajo. La pata "+" del módulo se deja
//! libre: no se necesita VCC porque no usamos sus pull-ups externas.
//!
//! Un hilo propio lee el GPIO y manda eventos por `mpsc` al tick principal
//! (igual que `img_rx`/`status_rx`): nunca toca Slint ni `AppState` desde el
//! hilo, porque no son `Send`. En no-Linux es un stub que nunca emite, para
//! poder compilar en macOS.

use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::app::state::AppState;
use crate::config::TRACK_ITEM_HEIGHT;
use crate::{standby, AppWindow, ScreenState};

/// Tiempo mínimo entre el último giro y una pulsación válida.
/// El dedo suele apoyar el pulsador al girar/cambiar de sentido; esos
/// "clicks" llegan pegados a los Steps y no son deliberados.
const ACCEPT_AFTER_STEP_GUARD: Duration = Duration::from_millis(250);

std::thread_local! {
    static LAST_STEP: std::cell::Cell<Option<Instant>> = const { std::cell::Cell::new(None) };
}

/// Pines BCM del encoder (ver cableado arriba).
#[allow(dead_code)]
pub const PIN_CLK: u8 = 5;
#[allow(dead_code)]
pub const PIN_DT: u8 = 6;
#[allow(dead_code)]
pub const PIN_SW: u8 = 13;

/// Eventos que el hilo GPIO envía al tick principal.
/// (En no-Linux nunca se construyen: el stub no emite.)
#[allow(dead_code)]
pub enum EncoderEvent {
    /// Giro: +1 horario (= portadas a la derecha, igual que tap en portada
    /// derecha), -1 antihorario. 1 evento por click/detent.
    /// Si lo sientes al revés: `ENCODER_FLIP=1`.
    Step(i32),
    /// Pulsación del botón del encoder (= aceptar).
    Accept,
}

/// Crea el hilo de lectura GPIO y devuelve el receptor de eventos.
/// Si el GPIO no está disponible, loguea el error y la app sigue con táctil.
pub fn spawn_encoder() -> mpsc::Receiver<EncoderEvent> {
    let (tx, rx) = mpsc::channel();
    spawn_thread(tx);
    rx
}

#[cfg(target_os = "linux")]
fn spawn_thread(tx: mpsc::Sender<EncoderEvent>) {
    std::thread::spawn(move || {
        let run = || -> Result<(), Box<dyn std::error::Error>> {
            let gpio = rppal::gpio::Gpio::new()?;
            let clk = gpio.get(PIN_CLK)?.into_input_pullup();
            let dt = gpio.get(PIN_DT)?.into_input_pullup();
            let sw = gpio.get(PIN_SW)?.into_input_pullup();
            log::info!(
                "Encoder: GPIO listo (CLK=GPIO{} DT=GPIO{} SW=GPIO{}, pull-up, activo en bajo)",
                PIN_CLK,
                PIN_DT,
                PIN_SW
            );
            log::info!(
                "Encoder: niveles iniciales CLK={} DT={} SW={}",
                clk.is_high(),
                dt.is_high(),
                sw.is_high()
            );
            if !sw.is_high() {
                log::warn!("Encoder: SW en bajo al arrancar: revisa GPIO{} / GND / pulsador", PIN_SW);
            }

            // Decodificación x1 (solo flanco de bajada de CLK): 1 evento por
            // pulso. Tras emitir, 30ms de lockout: los rebotes mecánicos y el
            // ruido del giro caen dentro de esa ventana, así que un click
            // físico = un único Step. Un giro rápido intencionado sigue
            // sumando (cada click separado >30ms cuenta).
            // Si 10 clicks lentos moviesen solo 5 álbumes, tu encoder es de
            // 2 detents/pulso y hay que pasar a x2 (dímelo y lo cambio).
            //
            // Separación giro/pulsación (el eje cabecea al pulsar y genera
            // flancos falsos): el giro se inhibe mientras SW está en bajo
            // (aunque aún no confirme) y 80ms tras soltar. Además cada flanco
            // espera 15ms de veto: si en esa ventana aparece SW en bajo, el
            // paso se descarta (era tembleque de la pulsación, no un giro).
            let flip = std::env::var("ENCODER_FLIP").map(|v| v == "1").unwrap_or(false);
            let mut prev_clk = clk.is_high();
            let mut low_count = 0u8;
            let mut armed = true;
            let mut sw_down = false;
            let mut last_release = Instant::now() - Duration::from_secs(1);
            let mut last_step = Instant::now() - Duration::from_secs(1);
            let mut pending: Option<(i32, u8, u8)> = None; // (dir, edad en ms, votos DT)
            use std::collections::VecDeque;
            // Salud de la línea SW: un Dupont flojo parpadea (inhibe pasos y
            // dispara Accepts fantasma) o queda en bajo (rueda muerta). En
            // ambos casos se ignora SW y el giro queda liberado; solo se
            // vuelve a usar SW tras 2s seguidos en alto.
            let mut sw_ignored = true; // sin validar hasta ver 2s en alto
            let mut ignore_reason = "sin validar";
            let mut high_since: Option<Instant> = None;
            let mut low_since: Option<Instant> = None;
            let mut glitches: VecDeque<Instant> = VecDeque::new();
            let mut step_times: VecDeque<Instant> = VecDeque::new();
            let mut fell_at: Option<Instant> = None;
            let mut prev_s = sw.is_high();
            let mut last_supp_log = Instant::now() - Duration::from_secs(1);

            loop {
                let c = clk.is_high();
                let s = sw.is_high();

                // --- Salud de SW ---
                // Solo cuentan los glitches: fases en bajo de <10ms. Una
                // pulsación real dura >=25ms (confirmación), así que probar
                // el botón rápido nunca dispara falsos positivos. Un cable
                // flojo, en cambio, genera ristras de micro-cortes.
                if s != prev_s {
                    prev_s = s;
                    if !s {
                        fell_at = Some(Instant::now());
                    } else if let Some(t0) = fell_at.take() {
                        if t0.elapsed() < Duration::from_millis(10) {
                            let now_g = Instant::now();
                            glitches.push_back(now_g);
                            while glitches.front().map(|t| now_g.duration_since(*t) > Duration::from_secs(1)).unwrap_or(false) {
                                glitches.pop_front();
                            }
                            if !sw_ignored && glitches.len() >= 6 {
                                let now_s = Instant::now();
                                while step_times.front().map(|t| now_s.duration_since(*t) > Duration::from_secs(1)).unwrap_or(false) {
                                    step_times.pop_front();
                                }
                                sw_ignored = true;
                                ignore_reason = "ruidoso (glitches)";
                                log::error!(
                                    "Encoder: SW (GPIO{}) con {} glitches en 1s ({} steps en 1s): cable flojo o ruido; pulsador ignorado, giro liberado",
                                    PIN_SW,
                                    glitches.len(),
                                    step_times.len()
                                );
                            }
                        }
                    }
                }
                if s {
                    if high_since.is_none() {
                        high_since = Some(Instant::now());
                    }
                    low_since = None;
                    if sw_ignored
                        && high_since.unwrap().elapsed() > Duration::from_secs(2)
                    {
                        sw_ignored = false;
                        log::info!("Encoder: SW estable tras '{}', pulsador activo de nuevo", ignore_reason);
                    }
                } else {
                    high_since = None;
                    if low_since.is_none() {
                        low_since = Some(Instant::now());
                    }
                    if !sw_ignored && low_since.unwrap().elapsed() > Duration::from_secs(5) {
                        sw_ignored = true;
                        ignore_reason = "atascado en bajo";
                        log::error!(
                            "Encoder: SW (GPIO{}) en bajo >5s: cableado mal o pulsador atascado; giro liberado, pulsador ignorado",
                            PIN_SW
                        );
                    }
                }

                // --- Pulsador con confirmación (25ms en bajo + re-arme al soltar) ---
                // Solo con línea sana (si está ignorada, ni Accepts ni bloqueos).
                if s {
                    if sw_down {
                        sw_down = false;
                        last_release = Instant::now();
                    }
                    low_count = 0;
                    armed = true;
                } else if armed && !sw_ignored {
                    low_count = low_count.saturating_add(1);
                    if low_count >= 25 {
                        armed = false;
                        low_count = 0;
                        sw_down = true;
                        pending = None; // lo que hubiera pendiente era tembleque
                        if tx.send(EncoderEvent::Accept).is_err() {
                            break;
                        }
                    }
                } else {
                    sw_down = true;
                }

                // --- Giro, inhibido durante la pulsación y 80ms tras soltar ---
                let press_settle = !sw_ignored
                    && (!s || sw_down || last_release.elapsed() < Duration::from_millis(80));
                if prev_clk && !c {
                    if press_settle {
                        if last_supp_log.elapsed() > Duration::from_secs(1) {
                            last_supp_log = Instant::now();
                            log::info!(
                                "Encoder: flanco ignorado por pulsación/settle (sw_high={} sw_down={})",
                                s,
                                sw_down
                            );
                        }
                    } else {
                    // Flanco de bajada de CLK; sentido por nivel de DT.
                    // Horario mapea a +1 (= portadas a la derecha, como el tap
                    // en la portada derecha). Verificado empíricamente en la Pi;
                    // si tu cableado cruza CLK/DT o el modelo invierte fases,
                    // usa ENCODER_FLIP=1.
                    // Voto de DT (settle 1ms + mayoría de 3): un mal contacto
                    // en DT falsea un solo sentido.
                        std::thread::sleep(Duration::from_micros(800));
                        let mut high_votes = 0;
                        for _ in 0..3 {
                            if dt.is_high() {
                                high_votes += 1;
                            }
                            std::thread::sleep(Duration::from_micros(300));
                        }
                        let mut dir = if high_votes >= 2 { 1 } else { -1 };
                        if flip {
                            dir = -dir;
                        }
                        pending = Some((dir, 0, high_votes));
                    }
                }
                prev_clk = clk.is_high();

                // --- Veto de 15ms: confirma que el flanco era giro real ---
                // (Con SW ignorado no hay veto: la línea no es fiable.)
                if let Some((d, age, votes)) = pending {
                    if !sw_ignored && !sw.is_high() {
                        pending = None; // apareció SW: era tembleque de pulsación
                    } else if age >= 15 {
                        pending = None;
                        if last_step.elapsed() >= Duration::from_millis(30) {
                            last_step = Instant::now();
                            step_times.push_back(last_step);
                            while step_times.len() > 64 {
                                step_times.pop_front();
                            }
                            log::info!(
                                "Encoder: giro {} (dir={:+}, DT {}/3 alto)",
                                if d > 0 { "derecha" } else { "izquierda" },
                                d,
                                votes
                            );
                            if tx.send(EncoderEvent::Step(d)).is_err() {
                                break;
                            }
                        }
                    } else {
                        pending = Some((d, age + 1, votes));
                    }
                }

                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(())
        };
        if let Err(e) = run() {
            log::error!("Encoder: GPIO no disponible: {} (sigo solo con táctil)", e);
        }
    });
}

#[cfg(not(target_os = "linux"))]
fn spawn_thread(_tx: mpsc::Sender<EncoderEvent>) {
    log::info!("Encoder: stub en no-Linux (sin GPIO, solo táctil)");
}

/// Aplica un evento del encoder según la pantalla visible.
/// Se llama desde el tick principal (hilo Slint), nunca desde el hilo GPIO.
pub fn handle_encoder_event(state: &AppState, ui: &AppWindow, ev: EncoderEvent) {
    *state.interaction.last_interaction.borrow_mut() = Instant::now();

    // En standby el primer evento solo despierta y se descarta.
    if standby::wake(state, ui, standby::WakeSource::Encoder) {
        return;
    }

    match ev {
        EncoderEvent::Step(dir) => {
            LAST_STEP.set(Some(Instant::now()));
            match ui.get_current_screen() {
            ScreenState::Selector => crate::screens::selector::step_slot(state, dir),
            ScreenState::TrackPicker => {
                if let Ok(mut tp) = state.interaction.track_physics.try_borrow_mut() {
                    tp.offset_y = (tp.offset_y - dir as f32 * TRACK_ITEM_HEIGHT)
                        .clamp(tp.min_offset, tp.max_offset);
                    tp.velocity = 0.0;
                    ui.set_track_list_offset(tp.offset_y.into());
                }
            }
            // Player: el giro se reserva (volumen u otro) para más adelante.
            _ => {
                log::debug!("Encoder: step {} ignorado en {:?}", dir, ui.get_current_screen());
            }
            }
        }
        EncoderEvent::Accept => {
            // Guarda anti-apoyo: ignora pulsaciones pegadas al giro.
            let recent_step = LAST_STEP
                .get()
                .map(|t| t.elapsed() < ACCEPT_AFTER_STEP_GUARD)
                .unwrap_or(false);
            if recent_step {
                log::info!("Encoder: accept ignorado (giro reciente, probable apoyo)");
                return;
            }
            match ui.get_current_screen() {
                ScreenState::Selector => crate::screens::selector::press_center(state, ui),
                ScreenState::Player => ui.invoke_toggle_pause(),
                _ => {
                    log::debug!("Encoder: accept ignorado en {:?}", ui.get_current_screen());
                }
            }
        }
    }
}
