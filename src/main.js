const $ = id => document.getElementById(id);
const invoke = window.__TAURI__?.core?.invoke;

/**
 * Escapa texto antes de meterlo en `innerHTML`.
 *
 * Los nombres de impresora y de dispositivo USB vienen de la configuración del local
 * (y de lo que reporte el hardware): si trajeran `<`, `>` o comillas rompían el marcado.
 * El CSP de la app ya bloquea scripts inline, pero escapar es la defensa correcta — y
 * esta ventana tiene acceso al IPC de Tauri.
 */
const HTML_ESCAPES = { '&': '&amp;', '<': '&lt;', '>': '&gt;', '"': '&quot;', "'": '&#39;' };
function esc(value) {
  return String(value ?? '').replace(/[&<>"']/g, ch => HTML_ESCAPES[ch]);
}

// Mostrar errores en la UI en lugar de usar alert()
function showMsg(msg) {
  const box = $('pairing-error');
  if (box) {
    box.textContent = msg;
    box.style.display = '';
    setTimeout(() => {
      box.style.display = 'none';
    }, 8000);
  }
}

if (!invoke) {
  document.body.innerHTML = '<p style="color:red;padding:20px">Error: Tauri API no disponible</p>';
  throw new Error('Tauri API no disponible');
}

async function refresh() {
  try {
    const status = await invoke('cmd_get_status');
    $('status-dot').className = 'dot ' + (status.ok ? 'dot--on' : 'dot--off');
    const pill = $('status-pill');
    if (pill) pill.className = 'pill ' + (status.ok ? 'pill--on' : 'pill--off');
    $('status-text').textContent = status.ok ? 'Activo' : 'Detenido';
    $('port').textContent = status.port;
    $('version').textContent = `v${status.version}`;
    $('paired').textContent = status.paired ? 'Sí' : 'No';
    $('device-id').textContent = status.device_id;
    $('business-id').textContent = status.business_id || '—';

    // `hidden` y no `style.display`: el CSS decide cómo se ve cada acción.
    $('unpair').hidden = !status.paired;
    $('pair').hidden = Boolean(status.paired);

    // Health check desde Rust (evita restricciones de red de WebView2 en Windows)
    let serverOk = false;
    try {
      serverOk = await invoke('cmd_check_health');
    } catch {
      // Si el comando falla, asumimos servidor no disponible
    }

    if (!serverOk) {
      $('status-dot').className = 'dot dot--off';
      const pill = $('status-pill');
      if (pill) pill.className = 'pill pill--off';
      $('status-text').textContent = `Servidor no responde en puerto ${status.port}`;
    }
  } catch (err) {
    showMsg('Error al obtener estado: ' + (err?.message || err));
  }
}

let pollHandle = null;

let lastPairingCode = null;

async function pollPairing() {
  try {
    const state = await invoke('cmd_get_pairing_state');
    const codeBox = $('pairing-code-box');
    const errBox = $('pairing-error');
    errBox.textContent = '';

    switch (state.status) {
      case 'waiting': {
        codeBox.hidden = false;
        // Solo actualizar si el código cambió, para no romper la selección de texto
        const code = state.pairing_code || '—';
        if (code !== lastPairingCode) {
          lastPairingCode = code;
          $('pairing-code').textContent = code;
        }
        // La instrucción ya está en la tarjeta: aquí sólo va el estado del código.
        $('pairing-help').textContent = 'El código vence en 10 minutos.';
        // Ya hay código en pantalla: el botón inferior sobra y estorba en pantallas bajas.
        $('pair').hidden = true;
        break;
      }
      case 'paired':
        codeBox.style.display = 'none';
        lastPairingCode = null;
        stopPolling();
        await refresh();
        showMsg('✅ Equipo vinculado correctamente.');
        break;
      case 'error':
        codeBox.style.display = 'none';
        lastPairingCode = null;
        errBox.textContent = state.error || 'Error en la vinculación.';
        stopPolling();
        break;
      default:
        codeBox.style.display = 'none';
    }
  } catch (err) {
    showMsg('Error en vinculación: ' + (err?.message || err));
  }
}

function startPolling() {
  if (pollHandle) return;
  pollHandle = setInterval(pollPairing, 2000);
  pollPairing();
}

function stopPolling() {
  if (pollHandle) {
    clearInterval(pollHandle);
    pollHandle = null;
  }
}

$('pair').addEventListener('click', async () => {
  // Limpiar info anterior para facilitar re-vinculación
  $('device-id').textContent = '—';
  $('business-id').textContent = '—';
  $('paired').textContent = 'No';
  stopPolling();
  $('pairing-code-box').hidden = true;

  showMsg('Iniciando vinculación…');
  try {
    await invoke('cmd_start_pairing');
    startPolling();
  } catch (error) {
    const message = error instanceof Error ? error.message : String(error);
    showMsg('No se pudo iniciar la vinculación: ' + message);
  }
});

let unpairPending = false;
$('unpair').addEventListener('click', async () => {
  if (!unpairPending) {
    unpairPending = true;
    $('unpair').textContent = '¿Confirmar desvincular?';
    $('unpair').className = 'btn btn--danger-ghost btn--block';
    showMsg('Haz clic de nuevo para confirmar la desvinculación.');
    setTimeout(() => {
      unpairPending = false;
      $('unpair').textContent = 'Desvincular equipo';
      $('unpair').className = 'btn btn--danger-ghost btn--block';
    }, 5000);
    return;
  }
  unpairPending = false;
  $('unpair').textContent = 'Desvincular equipo';
  try {
    await invoke('cmd_unpair');
    // Limpiar toda la info del equipo
    $('device-id').textContent = '—';
    $('business-id').textContent = '—';
    $('paired').textContent = 'No';
    $('unpair').style.display = 'none';
    $('pair').style.display = '';
    showMsg('Equipo desvinculado.');
  } catch (err) {
    showMsg('Error al desvincular: ' + (err?.message || err));
  }
});

// ── Printer management ─────────────────────────────────────────────────────

const BRIDGE_URL = 'http://localhost:9101';

async function scanUsb() {
  const btn = $('scan-usb');
  const list = $('usb-list');
  btn.disabled = true;
  btn.textContent = '⏳ Detectando…';
  list.innerHTML = '';

  let devices;

  // Intentar fetch HTTP primero; en Windows WebView2 bloquea loopback → usar Tauri command.
  try {
    const res = await fetch(`${BRIDGE_URL}/usb-devices`);
    const data = await res.json();
    devices = data.devices || [];
  } catch (fetchErr) {
    // Esperado en Windows: WebView2 bloquea fetch a localhost.
    console.warn(
      'fetch /usb-devices falló, usando Tauri cmd_scan_usb:',
      fetchErr?.message || fetchErr,
    );
    try {
      devices = await invoke('cmd_scan_usb');
    } catch (tauriErr) {
      console.error('cmd_scan_usb falló:', tauriErr);
      list.innerHTML = `<p class="error">Error al escanear: ${esc(tauriErr?.message || tauriErr)}</p>
        <p class="muted small">¿Está corriendo el servidor? Verificá el estado arriba.</p>`;
      btn.disabled = false;
      btn.textContent = '🔍 Detectar impresora USB';
      return;
    }
  }

  if (devices.length === 0) {
    list.innerHTML = '<p class="muted small">No se encontraron impresoras USB.</p>';
    btn.disabled = false;
    btn.textContent = '🔍 Detectar impresora USB';
    return;
  }

  list.innerHTML = devices
    .map(
      d => `
      <div class="printer-item">
        <div class="printer-item__main">
          <span class="printer-item__name">${esc(d.product || d.manufacturer || 'Impresora térmica')}</span>
          <span class="printer-item__meta">USB ${esc(d.vendorId)}:${esc(d.productId)}</span>
        </div>
        <div class="printer-item__actions">
          <button class="btn btn--ghost test-usb" data-vid="${esc(d.vendorId)}" data-pid="${esc(d.productId)}">
            Probar
          </button>
          <button class="btn btn--primary config-printer" data-vid="${esc(d.vendorId)}" data-pid="${esc(d.productId)}">
            Configurar
          </button>
        </div>
      </div>
    `,
    )
    .join('');

  list.querySelectorAll('.test-usb').forEach(btn => {
    btn.addEventListener('click', () => testUsbDevice(btn.dataset.vid, btn.dataset.pid));
  });
  list.querySelectorAll('.config-printer').forEach(btn => {
    btn.addEventListener('click', () => configurePrinter(btn.dataset.vid, btn.dataset.pid));
  });

  btn.disabled = false;
  btn.textContent = '🔍 Detectar impresora USB';
}

async function testUsbDevice(vendorId, productId) {
  $('printer-msg').textContent = '⏳ Enviando prueba...';
  try {
    const res = await fetch(`${BRIDGE_URL}/usb/test`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ vendorId, productId }),
    });
    const data = await res.json();
    if (data.ok) {
      $('printer-msg').textContent =
        '✅ Ticket de prueba enviado. Si la impresora imprime, configurala.';
    } else {
      $('printer-msg').textContent = `❌ ${data.error || 'Error al probar'}`;
    }
  } catch (fetchErr) {
    // Esperado en Windows: WebView2 bloquea fetch a localhost.
    console.warn(
      'fetch /usb/test falló, usando Tauri cmd_test_usb:',
      fetchErr?.message || fetchErr,
    );
    try {
      await invoke('cmd_test_usb', { vendorId, productId });
      $('printer-msg').textContent =
        '✅ Ticket de prueba enviado. Si la impresora imprime, configurala.';
    } catch (tauriErr) {
      console.error('cmd_test_usb falló:', tauriErr);
      $('printer-msg').textContent = `❌ ${tauriErr?.message || tauriErr}`;
    }
  }
}

let configuringDevice = null;

/** Guarda configuración de impresora: intenta fetch, fallback a Tauri (Windows). */
async function savePrinterConfig(body) {
  try {
    const res = await fetch(`${BRIDGE_URL}/printers/configure`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify(body),
    });
    if (!res.ok) {
      const err = await res.json();
      throw new Error(err.error || 'Error al guardar');
    }
    return await res.json();
  } catch (fetchErr) {
    console.warn('fetch /printers/configure falló, usando Tauri:', fetchErr?.message || fetchErr);
    return await invoke('cmd_configure_printer', {
      id: body.id || null,
      name: body.name,
      paperWidthMm: body.paperWidthMm,
      drawerPin: body.drawerPin,
      vendorId: body.connection?.vendorId || null,
      productId: body.connection?.productId || null,
    });
  }
}

async function editPrinter(id, currentName, drawerPin, paperWidth) {
  if (configuringDevice) {
    document.querySelector('.config-form-inline')?.remove();
  }
  configuringDevice = { vendorId: null, productId: null, editId: id };

  const list = $('printer-list');
  const form = document.createElement('div');
  form.className = 'config-form-inline';
  form.innerHTML = `
    <input type="text" id="printer-name-input" class="config-name-input"
           placeholder="Nombre" value="${currentName}" autofocus />
    <select id="printer-pin-input" class="config-pin-select">
      <option value="0" ${drawerPin == '0' ? 'selected' : ''}>Sin cajón</option>
      <option value="2" ${drawerPin == '2' ? 'selected' : ''}>Cajón pin 2</option>
      <option value="5" ${drawerPin == '5' ? 'selected' : ''}>Cajón pin 5</option>
    </select>
    <button id="confirm-edit" class="btn btn--primary">Guardar</button>
    <button id="cancel-edit" class="btn btn--ghost">Cancelar</button>
  `;
  list.appendChild(form);

  const input = form.querySelector('#printer-name-input');
  input.focus();
  input.select();

  const cleanup = () => {
    form.remove();
    configuringDevice = null;
  };

  form.querySelector('#cancel-edit').addEventListener('click', cleanup);

  form.querySelector('#confirm-edit').addEventListener('click', async () => {
    const name = input.value.trim();
    if (!name) return;
    const pin = parseInt(form.querySelector('#printer-pin-input').value);

    cleanup();
    $('printer-msg').textContent = '⏳ Guardando...';

    try {
      await savePrinterConfig({ id, name, paperWidthMm: parseInt(paperWidth), drawerPin: pin });
      $('printer-msg').textContent = `✅ "${name}" actualizada.`;
      loadPrinters();
    } catch (err) {
      $('printer-msg').textContent = `❌ ${err?.message || err}`;
    }
  });

  input.addEventListener('keydown', e => {
    if (e.key === 'Enter') form.querySelector('#confirm-edit').click();
    if (e.key === 'Escape') cleanup();
  });
}

async function configurePrinter(vendorId, productId) {
  // Si ya estamos configurando otro, cancelar
  if (configuringDevice) {
    document.querySelector('.config-form-inline')?.remove();
  }
  configuringDevice = { vendorId, productId };

  const list = $('usb-list');
  const form = document.createElement('div');
  form.className = 'config-form-inline';
  form.innerHTML = `
    <input type="text" id="printer-name-input" class="config-name-input" 
           placeholder="Nombre de la impresora" value="POS ${vendorId}" autofocus />
    <select id="printer-pin-input" class="config-pin-select">
      <option value="0">Sin cajón</option>
      <option value="2">Cajón pin 2</option>
      <option value="5">Cajón pin 5</option>
    </select>
    <button id="confirm-config" class="btn btn--primary">Guardar</button>
    <button id="cancel-config" class="btn btn--ghost">Cancelar</button>
  `;
  list.appendChild(form);

  const input = form.querySelector('#printer-name-input');
  input.focus();
  input.select();

  const cleanup = () => {
    form.remove();
    configuringDevice = null;
  };

  form.querySelector('#cancel-config').addEventListener('click', cleanup);

  form.querySelector('#confirm-config').addEventListener('click', async () => {
    const name = input.value.trim();
    if (!name) return;
    const pin = parseInt(form.querySelector('#printer-pin-input').value);

    cleanup();
    $('printer-msg').textContent = '⏳ Configurando...';

    try {
      await savePrinterConfig({
        name,
        paperWidthMm: 80,
        drawerPin: pin,
        connection: { type: 'usb', vendorId, productId },
      });
      $('printer-msg').textContent = `✅ "${name}" configurada correctamente.`;
      loadPrinters();
    } catch (err) {
      $('printer-msg').textContent = `❌ ${err?.message || err}`;
    }
  });

  input.addEventListener('keydown', e => {
    if (e.key === 'Enter') form.querySelector('#confirm-config').click();
    if (e.key === 'Escape') cleanup();
  });
}

async function loadPrinters() {
  const list = $('printer-list');
  let printers;
  try {
    const res = await fetch(`${BRIDGE_URL}/printers`);
    const data = await res.json();
    printers = data.printers || [];
  } catch (fetchErr) {
    console.warn(
      'fetch /printers falló, usando Tauri cmd_list_printers:',
      fetchErr?.message || fetchErr,
    );
    try {
      const data = await invoke('cmd_list_printers');
      printers = data.printers || [];
    } catch (tauriErr) {
      console.error('cmd_list_printers falló:', tauriErr);
      list.innerHTML = '';
      return;
    }
  }

  const counter = $('printer-count');
  if (counter) counter.textContent = String(printers.length);
  const empty = $('printer-empty');
  if (empty) empty.hidden = printers.length > 0;

  if (printers.length === 0) {
    list.innerHTML = '';
    return;
  }

  list.innerHTML = printers
    .map(
      p => `
      <div class="printer-item ${p.online ? 'printer-item--online' : ''}">
        <div class="printer-item__main">
          <span class="printer-item__name">${esc(p.name)}</span>
          <span class="printer-item__meta">${p.paperWidthMm}mm${p.drawerPin > 0 ? ` · Cajón pin ${p.drawerPin}` : ''} · ${p.online ? '🟢 Conectada' : '⚪ Sin verificar'}</span>
        </div>
        <div class="printer-item__actions">
          <button class="btn btn--ghost test-printer" data-id="${esc(p.id)}">Probar</button>
          <button class="btn btn--ghost edit-printer" data-id="${esc(p.id)}" data-name="${esc(p.name)}" data-pin="${p.drawerPin || 0}" data-width="${p.paperWidthMm}">Editar</button>
          <button class="btn btn--danger-ghost delete-printer" data-id="${esc(p.id)}">Eliminar</button>
        </div>
      </div>
    `,
    )
    .join('');

  list.querySelectorAll('.test-printer').forEach(btn => {
    btn.addEventListener('click', () => testPrinter(btn.dataset.id));
  });
  list.querySelectorAll('.edit-printer').forEach(btn => {
    btn.addEventListener('click', () =>
      editPrinter(btn.dataset.id, btn.dataset.name, btn.dataset.pin, btn.dataset.width),
    );
  });
  list.querySelectorAll('.delete-printer').forEach(btn => {
    btn.addEventListener('click', () => deletePrinter(btn.dataset.id));
  });
}

async function testPrinter(id) {
  $('printer-msg').textContent = '⏳ Enviando prueba...';
  try {
    const res = await fetch(`${BRIDGE_URL}/printers/test`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ id }),
    });
    const data = await res.json();
    if (data.ok) {
      $('printer-msg').textContent = '✅ Ticket de prueba enviado.';
    } else {
      $('printer-msg').textContent = `❌ ${data.error}`;
    }
  } catch (fetchErr) {
    console.warn('fetch /printers/test falló, usando Tauri:', fetchErr?.message || fetchErr);
    try {
      await invoke('cmd_test_printer', { id });
      $('printer-msg').textContent = '✅ Ticket de prueba enviado.';
      loadPrinters();
    } catch (tauriErr) {
      console.error('cmd_test_printer falló:', tauriErr);
      $('printer-msg').textContent = `❌ ${tauriErr?.message || tauriErr}`;
    }
  }
}

async function deletePrinter(id) {
  // confirm() no funciona en WebView de Tauri — usar doble-click
  const btn = document.querySelector(`.delete-printer[data-id="${id}"]`);
  if (!btn || btn.dataset.deleting !== 'true') {
    if (btn) {
      btn.dataset.deleting = 'true';
      btn.textContent = '¿Eliminar?';
      btn.classList.add('danger');
      setTimeout(() => {
        btn.dataset.deleting = 'false';
        btn.textContent = 'Eliminar';
        btn.classList.remove('danger');
      }, 4000);
    }
    return;
  }
  try {
    const res = await fetch(`${BRIDGE_URL}/printers/delete`, {
      method: 'POST',
      headers: { 'Content-Type': 'application/json' },
      body: JSON.stringify({ id }),
    });
    if (!res.ok) {
      const data = await res.json().catch(() => ({}));
      throw new Error(data.error || `Error ${res.status}`);
    }
    $('printer-msg').textContent = 'Impresora eliminada.';
    await loadPrinters();
  } catch (fetchErr) {
    console.warn('fetch /printers/delete falló, usando Tauri:', fetchErr?.message || fetchErr);
    try {
      await invoke('cmd_delete_printer', { id });
      $('printer-msg').textContent = 'Impresora eliminada.';
      await loadPrinters();
    } catch (tauriErr) {
      console.error('cmd_delete_printer falló:', tauriErr);
      $('printer-msg').textContent = `❌ ${tauriErr?.message || tauriErr}`;
    }
  }
}

// ─── Actualización ──────────────────────────────────────────────────────────

let pendingUpdate = null;

function setUpdateMsg(text, tone) {
  const box = $('update-msg');
  if (!box) return;
  box.textContent = text;
  box.style.color = tone === 'error' ? 'var(--danger)' : tone === 'ok' ? 'var(--ok)' : '';
}

async function checkForUpdate() {
  const checkBtn = $('update-check');
  const installBtn = $('update-install');

  checkBtn.disabled = true;
  const original = checkBtn.textContent;
  checkBtn.textContent = 'Buscando…';
  setUpdateMsg('Consultando la versión publicada…');

  try {
    const status = await invoke('cmd_check_update');
    $('version').textContent = `v${status.current}`;

    if (status.available) {
      pendingUpdate = status.available;
      setUpdateMsg(
        `Hay una versión nueva: v${status.available.version}` +
          (status.available.notes ? ` — ${status.available.notes}` : ''),
        'ok',
      );
      installBtn.hidden = false;
      installBtn.textContent = `Actualizar a v${status.available.version}`;
      checkBtn.hidden = true;
    } else {
      pendingUpdate = null;
      setUpdateMsg('Estás en la última versión. Tus impresoras se conservan siempre.', 'ok');
      installBtn.hidden = true;
      checkBtn.hidden = false;
    }
  } catch (err) {
    setUpdateMsg(`No se pudo comprobar: ${err?.message || err}`, 'error');
  } finally {
    checkBtn.disabled = false;
    checkBtn.textContent = original;
  }
}

async function installUpdate() {
  if (!pendingUpdate) return;
  const btn = $('update-install');
  btn.disabled = true;
  btn.textContent = 'Descargando… (la app se reinicia sola)';
  setUpdateMsg(
    'Instalando. La configuración de impresoras y la vinculación quedan guardadas aparte: no se pierden.',
  );

  try {
    await invoke('cmd_install_update');
    // Si todo sale bien la app se reinicia; si no, se avisa sin romper nada.
    setUpdateMsg('La app se reiniciará con la versión nueva…', 'ok');
  } catch (err) {
    btn.disabled = false;
    btn.textContent = `Actualizar a v${pendingUpdate.version}`;
    setUpdateMsg(`No se pudo actualizar: ${err?.message || err}`, 'error');
  }
}

$('update-check')?.addEventListener('click', checkForUpdate);
$('update-install')?.addEventListener('click', installUpdate);

$('scan-usb').addEventListener('click', scanUsb);
loadPrinters();

refresh();
setInterval(refresh, 5000);

if (window.location.hash === '#/pair') {
  invoke('cmd_start_pairing')
    .then(startPolling)
    .catch(err => showMsg('Error: ' + err));
}
