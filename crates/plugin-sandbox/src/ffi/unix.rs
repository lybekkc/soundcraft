//! macOS and Linux: POSIX shared memory and semaphores.

use std::ffi::{CString, c_void};
use std::io::{Error, Result};
use std::ptr;

fn text(name: &str) -> Result<CString> {
    CString::new(name).map_err(Error::other)
}

/// Shared memory mapped into this process.
pub struct Mapping {
    at: *mut c_void,
    len: usize,
}

impl Mapping {
    pub fn create(name: &str, len: usize) -> Result<Mapping> {
        Self::map(name, len, libc::O_CREAT | libc::O_EXCL | libc::O_RDWR, true)
    }

    pub fn open(name: &str, len: usize) -> Result<Mapping> {
        Self::map(name, len, libc::O_RDWR, false)
    }

    fn map(name: &str, len: usize, flags: libc::c_int, size: bool) -> Result<Mapping> {
        let name = text(name)?;
        // SAFETY: a NUL-terminated name. The descriptor is closed on every way out; the mapping stays.
        unsafe {
            let fd = libc::shm_open(name.as_ptr(), flags, 0o600 as libc::c_uint);
            if fd < 0 {
                return Err(Error::last_os_error());
            }
            let mut stat: libc::stat = std::mem::zeroed();
            let sized = if size {
                libc::ftruncate(fd, len as libc::off_t) == 0
            } else {
                libc::fstat(fd, &raw mut stat) == 0 && stat.st_size >= len as libc::off_t
            };
            let at =
                if sized { libc::mmap(ptr::null_mut(), len, libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED, fd, 0) } else { libc::MAP_FAILED };
            let error = Error::last_os_error();
            libc::close(fd);
            if at == libc::MAP_FAILED { Err(error) } else { Ok(Mapping { at, len }) }
        }
    }

    pub fn at(&self) -> *mut c_void {
        self.at
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the mapping made in `map`, unmapped once.
        unsafe { libc::munmap(self.at, self.len) };
    }
}

/// Takes the names away; both sides keep what they opened.
pub fn forget(name: &str) {
    if let Ok(name) = text(name) {
        // SAFETY: a NUL-terminated name.
        unsafe {
            libc::shm_unlink(name.as_ptr());
            libc::sem_unlink(name.as_ptr());
        }
    }
}

/// A named semaphore: rung by the app for every block.
pub struct Bell(*mut libc::sem_t);

// SAFETY: a semaphore is made for use from any thread.
unsafe impl Send for Bell {}
// SAFETY: as above.
unsafe impl Sync for Bell {}

impl Bell {
    pub fn create(name: &str) -> Result<Bell> {
        let name = text(name)?;
        // SAFETY: a NUL-terminated name, and the mode and value that `O_CREAT` asks for.
        Self::checked(unsafe { libc::sem_open(name.as_ptr(), libc::O_CREAT | libc::O_EXCL, 0o600 as libc::c_uint, 0 as libc::c_uint) })
    }

    pub fn open(name: &str) -> Result<Bell> {
        let name = text(name)?;
        // SAFETY: a NUL-terminated name.
        Self::checked(unsafe { libc::sem_open(name.as_ptr(), 0) })
    }

    fn checked(at: *mut libc::sem_t) -> Result<Bell> {
        if at == libc::SEM_FAILED { Err(Error::last_os_error()) } else { Ok(Bell(at)) }
    }

    /// Neither waits nor allocates.
    pub fn ring(&self) {
        // SAFETY: an open semaphore.
        unsafe { libc::sem_post(self.0) };
    }

    pub fn wait(&self) {
        // SAFETY: an open semaphore. A signal may interrupt the wait.
        while unsafe { libc::sem_wait(self.0) } != 0 && Error::last_os_error().raw_os_error() == Some(libc::EINTR) {}
    }
}

impl Drop for Bell {
    fn drop(&mut self) {
        // SAFETY: the handle from `sem_open`, closed once.
        unsafe { libc::sem_close(self.0) };
    }
}

/// The plugin process's pipes to the app, taken out of the way of the plugin: some print, and one that did would
/// garble the messages. What it prints goes nowhere, and what it reads is empty.
pub fn take_pipes() -> Result<(std::fs::File, std::fs::File)> {
    use std::os::fd::FromRawFd;
    // SAFETY: called once, before the plugin is loaded. Each descriptor is new and owned by one `File`.
    unsafe {
        let none = libc::open(c"/dev/null".as_ptr(), libc::O_RDWR);
        let (from, to) = (libc::dup(0), libc::dup(1));
        if none < 0 || from < 0 || to < 0 || libc::dup2(none, 0) < 0 || libc::dup2(none, 1) < 0 {
            return Err(Error::last_os_error());
        }
        libc::close(none);
        // Not inherited by a program the plugin starts, which would keep them open.
        libc::fcntl(from, libc::F_SETFD, libc::FD_CLOEXEC);
        libc::fcntl(to, libc::F_SETFD, libc::FD_CLOEXEC);
        Ok((std::fs::File::from_raw_fd(from), std::fs::File::from_raw_fd(to)))
    }
}

/// A crash ends the plugin process at once, without the system's "quit unexpectedly" question on top of the song. The
/// app notices by itself.
pub fn die_quietly() {
    extern "C" fn end(_: libc::c_int) {
        // SAFETY: `_exit` may be called in a signal handler.
        unsafe { libc::_exit(CRASHED) }
    }
    for signal in [libc::SIGSEGV, libc::SIGBUS, libc::SIGILL, libc::SIGFPE, libc::SIGABRT, libc::SIGTRAP] {
        // SAFETY: the handler only calls `_exit`.
        unsafe { libc::signal(signal, end as extern "C" fn(libc::c_int) as libc::sighandler_t) };
    }
}

/// Exit code of a plugin process that crashed.
pub const CRASHED: libc::c_int = 70;

/// Asks for the priority an audio callback has, for blocks of `seconds`.
#[cfg(target_os = "macos")]
#[allow(deprecated, reason = "libc points to the mach2 crate for these, which is no dependency here")]
pub fn realtime_thread(seconds: f64) {
    let mut base = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: calls about this thread, with valid places for their answers.
    unsafe {
        libc::mach_timebase_info(&raw mut base);
        let ticks = |s: f64| (s * 1e9 * f64::from(base.denom) / f64::from(base.numer.max(1))) as u32;
        let mut policy = libc::thread_time_constraint_policy {
            period: ticks(seconds),
            computation: ticks(seconds * 0.5),
            constraint: ticks(seconds),
            preemptible: 1,
        };
        libc::thread_policy_set(
            libc::mach_thread_self(),
            libc::THREAD_TIME_CONSTRAINT_POLICY as libc::thread_policy_flavor_t,
            (&raw mut policy).cast(),
            libc::THREAD_TIME_CONSTRAINT_POLICY_COUNT,
        );
    }
}

#[cfg(not(target_os = "macos"))]
pub fn realtime_thread(_seconds: f64) {}

/// The main thread's turn: what the system and the plugin's window have waiting, for `seconds` at most.
#[cfg(target_os = "macos")]
pub fn main_thread_turn(seconds: f64) {
    use objc2::MainThreadMarker;
    use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy, NSEventMask};
    use objc2_foundation::{NSDate, NSDefaultRunLoopMode};
    use std::sync::Once;
    static START: Once = Once::new();
    let Some(mtm) = MainThreadMarker::new() else { return };
    objc2::rc::autoreleasepool(|_| {
        let app = NSApplication::sharedApplication(mtm);
        START.call_once(|| {
            // Windows, but no icon in the Dock and no menu bar.
            app.setActivationPolicy(NSApplicationActivationPolicy::Accessory);
            app.finishLaunching();
        });
        let mut until = NSDate::dateWithTimeIntervalSinceNow(seconds);
        // SAFETY: a constant of the system's.
        let mode = unsafe { NSDefaultRunLoopMode };
        while let Some(event) = app.nextEventMatchingMask_untilDate_inMode_dequeue(NSEventMask::Any, Some(&until), mode, true) {
            app.sendEvent(&event);
            until = NSDate::distantPast();
        }
    });
}

#[cfg(not(target_os = "macos"))]
pub fn main_thread_turn(seconds: f64) {
    std::thread::sleep(std::time::Duration::from_secs_f64(seconds));
}

/// Brings this process to the front, so that a window it just opened has the keyboard.
pub fn come_forward() {
    #[cfg(target_os = "macos")]
    if let Some(mtm) = objc2::MainThreadMarker::new() {
        #[allow(deprecated, reason = "the call after it needs macOS 14")]
        objc2_app_kit::NSApplication::sharedApplication(mtm).activateIgnoringOtherApps(true);
    }
}

/// Whether the person is in the app or in this process, rather than in another program.
pub fn in_front(app: u32) -> bool {
    #[cfg(target_os = "macos")]
    {
        let front = objc2_app_kit::NSWorkspace::sharedWorkspace().frontmostApplication().map(|a| a.processIdentifier());
        front.is_none_or(|p| p == app as libc::pid_t || p == std::process::id() as libc::pid_t)
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = app;
        true
    }
}

/// Lets the plugin process come forward; only Windows asks for that.
pub fn allow_forward(_process: u32) {}
