#[allow(unused_imports)]
use anyhow::{anyhow, Context, Result};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, OnceLock};
use tokio::sync::Mutex;

/// Config persistida en ~/.cegel/bridge.json
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct BridgeConfig {
    pub port: u16,
    #[serde(default)]
    pub allowed_origins: Vec<String>,
    #[serde(default)]
    pub paired_business_id: Option<String>,
    /// Token de dispositivo (Bearer) entregado por el backend al confirmar pairing.
    /// Se persiste en claro; el backend sólo guarda su SHA-256.
    #[serde(default)]
    pub device_token: Option<String>,
    #[serde(default = "default_device_id")]
    pub device_id: String,
    /// URL base del backend de Cegel. Configurable para entornos staging.
    #[serde(default = "default_api_base")]
    pub cegel_api_base: String,
    /// Impresoras configuradas localmente por el bridge.
    #[serde(default)]
    pub printers: Vec<PrinterConfig>,
}

/// Configuración de una impresora gestionada por el bridge.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrinterConfig {
    pub id: String,
    pub name: String,
    /// Ancho del papel en mm: 80 o 58.
    #[serde(default = "default_paper_width")]
    pub paper_width_mm: u8,
    /// Pin del cajón monedero (0 = sin cajón, 2 o 5).
    #[serde(default)]
    pub drawer_pin: u8,
    /// Conexión detectada automáticamente por el bridge.
    pub connection: PrinterConnectionConfig,
    /// Si está Online según último test.
    #[serde(default)]
    pub online: bool,
}

/// Conexión detectada por el bridge (el usuario no la ingresa manualmente).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrinterConnectionConfig {
    #[serde(rename = "type")]
    pub conn_type: String, // "usb", "network", "serial", "winspool"
    pub host: Option<String>,
    pub port: Option<u16>,
    #[serde(rename = "vendorId")]
    pub vendor_id: Option<String>,
    #[serde(rename = "productId")]
    pub product_id: Option<String>,
    pub path: Option<String>,
}

fn default_paper_width() -> u8 {
    80
}

fn default_device_id() -> String {
    uuid::Uuid::new_v4().to_string()
}

fn default_api_base() -> String {
    "https://api.cegel.app".to_string()
}

impl Default for BridgeConfig {
    fn default() -> Self {
        #[allow(unused_mut)]
        let mut allowed: Vec<String> = vec![
            "https://www.cegel.app".into(),
            "https://cegel.app".into(),
            "tauri://localhost".into(),
        ];
        // Orígenes de desarrollo solo en debug builds.
        #[cfg(debug_assertions)]
        {
            allowed.push("http://localhost:1420".into());
            allowed.push("http://127.0.0.1:1420".into());
            allowed.push("http://localhost:5173".into());
            allowed.push("http://127.0.0.1:5173".into());
        }
        Self {
            port: 9101,
            allowed_origins: allowed,
            paired_business_id: None,
            device_token: None,
            device_id: default_device_id(),
            cegel_api_base: default_api_base(),
            printers: Vec::new(),
        }
    }
}

impl BridgeConfig {
    /// Valida que la URL del backend sea HTTPS (excepto en debug builds).
    pub fn validate_api_base(&self) -> Result<()> {
        #[cfg(not(debug_assertions))]
        if !self.cegel_api_base.starts_with("https://") {
            return Err(anyhow!(
                "cegel_api_base debe usar HTTPS en producción (actual: {})",
                self.cegel_api_base
            ));
        }
        Ok(())
    }
}

pub fn config_dir() -> Result<PathBuf> {
    let base = dirs::home_dir().context("no se pudo determinar HOME")?;
    let dir = base.join(".cegel");
    if !dir.exists() {
        fs::create_dir_all(&dir).context("no se pudo crear ~/.cegel")?;
        // Permisos restrictivos: solo el usuario actual puede acceder.
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));
        }
    }
    Ok(dir)
}

pub fn config_path() -> Result<PathBuf> {
    Ok(config_dir()?.join("bridge.json"))
}

pub fn load() -> BridgeConfig {
    match config_path().and_then(|p| {
        if !p.exists() {
            return Ok(BridgeConfig::default());
        }
        let raw = fs::read_to_string(&p)?;
        let cfg: BridgeConfig = serde_json::from_str(&raw)?;
        Ok(merge_with_defaults(cfg))
    }) {
        Ok(cfg) => cfg,
        Err(err) => {
            log::warn!("usando config por defecto ({err})");
            BridgeConfig::default()
        }
    }
}

fn merge_with_defaults(mut cfg: BridgeConfig) -> BridgeConfig {
    let defaults = BridgeConfig::default();
    for origin in defaults.allowed_origins {
        if !cfg
            .allowed_origins
            .iter()
            .any(|existing| existing == &origin)
        {
            cfg.allowed_origins.push(origin);
        }
    }
    cfg
}

/// Configuración vigente del proceso.
///
/// El HTTP server y el heartbeat tienen que ver LO MISMO: si el heartbeat leyera sólo el
/// disco, un fallo al guardar `bridge.json` (antivirus, carpeta protegida…) dejaría la
/// impresora funcionando en memoria pero invisible para la web — el síntoma «la configuré
/// en el bridge y no aparece en Impresoras».
static LIVE: OnceLock<Arc<Mutex<BridgeConfig>>> = OnceLock::new();

/// Registra la configuración viva (la misma que sirve el HTTP server).
pub fn set_live(cfg: Arc<Mutex<BridgeConfig>>) {
    let _ = LIVE.set(cfg);
}

fn live() -> Option<Arc<Mutex<BridgeConfig>>> {
    LIVE.get().cloned()
}

/// Config vigente: la de memoria si el server ya arrancó, si no la del disco.
pub async fn snapshot() -> BridgeConfig {
    match live() {
        Some(cfg) => cfg.lock().await.clone(),
        None => load(),
    }
}

/// Refleja en memoria un cambio ya persistido desde fuera del HTTP server
/// (comandos de la UI de Tauri, pairing, unpair).
pub async fn sync_live(cfg: BridgeConfig) {
    if let Some(live) = live() {
        *live.lock().await = cfg;
    }
}

/// Olvida la vinculación local cuando el API rechaza el token (401).
///
/// Pasa cuando el negocio revoca el equipo desde la web: el bridge se quedaba con su token,
/// seguía mostrando «Vinculado: Sí» y por eso el botón de vincular —y el código— no volvían a
/// aparecer. Aquí se limpia la credencial y la UI (que refresca cada 5 s) ofrece vincular otra
/// vez. Las impresoras configuradas se conservan: son del local, no de la vinculación.
pub async fn clear_device_link(reason: &str) {
    let mut cfg = load();
    if cfg.device_token.is_none() {
        return;
    }
    log::warn!("token del dispositivo rechazado ({reason}): se limpia la vinculación local");
    cfg.device_token = None;
    cfg.paired_business_id = None;
    if let Err(e) = save(&cfg) {
        log::error!("no se pudo guardar bridge.json sin token: {e}");
    }
    sync_live(cfg).await;
}

pub fn save(cfg: &BridgeConfig) -> Result<()> {
    let path = config_path()?;
    let raw = serde_json::to_string_pretty(cfg)?;
    fs::write(&path, raw).context("no se pudo escribir bridge.json")?;
    // device_token es secreto: restringir permisos a 0600 (solo el dueño lee/escribe).
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
            .context("no se pudo restringir permisos de bridge.json")?;
    }
    Ok(())
}

// ─── Printer management helpers ─────────────────────────────────────────────

impl BridgeConfig {
    /// Impresoras configuradas en el formato que espera el API (el mismo del heartbeat).
    ///
    /// Vive aquí y no en `pairing.rs` porque ahora lo usan DOS caminos: el heartbeat HTTP
    /// y el evento `printers:report` del canal `/device`. Duplicar el mapeo fue justo lo
    /// que dejó desincronizados los campos cuando se agregó `online`.
    pub fn printers_json(&self) -> serde_json::Value {
        serde_json::Value::Array(
            self.printers
                .iter()
                .map(|p| {
                    serde_json::json!({
                        "id": p.id,
                        "name": p.name,
                        "paperWidthMm": p.paper_width_mm,
                        "drawerPin": p.drawer_pin,
                        "connection": p.connection,
                        "online": p.online,
                    })
                })
                .collect(),
        )
    }

    pub fn find_printer(&self, id: &str) -> Option<&PrinterConfig> {
        self.printers.iter().find(|p| p.id == id)
    }

    pub fn find_printer_mut(&mut self, id: &str) -> Option<&mut PrinterConfig> {
        self.printers.iter_mut().find(|p| p.id == id)
    }

    pub fn add_printer(&mut self, mut printer: PrinterConfig) {
        if printer.id.is_empty() {
            printer.id = uuid::Uuid::new_v4().to_string();
        }
        self.printers.push(printer);
    }

    pub fn remove_printer(&mut self, id: &str) -> bool {
        log::info!(
            "remove_printer id={id}, printers_in_mem={}",
            self.printers.len()
        );
        for p in &self.printers {
            log::debug!("  existing: id='{}' vs request='{id}'", p.id);
        }
        let len_before = self.printers.len();
        self.printers.retain(|p| p.id != id);
        let removed = self.printers.len() < len_before;
        log::info!(
            "remove_printer removed={removed}, remaining={}",
            self.printers.len()
        );
        removed
    }
}

/// Genera un ticket de prueba ESC/POS (80mm o 58mm).
/// Restaura la configuración respaldada antes de una actualización si la actual falta.
///
/// Una actualización no debería tocar `~/.cegel/bridge.json`, pero si algo saliera mal
/// (instalador que reemplaza el directorio del usuario, escritura a medias) el local
/// quedaría SIN impresoras y SIN token — es decir, sin imprimir y con alguien del local
/// teniendo que volver a vincular. Este respaldo lo evita: se restaura y se sigue
/// imprimiendo con lo que había.
pub fn restore_backup() -> bool {
    let Ok(path) = config_path() else {
        return false;
    };
    let backup = path.with_extension("json.pre-update");
    if !backup.exists() {
        return false;
    }

    // Sólo se restaura si la config actual está ausente o vacía (sin impresoras y sin
    // token). Si el local ya está configurado, el respaldo se ignora.
    let needs_restore = match fs::read_to_string(&path) {
        Ok(raw) => match serde_json::from_str::<BridgeConfig>(&raw) {
            Ok(cfg) => cfg.printers.is_empty() && cfg.device_token.is_none(),
            Err(_) => true,
        },
        Err(_) => true,
    };
    if !needs_restore {
        return false;
    }

    match fs::copy(&backup, &path) {
        Ok(_) => {
            log::warn!(
                "config ausente o vacía: restaurada desde {}",
                backup.display()
            );
            true
        }
        Err(err) => {
            log::error!("no se pudo restaurar la config: {err}");
            false
        }
    }
}

pub fn generate_test_ticket(paper_width_mm: u8, open_drawer: bool) -> Vec<u8> {
    let mut buf: Vec<u8> = Vec::new();

    // Init
    buf.extend_from_slice(&[0x1B, 0x40]); // ESC @

    // Alineación centro
    buf.extend_from_slice(&[0x1B, 0x61, 0x01]);

    // Encabezado
    buf.extend_from_slice(b"\n");
    buf.extend_from_slice(b"==== CEGEL PRINT BRIDGE ====\n");
    buf.extend_from_slice(b"   Ticket de prueba\n");
    buf.extend_from_slice(b"\n");

    // Alineación izquierda
    buf.extend_from_slice(&[0x1B, 0x61, 0x00]);

    let line = if paper_width_mm <= 58 {
        "--------------------------------".as_bytes()
    } else {
        "------------------------------------------------".as_bytes()
    };
    buf.extend_from_slice(line);
    buf.extend_from_slice(b"\n");

    buf.extend_from_slice(b"Fecha : ");
    buf.extend_from_slice(chrono_now().as_bytes());
    buf.extend_from_slice(b"\n");
    buf.extend_from_slice(format!("Papel : {} mm\n", paper_width_mm).as_bytes());
    buf.extend_from_slice(b"Estado: Conexion exitosa\n");
    buf.extend_from_slice(line);
    buf.extend_from_slice(b"\n\n");

    // Centro
    buf.extend_from_slice(&[0x1B, 0x61, 0x01]);
    buf.extend_from_slice(b"TODO FUNCIONA CORRECTAMENTE\n");
    buf.extend_from_slice(b"La impresora esta lista para\n");
    buf.extend_from_slice(b"imprimir recibos y facturas.\n");
    buf.extend_from_slice(b"\n");

    buf.extend_from_slice(line);
    buf.extend_from_slice(b"\n");

    // Abrir cajón si se pidió
    if open_drawer {
        // Pulso pin 2 (común)
        buf.extend_from_slice(&[0x1B, 0x70, 0x00, 0x19, 0xFF]);
    }

    // Cortar
    buf.extend_from_slice(b"\n\n\n\n");
    buf.extend_from_slice(&[0x1D, 0x56, 0x00]); // GS V 0 (full cut)

    buf
}

fn chrono_now() -> String {
    // Fecha/hora simple sin depender de chrono crate
    use std::time::SystemTime;
    let now = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default();
    let secs = now.as_secs();
    // Calcular fecha aproximada
    let days = secs / 86400;
    let time_of_day = secs % 86400;
    let hours = time_of_day / 3600;
    let minutes = (time_of_day % 3600) / 60;
    // Fecha simple: 2024-01-01 + days
    let y = 2024 + (days / 365) as i64;
    let remaining = days % 365;
    let m = (remaining / 30) + 1;
    let d = (remaining % 30) + 1;
    format!(
        "{:04}-{:02}-{:02} {:02}:{:02}",
        y,
        m.clamp(1, 12),
        d.clamp(1, 28),
        hours,
        minutes
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    /// La config que sirve la UI es la misma que reporta el heartbeat, aunque el guardado en
    /// disco falle (antivirus, carpeta protegida): antes el heartbeat leía sólo el archivo y
    /// la impresora quedaba invisible para la web.
    #[tokio::test]
    async fn snapshot_usa_la_config_viva_aunque_el_disco_no_la_tenga() {
        let live = Arc::new(Mutex::new(BridgeConfig::default()));
        set_live(live.clone());

        {
            let mut guard = live.lock().await;
            guard.printers.push(PrinterConfig {
                id: "printer-1".into(),
                name: "CEGEL".into(),
                paper_width_mm: 80,
                drawer_pin: 2,
                connection: PrinterConnectionConfig {
                    conn_type: "usb".into(),
                    host: None,
                    port: None,
                    vendor_id: Some("0471".into()),
                    product_id: Some("0055".into()),
                    path: None,
                },
                online: true,
            });
        }

        let snapshot = snapshot().await;
        assert_eq!(snapshot.printers.len(), 1);
        assert_eq!(snapshot.printers[0].name, "CEGEL");
    }
}
