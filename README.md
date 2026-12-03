# Cegel Print Bridge

Daemon local (escritorio) que recibe trabajos ESC/POS enviados por la web app de Cegel (`www.cegel.app`) y los envía a la impresora térmica conectada al equipo. También acciona el cajón monedero (drawer kick).

Construido con **Tauri 2 + Rust**. Ligero (~10 MB), corre en segundo plano en la bandeja del sistema y arranca automáticamente con el equipo.

---

## Tabla de contenidos

- [Arquitectura](#arquitectura)
- [Endpoints HTTP](#endpoints-http)
- [Instalación para usuarios finales (cajeros)](#instalación-para-usuarios-finales-cajeros)
  - [macOS](#macos)
  - [Windows](#windows)
  - [Linux](#linux)
- [Configuración inicial / vinculación](#configuración-inicial--vinculación)
- [Setup de desarrollo](#setup-de-desarrollo)
- [Build & distribución sin pagar certificados](#build--distribución-sin-pagar-certificados)
- [Convenciones de código](#convenciones-de-código)

---

## Arquitectura

```
Web app (www.cegel.app)  ─►  HTTP POST http://127.0.0.1:9101/print
                                       │
                                       ▼
                          ┌────────────────────────┐
                          │  Cegel Print Bridge    │  (esta app, Rust)
                          │  ─ axum HTTP server    │
                          │  ─ worker de cola      │
                          │    (GET /api/devices/  │
                          │     print-jobs)        │
                          │  ─ adapters/usb,tcp,   │
                          │     serial             │
                          └───────────┬────────────┘
                                      ▼
                          Impresora térmica ESC/POS
```

El backend de Cegel genera los bytes ESC/POS (incluyendo QR DIAN, corte y pulso del cajón) y los devuelve en `base64`. El bridge sólo es transporte.

### Dos caminos de impresión

1. **Mismo equipo (PC de la caja):** la web detecta el bridge en loopback y hace `POST /print` directo (inmediato).
2. **Celular, tablet u otro computador:** no pueden hablar con `127.0.0.1` del equipo de la caja (y una página HTTPS no puede hacer `fetch` a HTTP local). La web deja el tiquete en la cola del API (`POST /api/print-jobs`), el servidor le adjunta los bytes y este bridge los recibe y confirma el resultado.

### Cómo recibe los trabajos (v0.9)

El bridge mantiene **un canal abierto** con el API (Socket.IO, namespace `/device`, autenticado con el token del dispositivo en el handshake):

| Dirección    | Evento            | Para qué                                                    |
| ------------ | ----------------- | ----------------------------------------------------------- |
| API → bridge | `print:job`       | Llega el tique al instante (~0,1 s) cuando la caja cobra    |
| bridge → API | `print:ack`       | Confirma si salió o no (la web lo ve sin sondear)           |
| API → bridge | `printers:sync`   | «Sincroniza ahora»: el local guardó una impresora en la web |
| bridge → API | `printers:report` | Responde con la configuración viva del equipo               |
| bridge → API | `print:pending`   | Al conectar: "mándame lo que quedó pendiente"               |

**Red de seguridad (importante):** la cola HTTP (`GET /api/devices/print-jobs`) sigue existiendo. Se usa al conectar y luego cada 5 minutos como reconciliación, y pasa a **cada 10 s** si el canal no está disponible (proxy que bloquea WebSocket, red del local, API viejo). Un socket caído **nunca** deja un local sin imprimir.

Antes de la v0.9 el bridge preguntaba cada **1 segundo** (24/7): ~86.400 peticiones al día por equipo, el 52 % del tráfico del servicio y ~52 MB diarios por local. Con el canal, en reposo sólo queda el ping/pong (~0,06 MB/día).

### La ventana de la app

La ventana mide 480×560 y no se redimensiona (es una utilidad de bandeja), así que la
interfaz está pensada para caber **sin scroll** y para verse bien hasta 320 px:

- **Cabecera**: nombre + estado en una píldora (Activo/Detenido). El detalle técnico
  (puerto, IDs) vive en «Detalles técnicos», colapsado.
- **Impresoras**: contador y botón «＋ Agregar» en la cabecera de la tarjeta; cada
  impresora con Probar / Editar / Eliminar (objetivos táctiles de 40 px).
- **Actualización**: versión actual + «Buscar actualización». Si hay una versión nueva
  aparece «Actualizar a vX» con la nota del release.
- **Vinculación**: cuando el equipo no está vinculado, la tarjeta con el código aparece
  arriba; el botón inferior desaparece al generarlo.

### Qué se conserva al actualizar

La configuración del local (impresoras, cajón, token del equipo y negocio) vive en
`~/.cegel/bridge.json`, **fuera del paquete de la app**: instalar una versión nueva no la
toca. Además, antes de instalar se guarda `bridge.json.pre-update` y, si al arrancar la
config está ausente o vacía, se restaura sola (`config::restore_backup`). Es decir: una
actualización no puede dejar el local sin impresoras ni obligar a vincular de nuevo.

### Auto-actualización

El bridge consulta `GET /api/devices/bridge-update` (con su token) a los 90 s de arrancar y cada 6 horas. La respuesta la decide el servidor —versión objetivo, porcentaje de despliegue y versión mínima—, así que se puede hacer canary por equipo o frenar un release malo sin tocar GitHub. Si hay actualización, descarga el manifiesto firmado (minisign) y se reinicia con la versión nueva.

Requisitos en el release: `bundle.createUpdaterArtifacts` (ya activo) y el secret `TAURI_SIGNING_PRIVATE_KEY` (+ `TAURI_SIGNING_PRIVATE_KEY_PASSWORD`) en GitHub. La llave pública vive en `tauri.conf.json` (`plugins.updater.pubkey`).

El servidor sólo encola si hay un equipo con heartbeat reciente (≤2 min) que reporte esa impresora; si no, responde 409 y la web abre el comprobante imprimible. Un trabajo reclamado que no se confirma vuelve a la cola (máx. 3 intentos) y se purga a las 24 h.

---

## Endpoints HTTP

Expuestos en `127.0.0.1:9101` (loopback únicamente, jamás expuesto a la red):

| Método | Ruta           | Descripción                                                                |
| ------ | -------------- | -------------------------------------------------------------------------- |
| `GET`  | `/health`      | Devuelve `{ ok, version, paired, businessId, deviceId }`.                  |
| `POST` | `/print`       | Imprime un ticket. Body: `{ bytesBase64, connection, printerId, label? }`. |
| `POST` | `/drawer-kick` | Abre el cajón. Mismo body que `/print` (bytes = `ESC p m`).                |

CORS permite por defecto `https://www.cegel.app`, `https://cegel.app`, `http://localhost:5173` y `http://127.0.0.1:5173`.

Todas las peticiones a `/print` y `/drawer-kick` deben enviar el header `X-Cegel-Business: <businessId>`. Si el bridge está vinculado a un negocio distinto, responde **403**. Esto evita que un cajero logueado en otra cuenta dispare la impresora del local equivocado.

### Forma de `connection`

```json
{ "type": "network", "host": "192.168.1.50", "port": 9100 }
{ "type": "usb", "vendorId": "04b8", "productId": "0e15" }
{ "type": "serial", "path": "/dev/tty.usbserial", "baudRate": 9600 }
```

---

## Instalación para usuarios finales (cajeros)

El bridge se instala **una sola vez en cada equipo** que tenga impresora térmica conectada. No se instala en celulares ni en computadores que sólo usan la web sin imprimir.

Descargar siempre el instalador desde `https://www.cegel.app/descargas` (o el link directo que entregue soporte).

### macOS

1. Descargar `Cegel Print Bridge_0.x.x_aarch64.dmg` desde [github.com/CesarPuerta/print-bridge/releases](https://github.com/CesarPuerta/print-bridge/releases)
2. Doble clic en el DMG → arrastrar **Cegel Print Bridge** a **Aplicaciones**
3. Si macOS lo bloquea con _"está dañado y no puede abrirse"_, ejecutar en Terminal:
   ```bash
   xattr -cr /Applications/Cegel\ Print\ Bridge.app
   ```
4. Primera ejecución: **clic derecho** sobre la app → **Abrir** → en el diálogo, **Abrir**
5. Conceder permisos de red local cuando macOS pregunte (requerido para `127.0.0.1:9101`)
6. Verificar: el ícono aparece en la barra de menús → "Estado: Activo"

### Windows

1. Descargar `Cegel Print Bridge_0.x.x_x64-setup.exe`
2. Doble clic → si SmartScreen bloquea: **Más información → Ejecutar de todos modos**
3. Seguir el instalador (NSIS), marcar "Iniciar con Windows"
4. Verificar: ícono en la bandeja del sistema (junto al reloj) → "Estado: Activo"

> ⚠️ **Si la app muestra "Servidor no responde" en Windows**, ver [Troubleshooting Windows](#troubleshooting-windows).

#### Driver USB para impresoras térmicas en Windows

Muchas impresoras POS chinas (GA-E200I, Xprinter, SNBC, etc.) usan chips USB-to-Serial que Windows maneja con drivers propios. Para que el bridge pueda enviar datos crudos ESC/POS, el dispositivo necesita el driver **WinUSB**:

1. Descargar [Zadig](https://zadig.akeo.ie) (herramienta gratuita de reemplazo de drivers USB)
2. Conectar la impresora USB al PC
3. Abrir Zadig → menú **Options → List All Devices**
4. Seleccionar la impresora de la lista (ej: `GA-E200I`, `USB Printing Support` o el VID/PID `0471:0055`)
5. En el campo "Driver" seleccionar **WinUSB** (o **libusbK**)
6. Clic en **Replace Driver** → esperar a que termine
7. **Desconectar y volver a conectar** la impresora USB
8. En el bridge, clic en **Detectar impresora USB** → debería aparecer

> 💡 Si el dispositivo no aparece en Zadig, asegurate de activar "List All Devices" en el menú Options. Si después del reemplazo la impresora no imprime, repetí el proceso seleccionando **libusbK** en lugar de WinUSB.

### Linux

1. Descargar `cegel-print-bridge_*.AppImage`
2. `chmod +x cegel-print-bridge*.AppImage && ./cegel-print-bridge*.AppImage`
3. Para acceso USB sin sudo: `sudo usermod -aG plugdev,dialout $USER` (cerrar sesión)

---

## Obtener Vendor ID y Product ID de la impresora USB

Al crear la impresora en `www.cegel.app/manager/printers` con tipo **USB**, necesitas estos dos valores hexadecimales.

### macOS

```bash
# Conectar la impresora por USB y ejecutar:
ioreg -r -c IOUSBDevice 2>&1 | grep -E "\"USB Product Name\"|\"idVendor\"|\"idProduct\""

# Buscar "USB Product Name" con tu modelo de impresora (ej: "Printer-80", "TM-T20")
# Tomar los valores decimales de idVendor e idProduct.

# Convertir decimal → hex con:
printf "Vendor:  8137 → 0x%04x\nProduct: 8214 → 0x%04x\n"
```

### Windows

```powershell
# PowerShell como Administrador — detecta CUALQUIER impresora USB (POS, térmica, etc.):
Get-PnpDevice -PresentOnly -Class USB | Where-Object {
  $_.FriendlyName -like "*Printer*" -or
  $_.FriendlyName -like "*POS*" -or
  $_.FriendlyName -like "*Thermal*"
} | Select-Object FriendlyName, InstanceId,
  @{n='VendorID';e={[regex]::Match($_.InstanceId, 'VID_([0-9A-F]{4})').Groups[1].Value}},
  @{n='ProductID';e={[regex]::Match($_.InstanceId, 'PID_([0-9A-F]{4})').Groups[1].Value}} |
  Format-Table -AutoSize

# Alternativa manual: Device Manager → Universal Serial Bus devices →
# clic derecho en la impresora → Properties → Details → Hardware Ids
# Buscar: USB\VID_04B8&PID_0E03 → vendorId: 04b8, productId: 0e03
```

### Valores comunes de Epson

| Modelo    | Vendor ID | Product ID |
| --------- | --------- | ---------- |
| TM-T20    | `04b8`    | `0e03`     |
| TM-T20II  | `04b8`    | `0e28`     |
| TM-T20III | `04b8`    | `0e47`     |
| TM-T88V   | `04b8`    | `0202`     |
| TM-U220   | `04b8`    | `0202`     |

---

## Configuración inicial / vinculación

1. Instala el bridge en el equipo que tiene la impresora conectada.
2. Abre la ventana del bridge (clic en el ícono de la bandeja → **Mostrar ventana**).
3. Haz clic en **Vincular equipo…** → se genera un código de 64 caracteres.
4. Abre `https://www.cegel.app/manager/devices` → **Vincular equipo** → pega el código.
5. El bridge detecta la vinculación automáticamente y queda listo para imprimir.

El estado se persiste en `~/.cegel/bridge.json`:

```json
{
  "port": 9101,
  "allowed_origins": ["https://www.cegel.app", "https://cegel.app"],
  "paired_business_id": "69f7...",
  "device_token": "<hex 64>",
  "device_id": "<uuid>",
  "cegel_api_base": "https://api.cegel.app"
}
```

Para desvincular: ventana del bridge → doble clic en **Desvincular**.

### Si la impresora no aparece en la web («Impresoras»)

1. La impresora tiene que estar **dentro de la app del bridge** (lista de impresoras), no
   sólo conectada por USB al equipo.
2. El bridge reporta sus impresoras al backend en cada heartbeat (**cada 60 s**). En
   Ajustes → Impresoras debe aparecer en ≤1 minuto; si no, recarga la página (la lista se
   cachea 5 minutos).
3. **Una sola instancia del bridge por equipo**: desde 0.8.1 una segunda instancia enfoca
   la existente y se cierra. Dos procesos abiertos pueden servir configuraciones distintas.
4. Si al guardar la impresora ves un error de permisos sobre `~/.cegel/bridge.json`, la
   impresora queda activa en memoria y **sí se reporta** (desde 0.8.1), pero no sobrevive a
   un reinicio: corrige permisos/antivirus sobre esa carpeta.
5. El bridge escribe un log con la ruta exacta de la config al arrancar: `config persistida
en …`.

---

## Setup de desarrollo

### Requisitos

- **Rust** 1.78+ (`curl https://sh.rustup.rs -sSf | sh`)
- **Node** 24 LTS (ver `.nvmrc`; `engines` exige `>=24 <25`)
- macOS: Xcode Command Line Tools (`xcode-select --install`)
- Linux: `sudo apt install libusb-1.0-0-dev libudev-dev libssl-dev libwebkit2gtk-4.1-dev`
- Windows: WebView2 (incluido en Win11) + MSVC Build Tools

### Pasos

```bash
git clone https://github.com/CesarPuerta/print-bridge.git
cd print-bridge
npm install            # instala Tauri CLI + tooling JS (lint, prettier, husky)
npm run dev            # ventana + servidor en :9101 con hot reload
```

Husky se instala solo en `npm install` (excepto cuando `NODE_ENV=production`).

### Comandos útiles

```bash
npm run lint           # ESLint sobre src/
npm run prettier       # check de formato
npm run format         # prettier + eslint --fix
npm run rust:fmt       # cargo fmt
npm run rust:lint      # cargo clippy
```

---

## Build & distribución sin pagar certificados

**Sí, funciona perfecto sin pagar nada.** El bridge no necesita firma para correr; los usuarios sólo ven una advertencia la primera vez. Los costos de signing son opcionales y sólo eliminan ese diálogo inicial.

### Build local sin firma (gratis)

```bash
# macOS (genera DMG ad-hoc, no firmado)
npm run build:unsigned

# Windows / Linux (no requieren signing por defecto)
npm run build
```

Salidas en `src-tauri/target/release/bundle/`:

- macOS: `dmg/Cegel-Print-Bridge_*.dmg`
- Windows: `nsis/Cegel-Print-Bridge_*-setup.exe` y `msi/*.msi`
- Linux: `appimage/*.AppImage` y `deb/*.deb`

### Lo que ven los usuarios con el binario sin firmar

| OS      | Bloqueo inicial                                    | Solución del usuario                                                |
| ------- | -------------------------------------------------- | ------------------------------------------------------------------- |
| macOS   | “No se puede abrir, desarrollador no identificado” | Clic derecho → Abrir → Abrir. **Solo la primera vez.**              |
| Windows | SmartScreen “PC protegido por Windows”             | Más información → Ejecutar de todos modos. **Solo la primera vez.** |
| Linux   | Ninguno                                            | —                                                                   |

Documentar esto en la página de descargas evita el 90 % de los tickets de soporte.

### Cuándo conviene pagar (opcional, no obligatorio)

| Tipo de firma           | Costo aprox.      | Beneficio                                             |
| ----------------------- | ----------------- | ----------------------------------------------------- |
| Apple Developer ID      | USD 99 / año      | Quita la advertencia en macOS + notarización          |
| Windows EV Code Signing | USD 200–400 / año | Quita SmartScreen inmediatamente                      |
| Windows OV Code Signing | USD 70–200 / año  | Quita SmartScreen tras ~10 instalaciones (reputación) |

**Recomendación:** lanzar sin firmar, documentar el “clic derecho → Abrir” en `/descargas`. Comprar firma sólo cuando el volumen de soporte lo justifique.

### Auto-update (gratis con GitHub Releases)

Tauri Updater puede chequear releases de un repositorio GitHub público y descargar la nueva versión automáticamente. Configurar en `src-tauri/tauri.conf.json` → `plugins.updater.endpoints` (pendiente entrega 5).

### Release final e instaladores

1. Actualiza la versión en **los tres** archivos: `package.json`, `src-tauri/tauri.conf.json` y
   `src-tauri/Cargo.toml` (este último es el que el bridge reporta en el heartbeat).
2. Ejecuta una prueba local: `npm run dev`.
3. Genera los bundles: `npm run build:unsigned` en macOS y `npm run build` en Windows/Linux.
4. Revisa `src-tauri/target/release/bundle/`.
5. Etiqueta la versión y empuja el tag:
   `git tag -a v0.1.1 -m "v0.1.1" && git push origin v0.1.1`.
6. GitHub Actions publica los instaladores desde `.github/workflows/release.yml`.

> **Sin tag no hay build.** El workflow sólo escucha `push` de tags `v*`; subir el commit a
> `main` no genera release. Si necesitas recompilar sin cambiar versión, lánzalo a mano:
> `gh workflow run release.yml --repo CesarPuerta/print-bridge -f tag=v0.1.1`
> (o desde Actions → _Release Cegel Print Bridge_ → _Run workflow_).
> En macOS con `tag.gpgSign=true` y sin llave GPG, usa `git -c tag.gpgSign=false tag -a …`.

---

## Convenciones de código

Mismas reglas que `soluciona-api` y `soluciona-web`:

- **Commits**: [Conventional Commits](https://www.conventionalcommits.org/). Validado por `commitlint` en `commit-msg` hook.
  - Tipos: `feat`, `fix`, `docs`, `style`, `refactor`, `perf`, `test`, `chore`, `ci`, `build`, `revert`
  - Ejemplo: `feat(pairing): agregar polling con timeout de 10 min`
- **Formato JS/JSON/MD**: Prettier (auto en `pre-commit` vía `lint-staged`).
- **Lint JS**: ESLint flat config.
- **Formato Rust**: `cargo fmt` (auto en `pre-commit` para `src-tauri/**/*.rs`).
- **Lint Rust**: `cargo clippy -- -D warnings` (validado en `pre-push`).

### Hooks de Git (Husky)

| Hook         | Acción                                           |
| ------------ | ------------------------------------------------ |
| `pre-commit` | `lint-staged` → prettier + eslint + cargo fmt    |
| `commit-msg` | `commitlint` valida el mensaje                   |
| `pre-push`   | `cargo fmt --check` + `cargo clippy -D warnings` |

---

## Estructura

```
soluciona-print-bridge/
├── package.json
├── commitlint.config.cjs
├── .prettierrc.cjs / .prettierignore
├── eslint.config.mjs
├── .editorconfig
├── .husky/                    # pre-commit, commit-msg, pre-push
├── src/                       # frontend de la ventana (vanilla HTML/JS)
│   ├── index.html
│   ├── main.js
│   └── styles.css
└── src-tauri/
    ├── Cargo.toml
    ├── rustfmt.toml
    ├── tauri.conf.json
    ├── build.rs
    ├── capabilities/default.json
    └── src/
        ├── main.rs            # entry
        ├── lib.rs             # setup Tauri + tray + spawn server + autostart
        ├── server.rs          # axum: /health, /print, /drawer-kick + enforce_business
        ├── pairing.rs         # flujo de pairing + heartbeat
        ├── types.rs           # PrintJob, Connection, respuestas
        ├── config.rs          # ~/.cegel/bridge.json
        └── adapters/
            ├── mod.rs
            ├── tcp.rs         # red 9100
            ├── usb.rs         # rusb / libusb bulk OUT
            └── serial.rs      # serialport-rs
```

---

## Troubleshooting Windows

---

### Impresora detectada pero no imprime en Windows

Si el escaneo USB encuentra la impresora pero al hacer clic en **Probar** sale error
("detectada pero no accesible" o "WinUsb_WritePipe falló"):

1. **Instalar driver WinUSB con Zadig** — ver [Driver USB](#driver-usb-para-impresoras-térmicas-en-windows) arriba.
2. Si ya instalaste Zadig y sigue fallando, probá con **libusbK** en lugar de WinUSB en Zadig.
3. Verificá en **Device Manager** que el dispositivo no aparezca como "Unknown Device" con ⚠️.
4. Desconectá y reconectá físicamente la impresora después de cada cambio de driver.

### "Servidor no responde" en la app de escritorio (Windows)

Esto ocurre cuando el frontend de Tauri (WebView2) no puede alcanzar el endpoint `/health`.
El servidor **ya está corriendo** (confirmado con `curl`), pero WebView2 a veces usa
IPv6 (`::1`) para `localhost` mientras el bridge solo escuchaba en IPv4 (`127.0.0.1`).

**A partir de v0.2.6**, el bridge escucha en ambas interfaces loopback (`127.0.0.1` y `::1`),
lo que resuelve el problema para la mayoría de los casos. Si aún persiste:

**Diagnóstico rápido:**

```powershell
# Verificar que el servidor responde (deberías ver JSON con "ok":true)
curl http://127.0.0.1:9101/health
curl http://[::1]:9101/health
```

**Si ninguna URL responde**, el servidor no se inició. Revisa logs en `%USERPROFILE%\.cegel\`.

**Si curl responde pero la app no**, ejecutar como Administrador:

```powershell
# Permitir loopback en WebView2 (causa más común en Windows 10/11)
CheckNetIsolation LoopbackExempt -a -n="Microsoft.Win32WebViewHost_cw5n1h2txyewy"

# Agregar regla de firewall
New-NetFirewallRule -DisplayName "Cegel Print Bridge" `
  -Direction Inbound -Protocol TCP -LocalPort 9101 `
  -Action Allow -Profile Private,Public
```

---

## Roadmap

- [x] Entrega 1–3: server local, adapters, scaffold Tauri
- [x] Entrega 4: pairing + heartbeat + autostart + multi-tenant
- [ ] Entrega 5: auto-update vía Tauri Updater (GitHub Releases)
- [ ] Adapter Bluetooth (BLE — `btleplug`)
- [ ] Cola persistente con reintentos para impresiones fallidas
