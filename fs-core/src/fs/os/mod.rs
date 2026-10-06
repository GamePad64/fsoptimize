//! The per-OS backends: one submodule per target platform, cfg-selected
//! (os-port spec §2.1). The portable code names [`PlatformBackend`] when it
//! needs "the backend of whatever we are running on" — the cfg lives here,
//! once, not in every consumer.
//!
//! Off Linux the backends are loud placeholders: every operation answers
//! `Err(Unsupported)`, which the tools surface as their unsupported-class
//! skips. The real macOS and Windows implementations land in os-port tasks
//! 2-4; nothing here pretends to work.

#[cfg(target_os = "linux")]
pub mod linux;
#[cfg(target_os = "macos")]
pub mod macos;
#[cfg(target_os = "windows")]
pub mod windows;

/// The backend of the running platform.
#[cfg(target_os = "linux")]
pub use linux::LinuxBackend as PlatformBackend;
#[cfg(target_os = "macos")]
pub use macos::MacosBackend as PlatformBackend;
#[cfg(target_os = "windows")]
pub use windows::WindowsBackend as PlatformBackend;

/// The filesystem block size of the volume holding `path` — the per-volume
/// alignment every tool aligns its requests to. Linux reads it from statx;
/// the stub platforms answer `Err(Unsupported)` until their backends land.
#[cfg(target_os = "linux")]
pub use linux::ffi::fs_block_size;
#[cfg(target_os = "macos")]
pub use macos::fs_block_size;
#[cfg(target_os = "windows")]
pub use windows::fs_block_size;
