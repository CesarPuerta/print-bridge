//! Auto-actualización del Print Bridge.
//!
//! POR QUÉ: hoy cada local tiene que instalar a mano la versión nueva. Con decenas de
//! equipos eso significa que la flota se queda atrás y que un arreglo de impresión no
//! llega a quien lo necesita.
//!
//! CÓMO: el endpoint del updater **no** es el `latest.json` de GitHub, sino nuestro API
//! (`GET /api/devices/bridge-update`, con el token del equipo). Así el servidor decide:
//!   - a qué porcentaje de equipos se les ofrece (canary estable por equipo),
//!   - cuándo se frena un despliegue malo (rollout en 0) sin tocar el release,
//!   - qué versión es mínima obligatoria.
//!
//! El binario igual se verifica con la firma minisign (`pubkey` en tauri.conf.json): si el
//! archivo no es el que firmamos, no se instala y el equipo sigue como estaba.
//!
//! NADA de la configuración del local (impresoras, token, negocio) vive en el paquete de
//! la app: está en `~/.cegel/bridge.json`. Aun así, antes de instalar se guarda un respaldo
//! y al arrancar se restaura si por alguna razón faltara (ver `config::restore_backup`).
use std::sync::Mutex;
use std::time::Duration;

use tauri::AppHandle;
use tauri_plugin_updater::UpdaterExt;

const VERSION: &str = env!("CARGO_PKG_VERSION");
/// Primera consulta: se espera a que la app termine de arrancar y de vincularse.
const FIRST_CHECK_DELAY: Duration = Duration::from_secs(90);
/// Después, cada 6 horas (el servidor decide si hay algo que ofrecer).
const CHECK_INTERVAL: Duration = Duration::from_secs(6 * 60 * 60);

/// Última oferta que respondió el API. Se usa al instalar si la reconsulta falla: el botón
/// ya se pintó con esos datos y no tiene sentido fallar por un corte momentáneo de red.
/// `rustls`/`reqwest` siguen verificando la firma del manifiesto antes de instalar.
static LAST_OFFER: Mutex<Option<UpdateOffer>> = Mutex::new(None);

fn remember_offer(offer: Option<&UpdateOffer>) {
    if let Ok(mut slot) = LAST_OFFER.lock() {
        *slot = offer.cloned();
    }
}

/// Oferta recordada (la del último chequeo exitoso).
pub fn cached_offer() -> Option<UpdateOffer> {
    LAST_OFFER.lock().ok().and_then(|slot| slot.clone())
}

/// Actualización que ofrece el servidor para este equipo.
#[derive(Clone, serde::Serialize)]
pub struct UpdateOffer {
    pub version: String,
    pub notes: Option<String>,
    /// URL del manifiesto firmado (sólo la usa Rust; no se muestra en la UI).
    #[serde(skip)]
    pub manifest: String,
}

/// Lanza el chequeo periódico en segundo plano. Nunca bloquea el arranque ni el worker de
/// impresión: si el API no responde, se reintenta en el siguiente ciclo.
pub fn spawn_update_checker(_app: AppHandle) {
    tauri::async_runtime::spawn(async move {
        tokio::time::sleep(FIRST_CHECK_DELAY).await;
        loop {
            match fetch_offer().await {
                Ok(Some(offer)) => log::info!("actualización {} disponible", offer.version),
                Ok(None) => log::debug!("sin actualizaciones"),
                Err(err) => log::debug!("consulta de actualización: {err}"),
            }
            tokio::time::sleep(CHECK_INTERVAL).await;
        }
    });
}

/// Copia la configuración antes de tocar el binario.
///
/// La config vive en `~/.cegel/bridge.json` (fuera del paquete de la app), así que una
/// actualización NO la borra; este respaldo cubre el caso raro de un instalador que
/// reemplace el directorio del usuario o una escritura a medias.
pub fn backup_config() {
    let Ok(path) = crate::config::config_path() else {
        return;
    };
    if !path.exists() {
        return;
    }
    let backup = path.with_extension("json.pre-update");
    match std::fs::copy(&path, &backup) {
        Ok(bytes) => log::info!("respaldo de config en {} ({bytes} B)", backup.display()),
        Err(err) => log::warn!("no se pudo respaldar la config: {err}"),
    }
}

/// Pregunta al API si hay actualización para este equipo (no instala nada).
pub async fn fetch_offer() -> anyhow::Result<Option<UpdateOffer>> {
    let cfg = crate::config::load();
    let Some(token) = cfg.device_token.clone() else {
        return Ok(None); // equipo sin vincular: no hay política que consultar
    };
    cfg.validate_api_base()?;

    let url = format!(
        "{}/api/devices/bridge-update",
        cfg.cegel_api_base.trim_end_matches('/')
    );
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(15))
        .use_rustls_tls()
        .build()?;

    let response = client
        .get(&url)
        .bearer_auth(&token)
        .header("X-Bridge-Version", VERSION)
        .send()
        .await?;
    /*
     * 401 = el equipo fue revocado (o lo reemplazó otro al vincularse). Aquí también hay que
     * olvidar la vinculación: esta es la PRIMERA pantalla que el usuario mira («Buscar
     * actualización») y antes se quedaba mostrando «Desvincular equipo» con un
     * «bridge-update HTTP 401 Unauthorized» que no dice qué hacer.
     */
    if response.status() == reqwest::StatusCode::UNAUTHORIZED {
        crate::config::clear_device_link("bridge-update 401").await;
        anyhow::bail!(
            "Este equipo ya no está vinculado al negocio. Vuelve a vincularlo con el código nuevo"
        );
    }
    if !response.status().is_success() {
        anyhow::bail!(
            "El servidor respondió {} al buscar actualización",
            response.status()
        );
    }

    let body: serde_json::Value = response.json().await?;
    let Some(update) = body
        .pointer("/data/update")
        .filter(|value| !value.is_null())
    else {
        remember_offer(None);
        return Ok(None); // «sigue como estás»
    };

    let manifest = update
        .get("url")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    if manifest.is_empty() {
        remember_offer(None);
        return Ok(None);
    }

    let offer = UpdateOffer {
        version: update
            .get("version")
            .and_then(|value| value.as_str())
            .unwrap_or("?")
            .to_string(),
        notes: update
            .get("notes")
            .and_then(|value| value.as_str())
            .map(str::to_string),
        manifest,
    };
    remember_offer(Some(&offer));
    Ok(Some(offer))
}

/// Comprueba la versión publicada SIN depender de la vinculación.
///
/// El API decide la política por equipo (canary, versión mínima), pero para eso hace falta el
/// token. Un equipo desvinculado se quedaba diciendo «estás en la última versión» aunque
/// hubiera una nueva: nadie podía actualizarlo ni desde el propio equipo. Aquí se consulta el
/// release público (endpoint de `tauri.conf.json`) y la firma se verifica igual antes de
/// instalar.
pub async fn check_public(app: &AppHandle) -> anyhow::Result<Option<UpdateOffer>> {
    let updater = app.updater_builder().build()?;
    let Some(update) = updater.check().await? else {
        return Ok(None);
    };
    Ok(Some(UpdateOffer {
        version: update.version.clone(),
        notes: update.body.clone(),
        // Vacío = al instalar se usan los endpoints de `tauri.conf.json`.
        manifest: String::new(),
    }))
}

/// Descarga e instala la actualización ofrecida y reinicia la app.
pub async fn install(app: &AppHandle, offer: &UpdateOffer) -> anyhow::Result<()> {
    // Antes de tocar nada: respaldo de la configuración del local (impresoras, token).
    backup_config();

    log::info!("instalando {}", offer.version);

    // Oferta del API: su manifiesto. Oferta del release público: los endpoints del config.
    let updater = if offer.manifest.trim().is_empty() {
        app.updater_builder().build()?
    } else {
        let endpoint: tauri::Url = offer.manifest.parse()?;
        app.updater_builder().endpoints(vec![endpoint])?.build()?
    };

    let Some(found) = updater.check().await? else {
        log::info!("el manifiesto no ofrece una versión más nueva");
        return Ok(());
    };

    // La firma se valida con la `pubkey` de tauri.conf.json antes de ejecutar nada: si el
    // archivo no es el que firmamos, esto falla y el equipo sigue con su versión actual.
    found
        .download_and_install(
            |chunk, total| log::debug!("actualización: {chunk} B de {total:?}"),
            || log::info!("actualización descargada; reiniciando"),
        )
        .await?;

    // El tique en curso se pierde (se reimprime): se reinicia para que quede la versión
    // nueva corriendo desde ya, sin depender de que alguien apague el equipo.
    app.restart();
}
