//! DeskHand — a tiny desktop-session agent that lets any AI control a
//! Windows or macOS computer. See README.md for the command protocol.

#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
mod windows;
#[cfg(target_os = "macos")]
mod macos;

#[cfg(windows)]
fn main() {
    windows::main();
}

#[cfg(target_os = "macos")]
fn main() {
    macos::main();
}

#[cfg(not(any(windows, target_os = "macos")))]
fn main() {
    eprintln!("DeskHand supports Windows and macOS only.");
}
