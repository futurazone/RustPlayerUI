//! Punto de entrada de PiPlayer Rust UI.
//!
//! Orquesta la inicialización y conecta los módulos:
//! - `app::state` → estado compartido (AppState con Rc<RefCell<>>)
//! - `touch_handlers` → eventos touch globales (down/move/up + long press)
//! - `callbacks` → callbacks de UI de Slint (botones, navegación)
//! - `player_sync` → sincronización con el servidor MPD (status, progress, watchdog)
//! - `warp` → animación de salto rápido por letra del alfabeto
//! - `physics` → física del carrusel horizontal y scroll vertical
//! - `standby` → logo estático cuando la salida es "streaming"
//!
//! El timer tick (~60fps) coordina: long press → status → warp → watchdog →
//! biblioteca → imágenes async → progress → física vertical → swiper + reciclaje.
//! En standby se muestra el logo, el tick baja a 4 fps y se salta todo lo que
//! no sea status/eventos.

mod app;
mod api;
mod callbacks;
mod config;
mod encoder;
mod loader;
mod physics;
mod player_sync;
mod screens;
mod services;
mod standby;
mod touch;
mod touch_handlers;
mod ui_utils;
mod warp;

slint::include_modules!();

use slint::{ComponentHandle, Image, Model};
use std::cell::RefCell;
use std::path::Path;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use crate::app::Application;
use crate::config::*;
use crate::ui_utils::*;
use crate::warp::WarpState;

/// Ajusta el periodo del tick principal al entrar/salir de standby.
/// Se ejecuta en Drop para cubrir también los returns tempranos del tick.
struct TickRateGuard<'a> {
    timer: &'a slint::Timer,
    state: &'a app::state::AppState,
}

impl Drop for TickRateGuard<'_> {
    fn drop(&mut self) {
        let interval = if standby::is_standby(self.state) {
            Duration::from_millis(TICK_STANDBY_MS)
        } else {
            Duration::from_millis(TICK_NORMAL_MS)
        };
        if self.timer.interval() != interval {
            self.timer.set_interval(interval);
        }
    }
}

/// En standby no se muestra ninguna portada: las imágenes que terminen de
/// cargarse se descartan y se liberan sus marcas de `loading` para poder
/// volver a pedirlas al despertar. No se convierten a texturas de Slint.
fn drain_standby_images(
    state: &app::state::AppState,
    img_rx: &mpsc::Receiver<(String, u32, u32, Vec<u8>)>,
) {
    while let Ok((path, _width, _height, _pixels)) = img_rx.try_recv() {
        if let Ok(mut img_s) = state.library.image_state.try_borrow_mut() {
            img_s.loading.remove(&path);
        }
    }
}

fn load_icons(ui: &AppWindow) {
    ui.set_icon_play(Image::load_from_path("assets/play.svg".as_ref()).unwrap_or_default());
    ui.set_icon_pause(Image::load_from_path("assets/pause.svg".as_ref()).unwrap_or_default());
    ui.set_icon_prev(Image::load_from_path("assets/prev.svg".as_ref()).unwrap_or_default());
    ui.set_icon_next(Image::load_from_path("assets/next.svg".as_ref()).unwrap_or_default());
    ui.set_icon_shuffle(Image::load_from_path("assets/shuffle.svg".as_ref()).unwrap_or_default());
    ui.set_icon_repeat(Image::load_from_path("assets/repeat.svg".as_ref()).unwrap_or_default());
    ui.set_icon_library(Image::load_from_path("assets/library.svg".as_ref()).unwrap_or_default());
    ui.set_icon_power(Image::load_from_path("assets/power.svg".as_ref()).unwrap_or_default());

    let splash_paths = [
        std::env::var("SPLASH_IMAGE").ok(),
        Some("assets/splash_design.png".to_string()),
        Some("../backend/splash_design.png".to_string()),
    ];

    for splash_path in splash_paths.into_iter().flatten() {
        if Path::new(&splash_path).exists() {
            if let Some(image) = Image::load_from_path(splash_path.as_ref()).ok() {
                ui.set_splash_image(image);
                log::info!("Splash loaded from {}", splash_path);
                return;
            }
        }
    }

    log::warn!("Splash image not found; using default empty image");
    ui.set_splash_image(Image::default());
}



fn main() -> Result<(), slint::PlatformError> {
    env_logger::init();
    log::info!("Starting Pi Player Rust UI...");

    // Inicialización de la aplicación y estado centralizado
    let (app, img_rx) = Application::init()?;
    let ui = app.ui;
    let state = app.state;

    load_icons(&ui);

    // Hilos de background
    let services::ServiceChannels { lib_rx, status_rx } =
        services::spawn_all_services(&state.api_url, state.power.low_power.clone());
    // Encoder rotativo por GPIO (en no-Linux es un stub que nunca emite)
    let enc_rx = encoder::spawn_encoder();

    // Registrar handlers
    touch_handlers::register_touch_handlers(&ui, &state);
    callbacks::register_callbacks(&ui, &state);

    // Timer tick principal (~60fps)
    let last_tick = Rc::new(RefCell::new(Instant::now()));
    let ui_weak = ui.as_weak();
    let state = state.clone();

    let app_start_time = Instant::now();
    let timer = Rc::new(slint::Timer::default());
    let timer_weak = Rc::downgrade(&timer);
    let mut splash_done = false;
    let mut backend_ready_time: Option<Instant> = None;
    let mut slow_frame_count: u32 = 0;

    timer.start(
        slint::TimerMode::Repeated,
        Duration::from_millis(TICK_NORMAL_MS),
        move || {
            let Some(timer) = timer_weak.upgrade() else {
                return;
            };
            let _tick_rate = TickRateGuard {
                timer: &timer,
                state: &state,
            };

            let now = Instant::now();
            let dt = {
                let Ok(mut last) = last_tick.try_borrow_mut() else {
                    return;
                };
                let mut dt = now.duration_since(*last).as_secs_f32();
                *last = now;
                // Ignorar el salto normal entre ticks de standby (250 ms).
                if dt > 0.022 && dt < 0.1 {
                    slow_frame_count += 1;
                    if slow_frame_count % 30 == 0 {
                        log::warn!("Perf: slow frame dt={:.3}s count={}", dt, slow_frame_count);
                    }
                }
                // CAP de dt para evitar saltos locos en la física si hay lag
                if dt > 0.05 { dt = 0.05; }
                dt
            };

            // 0. Control del SplashScreen (Startup Security Delay)
            if !splash_done {
                let has_data = !state.library.albums.borrow().is_empty();
                if has_data {
                    if backend_ready_time.is_none() {
                        backend_ready_time = Some(now);
                    }
                    if let Some(ready_t) = backend_ready_time {
                        let backend_safe = now.duration_since(ready_t).as_secs_f32() > 0.5;
                        let min_time_passed = now.duration_since(app_start_time).as_secs_f32() > 1.0;

                        if backend_safe && min_time_passed {
                            splash_done = true;
                            if let Some(ui) = ui_weak.upgrade() {
                                let is_playing = *state.playback.playback_state.borrow() == "play";
                                if is_playing {
                                    log::info!("STARTUP: Música detectada, saltando a Player");
                                    ui.set_current_screen(crate::ScreenState::Player);
                                } else {
                                    log::info!("STARTUP: Listo, saltando a Selector");
                                    ui.set_current_screen(crate::ScreenState::Selector);
                                }
                            }
                        }
                    }
                }
            }

            // 0b. Modo de bajo consumo: logo visible, sin tick de 60 fps.
            if standby::is_standby(&state) {
                // Poll lento: solo guardamos el estado para detectar si la
                // salida deja de ser "streaming". La UI no se toca.
                while let Ok(status) = status_rx.try_recv() {
                    player_sync::store_status(&status, &state);
                }

                // Un evento del encoder despierta (el primero se descarta).
                while let Ok(ev) = enc_rx.try_recv() {
                    if let Some(ui) = ui_weak.upgrade() {
                        encoder::handle_encoder_event(&state, &ui, ev);
                    }
                }

                // No cargar portadas mientras solo se ve el logo.
                drain_standby_images(&state, &img_rx);

                if let Some(ui) = ui_weak.upgrade() {
                    standby::tick(&state, &ui, splash_done);
                }
                return;
            }

            // 1. Comprobación de Long-Press (TouchState)
            if !touch_handlers::check_long_press(&state, &ui_weak, now) {
                return;
            }

            // 1b. Timer de apagado (auto-ocultar tras SHUTDOWN_AUTO_HIDE_SECS)
            if let Ok(mut timer_opt) = state.interaction.shutdown_timer.try_borrow_mut() {
                if let Some(start_t) = *timer_opt {
                    if now.duration_since(start_t).as_secs() >= SHUTDOWN_AUTO_HIDE_SECS as u64 {
                        if let Some(ui) = ui_weak.upgrade() {
                            ui.set_shutdown_visible(false);
                            *timer_opt = None;
                            log::info!("Shutdown button auto-hidden");
                        }
                    }
                }
            }

            // 2. Procesamiento de Status del Player (1 s normal / 5 s en espera)
            if let Ok(status) = status_rx.try_recv() {
                if let Some(ui) = ui_weak.upgrade() {
                    player_sync::process_status_update(&status, &state, &ui);
                }
            }

            // 2b. Eventos del encoder (GPIO, no bloqueante, drena todos)
            while let Ok(ev) = enc_rx.try_recv() {
                if let Some(ui) = ui_weak.upgrade() {
                    encoder::handle_encoder_event(&state, &ui, ev);
                }
            }

            // 2c. Entrada/salida del modo de bajo consumo (streaming).
            if let Some(ui) = ui_weak.upgrade() {
                standby::tick(&state, &ui, splash_done);
            }
            if standby::is_standby(&state) {
                return;
            }

            // 3. Gestión de Warp State Machine
            let mut recycled_from_warp = false;
            if let Ok(mut ws) = state.interaction.warp.try_borrow_mut() {
                if let Some(ui) = ui_weak.upgrade() {
                    match warp::process_warp_tick(&mut ws, &ui) {
                        warp::WarpTickResult::ExitingComplete {
                            target_idx,
                            direction,
                        } => {
                            if let Ok(mut s) = state.interaction.swiper.try_borrow_mut() {
                                s.lib_offset = target_idx - CENTER_INDEX;
                                s.offset_x = 0.0;
                                s.snap_target = 0.0;
                                s.velocity = 0.0;
                                recycled_from_warp = true;

                                *ws = WarpState::Entering {
                                    start_time: Instant::now(),
                                    duration: 0.35,
                                    direction,
                                };
                            }
                        }
                        _ => {}
                    }
                }
            }

            // 4. Watchdog de Inactividad (Retorno a Selector)
            if let Some(ui) = ui_weak.upgrade() {
                player_sync::check_inactivity_watchdog(&state, &ui);
            }

            // 5. Procesamiento de datos de la API (Biblioteca)
            if let Ok((new_albums, new_playlists)) = lib_rx.try_recv() {
                log::info!("API: Real data received, updating UI models...");
                
                // Mapa rápido para resolver portada de la canción actual sin escanear toda la librería por frame.
                let mut track_cover_by_id = std::collections::HashMap::new();
                for album in &new_albums {
                    if let Some(cover_path) = album.cover_thumb.as_ref().or(album.cover.as_ref()) {
                        if let Some(tracks) = &album.tracks {
                            for track in tracks {
                                track_cover_by_id.insert(track.track_id.clone(), cover_path.clone());
                            }
                        }
                    }
                }

                *state.library.albums.borrow_mut() = new_albums;
                *state.library.playlists.borrow_mut() = new_playlists;
                *state.library.track_cover_by_id.borrow_mut() = track_cover_by_id;

                // Preload initial window on first library load
                if let (Ok(mut img_s), Ok(mode)) = (
                    state.library.image_state.try_borrow_mut(),
                    state.library.current_mode.try_borrow(),
                ) {
                    let center = state.interaction.swiper.borrow().lib_offset + CENTER_INDEX;
                    *state.library.preload_window_center.borrow_mut() = center;
                    ui_utils::enqueue_preload_range(
                        center,
                        PRELOAD_WINDOW_HALF,
                        &mode,
                        &state.library.albums.borrow(),
                        &state.library.playlists.borrow(),
                        &mut img_s,
                        &state.library.loader,
                    );
                }

                if let Some(ui) = ui_weak.upgrade() {
                    if let (Ok(mut img_s), Ok(mode)) = (
                        state.library.image_state.try_borrow_mut(),
                        state.library.current_mode.try_borrow(),
                    ) {
                        let s = state.interaction.swiper.borrow();
                        let albums = state.library.albums.borrow();
                        let playlists = state.library.playlists.borrow();
                        for i in 0..VISIBLE_SLOTS {
                            state.library.model.set_row_data(
                                i as usize,
                                get_item_slint(
                                    &mode,
                                    &albums,
                                    &playlists,
                                    &mut img_s,
                                    &state.library.loader,
                                    s.lib_offset + i,
                                ),
                            );
                        }
                        if let Some(item_data) = state.library.model.row_data(CENTER_INDEX as usize) {
                            ui.set_bg_cover(item_data.cover.clone());
                        }
                    }
                }
            }

            // 6. Procesamiento de imágenes asíncronas (limitado a 4 por frame para evitar micro-stutter)
            // Durante el gesto se sube solo 1/frame para no robar tiempo al swiper;
            // en reposo se mantiene 4/frame para rellenar la caché rápido.
            let mut loaded_any = false;
            let mut uploaded_count = 0;
            let mut player_cover_update: Option<Image> = None;
            let current_covers = player_sync::cover_candidates(&state);
            let swiper_moving = state.interaction.swiper.borrow().is_moving
                || state.interaction.touch.borrow().active;
            let upload_budget: usize = if swiper_moving { 1 } else { 4 };

            while let Ok((path, width, height, pixels)) = img_rx.try_recv() {
                log::info!("Image: Received loaded pixels for {}", path);
                let buffer = slint::SharedPixelBuffer::<slint::Rgba8Pixel>::clone_from_slice(
                    &pixels, width, height,
                );
                let img = slint::Image::from_rgba8(buffer);

                // Portada actual: la del status manda; si no, la de la librería.
                if current_covers.iter().any(|cover| cover == &path) {
                    player_cover_update = Some(img.clone());
                }

                if let Ok(mut img_s) = state.library.image_state.try_borrow_mut() {
                    img_s.cache.insert(path.clone(), img.clone());
                    img_s.loading.remove(&path);

                    // Actualizar SOLO el slot visible que corresponde a esta imagen,
                    // en lugar de hacer full reload de todos los slots.
                    if let (Ok(mode), Ok(albums), Ok(playlists)) = (
                        state.library.current_mode.try_borrow(),
                        state.library.albums.try_borrow(),
                        state.library.playlists.try_borrow(),
                    ) {
                        let lib_off = state.interaction.swiper.borrow().lib_offset;
                        if let Some(slot) = ui_utils::find_slot_for_cover_path(
                            &mode, &albums, &playlists, &path, lib_off,
                        ) {
                            let new_data = get_item_slint(
                                &mode, &albums, &playlists, &mut img_s,
                                &state.library.loader, lib_off + slot,
                            );
                            if slot == CENTER_INDEX && new_data.cover.size().width > 0 {
                                // No cambiar la textura fullscreen a mitad del gesto:
                                // se deja al fondo diferido, que la aplica al asentarse.
                                let moving = state.interaction.swiper.try_borrow().map(|s| s.is_moving).unwrap_or(false)
                                    || state.interaction.touch.try_borrow().map(|t| t.active).unwrap_or(false);
                                if moving {
                                    if let (Ok(mut bg_idx), Ok(mut bg_time)) = (state.library.last_bg_target_idx.try_borrow_mut(), state.library.last_bg_update_time.try_borrow_mut()) {
                                        *bg_idx = slot as i32;
                                        *bg_time = Instant::now();
                                    }
                                } else if let Some(ui) = ui_weak.upgrade() {
                                    ui.set_bg_cover(new_data.cover.clone());
                                }
                            }
                            state.library.model.set_row_data(slot as usize, new_data);
                        }
                    }
                }
                loaded_any = true;
                uploaded_count += 1;
                if uploaded_count >= upload_budget {
                    break;
                }
            }

            // Apply player cover update after all borrows are done
            // (el fondo no se toca durante el gesto para no re-escalar fullscreen)
            if let Some(player_cover) = player_cover_update {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_player_cover(player_cover.clone());
                    let moving = state.interaction.swiper.try_borrow().map(|s| s.is_moving).unwrap_or(false)
                        || state.interaction.touch.try_borrow().map(|t| t.active).unwrap_or(false);
                    if !moving {
                        ui.set_bg_cover(player_cover);
                    }
                }
            }
            
            // Cleanup de caché una vez por tick si se cargaron imágenes
            if loaded_any {
                if let (Ok(mut img_s), Ok(mode)) = (state.library.image_state.try_borrow_mut(), state.library.current_mode.try_borrow()) {
                    ui_utils::cleanup_cache(
                        &mut img_s, 
                        *state.library.preload_window_center.borrow(),
                        &mode,
                        &state.library.albums.borrow(),
                        &state.library.playlists.borrow(),
                        &current_covers,
                    );
                }
            }

            // 7. Interpolación local del tiempo (Progress Bar)
            if let Some(ui) = ui_weak.upgrade() {
                player_sync::interpolate_progress(&state, &ui);
            }

            // 8. Física Vertical (TrackPicker)
            let tp_updated = if let Ok(mut tp) = state.interaction.track_physics.try_borrow_mut() {
                tp.update(dt)
            } else {
                false
            };

            if tp_updated {
                if let Some(ui) = ui_weak.upgrade() {
                    ui.set_track_list_offset(state.interaction.track_physics.borrow().offset_y.into());
                }
            }

            // DEFERRED BG UPDATE: el fondo solo cambia con el swiper asentado.
            // Durante el gesto se re-arma el timer para no cambiar la textura
            // fullscreen a mitad del drag (cuesta re-escalar a 1280x720 en la Pi).
            if let (Ok(mut bg_idx), Ok(mut bg_time)) = (state.library.last_bg_target_idx.try_borrow_mut(), state.library.last_bg_update_time.try_borrow_mut()) {
                if *bg_idx != -1 {
                    let moving = state.interaction.swiper.try_borrow().map(|s| s.is_moving).unwrap_or(false)
                        || state.interaction.touch.try_borrow().map(|t| t.active).unwrap_or(false);
                    if moving {
                        *bg_time = now; // congelar fondo hasta asentarse
                    } else if now.duration_since(*bg_time).as_millis() > 250 {
                        if let Some(ui) = ui_weak.upgrade() {
                            if let Some(item_data) = state.library.model.row_data(*bg_idx as usize) {
                                if item_data.cover.size().width > 0 {
                                    ui.set_bg_cover(item_data.cover.clone());
                                    *bg_idx = -1; // Consumido
                                }
                            }
                        }
                    }
                }
            }

            // 9. Update de Física y Reciclaje del Swiper
            let update_result = {
                let Ok(mut s) = state.interaction.swiper.try_borrow_mut() else {
                    return;
                };
                let Ok(ts) = state.interaction.touch.try_borrow() else {
                    return;
                };

                if !s.is_moving && !ts.active && !recycled_from_warp {
                    return;
                }

                let was_moving = s.is_moving;
                let physics_updated = s.update(dt);

                let old_lib_offset = s.lib_offset;
                while s.offset_x >= s.spacing {
                    s.lib_offset -= 1;
                    s.offset_x -= s.spacing;
                    s.snap_target -= s.spacing;
                }
                while s.offset_x <= -s.spacing {
                    s.lib_offset += 1;
                    s.offset_x += s.spacing;
                    s.snap_target += s.spacing;
                }
                
                let lib_delta = s.lib_offset - old_lib_offset;
                let recycled = lib_delta != 0 || recycled_from_warp;

                (
                    s.is_moving || was_moving,
                    s.offset_x,
                    s.spacing,
                    s.lib_offset,
                    lib_delta,
                    recycled,
                    physics_updated,
                )
            };

            let (is_moving, offset_x, spacing, lib_offset, lib_delta, recycled, physics_updated) =
                update_result;

            // 10. Actualización Sincrónica de la UI
            if physics_updated || is_moving || recycled {
                if let Some(ui) = ui_weak.upgrade() {
                    let off = offset_x;
                    for i in 0..VISIBLE_SLOTS {
                        let visual_i = i - CENTER_INDEX;
                        let x = CENTER_X + (visual_i as f32) * spacing + off;
                        state.interaction.x_positions.set_row_data(i as usize, x);
                    }

                    let shift = (-off / spacing).round() as i32;
                    let visual_center = (CENTER_INDEX + shift).clamp(0, VISIBLE_SLOTS - 1);

                    let center_changed = ui.get_center_index() != visual_center;
                    if center_changed || recycled {
                        ui.set_center_index(visual_center);
                    }

                    if recycled {
                        if let (Ok(mut img_s), Ok(mode)) = (
                            state.library.image_state.try_borrow_mut(),
                            state.library.current_mode.try_borrow(),
                        ) {
                            let albums = state.library.albums.borrow();
                            let playlists = state.library.playlists.borrow();

                            // OPTIMIZACIÓN: Recarga completa solo en warp o cambio de modo.
                            // Desplazamiento suave de 1 slot mueve datos existentes.
                            if !recycled_from_warp && lib_delta == 1 {
                                // Desplazamiento a la derecha (lib_offset aumenta): 
                                // Corremos todos los items una posición a la izquierda y cargamos el nuevo a la derecha.
                                for i in 0..(VISIBLE_SLOTS - 1) {
                                    if let Some(d) = state.library.model.row_data((i + 1) as usize) {
                                        state.library.model.set_row_data(i as usize, d);
                                    }
                                }
                                state.library.model.set_row_data((VISIBLE_SLOTS - 1) as usize, get_item_slint(&mode, &albums, &playlists, &mut img_s, &state.library.loader, lib_offset + VISIBLE_SLOTS - 1));
                            } else if !recycled_from_warp && lib_delta == -1 {
                                // Desplazamiento a la izquierda (lib_offset disminuye):
                                // Corremos todos los items una posición a la derecha y cargamos el nuevo a la izquierda.
                                for i in (1..VISIBLE_SLOTS).rev() {
                                    if let Some(d) = state.library.model.row_data((i - 1) as usize) {
                                        state.library.model.set_row_data(i as usize, d);
                                    }
                                }
                                state.library.model.set_row_data(0, get_item_slint(&mode, &albums, &playlists, &mut img_s, &state.library.loader, lib_offset));
                            } else {
                                // Caso general: recarga completa (Warp, cambio de modo brusco o multi-slot)
                                for i in 0..VISIBLE_SLOTS {
                                    state.library.model.set_row_data(
                                        i as usize,
                                        get_item_slint(
                                            &mode,
                                            &albums,
                                            &playlists,
                                            &mut img_s,
                                            &state.library.loader,
                                            lib_offset + i,
                                        ),
                                    );
                                }
                            }

                        }
                    }

                    // Fondo: Solicitamos actualización diferida (Lazy Background como en Python)
                    if center_changed || recycled {
                        if let (Ok(mut bg_idx), Ok(mut bg_time)) = (state.library.last_bg_target_idx.try_borrow_mut(), state.library.last_bg_update_time.try_borrow_mut()) {
                            *bg_idx = visual_center as i32;
                            *bg_time = now;
                        }
                    }
                }
            }

            // 11. Preload window shift check (después de la física)
            // Renovación fina: cada paso solo encola los bordes nuevos con
            // prioridad, en vez de re-encolar 101 paths de golpe.
            {
                let current_center = state.interaction.swiper.borrow().lib_offset + CENTER_INDEX;
                let window_center = *state.library.preload_window_center.borrow();
                if (current_center - window_center).abs() > WINDOW_SHIFT_THRESHOLD {
                    let old_center = window_center;
                    let new_center = current_center;
                    *state.library.preload_window_center.borrow_mut() = new_center;
                    if let (Ok(mut img_s), Ok(mode)) = (
                        state.library.image_state.try_borrow_mut(),
                        state.library.current_mode.try_borrow(),
                    ) {
                        ui_utils::enqueue_new_edges(
                            old_center,
                            new_center,
                            PRELOAD_WINDOW_HALF,
                            &mode,
                            &state.library.albums.borrow(),
                            &state.library.playlists.borrow(),
                            &mut img_s,
                            &state.library.loader,
                        );
                    }
                }
            }

            // 12. (El fondo diferido ahora se ejecuta antes del early return del Paso 9)
        },
    );

    ui.run()
}
