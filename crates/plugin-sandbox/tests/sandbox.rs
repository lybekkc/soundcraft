//! Plugins in processes of their own, with plugins that crash and hang (`harness = false`: this program is also the
//! plugin process, as the app is).

#[cfg(any(unix, windows))]
fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.first().is_some_and(|a| a == soundcraft_plugin_sandbox::HOST_ARG) {
        std::process::exit(soundcraft_plugin_sandbox::child::run(args.get(1..).unwrap_or_default(), desktop::create));
    }
    desktop::tests();
}

#[cfg(not(any(unix, windows)))]
fn main() {}

#[cfg(any(unix, windows))]
mod desktop {
    use soundcraft_dsp::{Category, ParamInfo, Plugin, PluginEditor, PluginInfo, Taper, Transport, Unit};
    use soundcraft_plugin_sandbox::child::Loaded;
    use soundcraft_plugin_sandbox::take_crashes;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU32, Ordering};
    use std::time::{Duration, Instant};

    static PARAMS: [ParamInfo; 1] = [ParamInfo {
        id: "gain",
        name: "Gain",
        min: 0.0,
        max: 4.0,
        default: 1.0,
        unit: Unit::Ratio,
        taper: Taper::Linear,
        choices: &["a", "b"],
        automatable: false,
    }];
    static EFFECT: PluginInfo = PluginInfo {
        id: "test:gain",
        name: "Test Gain",
        short_name: "Gain",
        category: Category::Eq,
        params: &PARAMS,
        is_instrument: false,
        audiosuite: true,
    };
    static SYNTH: PluginInfo = PluginInfo { id: "test:synth", name: "Test Synth", is_instrument: true, audiosuite: false, ..EFFECT };

    /// Multiplies by its gain. As a synth it puts out the velocity of the last note from the note's own frame on. Above a
    /// gain of 3 it crashes, and note 1 makes it hang.
    struct Test {
        info: &'static PluginInfo,
        gain: f32,
        level: f32,
        note: Option<(usize, u8)>,
        slow: Duration,
        idles: usize,
        shown: Arc<AtomicU32>,
    }

    /// Whether it is open, and the plugin's gain as `f32` bits.
    struct Window(bool, Arc<AtomicU32>);

    impl PluginEditor for Window {
        fn open(&mut self) -> Result<(), String> {
            self.0 = true;
            Ok(())
        }
        fn close(&mut self) {
            self.0 = false;
        }
        fn is_open(&self) -> bool {
            self.0
        }
        fn idle(&mut self) -> Vec<(String, f32)> {
            if self.0 { vec![("gain".into(), 0.5)] } else { Vec::new() }
        }
        fn param(&self, _id: &str) -> Option<f32> {
            Some(f32::from_bits(self.1.load(Ordering::Relaxed)))
        }
        fn value_text(&mut self, _id: &str, value: f32) -> Option<String> {
            Some(format!("{value} times"))
        }
        fn value_from_text(&mut self, _id: &str, text: &str) -> Option<f32> {
            text.strip_suffix(" times")?.parse().ok()
        }
    }

    impl Plugin for Test {
        fn info(&self) -> &'static PluginInfo {
            self.info
        }
        fn prepare(&mut self, _rate: f32, _block: usize, _channels: usize) {}
        fn reset(&mut self) {
            self.level = 0.0;
        }
        fn set_param(&mut self, _id: &str, value: f32) -> bool {
            self.gain = value;
            self.shown.store(value.to_bits(), Ordering::Relaxed);
            true
        }
        fn param(&self, _id: &str) -> Option<f32> {
            Some(self.gain)
        }
        fn set_transport(&mut self, t: &Transport) {
            // Seen from outside as the latency.
            self.level = if self.info.is_instrument { self.level } else { t.tempo as f32 };
        }
        fn idle(&mut self) {
            self.idles += 1;
        }
        fn restarts(&self) -> usize {
            self.idles
        }
        fn latency(&self) -> usize {
            self.level as usize
        }
        fn note_on(&mut self, offset: usize, note: u8, velocity: u8) {
            assert!(note != 2, "note 2 panics");
            if note == 1 {
                loop {
                    std::thread::sleep(Duration::from_secs(1));
                }
            }
            self.note = Some((offset, velocity));
        }
        fn process(&mut self, io: &mut [Vec<f32>], frames: usize) {
            // What a plugin prints must not get in the way of the messages.
            println!("noise from the plugin");
            std::thread::sleep(self.slow);
            if self.gain > 3.0 {
                std::process::abort();
            }
            for c in io.iter_mut() {
                for (i, s) in c.iter_mut().take(frames).enumerate() {
                    *s = match (self.info.is_instrument, self.note) {
                        (false, _) => *s * self.gain,
                        (true, Some((at, v))) if i >= at => f32::from(v),
                        _ => 0.0,
                    };
                }
            }
        }
        fn save_state(&mut self) -> Option<Vec<u8>> {
            Some(self.gain.to_le_bytes().into())
        }
        fn load_state(&mut self, data: &[u8]) -> bool {
            data.try_into().is_ok_and(|b| self.set_param("gain", f32::from_le_bytes(b)))
        }
        fn editor(&mut self) -> Option<Box<dyn PluginEditor>> {
            Some(Box::new(Window(false, self.shown.clone())))
        }
    }

    pub fn create(id: &str) -> Option<Loaded> {
        let (info, slow) = match id {
            "test:gain" => (&EFFECT, 0),
            "test:slow" => (&EFFECT, 40),
            "test:synth" => (&SYNTH, 0),
            "test:crash" => std::process::abort(),
            _ => return None,
        };
        let plugin = Box::new(Test {
            info,
            gain: 1.0,
            level: 0.0,
            note: None,
            slow: Duration::from_millis(slow),
            idles: 0,
            shown: Arc::new(AtomicU32::new(1.0f32.to_bits())),
        });
        Some(Loaded { plugin, mono_to_stereo: id == "test:synth" })
    }

    fn spawn(id: &str, env: &[(&str, &std::ffi::OsStr)]) -> Result<Box<dyn Plugin>, String> {
        let made = soundcraft_plugin_sandbox::spawn(id, env)?;
        assert_eq!(made.mono_to_stereo, id == "test:synth");
        Ok(made.plugin)
    }

    /// A block of ones, paced like a real one.
    fn block(p: &mut dyn Plugin, frames: usize) -> Vec<Vec<f32>> {
        std::thread::sleep(Duration::from_millis(5));
        let mut io = vec![vec![1.0f32; frames]; 2];
        p.process(&mut io, frames);
        io
    }

    fn until(what: &str, mut is: impl FnMut() -> bool) {
        let start = Instant::now();
        while !is() {
            assert!(start.elapsed() < Duration::from_secs(8), "{what}");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn sounds_and_keeps_its_settings() {
        let mut p = spawn("test:gain", &[]).unwrap();
        assert_eq!(*p.info(), EFFECT);
        p.prepare(48_000.0, 512, 2);
        assert!(p.set_param("gain", 0.25) && !p.set_param("other", 1.0));
        until("the gain is heard", || block(p.as_mut(), 512) == vec![vec![0.25; 512]; 2]);
        p.set_transport(&Transport { tempo: 90.0, ..Transport::default() });
        until("the transport arrives", || {
            block(p.as_mut(), 64);
            p.latency() == 90
        });
        // Longer than one exchange, and offline, so nothing is late.
        p.set_offline(true);
        assert_eq!(block(p.as_mut(), 10_000), vec![vec![0.25; 10_000]; 2]);
        p.idle();
        p.idle();
        assert_eq!(p.restarts(), 2, "the plugin's idle time reaches it");
        let state = p.save_state().unwrap();
        let mut other = spawn("test:gain", &[]).unwrap();
        other.set_offline(true);
        assert!(other.load_state(&state) && !other.load_state(&[1]));
        assert_eq!(other.param("gain"), Some(1.0), "the state's value is the plugin's, not one that was set here");
        assert_eq!(block(other.as_mut(), 10), vec![vec![0.25; 10]; 2]);
        assert!(other.set_param("gain", 2.0) && other.load_state(&state));
        assert_eq!(other.param("gain"), Some(0.25));

        let mut e = p.editor().unwrap();
        assert_eq!(e.value_text("gain", 2.0).as_deref(), Some("2 times"));
        assert_eq!((e.value_from_text("gain", "3 times"), e.value_from_text("gain", "x")), (Some(3.0), None));
        assert!(!e.is_open() && e.open().is_ok() && e.is_open());
        until("the edit arrives", || e.idle() == [("gain".to_owned(), 0.5)]);
        e.close();
        assert!(!e.is_open());
        drop(p);
        until("the process ends", || e.open().is_err());
    }

    fn notes_start_on_their_frame() {
        let mut p = spawn("test:synth", &[]).unwrap();
        p.set_offline(true);
        p.note_on(7, 60, 99);
        let io = block(p.as_mut(), 16);
        assert_eq!(io[0].iter().position(|s| *s == 99.0), Some(7));
    }

    fn a_crash_stops_only_the_plugin() {
        let mut p = spawn("test:gain", &[]).unwrap();
        p.set_param("gain", 0.5);
        until("it sounds", || block(p.as_mut(), 256)[0][0] == 0.5);
        p.set_param("gain", 4.0);
        // Dry until the crash is noticed, then a failed plugin to the mixer.
        assert_eq!(block(p.as_mut(), 256), vec![vec![1.0; 256]; 2]);
        until("the crash is noticed", || take_crashes() == ["Test Gain"]);
        assert!(block(p.as_mut(), 256).iter().flatten().all(|s| s.is_nan()));
        assert!(p.save_state().is_none() && p.editor().unwrap().open().is_err());
        assert!(spawn("test:gain", &[]).is_ok(), "a new one starts");

        let mut p = spawn("test:synth", &[]).unwrap();
        p.note_on(0, 2, 100);
        assert_eq!(block(p.as_mut(), 64)[0], [0.0; 64], "silent until the crash is noticed");
        until("the crash is noticed", || take_crashes() == ["Test Synth"]);
        assert!(block(p.as_mut(), 64)[0].iter().all(|s| s.is_nan()));

        // Offline the block waits for the end of the process, so nothing goes out without the effect unnoticed.
        let mut p = spawn("test:gain", &[]).unwrap();
        p.set_offline(true);
        p.set_param("gain", 4.0);
        assert!(block(p.as_mut(), 256).iter().flatten().all(|s| s.is_nan()));
        until("the crash is noticed", || take_crashes() == ["Test Gain"]);
    }

    fn a_hang_holds_nothing_up() {
        let mut p = spawn("test:synth", &[]).unwrap();
        p.note_on(0, 1, 100);
        let start = Instant::now();
        let mut longest = Duration::ZERO;
        while take_crashes().is_empty() {
            assert!(start.elapsed() < Duration::from_secs(8), "the hang is noticed");
            let t = Instant::now();
            let mut io = vec![vec![1.0f32; 480]; 2];
            p.process(&mut io, 480);
            longest = longest.max(t.elapsed());
            assert!(io[0] == [0.0; 480] || io[0][0].is_nan());
            std::thread::sleep(Duration::from_millis(5));
        }
        // The block lasts 10 ms. A busy machine may put this thread aside for a while.
        assert!(longest < Duration::from_millis(10), "{longest:?}");
    }

    /// Four slow ones on one thread wait no longer than one: a chain of them leaves time for the rest of the mix.
    fn slow_plugins_share_the_wait() {
        let mut chain: Vec<_> = (0..4).map(|_| spawn("test:slow", &[]).unwrap()).collect();
        let (mut spent, blocks) = (Duration::ZERO, 60);
        for _ in 0..blocks {
            let t = Instant::now();
            let mut io = vec![vec![1.0f32; 480]; 2];
            for p in &mut chain {
                p.process(&mut io, 480);
            }
            spent += t.elapsed();
            std::thread::sleep(Duration::from_millis(10).saturating_sub(t.elapsed()));
        }
        let share = spent.as_secs_f64() / (f64::from(blocks) * 0.010);
        println!("  four slow plugins held the thread for {:.0} % of the time", share * 100.0);
        assert!(share < 0.7, "{share}");
    }

    fn what_cannot_load_says_why() {
        assert!(spawn("test:none", &[]).err().unwrap().contains("could not be loaded"));
        assert!(spawn("test:crash", &[]).err().unwrap().contains("crashed while it was loaded"));
    }

    pub fn tests() {
        let all: [(&str, fn()); 6] = [
            ("sounds_and_keeps_its_settings", sounds_and_keeps_its_settings),
            ("notes_start_on_their_frame", notes_start_on_their_frame),
            ("a_crash_stops_only_the_plugin", a_crash_stops_only_the_plugin),
            ("a_hang_holds_nothing_up", a_hang_holds_nothing_up),
            ("slow_plugins_share_the_wait", slow_plugins_share_the_wait),
            ("what_cannot_load_says_why", what_cannot_load_says_why),
        ];
        for (name, test) in all {
            println!("test {name}");
            test();
        }
        println!("sandbox: ok, {} tests", all.len());
    }
}
