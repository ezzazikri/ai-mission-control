use std::path::PathBuf;
use std::sync::Mutex;

use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager, State, WebviewUrl, Window, WindowEvent,
};

/// Lebar sidebar dan tinggi topbar di frontend (src/index.html), dalam piksel logis.
/// Child webview akun diposisikan tepat di area kanan bawah topbar.
const SIDEBAR_WIDTH: f64 = 270.0;
const TOPBAR_HEIGHT: f64 = 58.0;

/// Label tetap untuk child webview akun. Hanya SATU yang hidup pada satu waktu
/// supaya memori ringan; sesi login tetap tersimpan di data_directory per akun.
const ACCOUNT_WEBVIEW_LABEL: &str = "account-view";

#[derive(Default)]
struct AppState {
    /// ID akun yang sedang ditampilkan, bila ada.
    active_account: Mutex<Option<String>>,
}

/// ID akun dipakai sebagai nama folder, jadi hanya izinkan karakter aman.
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

/// Folder data (cookie, localStorage, cache WebView2) khusus satu akun.
/// Inilah yang membuat sesi login tiap akun terpisah dan tidak saling menendang.
fn account_data_dir(app: &AppHandle, id: &str) -> Result<PathBuf, String> {
    let base = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("Folder data aplikasi tidak ditemukan: {e}"))?;
    Ok(base.join("accounts").join(sanitize_id(id)?))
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

fn close_account_webview(app: &AppHandle) {
    if let Some(webview) = app.get_webview(ACCOUNT_WEBVIEW_LABEL) {
        let _ = webview.close();
    }
    // Penutupan webview di Windows berjalan async: labelnya masih terdaftar
    // sesaat. Tunggu sampai benar-benar hilang supaya membuka webview baru
    // dengan label yang sama tidak gagal "already exists".
    for _ in 0..60 {
        if app.get_webview(ACCOUNT_WEBVIEW_LABEL).is_none() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

/// Buka situs akun di dalam jendela aplikasi (child webview di area Room Chat).
/// Perintah ini async karena di Windows pembuatan webview dari perintah sinkron
/// bisa deadlock (peringatan resmi Tauri/WebView2).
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

    let data_dir = account_data_dir(&app, &id)?;
    std::fs::create_dir_all(&data_dir)
        .map_err(|e| format!("Folder data akun gagal dibuat: {e}"))?;

    // Tutup webview akun sebelumnya: hanya satu yang hidup (hemat memori).
    close_account_webview(&app);

    let (position, size) = account_bounds(&window)?;
    let builder = tauri::webview::WebviewBuilder::new(
        ACCOUNT_WEBVIEW_LABEL,
        WebviewUrl::External(parsed),
    )
    .data_directory(data_dir)
    .auto_resize();

    window
        .add_child(builder, position, size)
        .map_err(|e| format!("Webview akun gagal dibuka: {e}"))?;

    *state.active_account.lock().unwrap() = Some(id);
    Ok(())
}

/// Tutup webview akun aktif (sesi login tetap tersimpan di folder datanya).
#[tauri::command]
async fn close_account(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    close_account_webview(&app);
    *state.active_account.lock().unwrap() = None;
    Ok(())
}

/// Muat ulang halaman akun aktif.
#[tauri::command]
async fn reload_account(app: AppHandle) -> Result<(), String> {
    if let Some(webview) = app.get_webview(ACCOUNT_WEBVIEW_LABEL) {
        webview
            .eval("window.location.reload()")
            .map_err(|e| format!("Reload gagal: {e}"))?;
    }
    Ok(())
}

/// Hapus seluruh data/sesi satu akun (logout total + bersih-bersih).
/// Webview akun ditutup dulu; di Windows folder WebView2 kadang masih terkunci
/// sesaat, jadi kegagalan dilaporkan apa adanya ke frontend.
#[tauri::command]
async fn delete_account_data(
    app: AppHandle,
    state: State<'_, AppState>,
    id: String,
) -> Result<(), String> {
    // Selalu tutup webview akun: hanya satu yang hidup, dan folder datanya
    // terkunci selama webview itu masih terbuka (os error 32 di Windows).
    close_account_webview(&app);
    *state.active_account.lock().unwrap() = None;
    let dir = account_data_dir(&app, &id)?;
    if dir.exists() {
        // Proses WebView2 butuh waktu melepas kunci file setelah webview
        // ditutup, jadi coba hapus berulang sampai sekitar 5 detik.
        let mut last_err = None;
        for _ in 0..20 {
            match std::fs::remove_dir_all(&dir) {
                Ok(()) => {
                    last_err = None;
                    break;
                }
                Err(e) => {
                    last_err = Some(e);
                    std::thread::sleep(std::time::Duration::from_millis(250));
                }
            }
        }
        if let Some(e) = last_err {
            return Err(format!("Data akun gagal dihapus (mungkin masih terkunci): {e}"));
        }
    }
    Ok(())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .manage(AppState::default())
        .invoke_handler(tauri::generate_handler![
            open_account,
            close_account,
            reload_account,
            delete_account_data
        ])
        .on_window_event(|window, event| {
            // Child webview mengikuti resize jendela agar tetap pas di area Room Chat.
            if let WindowEvent::Resized(_) = event {
                if let Some(webview) = window.app_handle().get_webview(ACCOUNT_WEBVIEW_LABEL) {
                    if let Ok((position, size)) = account_bounds(window) {
                        let _ = webview.set_position(position);
                        let _ = webview.set_size(size);
                    }
                }
            }
        })
        .run(tauri::generate_context!())
        .expect("error saat menjalankan AI Mission Control");
}
