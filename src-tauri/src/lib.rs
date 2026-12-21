use std::path::PathBuf;
use std::sync::Mutex;

use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, State, WebviewUrl, Window, WindowEvent,
};
use tauri::Emitter;

/// Lebar sidebar dan tinggi topbar di frontend (src/index.html), dalam piksel logis.
/// Child webview akun diposisikan tepat di area kanan bawah topbar.
const SIDEBAR_WIDTH: f64 = 270.0;
const TOPBAR_HEIGHT: f64 = 58.0;

/// Awalan label child webview per akun: "account-<id>".
/// Webview tiap akun tetap hidup dan hanya disembunyikan saat pindah sheet,
/// jadi posisi chat tetap dan halaman tidak reload.
const ACCOUNT_LABEL_PREFIX: &str = "account-";

/// Pengamat "agent selesai menjawab" yang disuntikkan ke halaman akun.
/// Mendeteksi tombol Stop (sedang menjawab) lalu hilangnya, atau teks yang
/// tumbuh lalu berhenti berubah. Saat selesai, judul dokumen diubah sesaat
/// menjadi penanda MC_DONE_... yang ditangkap callback Rust untuk notifikasi.
const DONE_WATCHER_SCRIPT: &str = r#"
(function () {
  if (window.__mcDoneWatcher) return;
  window.__mcDoneWatcher = true;
  var wasBusy = false, busyStartLen = 0, lastLen = 0, lastChange = Date.now(), grew = false;
  function busyNow() {
    var els = document.querySelectorAll(
      'button[aria-label*="stop" i], [data-testid*="stop" i], button[aria-label*="berhenti" i]');
    for (var i = 0; i < els.length; i++) {
      if (els[i].offsetParent !== null || els[i].getClientRects().length > 0) return true;
    }
    return false;
  }
  function done() {
    var original = document.title;
    document.title = 'MC_DONE_' + Date.now();
    setTimeout(function () { document.title = original; }, 700);
  }
  setInterval(function () {
    try {
      var len = (document.body && document.body.innerText || '').length;
      var busy = busyNow();
      if (busy && !wasBusy) busyStartLen = len;
      if (wasBusy && !busy && len > busyStartLen + 20) { done(); grew = false; }
      if (len > lastLen + 200) { grew = true; lastChange = Date.now(); }
      if (grew && !busy && Date.now() - lastChange > 8000) { done(); grew = false; }
      lastLen = len;
      wasBusy = busy;
    } catch (e) {}
  }, 2000);
})();
"#;

#[derive(Default)]
struct AppState {
    /// ID akun yang sedang ditampilkan, bila ada.
    active_account: Mutex<Option<String>>,
}

/// ID akun dipakai sebagai nama folder dan label webview, jadi hanya izinkan
/// karakter aman.
fn sanitize_id(id: &str) -> Result<String, String> {
    let clean: String = id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
        .collect();
    if clean.is_empty() || clean.len() > 80 {
        return Err("ID akun tidak valid".to_string());
    }
    Ok(clean)
}

fn account_label(id: &str) -> Result<String, String> {
    Ok(format!("{ACCOUNT_LABEL_PREFIX}{}", sanitize_id(id)?))
}

/// Folder data (cookie, localStorage, cache WebView2) khusus satu akun.
/// Inilah yang membuat sesi login tiap akun terpisah dan tidak saling menendang.
fn account_data_dir(app: &AppHandle, id: &str) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Folder data aplikasi tidak ditemukan: {e}"))?;
    Ok(base.join("accounts").join(sanitize_id(id)?))
}

fn accounts_base_dir(app: &AppHandle) -> Option<PathBuf> {
    app.path()
        .app_local_data_dir()
        .ok()
        .map(|base| base.join("accounts"))
}

/// Posisi + ukuran area Room Chat (kanan sidebar, bawah topbar), piksel logis.
fn account_bounds(window: &Window) -> Result<(LogicalPosition<f64>, LogicalSize<f64>), String> {
    let scale = window.scale_factor().unwrap_or(1.0);
    let inner = window
        .inner_size()
        .map_err(|e| format!("Ukuran jendela tidak terbaca: {e}"))?;
    let width = inner.width as f64 / scale;
    let height = inner.height as f64 / scale;
    Ok((
        LogicalPosition::new(SIDEBAR_WIDTH, TOPBAR_HEIGHT),
        LogicalSize::new(
            (width - SIDEBAR_WIDTH).max(200.0),
            (height - TOPBAR_HEIGHT).max(200.0),
        ),
    ))
}

/// Sembunyikan semua webview akun (tetap hidup, tidak reload saat ditampilkan lagi).
fn hide_all_account_webviews(app: &AppHandle) {
    for (label, webview) in app.webviews() {
        if label.starts_with(ACCOUNT_LABEL_PREFIX) {
            let _ = webview.hide();
        }
    }
}

/// Tutup webview satu akun dan tunggu labelnya benar-benar hilang.
/// Penutupan di Windows berjalan async; tanpa menunggu, membuka webview baru
/// dengan label yang sama bisa gagal "already exists".
fn close_account_webview(app: &AppHandle, label: &str) {
    if let Some(webview) = app.get_webview(label) {
        let _ = webview.close();
    }
    for _ in 0..60 {
        if app.get_webview(label).is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// File daftar folder data yang penghapusannya tertunda (masih terkunci
/// WebView2). Dibersihkan saat aplikasi berikutnya dibuka, sebelum webview
/// akun mana pun dibuat.
fn pending_delete_file(app: &AppHandle) -> Option<PathBuf> {
    accounts_base_dir(app).map(|base| base.join("pending-delete.txt"))
}

fn schedule_delete(app: &AppHandle, dir: &PathBuf) {
    if let Some(file) = pending_delete_file(app) {
        if let Some(parent) = file.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        use std::io::Write;
        if let Ok(mut f) = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&file)
        {
            let _ = writeln!(f, "{}", dir.display());
        }
    }
}

/// Bersihkan folder trash dan daftar pending-delete. Dipanggil sekali di
/// startup; saat itu belum ada webview akun, jadi folder tidak terkunci.
fn cleanup_pending_deletes(app: &AppHandle) {
    let Some(base) = accounts_base_dir(app) else {
        return;
    };
    // Folder hasil rename saat hapus akun (trash-<id>-<waktu>).
    if let Ok(entries) = std::fs::read_dir(&base) {
        for entry in entries.flatten() {
            if entry
                .file_name()
                .to_string_lossy()
                .starts_with("trash-")
            {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
    // Daftar folder yang gagal dihapus dan juga gagal di-rename.
    if let Some(file) = pending_delete_file(app) {
        if let Ok(content) = std::fs::read_to_string(&file) {
            let mut remaining = Vec::new();
            for line in content.lines() {
                let path = PathBuf::from(line.trim());
                // Hanya hapus di dalam folder accounts demi keamanan.
                if path.starts_with(&base) && path.exists() {
                    if std::fs::remove_dir_all(&path).is_err() {
                        remaining.push(line.to_string());
                    }
                }
            }
            if remaining.is_empty() {
                let _ = std::fs::remove_file(&file);
            } else {
                let _ = std::fs::write(&file, remaining.join("\n"));
            }
        }
    }
}

/// Tampilkan situs akun di dalam jendela aplikasi (child webview di area
/// Room Chat). Webview akun yang sudah pernah dibuat hanya ditampilkan lagi
/// (hide/show), jadi pindah sheet tidak reload. Perintah ini async karena di
/// Windows pembuatan webview dari perintah sinkron bisa deadlock.
#[tauri::command]
async fn open_account(
    app: AppHandle,
    window: Window,
    state: State<'_, AppState>,
    id: String,
    url: String,
    label: Option<String>,
) -> Result<(), String> {
    let parsed: tauri::Url = url
        .parse()
        .map_err(|_| format!("URL tidak valid: {url}"))?;
    // Hanya izinkan situs platform yang dikenal, bukan URL sembarang.
    match parsed.host_str() {
        Some("muse.ai") | Some("claude.ai") | Some("chatgpt.com") | Some("chat.deepseek.com") | Some("gemini.google.com") => {}
        _ => return Err(format!("Situs tidak diizinkan: {url}")),
    }

    let label = account_label(&id)?;
    let (position, size) = account_bounds(&window)?;

    // Sembunyikan webview akun lain; yang ini ditampilkan di bawah.
    hide_all_account_webviews(&app);

    if let Some(webview) = app.get_webview(&label) {
        // Sudah pernah dibuat: tampilkan lagi tanpa reload.
        let _ = webview.set_position(position);
        let _ = webview.set_size(size);
        webview
            .show()
            .map_err(|e| format!("Webview akun gagal ditampilkan: {e}"))?;
    } else {
        let data_dir = account_data_dir(&app, &id)?;
        std::fs::create_dir_all(&data_dir)
            .map_err(|e| format!("Folder data akun gagal dibuat: {e}"))?;
        let notify_label = id.clone();
        let notify_app = app.clone();
        let builder = tauri::webview::WebviewBuilder::new(label, WebviewUrl::External(parsed))
            .data_directory(data_dir)
            .initialization_script(DONE_WATCHER_SCRIPT)
            .on_document_title_changed(move |_webview, title| {
                if title.starts_with("MC_DONE_") {
                    // Tanpa popup: frontend menyalakan lampu biru di sheet ini.
                    let _ = notify_app.emit("account-done", notify_label.clone());
                }
            })
            .auto_resize();
        window
            .add_child(builder, position, size)
            .map_err(|e| format!("Webview akun gagal dibuka: {e}"))?;
    }

    *state.active_account.lock().unwrap() = Some(id);
    Ok(())
}

/// Tidurkan satu akun: catat URL terakhirnya, lalu tutup webview-nya
/// supaya RAM/CPU bebas. Sesi login tetap tersimpan di folder datanya,
/// jadi membangunkan lagi tidak perlu login ulang.
#[tauri::command]
async fn sleep_account(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<Option<String>, String> {
    let label = account_label(&id)?;
    let last_url = app
        .get_webview(&label)
        .and_then(|webview| webview.url().ok())
        .map(|url| url.to_string());
    close_account_webview(&app, &label);
    let mut active = state.active_account.lock().unwrap();
    if active.as_deref() == Some(id.as_str()) {
        *active = None;
    }
    Ok(last_url)
}

/// Total memori (RSS, MB) proses aplikasi + semua proses anaknya
/// (proses WebView2 per akun). Dipakai indikator memori di sidebar.
#[tauri::command]
async fn memory_usage_mb() -> Result<f64, String> {
    let mut sys = sysinfo::System::new();
    sys.refresh_processes(sysinfo::ProcessesToUpdate::All, true);
    let own = sysinfo::get_current_pid().map_err(|e| e.to_string())?;
    // Kumpulkan pid sendiri + semua keturunannya.
    let mut wanted = std::collections::HashSet::new();
    wanted.insert(own);
    loop {
        let mut grew = false;
        for (pid, process) in sys.processes() {
            if let Some(parent) = process.parent() {
                if wanted.contains(&parent) && !wanted.contains(pid) {
                    wanted.insert(*pid);
                    grew = true;
                }
            }
        }
        if !grew {
            break;
        }
    }
    let bytes: u64 = wanted
        .iter()
        .filter_map(|pid| sys.process(*pid))
        .map(|process| process.memory())
        .sum();
    Ok(bytes as f64 / 1_048_576.0)
}

/// Sembunyikan webview akun aktif (untuk dialog di frontend).
/// Webview tidak ditutup, jadi menampilkannya lagi tidak reload.
#[tauri::command]
async fn hide_account(app: AppHandle) -> Result<(), String> {
    hide_all_account_webviews(&app);
    Ok(())
}

/// Muat ulang halaman akun aktif.
#[tauri::command]
async fn reload_account(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let active = state.active_account.lock().unwrap().clone();
    if let Some(id) = active {
        if let Ok(label) = account_label(&id) {
            if let Some(webview) = app.get_webview(&label) {
                webview
                    .eval("window.location.reload()")
                    .map_err(|e| format!("Reload gagal: {e}"))?;
            }
        }
    }
    Ok(())
}

/// Hapus seluruh data/sesi satu akun (logout total + bersih-bersih).
/// Selalu berhasil dari sisi user: webview akun itu ditutup, folder dicoba
/// dihapus dengan retry singkat, dan bila masih terkunci WebView2 (os error
/// 32) folder di-rename jadi trash / dicatat di pending-delete untuk
/// dibersihkan saat aplikasi berikutnya dibuka. Error kunci tidak
/// ditampilkan ke user.
#[tauri::command]
async fn delete_account_data(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    let label = account_label(&id)?;
    close_account_webview(&app, &label);
    {
        let mut active = state.active_account.lock().unwrap();
        if active.as_deref() == Some(id.as_str()) {
            *active = None;
        }
    }
    let dir = account_data_dir(&app, &id)?;
    if !dir.exists() {
        return Ok(());
    }
    // Proses WebView2 butuh waktu melepas kunci file setelah webview ditutup.
    for _ in 0..8 {
        if std::fs::remove_dir_all(&dir).is_ok() {
            return Ok(());
        }
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    // Masih terkunci: rename ke folder trash supaya akun benar-benar hilang
    // dari pemakaian, lalu bersihkan fisiknya di startup berikutnya.
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Some(base) = accounts_base_dir(&app) {
        let trash = base.join(format!("trash-{}-{stamp}", sanitize_id(&id)?));
        if std::fs::rename(&dir, &trash).is_ok() {
            // Coba hapus langsung juga; kalau gagal, startup yang membersihkan.
            let _ = std::fs::remove_dir_all(&trash);
            return Ok(());
        }
    }
    // Rename pun gagal: jadwalkan lewat daftar pending-delete.
    schedule_delete(&app, &dir);
    Ok(())
}

/// Webview akun yang sedang aktif, bila sudah pernah dibuat.
fn active_account_webview(app: &AppHandle, state: &State<'_, AppState>) -> Result<tauri::Webview, String> {
    let active = state
        .active_account
        .lock()
        .unwrap()
        .clone()
        .ok_or_else(|| "Belum ada sheet aktif".to_string())?;
    let label = account_label(&active)?;
    app.get_webview(&label)
        .ok_or_else(|| "Sheet akun belum dibuka".to_string())
}

/// Muat URL platform baru di sheet aktif (dipakai saat platform sheet diedit).
/// Hanya situs platform yang dikenal yang diizinkan.
#[tauri::command]
async fn navigate_account(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
) -> Result<(), String> {
    let parsed: tauri::Url = url
        .parse()
        .map_err(|_| format!("URL tidak valid: {url}"))?;
    match parsed.host_str() {
        Some("muse.ai") | Some("claude.ai") | Some("chatgpt.com") | Some("chat.deepseek.com") | Some("gemini.google.com") => {}
        _ => return Err(format!("Situs tidak diizinkan: {url}")),
    }
    let webview = active_account_webview(&app, &state)?;
    let quoted = serde_json::to_string(&url).map_err(|e| e.to_string())?;
    webview
        .eval(format!("window.location.href = {quoted};"))
        .map_err(|e| format!("Gagal memuat halaman platform: {e}"))
}

/// Buka link verifikasi email di sheet aktif. Host apa pun diizinkan,
/// tapi hanya https, supaya sesi hasil verifikasi nyangkut di sheet ini.
#[tauri::command]
async fn open_link_in_account(
    app: AppHandle,
    state: State<'_, AppState>,
    url: String,
) -> Result<(), String> {
    let parsed: tauri::Url = url
        .parse()
        .map_err(|_| format!("URL tidak valid: {url}"))?;
    if parsed.scheme() != "https" {
        return Err("Link verifikasi harus https".to_string());
    }
    let webview = active_account_webview(&app, &state)?;
    let quoted = serde_json::to_string(&url).map_err(|e| e.to_string())?;
    webview
        .eval(format!("window.location.href = {quoted};"))
        .map_err(|e| format!("Gagal membuka link verifikasi: {e}"))
}

/// Isi kolom email atau kolom kode OTP di halaman sheet aktif.
/// kind = "email" | "code". Memakai native value setter supaya framework
/// halaman (React dsb.) menyadari perubahan nilainya, lalu dispatch
/// event input/change.
#[tauri::command]
async fn fill_account(
    app: AppHandle,
    state: State<'_, AppState>,
    kind: String,
    value: String,
) -> Result<(), String> {
    if kind != "email" && kind != "code" {
        return Err(format!("Jenis isian tidak dikenal: {kind}"));
    }
    let webview = active_account_webview(&app, &state)?;
    // Kutip value sebagai string JSON yang aman untuk disisipkan ke script.
    let quoted = serde_json::to_string(&value).map_err(|e| e.to_string())?;
    let script = r#"
(function () {
  var kind = __KIND__;
  var value = __VALUE__;
  function visible(el) {
    return el && !el.disabled && !el.readOnly &&
      (el.offsetParent !== null || el.getClientRects().length > 0);
  }
  function setVal(el, val) {
    var proto = el.tagName === 'TEXTAREA'
      ? window.HTMLTextAreaElement.prototype
      : window.HTMLInputElement.prototype;
    var desc = Object.getOwnPropertyDescriptor(proto, 'value');
    if (desc && desc.set) desc.set.call(el, val);
    else el.value = val;
    el.dispatchEvent(new Event('input', { bubbles: true }));
    el.dispatchEvent(new Event('change', { bubbles: true }));
  }
  function firstVisible(selectors) {
    for (var i = 0; i < selectors.length; i++) {
      var els = document.querySelectorAll(selectors[i]);
      for (var j = 0; j < els.length; j++) {
        if (visible(els[j])) return els[j];
      }
    }
    return null;
  }
  if (kind === 'email') {
    var emailEl = firstVisible([
      'input[type="email"]',
      'input[autocomplete="email"]',
      'input[name*="email" i]',
      'input[placeholder*="email" i]'
    ]);
    if (emailEl) { emailEl.focus(); setVal(emailEl, value); }
    return;
  }
  // kind === 'code': satu kolom kode, atau deretan kotak per karakter.
  var codeEl = firstVisible([
    'input[autocomplete="one-time-code"]',
    'input[name*="code" i]',
    'input[name*="otp" i]',
    'input[placeholder*="code" i]',
    'input[placeholder*="otp" i]'
  ]);
  if (codeEl) { codeEl.focus(); setVal(codeEl, value); return; }
  var boxes = Array.prototype.slice.call(
    document.querySelectorAll('input[maxlength="1"]')
  ).filter(visible);
  if (boxes.length >= value.length && boxes.length >= 4) {
    boxes[0].focus();
    for (var k = 0; k < value.length; k++) setVal(boxes[k], value[k]);
  }
})();
"#
    .replace("__KIND__", &serde_json::to_string(&kind).map_err(|e| e.to_string())?)
    .replace("__VALUE__", &quoted);
    webview
        .eval(script)
        .map_err(|e| format!("Gagal mengisi halaman akun: {e}"))
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .setup(|app| {
            // Bersihkan sisa hapus akun sebelum webview akun dibuat.
            cleanup_pending_deletes(app.handle());
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            open_account,
            sleep_account,
            memory_usage_mb,
            hide_account,
            reload_account,
            delete_account_data,
            navigate_account,
            open_link_in_account,
            fill_account
        ])
        .on_window_event(|window, event| {
            // Semua webview akun mengikuti resize jendela agar tetap pas di
            // area Room Chat saat ditampilkan.
            if let WindowEvent::Resized(_) = event {
                if let Ok((position, size)) = account_bounds(window) {
                    for (label, webview) in window.app_handle().webviews() {
                        if label.starts_with(ACCOUNT_LABEL_PREFIX) {
                            let _ = webview.set_position(position);
                            let _ = webview.set_size(size);
                        }
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error saat menjalankan AI Mission Control");
}
