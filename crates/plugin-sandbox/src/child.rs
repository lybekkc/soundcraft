//! The plugin process: loads one plugin and serves it to the app until the app says stop, or is gone.

use crate::describe::Traits;
use crate::ffi::{self, Bell, Event, MAX_CHANNELS, MAX_EVENTS, MAX_FRAMES, MAX_PARAMS, Region, event};
use crate::lock;
use crate::wire::{self, Kind, Message};
use soundcraft_dsp::{Plugin, PluginEditor, PluginInfo, PluginStateReader};
use std::fs::File;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::sync::{Arc, Mutex};

/// The plugin the process is for.
pub struct Loaded {
    pub plugin: Box<dyn Plugin>,
    /// It makes stereo from a mono input.
    pub mono_to_stereo: bool,
}

/// How long the main thread waits for its window's events before it looks for the app's messages again.
const TURN: f64 = 0.004;
/// Parameter values read again each turn; a plugin with more takes several turns.
const PARAMS_A_TURN: usize = 256;

struct Audio {
    plugin: Mutex<Box<dyn Plugin>>,
    region: Region,
    bell: Bell,
    info: &'static PluginInfo,
    quit: AtomicBool,
}

/// What the main thread keeps.
struct Main {
    audio: Arc<Audio>,
    editor: Option<Box<dyn PluginEditor>>,
    reader: Option<Box<dyn PluginStateReader>>,
    to: File,
    app: u32,
    open: bool,
    /// Asked for by the app, and hidden because another program is in front.
    aside: bool,
    behind: bool,
    next_param: usize,
}

/// Serves the plugin named by `args` (what follows [`crate::HOST_ARG`]) on this thread, the process's main one, until
/// the app is done with it. `create` loads a plugin by id. Returns the exit code.
pub fn run(args: &[String], create: impl FnOnce(&str) -> Option<Loaded>) -> i32 {
    ffi::die_quietly();
    let Ok((mut from, mut to)) = ffi::take_pipes() else { return 1 };
    let [id, name, app] = args else { return 2 };
    let app = app.parse().unwrap_or(0);
    // The system's part of the main thread first: plugins expect a running app.
    ffi::main_thread_turn(0.0);
    let opened = Region::open(name).and_then(|r| Ok((r, Bell::open(name)?)));
    let (region, bell) = match opened {
        Ok(o) => o,
        Err(e) => return refuse(&mut to, &e.to_string()),
    };
    let Some(Loaded { mut plugin, mono_to_stereo }) = create(id) else { return refuse(&mut to, &format!("{id} could not be loaded")) };
    let (info, editor, reader) = (plugin.info(), plugin.editor(), plugin.state_reader());
    let described = crate::describe::write(
        info,
        Traits {
            window: editor.as_ref().is_some_and(|e| e.has_window()),
            mono_to_stereo,
            shows_host_values: editor.as_ref().is_some_and(|e| e.shows_host_values()),
            edits_with_blocks: editor.as_ref().is_some_and(|e| e.edits_come_with_a_block()),
        },
    );
    let audio = Arc::new(Audio { plugin: Mutex::new(plugin), region, bell, info, quit: AtomicBool::new(false) });
    let mut main = Main { audio: audio.clone(), editor, reader, to, app, open: false, aside: false, behind: false, next_param: 0 };
    main.report();
    main.show_params(info.params.len());
    if wire::send(&mut main.to, Kind::Ready, 0, &described).is_err() {
        return 1;
    }
    let (tell, messages) = channel();
    let threads = std::thread::Builder::new().name("plugin audio".into()).spawn(move || audio.serve()).and_then(|a| {
        // Ends with the pipe, which is when the app is gone too.
        std::thread::Builder::new()
            .name("plugin messages".into())
            .spawn(move || while wire::receive(&mut from).is_ok_and(|m| tell.send(m).is_ok()) {})?;
        Ok(a)
    });
    let Ok(sound) = threads else { return 1 };
    main.serve(&messages);
    main.audio.quit.store(true, Ordering::Release);
    main.audio.bell.ring();
    let _ = sound.join();
    0
}

fn refuse(to: &mut File, why: &str) -> i32 {
    let _ = wire::send(to, Kind::Failed, 0, why.as_bytes());
    1
}

impl Audio {
    /// The audio thread: a block for every ring.
    fn serve(&self) {
        ffi::realtime_thread(256.0 / 48_000.0);
        let mut io = vec![vec![0.0f32; MAX_FRAMES]; MAX_CHANNELS];
        let c = self.region.counters();
        loop {
            self.bell.wait();
            if self.quit.load(Ordering::Acquire) || c.quit.load(Ordering::Acquire) != 0 {
                return;
            }
            let asked = c.asked.load(Ordering::Acquire);
            if asked == c.done.load(Ordering::Relaxed) {
                continue;
            }
            self.block(&mut io);
            c.done.store(asked, Ordering::Release);
        }
    }

    fn block(&self, io: &mut [Vec<f32>]) {
        let c = self.region.counters();
        let frames = (c.frames.load(Ordering::Relaxed) as usize).min(MAX_FRAMES);
        let channels = (c.channels.load(Ordering::Relaxed) as usize).min(MAX_CHANNELS);
        let mut p = lock(&self.plugin);
        if let Some(t) = self.region.transport() {
            p.set_transport(&t);
        }
        for i in 0..(c.events.load(Ordering::Relaxed) as usize).min(MAX_EVENTS) {
            self.give(p.as_mut(), self.region.event(i));
        }
        let Some(io) = io.get_mut(..channels) else { return };
        for (ch, buffer) in io.iter_mut().enumerate() {
            self.region.read_audio(ch, buffer.get_mut(..frames).unwrap_or_default());
        }
        if frames > 0 {
            p.process(io, frames);
        }
        for (ch, buffer) in io.iter().enumerate() {
            self.region.write_audio(ch, buffer.get(..frames).unwrap_or_default());
        }
        let small = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
        c.latency.store(small(p.latency()), Ordering::Relaxed);
        c.tail.store(small(p.tail_samples()), Ordering::Relaxed);
        c.reduction.store(p.gain_reduction_db().to_bits(), Ordering::Relaxed);
    }

    fn give(&self, p: &mut dyn Plugin, e: Event) {
        let at = e.offset as usize;
        match e.kind {
            event::NOTE_ON => p.note_on(at, e.a as u8, e.b as u8),
            event::NOTE_OFF => p.note_off(at, e.a as u8),
            event::MIDI => {
                let [a, b, c, _] = e.a.to_le_bytes();
                p.midi(at, [a, b, c]);
            }
            event::ALL_NOTES_OFF => p.all_notes_off(),
            event::RESET => p.reset(),
            event::RESUME => p.resume(),
            event::PARAM => {
                if let Some(param) = self.info.params.get(e.a as usize) {
                    p.set_param(param.id, e.value);
                }
            }
            _ => {}
        }
    }
}

impl Main {
    fn serve(&mut self, messages: &Receiver<Message>) {
        loop {
            loop {
                match messages.try_recv() {
                    Ok(m) => self.answer(&m),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return,
                }
            }
            if self.audio.region.counters().quit.load(Ordering::Acquire) != 0 {
                return;
            }
            self.turn();
            ffi::main_thread_turn(TURN);
        }
    }

    fn say(&mut self, kind: Kind, number: u32, body: &[u8]) {
        // The app is gone when this fails, and then the messages end too.
        let _ = wire::send(&mut self.to, kind, number, body);
    }

    fn answer(&mut self, m: &Message) {
        let done = self.act(m);
        match done {
            Ok(body) => self.say(Kind::Ok, m.number, &body),
            Err(why) => self.say(Kind::Failed, m.number, why.as_bytes()),
        }
    }

    fn act(&mut self, m: &Message) -> Result<Vec<u8>, String> {
        match m.kind {
            Kind::Prepare => {
                let word = |i: usize| m.body.get(4 * i..4 * i + 4).and_then(|b| b.try_into().ok()).map(u32::from_le_bytes).ok_or("too short");
                let (rate, block, channels) = (f32::from_bits(word(0)?), word(1)? as usize, word(2)? as usize);
                lock(&self.audio.plugin).prepare(rate, block.clamp(1, MAX_FRAMES), channels.clamp(1, MAX_CHANNELS));
                self.report();
            }
            Kind::Offline => lock(&self.audio.plugin).set_offline(m.body.first() == Some(&1)),
            Kind::Load => {
                if !lock(&self.audio.plugin).load_state(&m.body) {
                    return Err("the plug-in refused the state".into());
                }
                self.report();
                self.show_params(self.audio.info.params.len());
            }
            Kind::Save => {
                let state = match &mut self.reader {
                    Some(r) => r.save_state(),
                    None => lock(&self.audio.plugin).save_state(),
                };
                return state.ok_or_else(|| "no state".into());
            }
            Kind::Idle => {
                let mut p = lock(&self.audio.plugin);
                p.idle();
                self.audio.region.counters().restarts.store(u32::try_from(p.restarts()).unwrap_or(u32::MAX), Ordering::Relaxed);
                drop(p);
                self.report();
            }
            Kind::Open => {
                self.editor.as_mut().ok_or("no editor")?.open()?;
                (self.open, self.behind) = (true, false);
                ffi::come_forward();
            }
            Kind::Close => {
                if let Some(e) = &mut self.editor {
                    e.close();
                }
                self.open = false;
            }
            Kind::Aside => {
                self.aside = m.body.first() == Some(&1);
                self.hide_or_show();
            }
            Kind::Text | Kind::FromText => return self.text(m),
            Kind::SetParam => {
                let (id, value) = numbered(&m.body).ok_or("too short")?;
                if let Some(e) = &mut self.editor {
                    e.set_param(id, value);
                }
            }
            _ => return Err("unknown question".into()),
        }
        Ok(Vec::new())
    }

    fn text(&mut self, m: &Message) -> Result<Vec<u8>, String> {
        let e = self.editor.as_mut().ok_or("no editor")?;
        if m.kind == Kind::Text {
            let (id, value) = numbered(&m.body).ok_or("too short")?;
            return e.value_text(id, value).map(String::into_bytes).ok_or_else(|| "no text".into());
        }
        let (id, text) = std::str::from_utf8(&m.body).ok().and_then(|s| s.split_once('\0')).ok_or("not text")?;
        e.value_from_text(id, text).map(|v| v.to_bits().to_le_bytes().to_vec()).ok_or_else(|| "not a value".into())
    }

    fn hide_or_show(&mut self) {
        if let Some(e) = &mut self.editor {
            e.set_aside(self.aside || self.behind);
        }
    }

    /// What the app does for a plugin of its own every frame.
    fn turn(&mut self) {
        self.report();
        self.show_params(PARAMS_A_TURN);
        let Some(e) = &mut self.editor else { return };
        let (edits, dirty, open) = (e.idle(), e.state_changed(), e.is_open());
        self.audio.region.counters().blocks.store(e.blocks_run(), Ordering::Release);
        if open {
            e.service_window();
        }
        for (id, value) in edits {
            self.say(Kind::Edit, 0, &number(&id, value));
        }
        if dirty {
            self.say(Kind::Dirty, 0, &[]);
        }
        if self.open && !open {
            self.open = false;
            self.say(Kind::Closed, 0, &[]);
        }
        // The window floats above SoundCraft, not above the other programs.
        let behind = self.open && !ffi::in_front(self.app);
        if behind != self.behind {
            self.behind = behind;
            self.hide_or_show();
        }
    }

    /// Latency and tail, which may change with no block to carry them. Skipped while a block is under way, which
    /// reports them itself.
    fn report(&self) {
        if let Ok(p) = self.audio.plugin.try_lock() {
            let c = self.audio.region.counters();
            c.latency.store(u32::try_from(p.latency()).unwrap_or(u32::MAX), Ordering::Relaxed);
            c.tail.store(u32::try_from(p.tail_samples()).unwrap_or(u32::MAX), Ordering::Relaxed);
        }
    }

    fn show_params(&mut self, most: usize) {
        let Some(e) = &self.editor else { return };
        let params = self.audio.info.params.get(..self.audio.info.params.len().min(MAX_PARAMS)).unwrap_or_default();
        for _ in 0..most.min(params.len()) {
            let i = self.next_param % params.len();
            self.next_param = i + 1;
            if let (Some(p), Some(slot)) = (params.get(i), self.audio.region.counters().params.get(i)) {
                slot.store(e.param(p.id).unwrap_or(f32::NAN).to_bits(), Ordering::Relaxed);
            }
        }
    }
}

/// A value and the parameter it is for.
pub(crate) fn number(id: &str, value: f32) -> Vec<u8> {
    [&value.to_bits().to_le_bytes(), id.as_bytes()].concat()
}

pub(crate) fn numbered(body: &[u8]) -> Option<(&str, f32)> {
    let (value, id) = body.split_first_chunk::<4>()?;
    Some((std::str::from_utf8(id).ok()?, f32::from_bits(u32::from_le_bytes(*value))))
}
