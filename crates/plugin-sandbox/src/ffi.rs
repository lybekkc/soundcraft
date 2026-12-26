//! Shared memory, the semaphore that wakes the plugin process, and the system calls that process makes for itself.

use soundcraft_dsp::Transport;
use std::io::Result;
use std::ptr;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};

#[cfg(unix)]
#[path = "ffi/unix.rs"]
mod sys;
#[cfg(windows)]
#[path = "ffi/windows.rs"]
mod sys;

pub use sys::{Bell, allow_forward, come_forward, die_quietly, forget, in_front, main_thread_turn, realtime_thread, take_pipes};

/// Frames in one exchange; a longer block goes in parts.
pub const MAX_FRAMES: usize = 4096;
pub const MAX_CHANNELS: usize = 64;
pub const MAX_EVENTS: usize = 2048;
/// Parameters whose live value is shown; a plugin's others read as unknown.
pub const MAX_PARAMS: usize = 8192;

/// What an [`Event`] is.
pub mod event {
    pub const NOTE_ON: u32 = 1;
    pub const NOTE_OFF: u32 = 2;
    pub const MIDI: u32 = 3;
    pub const ALL_NOTES_OFF: u32 = 4;
    pub const RESET: u32 = 5;
    pub const PARAM: u32 = 6;
    pub const RESUME: u32 = 7;
}

/// Something for the plugin before a block, in order. Any bits are a valid event.
#[repr(C)]
#[derive(Clone, Copy, Default, Debug, PartialEq)]
pub struct Event {
    pub kind: u32,
    pub offset: u32,
    pub a: u32,
    pub b: u32,
    pub value: f32,
}

/// [`Transport`] with a layout both processes agree on, and valid whatever its bits.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct RawTransport {
    set: u32,
    playing: u32,
    recording: u32,
    numerator: u32,
    denominator: u32,
    pad: u32,
    tempo: f64,
    samples: i64,
    seconds: f64,
    quarters: f64,
    bar_start: f64,
    bar: i64,
}

/// The counters and answers in the shared memory.
#[repr(C)]
pub struct Counters {
    /// The block the app asked for last, and the one the plugin process finished last.
    pub asked: AtomicU64,
    pub done: AtomicU64,
    /// The plugin process is to end.
    pub quit: AtomicU32,
    pub frames: AtomicU32,
    pub channels: AtomicU32,
    pub events: AtomicU32,
    /// From the plugin process: samples, and dB as `f32` bits.
    pub latency: AtomicU32,
    pub tail: AtomicU32,
    pub reduction: AtomicU32,
    /// How often [`soundcraft_dsp::Plugin::idle`] restarted it, and the blocks its editor counted.
    pub restarts: AtomicU32,
    pub blocks: AtomicU64,
    /// Its parameters' values now, as `f32` bits.
    pub params: [AtomicU32; MAX_PARAMS],
}

#[repr(C)]
struct Shared {
    counters: Counters,
    transport: RawTransport,
    events: [Event; MAX_EVENTS],
    audio: [[f32; MAX_FRAMES]; MAX_CHANNELS],
}

/// The memory both processes see. The plain parts have one owner at a time: the app until it raises `asked`, the
/// plugin process until `done` reaches it. A process that breaks that rule spoils the sound of its own plugin only:
/// every value here is valid whatever its bits, and nothing here is an address or a length that is trusted.
pub struct Region(sys::Mapping);

// SAFETY: a mapping that lives as long as the value; see above for who touches what.
unsafe impl Send for Region {}
// SAFETY: as above. The counters are atomics.
unsafe impl Sync for Region {}

impl Region {
    /// The app's side: new memory, zeroed, which is a valid [`Shared`].
    pub fn create(name: &str) -> Result<Region> {
        sys::Mapping::create(name, size_of::<Shared>()).map(Region)
    }

    /// The plugin process's side. Refuses memory that is too small: that would fault on use.
    pub fn open(name: &str) -> Result<Region> {
        sys::Mapping::open(name, size_of::<Shared>()).map(Region)
    }

    fn at(&self) -> *mut Shared {
        self.0.at().cast()
    }

    pub fn counters(&self) -> &Counters {
        // SAFETY: mapped as long as `self`, and only atomics.
        unsafe { &(*self.at()).counters }
    }

    /// Writes the start of channel `ch`; a channel there is no room for is left out.
    pub fn write_audio(&self, ch: usize, from: &[f32]) {
        if ch < MAX_CHANNELS {
            // SAFETY: inside channel `ch`, never through a reference to the shared memory.
            unsafe { ptr::copy_nonoverlapping(from.as_ptr(), (&raw mut (*self.at()).audio[ch]).cast::<f32>(), from.len().min(MAX_FRAMES)) };
        }
    }

    pub fn read_audio(&self, ch: usize, to: &mut [f32]) {
        if ch < MAX_CHANNELS {
            // SAFETY: as in `write_audio`; any bits are an `f32`.
            unsafe { ptr::copy_nonoverlapping((&raw const (*self.at()).audio[ch]).cast::<f32>(), to.as_mut_ptr(), to.len().min(MAX_FRAMES)) };
        }
    }

    pub fn write_events(&self, from: &[Event]) {
        let n = from.len().min(MAX_EVENTS);
        // SAFETY: inside the event list, as above.
        unsafe { ptr::copy_nonoverlapping(from.as_ptr(), (&raw mut (*self.at()).events).cast::<Event>(), n) };
        self.counters().events.store(n as u32, Ordering::Relaxed);
    }

    pub fn event(&self, at: usize) -> Event {
        if at >= MAX_EVENTS {
            return Event::default();
        }
        // SAFETY: inside the event list; any bits are an event.
        unsafe { ptr::read((&raw const (*self.at()).events).cast::<Event>().add(at)) }
    }

    pub fn write_transport(&self, t: Option<&Transport>) {
        let raw = t.map_or_else(RawTransport::default, |t| RawTransport {
            set: 1,
            playing: u32::from(t.playing),
            recording: u32::from(t.recording),
            numerator: t.numerator,
            denominator: t.denominator,
            pad: 0,
            tempo: t.tempo,
            samples: t.samples,
            seconds: t.seconds,
            quarters: t.quarters,
            bar_start: t.bar_start,
            bar: t.bar,
        });
        // SAFETY: mapped, as above.
        unsafe { ptr::write(&raw mut (*self.at()).transport, raw) };
    }

    pub fn transport(&self) -> Option<Transport> {
        // SAFETY: mapped, as above; any bits are valid.
        let r = unsafe { ptr::read(&raw const (*self.at()).transport) };
        (r.set != 0).then_some(Transport {
            playing: r.playing != 0,
            recording: r.recording != 0,
            tempo: r.tempo,
            numerator: r.numerator,
            denominator: r.denominator,
            samples: r.samples,
            seconds: r.seconds,
            quarters: r.quarters,
            bar_start: r.bar_start,
            bar: r.bar,
        })
    }
}
