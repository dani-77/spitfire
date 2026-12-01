//! Spots settings config.lua sets that spitfire doesn't know — a typo such
//! as `spitfire.anim = { enabeld = false }` or `spitfire.ani = ...` is
//! valid Lua, so it would otherwise just be ignored without a word, as
//! Niri warns about unknown config fields.

use mlua::{Lua, Table, Value};

/// What a known table may hold.
enum Shape {
    /// These keys, each with its own shape.
    Fields(&'static [(&'static str, Shape)]),
    /// A list (or map) whose every entry has this shape.
    Each(&'static Shape),
    /// Anything: a plain value, or a table spitfire reads freely.
    Any,
}

use Shape::{Any, Each, Fields};

const OFFSET: Shape = Fields(&[("x", Any), ("y", Any)]);
const SHADOW_SPEC: &[(&str, Shape)] = &[
    ("softness", Any),
    ("spread", Any),
    ("offset", OFFSET),
    ("color", Any),
];
const LAYER_SHADOW: Shape = Fields(&[
    ("namespace", Any),
    ("radius", Any),
    ("softness", Any),
    ("spread", Any),
    ("offset", OFFSET),
    ("color", Any),
]);
const OUTPUT_SPEC: Shape = Fields(&[
    ("mode", Any),
    ("scale", Any),
    ("position", Fields(&[("x", Any), ("y", Any)])),
    ("transform", Any),
]);

/// Everything config.lua may set on the `spitfire` table. The API
/// namespaces (`window`, `layout`, ...) are tables of functions spitfire
/// installs itself; only their data fields are listed where they have any.
const SPITFIRE: Shape = Fields(&[
    // functions
    ("bind", Any),
    ("unbind", Any),
    ("gesture", Any),
    ("wheel", Any),
    ("spawn", Any),
    ("autostart", Any),
    ("quit", Any),
    ("reload", Any),
    ("hotkeys", Any),
    ("rule", Any),
    (
        "layout",
        Fields(&[("set", Any), ("cycle", Any), ("default", Any)]),
    ),
    ("mfact", Any),
    ("nmaster", Any),
    ("window", Any),
    ("scratchpad", Any),
    ("workspace", Any),
    // settings
    ("gaps", Fields(&[("inner", Any), ("outer", Any)])),
    (
        "border",
        Fields(&[
            ("width", Any),
            ("active", Any),
            ("inactive", Any),
            ("radius", Any),
        ]),
    ),
    (
        "bar",
        Fields(&[
            ("enable", Any),
            ("height", Any),
            ("bg", Any),
            ("fg", Any),
            ("fg_active", Any),
        ]),
    ),
    (
        "keyboard",
        Fields(&[
            ("layout", Any),
            ("variant", Any),
            ("model", Any),
            ("options", Any),
            ("rules", Any),
            ("repeat_delay", Any),
            ("repeat_rate", Any),
        ]),
    ),
    ("output", Fields(&[("scale", Any)])),
    ("outputs", Each(&OUTPUT_SPEC)),
    ("anim", Fields(&[("enabled", Any), ("duration", Any)])),
    ("blur", Fields(&[("radius", Any)])),
    (
        "shadow",
        Fields(&[
            ("enable", Any),
            ("softness", Any),
            ("spread", Any),
            ("offset", OFFSET),
            ("color", Any),
            ("inactive", Any),
            ("floating", Fields(SHADOW_SPEC)),
            ("layers", Each(&LAYER_SHADOW)),
        ]),
    ),
    (
        "scroller",
        Fields(&[("default_width", Any), ("widths", Any)]),
    ),
    ("environment", Any),
    ("focus_follows_mouse", Any),
    ("snap", Any),
]);

/// The names of the settings config.lua set that spitfire doesn't know,
/// as `spitfire.anim.enabeld`.
pub(crate) fn unknown_settings(lua: &Lua) -> Vec<String> {
    let mut unknown = Vec::new();
    if let Ok(spitfire) = lua.globals().get::<Table>("spitfire") {
        walk(&spitfire, &SPITFIRE, "spitfire", &mut unknown);
    }
    unknown.sort();
    unknown
}

fn walk(table: &Table, shape: &Shape, path: &str, unknown: &mut Vec<String>) {
    match shape {
        Any => {}
        Fields(fields) => {
            for (key, value) in table.pairs::<Value, Value>().flatten() {
                let Value::String(key) = key else {
                    continue;
                };
                let Ok(key) = key.to_str() else {
                    continue;
                };
                let key = key.to_string();
                match fields.iter().find(|(name, _)| *name == key) {
                    Some((_, inner)) => {
                        if let Value::Table(t) = value {
                            walk(&t, inner, &format!("{path}.{key}"), unknown);
                        }
                    }
                    None => unknown.push(format!("{path}.{key}")),
                }
            }
        }
        Each(inner) => {
            for (key, value) in table.pairs::<Value, Value>().flatten() {
                let name = match &key {
                    Value::String(s) => s
                        .to_str()
                        .map(|s| format!("{path}[\"{s}\"]"))
                        .unwrap_or_else(|_| path.to_string()),
                    Value::Integer(i) => format!("{path}[{i}]"),
                    _ => path.to_string(),
                };
                if let Value::Table(t) = value {
                    walk(&t, inner, &name, unknown);
                }
            }
        }
    }
}
