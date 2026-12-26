//! Third-party plugins in processes of their own: when a plugin crashes or hangs, only its sound stops, and the song
//! plays on.
//!
//! The process is this program started again with [`HOST_ARG`]: the app hands its `main` to [`child::run`] then. To
//! the mixer a plugin there is a [`Plugin`] like any other ([`spawn`]). Audio, notes and the transport cross in shared
//! memory, block by block; everything else goes over pipes.
//!
//! The design comes from LiveDAW's plugin processes. Off until [`set_enabled`].

#[cfg(any(unix, windows))]
pub mod child;
#[cfg(any(unix, windows))]
mod describe;
#[cfg(any(unix, windows))]
#[allow(unsafe_code)]
mod ffi;
#[cfg(any(unix, windows))]
mod remote;
#[cfg(any(unix, windows))]
mod wire;

use soundcraft_dsp::Plugin;
use std::ffi::OsStr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};

/// The argument that makes the program a plugin process.
pub const HOST_ARG: &str = "--plugin-host";

static ENABLED: AtomicBool = AtomicBool::new(false);
static CRASHES: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// Whether new plugins get a process of their own.
pub fn set_enabled(on: bool) {
    ENABLED.store(on, Ordering::Relaxed);
}

pub fn enabled() -> bool {
    cfg!(any(unix, windows)) && ENABLED.load(Ordering::Relaxed)
}

/// A plugin in a process of its own.
pub struct Spawned {
    pub plugin: Box<dyn Plugin>,
    /// It makes stereo from a mono input.
    pub mono_to_stereo: bool,
}

/// Starts plugin `id` in a process of its own and waits until it is loaded. The process gets `env` on top of this one's
/// environment. Never on the audio thread.
pub fn spawn(id: &str, env: &[(&str, &OsStr)]) -> Result<Spawned, String> {
    #[cfg(any(unix, windows))]
    return remote::RemotePlugin::spawn(id, env).map(|p| Spawned { mono_to_stereo: p.mono_to_stereo(), plugin: Box::new(p) });
    #[cfg(not(any(unix, windows)))]
    Err(format!("{id} {env:?}: plugin processes are not supported on this system"))
}

/// The names of the plugins whose process crashed or hung since this was last asked.
pub fn take_crashes() -> Vec<String> {
    std::mem::take(&mut *lock(&CRASHES))
}

pub(crate) fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}
