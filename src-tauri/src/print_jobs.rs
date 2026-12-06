//! Cola de impresión remota.
//!
//! El bridge escucha en loopback, así que un celular no puede enviarle bytes directo
//! (además el navegador bloquea HTTP desde una página HTTPS). La web deja el tiquete en
//! `/api/print-jobs`, el servidor le adjunta los bytes ESC/POS y este worker los recoge con
//! el token del dispositivo para escribirlos en la impresora física del local.

use crate::adapters;
use crate::config::{self, BridgeConfig};
use crate::server::printer_connection_to_types;
use crate::types::Connection;
use base64::{engine::general_purpose, Engine};
use rust_socketio::asynchronous::{Client as SocketClient, ClientBuilder};
use rust_socketio::Payload;
use serde::Deserialize;
use std::sync::OnceLock;
use std::time::Duration;

const VERSION: &str = env!("CARGO_PKG_VERSION");
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const ACK_ATTEMPTS: u32 = 3;

/// Con el canal `/device` conectado, la cola se reconcilia por HTTP solo de vez en cuando:
/// los trabajos llegan por evento (~0,1 s) y este poll es la red de seguridad para el caso
/// raro de un evento perdido durante una reconexión.
const RECONCILE_INTERVAL: Duration = Duration::from_secs(5 * 60);
/// Sin canal (proxy que bloquea WebSocket, red del local, servidor viejo): se pregunta
/// cada 10 s. Antes era 1 s = ~86.400 peticiones al día por equipo.
const FALLBACK_POLL_INTERVAL: Duration = Duration::from_secs(10);
/// Espera antes de reintentar abrir el canal.
const CHANNEL_RETRY_INTERVAL: Duration = Duration::from_secs(30);

/// Un único cliente HTTP para todo el proceso: reutiliza la conexión TLS.
/// Antes se creaba uno nuevo en cada poll (handshake TLS completo cada segundo).
fn http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(REQUEST_TIMEOUT)
            .use_rustls_tls()
            .build()
            .unwrap_or_else(|_| reqwest::Client::new())
    })
}

#[derive(Deserialize)]
struct Envelope<T> {
    success: bool,
    data: Option<T>,
}

#[derive(Deserialize)]
struct RemoteJob {
    id: String,
    #[serde(rename = "printerId")]
    printer_id: String,
    connection: Connection,
    #[serde(rename = "bytesBase64")]
    bytes_base64: String,
    label: Option<String>,
}

fn api_url(cfg: &BridgeConfig, path: &str) -> String {
    format!("{}{}", cfg.cegel_api_base.trim_end_matches('/'), path)
}

/// Worker de impresión: canal en tiempo real con el API, con la cola HTTP como respaldo.
///
/// Camino normal: el API empuja `print:job` por Socket.IO (namespace `/device`) y el
/// bridge imprime y confirma con `print:ack`. Si el canal no está disponible se pregunta
/// por HTTP cada 10 s, así un local NUNCA se queda sin imprimir por un socket caído.
pub async fn run_worker() {
    loop {
        let cfg = config::load();
        let Some(token) = cfg.device_token.clone() else {
            tokio::time::sleep(CHANNEL_RETRY_INTERVAL).await;
            continue;
        };

        match connect_channel(&cfg, &token).await {
            Ok(client) => {
                log::info!("canal /device conectado");
                // `connect()` devuelve ANTES de que el handshake del namespace cierre
                // (verificado contra el API real: un emit inmediato se pierde). Sin esta
                // pausa, lo pendiente no se pide y el local arranca «sin trabajos».
                tokio::time::sleep(Duration::from_millis(1500)).await;
                // Al conectar se pide lo que quedó pendiente (evento perdido mientras
                // estábamos desconectados).
                let _ = client.emit("print:pending", serde_json::json!({})).await;

                loop {
                    tokio::time::sleep(RECONCILE_INTERVAL).await;
                    if let Err(err) = poll_once().await {
                        log::debug!("reconciliación de la cola: {err}");
                    }
                }
            }
            Err(err) => {
                log::warn!("canal /device no disponible ({err}); se usa la cola HTTP");
                if let Err(err) = poll_once().await {
                    // Sin red o API caído es normal en una caja: se reintenta al ciclo.
                    log::debug!("cola de impresión: {err}");
                }
                tokio::time::sleep(FALLBACK_POLL_INTERVAL).await;
            }
        }
    }
}

/// Abre el canal en tiempo real y registra los manejadores de eventos.
///
/// El token del dispositivo viaja en el handshake (`auth`), nunca en la URL.
async fn connect_channel(cfg: &BridgeConfig, token: &str) -> anyhow::Result<SocketClient> {
    cfg.validate_api_base()?;
    let base = cfg.cegel_api_base.trim_end_matches('/').to_string();
    let cfg_for_jobs = cfg.clone();

    let client = ClientBuilder::new(base)
        .namespace("/device")
        .auth(serde_json::json!({ "token": token }))
        .reconnect(true)
        .reconnect_on_disconnect(true)
        .on("print:job", move |payload, socket| {
            let cfg = cfg_for_jobs.clone();
            Box::pin(async move {
                let Some(value) = first_payload_value(payload) else {
                    return;
                };
                match serde_json::from_value::<RemoteJob>(value) {
                    Ok(job) => {
                        let outcome = print_job(&cfg, &job);
                        match &outcome {
                            Ok(()) => log::info!(
                                "impreso {} ({})",
                                job.label.as_deref().unwrap_or("job"),
                                job.id
                            ),
                            Err(err) => log::warn!(
                                "falló {} ({}): {err}",
                                job.label.as_deref().unwrap_or("job"),
                                job.id
                            ),
                        }
                        let _ = socket.emit("print:ack", ack_body(&job.id, outcome)).await;
                    }
                    Err(err) => log::warn!("trabajo de impresión ilegible: {err}"),
                }
            })
        })
        .on("printers:sync", move |_payload, socket| {
            Box::pin(async move {
                // El usuario acaba de guardar una impresora en la web: se responde con la
                // configuración viva del equipo al instante (antes: hasta 60 s).
                let live = config::load();
                let _ = socket
                    .emit(
                        "printers:report",
                        serde_json::json!({
                            "bridgeVersion": VERSION,
                            "printers": live.printers_json(),
                        }),
                    )
                    .await;
            })
        })
        .connect()
        .await?;

    Ok(client)
}

/// Primer valor del payload de un evento Socket.IO (el JSON del mensaje).
#[allow(deprecated)]
fn first_payload_value(payload: Payload) -> Option<serde_json::Value> {
    match payload {
        Payload::Text(values) => values.into_iter().next(),
        // El servidor manda JSON (Text); el resto no es un trabajo de impresión.
        Payload::String(raw) => serde_json::from_str(&raw).ok(),
        Payload::Binary(_) => None,
    }
}

/// Cuerpo del `print:ack` del canal (mismo contenido que el ack HTTP).
fn ack_body(job_id: &str, outcome: Result<(), String>) -> serde_json::Value {
    match outcome {
        Ok(()) => serde_json::json!({ "jobId": job_id, "ok": true }),
        Err(err) => serde_json::json!({
            "jobId": job_id,
            "ok": false,
            "error": err.chars().take(400).collect::<String>(),
        }),
    }
}

async fn poll_once() -> anyhow::Result<()> {
    let cfg = config::load();
    let Some(token) = cfg.device_token.clone() else {
        return Ok(());
    };

    let client = http_client();

    let res = client
        .get(api_url(&cfg, "/api/devices/print-jobs"))
        .bearer_auth(&token)
        .header("X-Bridge-Version", VERSION)
        .send()
        .await?;

    // 401 en la cola es la señal más rápida (10 s) de que el equipo fue revocado desde la
    // web: se limpia la vinculación local en vez de reintentar para siempre.
    if res.status() == reqwest::StatusCode::UNAUTHORIZED {
        config::clear_device_link("print-jobs 401").await;
        return Ok(());
    }
    if !res.status().is_success() {
        log::warn!("print-jobs HTTP {}", res.status());
        return Ok(());
    }

    let body: Envelope<serde_json::Value> = res.json().await?;
    if !body.success {
        return Ok(());
    }
    let Some(payload) = body.data else {
        return Ok(());
    };
    let Some(jobs) = payload.get("jobs").and_then(|value| value.as_array()) else {
        return Ok(());
    };

    for raw in jobs {
        // Un trabajo con forma inválida no debe tumbar el resto del lote: se confirma como
        // fallido y se sigue (si no, el servidor lo reintentaría para siempre).
        match serde_json::from_value::<RemoteJob>(raw.clone()) {
            Ok(job) => {
                let outcome = print_job(&cfg, &job);
                match &outcome {
                    Ok(()) => log::info!(
                        "impreso {} ({})",
                        job.label.as_deref().unwrap_or("job"),
                        job.id
                    ),
                    Err(err) => log::warn!(
                        "falló {} ({}): {err}",
                        job.label.as_deref().unwrap_or("job"),
                        job.id
                    ),
                }
                ack(client, &cfg, &token, &job.id, outcome).await;
            }
            Err(err) => {
                log::warn!("trabajo de impresión ilegible: {err}");
                if let Some(id) = raw.get("id").and_then(|value| value.as_str()) {
                    let detail = format!("Trabajo de impresión ilegible: {err}");
                    ack(client, &cfg, &token, id, Err(detail)).await;
                }
            }
        }
    }

    Ok(())
}

/// Imprime un trabajo. La conexión viaja en el propio job (la conoce el servidor), así que
/// la impresora no tiene que estar «configurada» en este bridge.
fn print_job(cfg: &BridgeConfig, job: &RemoteJob) -> Result<(), String> {
    let bytes = general_purpose::STANDARD
        .decode(job.bytes_base64.as_bytes())
        .map_err(|e| format!("bytesBase64 inválido: {e}"))?;
    if bytes.is_empty() {
        return Err("payload vacío".into());
    }

    let connection = resolve_connection(cfg, job);
    adapters::send_bytes(&connection, &bytes).map_err(|e| e.to_string())
}

fn resolve_connection(cfg: &BridgeConfig, job: &RemoteJob) -> Connection {
    let has_explicit = job.connection.vendor_id.is_some()
        || job.connection.host.is_some()
        || job.connection.path.is_some();

    if has_explicit {
        return job.connection.clone();
    }

    match cfg.find_printer(&job.printer_id) {
        Some(printer) => printer_connection_to_types(printer),
        // Sin datos de conexión y sin impresora local: se intenta USB genérico para que el
        // error que llegue al ack sea el del adaptador y no un «no encontrada» opaco.
        None => job.connection.clone(),
    }
}

async fn ack(
    client: &reqwest::Client,
    cfg: &BridgeConfig,
    token: &str,
    job_id: &str,
    outcome: Result<(), String>,
) {
    let body = match outcome {
        Ok(()) => serde_json::json!({ "ok": true }),
        Err(err) => serde_json::json!({
            "ok": false,
            "error": err.chars().take(400).collect::<String>(),
        }),
    };
    let url = api_url(cfg, &format!("/api/devices/print-jobs/{job_id}/ack"));

    for attempt in 1..=ACK_ATTEMPTS {
        match client
            .post(&url)
            .bearer_auth(token)
            .header("X-Bridge-Version", VERSION)
            .json(&body)
            .send()
            .await
        {
            Ok(res) if res.status().is_success() => return,
            Ok(res) => log::warn!("ack HTTP {} (intento {attempt})", res.status()),
            Err(err) => log::warn!("ack error: {err} (intento {attempt})"),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
    log::error!("no se pudo confirmar el trabajo {job_id}; el servidor lo reintentará");
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Payload REAL de `GET /api/devices/print-jobs` (capturado contra la app completa).
    /// Fija el contrato con el API: si cambia un nombre de campo, este test lo delata en vez
    /// de descubrirlo con la impresora del local sin imprimir.
    const CLAIM_PAYLOAD: &str = r#"{
      "success": true,
      "message": "1 trabajo(s) de impresión",
      "data": {
        "jobs": [
          {
            "id": "6adfb50544911198a73b8960",
            "printerId": "6adfb50544911198a73b895a",
            "connection": { "type": "usb", "vendorId": "0471", "productId": "0055" },
            "bytesBase64": "G0AbRRt0Ew==",
            "label": "invoice:6adfb50544911198a73b895f"
          }
        ]
      }
    }"#;

    #[test]
    fn parsea_la_cola_tal_como_la_manda_el_api() {
        let body: Envelope<serde_json::Value> = serde_json::from_str(CLAIM_PAYLOAD).unwrap();
        assert!(body.success);

        let jobs = body
            .data
            .unwrap()
            .get("jobs")
            .and_then(|value| value.as_array())
            .unwrap()
            .clone();
        assert_eq!(jobs.len(), 1);

        let job: RemoteJob = serde_json::from_value(jobs[0].clone()).unwrap();
        assert_eq!(job.id, "6adfb50544911198a73b8960");
        assert_eq!(job.printer_id, "6adfb50544911198a73b895a");
        assert_eq!(
            job.label.as_deref(),
            Some("invoice:6adfb50544911198a73b895f")
        );
        assert!(matches!(
            job.connection.conn_type,
            crate::types::ConnectionType::Usb
        ));
        assert_eq!(job.connection.vendor_id.as_deref(), Some("0471"));
        assert_eq!(job.connection.product_id.as_deref(), Some("0055"));
        assert!(!general_purpose::STANDARD
            .decode(job.bytes_base64.as_bytes())
            .unwrap()
            .is_empty());
    }

    #[test]
    fn un_job_ilegible_no_arrastra_al_resto_del_lote() {
        let raw = serde_json::json!({ "id": "job-1", "printerId": "p1" });
        assert!(serde_json::from_value::<RemoteJob>(raw).is_err());
    }
}
