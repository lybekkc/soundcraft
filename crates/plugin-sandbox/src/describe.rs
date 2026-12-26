//! A plugin's description, from its process to the app.

use serde_json::{Value, json};
use soundcraft_dsp::{Category, ParamInfo, PluginInfo, Taper, Unit};
use std::collections::HashMap;
use std::sync::Mutex;

const UNITS: [Unit; 11] =
    [Unit::None, Unit::Db, Unit::Hz, Unit::Ms, Unit::Percent, Unit::Ratio, Unit::Semitones, Unit::Cents, Unit::Seconds, Unit::Toggle, Unit::Choice];

/// The descriptions read so far, one per plugin: they are kept for the run.
static KNOWN: Mutex<Option<HashMap<Vec<u8>, &'static PluginInfo>>> = Mutex::new(None);

/// What is known about a plugin besides its [`PluginInfo`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Traits {
    /// It has a window of its own.
    pub window: bool,
    /// It makes stereo from a mono input.
    pub mono_to_stereo: bool,
    /// See [`soundcraft_dsp::PluginEditor::shows_host_values`] and
    /// [`soundcraft_dsp::PluginEditor::edits_come_with_a_block`].
    pub shows_host_values: bool,
    pub edits_with_blocks: bool,
}

pub struct Described {
    pub info: &'static PluginInfo,
    pub traits: Traits,
}

pub fn write(info: &PluginInfo, traits: Traits) -> Vec<u8> {
    let params: Vec<Value> = info
        .params
        .iter()
        .map(|p| {
            let taper = match p.taper {
                Taper::Log => json!("log"),
                Taper::Curve(points) => json!(points),
                _ => Value::Null,
            };
            let unit = UNITS.iter().position(|u| *u == p.unit);
            json!({"id": p.id, "name": p.name, "min": p.min, "max": p.max, "default": p.default, "unit": unit, "taper": taper, "choices": p.choices, "automatable": p.automatable})
        })
        .collect();
    json!({
        "id": info.id, "name": info.name, "short": info.short_name, "category": info.category, "params": params,
        "instrument": info.is_instrument, "audiosuite": info.audiosuite, "window": traits.window,
        "mono_to_stereo": traits.mono_to_stereo, "shows_host_values": traits.shows_host_values, "edits_with_blocks": traits.edits_with_blocks,
    })
    .to_string()
    .into_bytes()
}

fn keep(v: Option<&Value>) -> &'static str {
    Box::leak(v.and_then(Value::as_str).unwrap_or_default().to_owned().into_boxed_str())
}

fn param(v: &Value) -> ParamInfo {
    let number = |k: &str| v.get(k).and_then(Value::as_f64).unwrap_or(0.0) as f32;
    let list = |k: &str| v.get(k).and_then(Value::as_array).cloned().unwrap_or_default();
    ParamInfo {
        id: keep(v.get("id")),
        name: keep(v.get("name")),
        min: number("min"),
        max: number("max"),
        default: number("default"),
        unit: v.get("unit").and_then(Value::as_u64).and_then(|i| UNITS.get(usize::try_from(i).ok()?)).copied().unwrap_or(Unit::None),
        taper: match v.get("taper") {
            Some(Value::String(s)) if s == "log" => Taper::Log,
            Some(Value::Array(points)) => Taper::Curve(Box::leak(points.iter().map(|p| p.as_f64().unwrap_or(0.0) as f32).collect())),
            _ => Taper::Linear,
        },
        choices: Box::leak(list("choices").iter().map(|c| keep(Some(c))).collect()),
        automatable: v.get("automatable").and_then(Value::as_bool).unwrap_or(true),
    }
}

pub fn read(bytes: &[u8]) -> Option<Described> {
    let v: Value = serde_json::from_slice(bytes).ok()?;
    let flag = |k: &str| v.get(k).and_then(Value::as_bool).unwrap_or(false);
    let traits = Traits {
        window: flag("window"),
        mono_to_stereo: flag("mono_to_stereo"),
        shows_host_values: flag("shows_host_values"),
        edits_with_blocks: flag("edits_with_blocks"),
    };
    let mut known = crate::lock(&KNOWN);
    let known = known.get_or_insert_with(HashMap::new);
    if let Some(info) = known.get(bytes) {
        return Some(Described { info, traits });
    }
    let info: &'static PluginInfo = Box::leak(Box::new(PluginInfo {
        id: keep(v.get("id")),
        name: keep(v.get("name")),
        short_name: keep(v.get("short")),
        category: v.get("category").and_then(|c| serde_json::from_value(c.clone()).ok()).unwrap_or(Category::Other),
        params: Box::leak(v.get("params")?.as_array()?.iter().map(param).collect()),
        is_instrument: flag("instrument"),
        audiosuite: flag("audiosuite"),
    }));
    known.insert(bytes.to_vec(), info);
    Some(Described { info, traits })
}
