# AI Mission Control (Tauri 2)

Aplikasi desktop Windows untuk mengelola banyak akun Muse, Claude, dan ChatGPT
dalam satu jendela. Login dan chat dilakukan **di dalam Room Chat**, dengan sesi
login terpisah per akun. Versi Tauri ini jauh lebih ringan daripada versi
Electron karena memakai WebView2 bawaan Windows, bukan membawa browser sendiri.

## Fitur

- Sidebar: Room Chat, Control Account, Setting, dan daftar akun
- Akun bawaan Muse-1 sampai Muse-5, bisa tambah akun Muse/Claude/ChatGPT
- Sesi login tiap akun terpisah (folder data sendiri per akun)
- Hanya satu webview akun yang hidup pada satu waktu supaya hemat memori;
  pindah akun memuat ulang halaman, tetapi login tidak hilang
- Muat ulang, logout total (hapus data akun), dan hapus akun

## Cara build lewat GitHub Actions

1. Upload repo ini ke GitHub.
2. Buka tab **Actions**, pilih workflow **Build Windows**, klik **Run workflow**
   (workflow juga berjalan otomatis setiap push ke branch `main`).
3. Setelah selesai, unduh artifact **AI-Mission-Control-Windows**.
4. Ekstrak, lalu double-click `ai-mission-control.exe`. Tidak perlu installer.
   Syarat: Windows 10/11 dengan WebView2 Runtime (sudah bawaan di Windows 11
   dan Windows 10 versi baru).

## Cara build lokal (Windows)

Butuh Node.js, Rust, dan Microsoft C++ Build Tools:

```powershell
npm install
npx tauri build --no-bundle
```

Hasilnya di `src-tauri/target/release/ai-mission-control.exe`.

## Struktur

- `src/index.html` — frontend polos (HTML/CSS/JS, tanpa framework)
- `src-tauri/src/lib.rs` — perintah Rust: buka/tutup/reload akun, hapus data akun
- `.github/workflows/build-windows.yml` — build otomatis di GitHub

## Catatan teknis

Menampilkan situs akun di dalam jendela memakai child webview Tauri 2
(`WebviewBuilder` + `Window::add_child`) yang masih di balik fitur Cargo
`unstable`. API-nya bisa berubah di rilis Tauri berikutnya, jadi versi Tauri
sebaiknya tidak dinaikkan sembarangan tanpa menguji ulang.
