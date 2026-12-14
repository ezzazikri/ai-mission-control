use std::path::PathBuf;
use std::sync::Mutex;

use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, State, WebviewUrl, Window, WindowEvent,
};

/// Lebar sidebar dan tinggi topbar di frontend (src/index.html), dalam piksel logis.
/// Child webview akun diposisikan tepat di area kanan bawah topbar.
const SIDEBAR_WIDTH: f64 = 270.0;
const TOPBAR_HEIGHT: f64 = 58.0;

/// Awalan label child webview per akun: "account-<id>".
/// Webview tiap akun tetap hidup dan hanya disembunyikan saat pindah sheet,
/// jadi posisi chat tetap dan halaman tidak reload.
const ACCOUNT_LABEL_PREFIX: &str = "account-";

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
) -> Result<(), String> {
    let parsed: tauri::Url = url
        .parse()
        .map_err(|_| format!("URL tidak valid: {url}"))?;
    // Hanya izinkan situs platform yang dikenal, bukan URL sembarang.
    match parsed.host_str() {
        Some("muse.ai") | Some("claude.ai") | Some("chatgpt.com") => {}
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
        let builder = tauri::webview::WebviewBuilder::new(label, WebviewUrl::External(parsed))
            .data_directory(data_dir)
            .auto_resize();
        window
            .add_child(builder, position, size)
            .map_err(|e| format!("Webview akun gagal dibuka: {e}"))?;
    }

    *state.active_account.lock().unwrap() = Some(id);
    Ok(())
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
            hide_account,
            reload_account,
            delete_account_data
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
