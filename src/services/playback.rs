//! Servicio de polling del estado del reproductor.
//!
//! Hace GET `/status` al backend en un hilo dedicado. En modo de bajo consumo
//! (logo de espera visible) baja a 5 s; en uso normal vuelve a 1 s, aunque
//! la salida siga siendo "streaming".
//! El estado recibido se envía al canal `status_tx` para que el timer
//! principal actualice la UI (metadata, barra de progreso, botones,
//! y watchdog de inactividad).
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::time::Duration;
use crate::api;
use crate::config::{STATUS_POLL_NORMAL_MS, STATUS_POLL_STREAMING_MS};

pub fn spawn_status_poller(
    api_url: &str,
    status_tx: mpsc::Sender<api::PlayerStatus>,
    low_power: std::sync::Arc<AtomicBool>,
) {
    let api_url = api_url.to_string();
    std::thread::spawn(move || {
        let mut interval = Duration::from_millis(STATUS_POLL_NORMAL_MS);
        loop {
            match api::get_real_status(&api_url) {
                Ok(status) => {
                    let streaming = status.is_streaming_audio();
                    let _ = status_tx.send(status);

                    let next = Duration::from_millis(
                        if streaming && low_power.load(Ordering::Relaxed) {
                            STATUS_POLL_STREAMING_MS
                        } else {
                            STATUS_POLL_NORMAL_MS
                        },
                    );
                    if next != interval {
                        log::info!(
                            "Status poll: intervalo {} ms (streaming={}, low_power={})",
                            next.as_millis(),
                            streaming,
                            low_power.load(Ordering::Relaxed)
                        );
                        interval = next;
                    }
                }
                Err(e) => {
                    log::debug!("Status poll: error de red: {}", e);
                    interval = Duration::from_millis(
                        if low_power.load(Ordering::Relaxed) {
                            STATUS_POLL_STREAMING_MS
                        } else {
                            STATUS_POLL_NORMAL_MS
                        },
                    );
                }
            }
            std::thread::sleep(interval);
        }
    });
}
