// Sembunyikan jendela konsol di Windows saat build release.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

fn main() {
    ai_mission_control_lib::run()
}
