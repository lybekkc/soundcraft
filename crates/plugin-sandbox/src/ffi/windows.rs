//! Windows: a named file mapping in memory and a named semaphore.

use std::ffi::c_void;
use std::fs::File;
use std::io::{Error, Result};
use std::os::windows::io::FromRawHandle;
use std::ptr;
use windows_sys::Win32::Foundation::{
    CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, SetHandleInformation,
};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::Console::{GetStdHandle, STD_INPUT_HANDLE, STD_OUTPUT_HANDLE, SetStdHandle};
use windows_sys::Win32::System::Diagnostics::Debug::{
    EXCEPTION_POINTERS, SEM_FAILCRITICALERRORS, SEM_NOGPFAULTERRORBOX, SetErrorMode, SetUnhandledExceptionFilter,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, OpenFileMappingW, PAGE_READWRITE, UnmapViewOfFile,
};
use windows_sys::Win32::System::Ole::OleInitialize;
use windows_sys::Win32::System::Threading::{
    AvSetMmThreadCharacteristicsW, CreateSemaphoreW, GetCurrentProcess, INFINITE, OpenSemaphoreW, ReleaseSemaphore, SEMAPHORE_MODIFY_STATE,
    SYNCHRONIZATION_SYNCHRONIZE, TerminateProcess, WaitForSingleObject,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE, PeekMessageW, QS_ALLINPUT,
    TranslateMessage,
};

fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

/// A name for this logon session. Mappings and semaphores share one set of names, so `kind` tells them apart.
fn object(kind: &str, name: &str) -> Vec<u16> {
    wide(&format!("Local\\{}-{kind}", name.trim_start_matches('/')))
}

/// Shared memory mapped into this process. The handle keeps its name until the value is dropped.
pub struct Mapping {
    at: *mut c_void,
    handle: HANDLE,
}

impl Mapping {
    pub fn create(name: &str, len: usize) -> Result<Mapping> {
        let (high, low) = ((len as u64 >> 32) as u32, len as u32);
        // SAFETY: a NUL-terminated name. The memory is the paging file's, new and zeroed. A name that is taken opens
        // the other's memory, but the names hold this process's id and a count.
        Self::map(unsafe { CreateFileMappingW(INVALID_HANDLE_VALUE, ptr::null(), PAGE_READWRITE, high, low, object("mem", name).as_ptr()) }, len)
    }

    /// Memory smaller than `len` is refused by the system.
    pub fn open(name: &str, len: usize) -> Result<Mapping> {
        // SAFETY: a NUL-terminated name.
        Self::map(unsafe { OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, object("mem", name).as_ptr()) }, len)
    }

    fn map(handle: HANDLE, len: usize) -> Result<Mapping> {
        if handle.is_null() {
            return Err(Error::last_os_error());
        }
        // SAFETY: an open mapping, closed again when it can't be seen here.
        unsafe {
            let at = MapViewOfFile(handle, FILE_MAP_ALL_ACCESS, 0, 0, len).Value;
            if at.is_null() {
                let error = Error::last_os_error();
                CloseHandle(handle);
                return Err(error);
            }
            Ok(Mapping { at, handle })
        }
    }

    pub fn at(&self) -> *mut c_void {
        self.at
    }
}

impl Drop for Mapping {
    fn drop(&mut self) {
        // SAFETY: the view and the handle from `map`, let go of once.
        unsafe {
            UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.at });
            CloseHandle(self.handle);
        }
    }
}

/// The names go with the last handle here.
pub fn forget(_name: &str) {}

/// A named semaphore: rung by the app for every block.
pub struct Bell(HANDLE);

// SAFETY: a semaphore is made for use from any thread.
unsafe impl Send for Bell {}
// SAFETY: as above.
unsafe impl Sync for Bell {}

impl Bell {
    pub fn create(name: &str) -> Result<Bell> {
        // SAFETY: a NUL-terminated name.
        Self::checked(unsafe { CreateSemaphoreW(ptr::null(), 0, i32::MAX, object("bell", name).as_ptr()) })
    }

    pub fn open(name: &str) -> Result<Bell> {
        // SAFETY: a NUL-terminated name.
        Self::checked(unsafe { OpenSemaphoreW(SYNCHRONIZATION_SYNCHRONIZE | SEMAPHORE_MODIFY_STATE, 0, object("bell", name).as_ptr()) })
    }

    fn checked(handle: HANDLE) -> Result<Bell> {
        if handle.is_null() { Err(Error::last_os_error()) } else { Ok(Bell(handle)) }
    }

    /// Neither waits nor allocates.
    pub fn ring(&self) {
        // SAFETY: an open semaphore.
        unsafe { ReleaseSemaphore(self.0, 1, ptr::null_mut()) };
    }

    pub fn wait(&self) {
        // SAFETY: an open semaphore.
        unsafe { WaitForSingleObject(self.0, INFINITE) };
    }
}

impl Drop for Bell {
    fn drop(&mut self) {
        // SAFETY: the handle from `checked`, closed once.
        unsafe { CloseHandle(self.0) };
    }
}

/// The plugin process's pipes to the app, taken out of the way of the plugin: some print, and one that did would
/// garble the messages. What it prints goes nowhere, and what it reads is empty.
pub fn take_pipes() -> Result<(File, File)> {
    // SAFETY: called once, before the plugin is loaded. Each handle is new and owned by one `File`; the copies are not
    // inherited by a program the plugin starts.
    unsafe {
        let me = GetCurrentProcess();
        let copy = |handle: HANDLE| {
            let mut to: HANDLE = ptr::null_mut();
            let copied = DuplicateHandle(me, handle, me, &raw mut to, 0, 0, DUPLICATE_SAME_ACCESS) != 0;
            if copied { Ok(File::from_raw_handle(to)) } else { Err(Error::last_os_error()) }
        };
        let (input, output) = (GetStdHandle(STD_INPUT_HANDLE), GetStdHandle(STD_OUTPUT_HANDLE));
        let pipes = (copy(input)?, copy(output)?);
        let share = FILE_SHARE_READ | FILE_SHARE_WRITE;
        let none = CreateFileW(wide("NUL").as_ptr(), GENERIC_READ | GENERIC_WRITE, share, ptr::null(), OPEN_EXISTING, 0, ptr::null_mut());
        if none == INVALID_HANDLE_VALUE {
            return Err(Error::last_os_error());
        }
        SetStdHandle(STD_INPUT_HANDLE, none);
        SetStdHandle(STD_OUTPUT_HANDLE, none);
        // The C library took the pipes when the process started, and a plugin prints through it.
        let c_none = libc::open(c"NUL".as_ptr(), libc::O_RDWR);
        if c_none >= 0 {
            libc::dup2(c_none, 0);
            libc::dup2(c_none, 1);
        }
        // Where the C library doesn't have them they are still open, and are not to reach another program.
        SetHandleInformation(input, 1, 0);
        SetHandleInformation(output, 1, 0);
        Ok(pipes)
    }
}

/// Exit code of a plugin process that crashed.
const CRASHED: u32 = 70;

/// A crash ends the plugin process at once, without the system's question on top of the song. The app notices by itself.
pub fn die_quietly() {
    unsafe extern "system" fn end(_: *const EXCEPTION_POINTERS) -> i32 {
        // SAFETY: ends this process.
        unsafe { TerminateProcess(GetCurrentProcess(), CRASHED) };
        1
    }
    // SAFETY: the filter only ends the process.
    unsafe {
        SetErrorMode(SEM_FAILCRITICALERRORS | SEM_NOGPFAULTERRORBOX);
        SetUnhandledExceptionFilter(Some(end));
    }
}

/// Asks for the priority an audio callback has.
pub fn realtime_thread(_seconds: f64) {
    let mut index = 0;
    // SAFETY: a NUL-terminated name of a task Windows has, and a place for its answer.
    unsafe { AvSetMmThreadCharacteristicsW(wide("Pro Audio").as_ptr(), &raw mut index) };
}

/// The main thread's turn: what the system and the plugin's window have waiting, for `seconds` at most.
pub fn main_thread_turn(seconds: f64) {
    static START: std::sync::Once = std::sync::Once::new();
    // SAFETY: calls about this thread's own messages, with a valid place for each. Plugins expect OLE on the main
    // thread, for drag and drop.
    unsafe {
        START.call_once(|| {
            OleInitialize(ptr::null());
        });
        MsgWaitForMultipleObjectsEx(0, ptr::null(), (seconds * 1e3) as u32, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
        let mut message: MSG = std::mem::zeroed();
        while PeekMessageW(&raw mut message, ptr::null_mut(), 0, 0, PM_REMOVE) != 0 {
            TranslateMessage(&raw const message);
            DispatchMessageW(&raw const message);
        }
    }
}

/// A window that opens comes forward by itself once [`allow_forward`] let it.
pub fn come_forward() {}

/// The app has the keyboard, so it is asked before the process it started may take it.
pub fn allow_forward(process: u32) {
    // SAFETY: takes any id.
    unsafe { AllowSetForegroundWindow(process) };
}

/// The plugin's window is an ordinary one here, which other programs cover: it needs no hiding.
pub fn in_front(_app: u32) -> bool {
    true
}
