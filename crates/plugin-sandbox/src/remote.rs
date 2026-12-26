//! The app's side of a plugin in its own process: a [`Plugin`] like any other to the mixer. Each block is handed over
//! and waited for, but never for long: when the process is late, an effect lets the sound through dry and an instrument
//! is silent. Once it is gone every sample is NaN, which the mixer takes as a plugin that failed: it takes the plugin out
//! of the sound and says so, also after an export.

use crate::child::{number, numbered};
use crate::describe::Traits;
use crate::ffi::{Bell, Event, MAX_CHANNELS, MAX_EVENTS, MAX_FRAMES, Region, event};
use crate::lock;
use crate::wire::{self, Kind, Message};
use soundcraft_dsp::{Plugin, PluginEditor, PluginInfo, PluginStateReader, Transport};
use std::cell::Cell;
use std::ffi::OsStr;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Loading can take long: sample libraries.
const LOADING: Duration = Duration::from_secs(60);
const ANSWER: Duration = Duration::from_secs(10);
/// The window's thread waits for these, so they are short.
const QUICK: Duration = Duration::from_millis(250);
/// A block that is not done after this long will not be.
const HUNG: Duration = Duration::from_secs(3);
/// The part of the time an audio thread may spend waiting for plugin processes, all of them together.
const SHARE: f64 = 0.6;

struct Link {
    region: Region,
    bell: Bell,
    info: &'static PluginInfo,
    traits: Traits,
    process: u32,
    /// The question's pipe, its number and the answers. Never touched by the audio thread.
    talk: Mutex<Talk>,
    news: Mutex<News>,
    dead: AtomicBool,
    /// The app is done with it: its end is not a crash.
    closing: AtomicBool,
    open: AtomicBool,
}

struct Talk {
    to: ChildStdin,
    answers: Receiver<Message>,
    number: u32,
}

#[derive(Default)]
struct News {
    edits: Vec<(String, f32)>,
    dirty: bool,
}

impl Link {
    /// Asks and waits for the answer: `None` when none came in time or the plugin process said no.
    fn ask(&self, kind: Kind, body: &[u8], wait: Duration) -> Result<Vec<u8>, String> {
        let gone = || format!("{} is not answering", self.info.name);
        if self.dead.load(Ordering::Acquire) {
            return Err(format!("{} has crashed", self.info.name));
        }
        let mut talk = lock(&self.talk);
        talk.number = talk.number.wrapping_add(1).max(1);
        let number = talk.number;
        wire::send(&mut talk.to, kind, number, body).map_err(|_| gone())?;
        let until = Instant::now() + wait;
        loop {
            let m = talk.answers.recv_timeout(until.saturating_duration_since(Instant::now())).map_err(|_| gone())?;
            // An answer that came too late for its own question is passed over.
            if m.number == number {
                return if m.kind == Kind::Ok { Ok(m.body) } else { Err(String::from_utf8_lossy(&m.body).into_owned()) };
            }
        }
    }

    /// Sorts what the plugin process says until its pipe ends.
    fn listen(&self, from: &mut std::process::ChildStdout, answers: &std::sync::mpsc::Sender<Message>) {
        while let Ok(m) = wire::receive(from) {
            match m.kind {
                Kind::Edit => {
                    if let Some((id, value)) = numbered(&m.body) {
                        let mut news = lock(&self.news);
                        match news.edits.iter_mut().find(|e| e.0 == id) {
                            Some(e) => e.1 = value,
                            None => news.edits.push((id.to_owned(), value)),
                        }
                    }
                }
                Kind::Dirty => lock(&self.news).dirty = true,
                Kind::Closed => self.open.store(false, Ordering::Release),
                _ => {
                    if answers.send(m).is_err() {
                        return;
                    }
                }
            }
        }
    }

    /// Waits for the process to end, and ends it when it hangs or doesn't stop when told.
    fn watch(&self, child: &mut Child) {
        let c = self.region.counters();
        let (mut last, mut since) = (0, Instant::now());
        while !matches!(child.try_wait(), Ok(Some(_)) | Err(_)) {
            let closing = self.closing.load(Ordering::Acquire);
            let (asked, done) = (c.asked.load(Ordering::Relaxed), c.done.load(Ordering::Relaxed));
            if !closing && (asked == done || done != last) {
                (last, since) = (done, Instant::now());
            }
            if since.elapsed() > HUNG {
                let _ = child.kill();
                let _ = child.wait();
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        self.dead.store(true, Ordering::Release);
        self.open.store(false, Ordering::Release);
        if !self.closing.load(Ordering::Acquire) {
            log::error!("{}: the plug-in's process crashed or hung; it is out of the sound until it is loaded again", self.info.name);
            lock(&crate::CRASHES).push(self.info.name.to_owned());
        }
    }
}

pub struct RemotePlugin {
    link: Arc<Link>,
    rate: f32,
    offline: bool,
    events: Vec<Event>,
    /// What each parameter was set to last, and the declared default for one that was never set. A plugin may start with
    /// other values than the defaults it declares (Dexed declares 0 throughout), and the mixer sends a stored value that
    /// differs from the one here: an untouched parameter then stays as the plugin has it.
    params: Vec<f32>,
    transport: Option<Transport>,
    /// Still on an earlier block.
    behind: bool,
}

/// Takes the name away however loading goes: both sides have the memory open by then.
struct Named(String);

impl Drop for Named {
    fn drop(&mut self) {
        crate::ffi::forget(&self.0);
    }
}

impl RemotePlugin {
    pub fn mono_to_stereo(&self) -> bool {
        self.link.traits.mono_to_stereo
    }

    pub fn spawn(id: &str, env: &[(&str, &OsStr)]) -> Result<RemotePlugin, String> {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let failed = |e: std::io::Error| format!("{id}: the plug-in's process did not start: {e}");
        let app = std::process::id();
        // At most 31 bytes, the limit on macOS.
        let name = Named(format!("/sc-{app:x}-{:x}", NEXT.fetch_add(1, Ordering::Relaxed)));
        let region = Region::create(&name.0).map_err(failed)?;
        let bell = Bell::create(&name.0).map_err(failed)?;
        let mut child = Command::new(std::env::current_exe().map_err(failed)?)
            .args([crate::HOST_ARG, id, &name.0, &app.to_string()])
            .envs(env.iter().copied())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(failed)?;
        let (Some(to), Some(mut from)) = (child.stdin.take(), child.stdout.take()) else { return Err(format!("{id}: no pipes")) };
        let (tell, answers) = channel();
        let (ready, loaded) = channel();
        let (hand, link) = channel::<Arc<Link>>();
        std::thread::Builder::new()
            .name("plugin news".into())
            .spawn(move || {
                let _ = ready.send(wire::receive(&mut from));
                if let Ok(link) = link.recv() {
                    link.listen(&mut from, &tell);
                }
            })
            .map_err(failed)?;
        let first = loaded.recv_timeout(LOADING);
        let described = match first {
            Ok(Ok(m)) if m.kind == Kind::Ready => crate::describe::read(&m.body).ok_or_else(|| format!("{id}: unreadable description")),
            Ok(Ok(m)) => Err(String::from_utf8_lossy(&m.body).into_owned()),
            Ok(Err(_)) => Err(format!("{id} crashed while it was loaded")),
            Err(_) => Err(format!("{id} took too long to load")),
        };
        let described = match described {
            Ok(d) => d,
            Err(why) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(why);
            }
        };
        let info = described.info;
        let made = Arc::new(Link {
            region,
            bell,
            info,
            traits: described.traits,
            process: child.id(),
            talk: Mutex::new(Talk { to, answers, number: 0 }),
            news: Mutex::default(),
            dead: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            open: AtomicBool::new(false),
        });
        let _ = hand.send(made.clone());
        let watched = made.clone();
        std::thread::Builder::new().name("plugin watch".into()).spawn(move || watched.watch(&mut child)).map_err(failed)?;
        Ok(RemotePlugin {
            link: made,
            rate: 48_000.0,
            offline: false,
            events: Vec::with_capacity(MAX_EVENTS),
            params: info.params.iter().map(|p| p.default).collect(),
            transport: None,
            behind: false,
        })
    }

    fn push(&mut self, e: Event) {
        if self.events.len() < MAX_EVENTS {
            self.events.push(e);
        }
    }

    fn without(&self, io: &mut [Vec<f32>], from: usize, frames: usize) {
        let value = match self.link.dead.load(Ordering::Acquire) {
            true => f32::NAN,
            false if self.link.info.is_instrument => 0.0,
            false => return,
        };
        io.iter_mut().filter_map(|c| c.get_mut(from..from + frames)).for_each(|c| c.fill(value));
    }

    /// One exchange of `frames` frames, `from` frames into the block.
    fn exchange(&mut self, io: &mut [Vec<f32>], from: usize, frames: usize) {
        let link = Arc::clone(&self.link);
        let c = link.region.counters();
        if link.dead.load(Ordering::Acquire) {
            self.events.clear();
            return self.without(io, from, frames);
        }
        if self.behind {
            if c.done.load(Ordering::Acquire) != c.asked.load(Ordering::Relaxed) {
                // The events wait too, so no note-off is lost.
                return self.without(io, from, frames);
            }
            self.behind = false;
        }
        for (ch, buffer) in io.iter().enumerate() {
            link.region.write_audio(ch, buffer.get(from..from + frames).unwrap_or_default());
        }
        link.region.write_events(&self.events);
        self.events.clear();
        link.region.write_transport(self.transport.as_ref());
        c.frames.store(frames as u32, Ordering::Relaxed);
        c.channels.store(io.len().min(MAX_CHANNELS) as u32, Ordering::Relaxed);
        let block = c.asked.load(Ordering::Relaxed) + 1;
        c.asked.store(block, Ordering::Release);
        link.bell.ring();
        let done = || c.done.load(Ordering::Acquire) == block;
        let came = if self.offline { wait_long(&link, done) } else { wait_briefly(frames as f64 / f64::from(self.rate.max(1.0)), done) };
        if !came {
            self.behind = true;
            return self.without(io, from, frames);
        }
        for (ch, buffer) in io.iter_mut().enumerate() {
            link.region.read_audio(ch, buffer.get_mut(from..from + frames).unwrap_or_default());
        }
    }
}

/// An offline render has no deadline: it waits as long as the process lives (the watch ends one that hangs).
fn wait_long(link: &Link, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    while !done() {
        if link.dead.load(Ordering::Acquire) {
            return done();
        }
        // Most blocks take less than the shortest sleep some systems have.
        if start.elapsed() < Duration::from_millis(2) {
            std::thread::yield_now();
        } else {
            std::thread::sleep(Duration::from_micros(50));
        }
    }
    true
}

thread_local! {
    /// What this thread may still wait, in seconds, and when that was counted.
    static LEFT: Cell<(f64, Option<Instant>)> = const { Cell::new((0.0, None)) };
}

/// Waits for `done`, on an audio thread with `block` seconds of sound to make. All plugins on the thread share the
/// time: it grows with the clock, [`SHARE`] of it, up to a block's worth. So several slow ones in a row cost no more
/// than one, and there is time left for the rest of the mix.
fn wait_briefly(block: f64, done: impl Fn() -> bool) -> bool {
    let start = Instant::now();
    let most = SHARE * block;
    let (left, counted) = LEFT.get();
    let left = counted.map_or(most, |t| (left + SHARE * start.duration_since(t).as_secs_f64()).min(most));
    let came = loop {
        if done() {
            break true;
        }
        if start.elapsed().as_secs_f64() >= left {
            break done();
        }
        std::hint::spin_loop();
    };
    LEFT.set((left - start.elapsed().as_secs_f64(), Some(start)));
    came
}

impl Drop for RemotePlugin {
    fn drop(&mut self) {
        self.link.closing.store(true, Ordering::Release);
        self.link.region.counters().quit.store(1, Ordering::Release);
        self.link.bell.ring();
    }
}

impl Plugin for RemotePlugin {
    fn info(&self) -> &'static PluginInfo {
        self.link.info
    }

    fn prepare(&mut self, sample_rate: f32, max_block: usize, channels: usize) {
        self.rate = sample_rate;
        let word = |n: usize| u32::try_from(n).unwrap_or(u32::MAX).to_le_bytes();
        let body = [sample_rate.to_bits().to_le_bytes(), word(max_block.min(MAX_FRAMES)), word(channels)].concat();
        if let Err(why) = self.link.ask(Kind::Prepare, &body, ANSWER) {
            log::warn!("{why}");
        }
    }

    fn set_offline(&mut self, offline: bool) {
        self.offline = offline;
        let _ = self.link.ask(Kind::Offline, &[u8::from(offline)], ANSWER);
    }

    fn reset(&mut self) {
        self.push(Event { kind: event::RESET, ..Event::default() });
    }

    fn resume(&mut self) {
        self.push(Event { kind: event::RESUME, ..Event::default() });
    }

    fn set_param(&mut self, id: &str, value: f32) -> bool {
        let Some(i) = self.link.info.params.iter().position(|p| p.id == id) else { return false };
        let (Some(p), Some(now)) = (self.link.info.params.get(i), self.params.get_mut(i)) else { return false };
        *now = p.clamp(value);
        let e = Event { kind: event::PARAM, a: i as u32, value: *now, ..Event::default() };
        // The newest value replaces the one before it, unless something came in between.
        match self.events.last_mut() {
            Some(last) if last.kind == event::PARAM && last.a == e.a => *last = e,
            _ => self.push(e),
        }
        true
    }

    fn param(&self, id: &str) -> Option<f32> {
        self.params.get(self.link.info.params.iter().position(|p| p.id == id)?).copied()
    }

    fn value_text(&mut self, id: &str, value: f32) -> Option<String> {
        text_of(&self.link, id, value)
    }

    fn value_from_text(&mut self, id: &str, text: &str) -> Option<f32> {
        value_of(&self.link, id, text)
    }

    fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
        let frames = io.iter().map(Vec::len).fold(frames, usize::min);
        let mut from = 0;
        while from < frames {
            let n = (frames - from).min(MAX_FRAMES);
            self.exchange(io, from, n);
            from += n;
        }
    }

    fn idle(&mut self) {
        // One that is stuck in a block is not waited for a second time.
        if !self.behind {
            let _ = self.link.ask(Kind::Idle, &[], ANSWER);
        }
    }

    fn restarts(&self) -> usize {
        self.link.region.counters().restarts.load(Ordering::Relaxed) as usize
    }

    fn latency(&self) -> usize {
        self.link.region.counters().latency.load(Ordering::Relaxed) as usize
    }

    fn tail_samples(&self) -> usize {
        self.link.region.counters().tail.load(Ordering::Relaxed) as usize
    }

    fn gain_reduction_db(&self) -> f32 {
        f32::from_bits(self.link.region.counters().reduction.load(Ordering::Relaxed))
    }

    fn set_transport(&mut self, transport: &Transport) {
        self.transport = Some(*transport);
    }

    fn note_on(&mut self, offset: usize, note: u8, velocity: u8) {
        self.push(Event { kind: event::NOTE_ON, offset: offset as u32, a: note.into(), b: velocity.into(), ..Event::default() });
    }

    fn note_off(&mut self, offset: usize, note: u8) {
        self.push(Event { kind: event::NOTE_OFF, offset: offset as u32, a: note.into(), ..Event::default() });
    }

    fn midi(&mut self, offset: usize, msg: [u8; 3]) {
        let [a, b, c] = msg;
        self.push(Event { kind: event::MIDI, offset: offset as u32, a: u32::from_le_bytes([a, b, c, 0]), ..Event::default() });
    }

    fn all_notes_off(&mut self) {
        self.push(Event { kind: event::ALL_NOTES_OFF, ..Event::default() });
    }

    fn load_state(&mut self, data: &[u8]) -> bool {
        if self.link.ask(Kind::Load, data, ANSWER).is_err() {
            return false;
        }
        let shown = &self.link.region.counters().params;
        for ((now, slot), p) in self.params.iter_mut().zip(shown).zip(self.link.info.params) {
            let value = f32::from_bits(slot.load(Ordering::Relaxed));
            if value.is_finite() && *now != p.default {
                *now = value;
            }
        }
        true
    }

    fn open_editor(&mut self) -> Result<(), String> {
        RemoteEditor(self.link.clone()).open()
    }

    fn close_editor(&mut self) {
        RemoteEditor(self.link.clone()).close();
    }

    fn editor(&mut self) -> Option<Box<dyn PluginEditor>> {
        Some(Box::new(RemoteEditor(self.link.clone())))
    }

    fn state_reader(&mut self) -> Option<Box<dyn PluginStateReader>> {
        let link = self.link.clone();
        Some(Box::new(move || link.ask(Kind::Save, &[], ANSWER).ok()))
    }
}

fn text_of(link: &Link, id: &str, value: f32) -> Option<String> {
    String::from_utf8(link.ask(Kind::Text, &number(id, value), QUICK).ok()?).ok()
}

fn value_of(link: &Link, id: &str, text: &str) -> Option<f32> {
    let answer = link.ask(Kind::FromText, format!("{id}\0{text}").as_bytes(), QUICK).ok()?;
    Some(f32::from_bits(u32::from_le_bytes(answer.try_into().ok()?)))
}

/// The plugin's window, which its own process shows.
struct RemoteEditor(Arc<Link>);

impl PluginEditor for RemoteEditor {
    fn open(&mut self) -> Result<(), String> {
        crate::ffi::allow_forward(self.0.process);
        self.0.ask(Kind::Open, &[], ANSWER)?;
        self.0.open.store(true, Ordering::Release);
        Ok(())
    }

    fn close(&mut self) {
        if self.0.open.swap(false, Ordering::AcqRel) {
            let _ = self.0.ask(Kind::Close, &[], QUICK);
        }
    }

    fn is_open(&self) -> bool {
        self.0.open.load(Ordering::Acquire)
    }

    fn set_aside(&mut self, aside: bool) {
        if self.is_open() {
            let _ = self.0.ask(Kind::Aside, &[u8::from(aside)], QUICK);
        }
    }

    fn idle(&mut self) -> Vec<(String, f32)> {
        std::mem::take(&mut lock(&self.0.news).edits)
    }

    fn state_changed(&mut self) -> bool {
        std::mem::take(&mut lock(&self.0.news).dirty)
    }

    fn set_param(&mut self, id: &str, value: f32) {
        let _ = self.0.ask(Kind::SetParam, &number(id, value), QUICK);
    }

    fn shows_host_values(&self) -> bool {
        self.0.traits.shows_host_values
    }

    fn edits_come_with_a_block(&self) -> bool {
        self.0.traits.edits_with_blocks
    }

    fn blocks_run(&self) -> u64 {
        if self.0.traits.edits_with_blocks { self.0.region.counters().blocks.load(Ordering::Acquire) } else { 1 }
    }

    fn values(&self) -> Vec<(String, f32)> {
        self.0.info.params.iter().filter_map(|p| Some((p.id.to_owned(), p.clamp(self.param(p.id)?)))).collect()
    }

    fn value_text(&mut self, id: &str, value: f32) -> Option<String> {
        text_of(&self.0, id, value)
    }

    fn value_from_text(&mut self, id: &str, text: &str) -> Option<f32> {
        value_of(&self.0, id, text)
    }

    fn param(&self, id: &str) -> Option<f32> {
        let i = self.0.info.params.iter().position(|p| p.id == id)?;
        let value = f32::from_bits(self.0.region.counters().params.get(i)?.load(Ordering::Relaxed));
        value.is_finite().then_some(value)
    }

    fn has_window(&self) -> bool {
        self.0.traits.window
    }
}
