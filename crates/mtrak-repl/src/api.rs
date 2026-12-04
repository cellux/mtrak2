//! The `mtrak` REPL API installed into the per-evaluation environment.

use std::cell::RefCell;

use mlua::{Lua, Scope, Table, Value};

use mtrak_core::composition::PatternId;
use mtrak_core::settings::Scale;
use mtrak_engine::fennel::FennelCompiler;
use mtrak_tui::App;

use crate::events::call_from_lua;

/// The curated standard-library globals shared with macro code.
pub(crate) const SAFE_GLOBALS: &[&str] = &[
    "string", "table", "math", "pairs", "ipairs", "next", "type", "tostring", "tonumber", "error",
    "assert", "select", "pcall", "xpcall",
];

/// Macro-only names that must be allowed as quoted-form symbols but rejected
/// when called, because the REPL does not run as a macro coroutine.
pub(crate) const REJECTED_GLOBALS: &[&str] = &["emit", "wait", "trigger", "stop-track"];

/// The HTTP routes the listener accepts.
pub const ROUTES: &[&str] = &["/eval", "/play", "/stop", "/repl/reset", "/status", "/help"];

/// The `mtrak` namespaces installed for every evaluation.
pub const NAMESPACES: &[&str] = &[
    "patterns", "macros", "settings", "project", "events", "audio", "repl",
];

/// The settings keys accepted by `mtrak.settings`.
pub const SETTING_KEYS: &[&str] = &["root", "scale", "shift"];

/// Installs the REPL API into `api`, whose `__index` is the persistent globals
/// table.
pub fn install_api<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    lua: &'env Lua,
    api: &Table,
    globals: &'scope Table,
    app: &'scope RefCell<&'env mut App>,
    compiler: &'env FennelCompiler,
) -> mlua::Result<()> {
    for name in SAFE_GLOBALS {
        let value: Value = lua.globals().get(*name)?;
        api.set(*name, value)?;
    }
    for name in REJECTED_GLOBALS {
        let name = *name;
        let reject = scope.create_function(move |_, _: mlua::MultiValue| {
            Err::<(), _>(mlua::Error::RuntimeError(format!(
                "{name} is not available in the REPL"
            )))
        })?;
        // Fennel rewrites globals that are not valid Lua identifiers, so install
        // the handler under both the raw and the mangled name.
        api.set(name, reject.clone())?;
        api.set(fennel_global_name(name), reject)?;
    }
    let mtrak = lua.create_table()?;
    install_patterns(scope, lua, &mtrak, app)?;
    install_macros(scope, lua, &mtrak, app, compiler)?;
    install_settings(scope, lua, &mtrak, app)?;
    install_project(scope, lua, &mtrak, app)?;
    install_audio(scope, lua, &mtrak, app)?;
    install_repl(scope, lua, &mtrak, globals, compiler)?;
    crate::events::install_events(lua, &mtrak)?;
    api.set("mtrak", mtrak)?;
    Ok(())
}

fn install_patterns<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    lua: &'env Lua,
    mtrak: &Table,
    app: &'scope RefCell<&'env mut App>,
) -> mlua::Result<()> {
    let patterns = lua.create_table()?;

    patterns.set(
        "list",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app
                .project()
                .composition
                .pattern_ids()
                .into_iter()
                .map(|id| id.value())
                .collect::<Vec<u8>>())
        })?,
    )?;

    patterns.set(
        "get",
        scope.create_function(|lua, id: Value| {
            let id = value_to_byte(id, "pattern id")?;
            let app = app.borrow();
            let pattern = app
                .project()
                .composition
                .pattern(PatternId(id))
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("pattern {id:02X} does not exist"))
                })?;
            let table = lua.create_table()?;
            table.set("id", pattern.id().value())?;
            table.set("name", pattern.name().map(str::to_string))?;
            table.set("lpb", pattern.lpb())?;
            table.set("rows", pattern.row_count())?;
            table.set("tracks", pattern.track_count())?;
            Ok(table)
        })?,
    )?;

    patterns.set(
        "create",
        scope.create_function(|_, (id, opts): (Value, Option<Table>)| {
            let id = value_to_byte(id, "pattern id")?;
            let mut app = app.borrow_mut();
            // Reject malformed geometry options instead of silently falling
            // back to defaults.
            let (lpb, rows, tracks) = match opts {
                Some(table) => (
                    table_u32(&table, "lpb")?.unwrap_or(4),
                    table_usize(&table, "rows")?.unwrap_or(64),
                    table_usize(&table, "tracks")?.unwrap_or(16),
                ),
                None => (4, 64, 16),
            };
            app.repl_project_mut()
                .composition
                .create_pattern_at(PatternId(id), lpb)
                .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
            // Validate the requested geometry on a clone so a rejected size
            // cannot leave a half-created pattern behind.
            let geometry = (|| -> Result<(), String> {
                let pattern = app
                    .repl_project_mut()
                    .composition
                    .pattern_mut(PatternId(id))
                    .ok_or_else(|| format!("pattern {id:02X} was not created"))?;
                let mut candidate = pattern.clone();
                candidate
                    .resize_rows(rows)
                    .map_err(|error| error.to_string())?;
                candidate
                    .resize_tracks(tracks)
                    .map_err(|error| error.to_string())?;
                *pattern = candidate;
                Ok(())
            })();
            if let Err(error) = geometry {
                let _ = app
                    .repl_project_mut()
                    .composition
                    .delete_pattern(PatternId(id));
                return Err(mlua::Error::RuntimeError(error));
            }
            app.repl_after_pattern_change();
            Ok(())
        })?,
    )?;

    patterns.set(
        "delete",
        scope.create_function(|_, id: Value| {
            let id = value_to_byte(id, "pattern id")?;
            let mut app = app.borrow_mut();
            if app.project().composition.selected_main() == PatternId(id) {
                return Err(mlua::Error::RuntimeError(format!(
                    "pattern {id:02X} is the selected main and cannot be deleted"
                )));
            }
            app.repl_project_mut()
                .composition
                .delete_pattern(PatternId(id))
                .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
            app.repl_after_pattern_change();
            Ok(())
        })?,
    )?;

    patterns.set(
        "set-name",
        scope.create_function(|_, (id, name): (Value, Option<String>)| {
            let id = value_to_byte(id, "pattern id")?;
            let mut app = app.borrow_mut();
            let pattern = app
                .repl_project_mut()
                .composition
                .pattern_mut(PatternId(id))
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("pattern {id:02X} does not exist"))
                })?;
            pattern.set_name(name);
            app.repl_after_pattern_change();
            Ok(())
        })?,
    )?;

    patterns.set(
        "set-lpb",
        scope.create_function(|_, (id, lpb): (Value, Value)| {
            let id = value_to_byte(id, "pattern id")?;
            let lpb = value_to_u32(lpb, "lpb")?;
            let mut app = app.borrow_mut();
            app.repl_project_mut()
                .composition
                .set_pattern_lpb(PatternId(id), lpb)
                .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
            app.repl_after_pattern_change();
            Ok(())
        })?,
    )?;

    patterns.set(
        "resize",
        scope.create_function(|_, (id, opts): (Value, Table)| {
            let id = value_to_byte(id, "pattern id")?;
            let mut app = app.borrow_mut();
            let rows = table_usize(&opts, "rows")?;
            let tracks = table_usize(&opts, "tracks")?;
            // Apply both axes to a clone so a rejected size leaves the original
            // pattern untouched.
            let pattern = app
                .repl_project_mut()
                .composition
                .pattern_mut(PatternId(id))
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("pattern {id:02X} does not exist"))
                })?;
            let mut candidate = pattern.clone();
            if let Some(rows) = rows {
                candidate
                    .resize_rows(rows)
                    .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
            }
            if let Some(tracks) = tracks {
                candidate
                    .resize_tracks(tracks)
                    .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
            }
            *pattern = candidate;
            app.repl_after_pattern_change();
            Ok(())
        })?,
    )?;

    patterns.set(
        "get-slot",
        scope.create_function(|lua, (id, row, track): (Value, Value, Value)| {
            let id = value_to_byte(id, "pattern id")?;
            let row = value_to_usize(row, "row")?;
            let track = value_to_usize(track, "track")?;
            let app = app.borrow();
            let pattern = app
                .project()
                .composition
                .pattern(PatternId(id))
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("pattern {id:02X} does not exist"))
                })?;
            let slot = pattern.slot(row, track).ok_or_else(|| {
                mlua::Error::RuntimeError(format!("slot {row}:{track} is outside pattern {id:02X}"))
            })?;
            let table = lua.create_table()?;
            table.set("event", crate::events::call_to_lua(lua, slot.value)?)?;
            table.set("offset", slot.offset)?;
            Ok(table)
        })?,
    )?;

    patterns.set(
        "set-slot",
        scope.create_function(
            |_, (id, row, track, event, offset): (Value, Value, Value, Value, Option<Value>)| {
                let id = value_to_byte(id, "pattern id")?;
                let row = value_to_usize(row, "row")?;
                let track = value_to_usize(track, "track")?;
                let offset = match offset {
                    Some(value) => Some(value_to_u32(value, "offset")?),
                    None => None,
                };
                let event = call_from_lua(event)?;
                let mut app = app.borrow_mut();
                let pattern = app
                    .repl_project_mut()
                    .composition
                    .pattern_mut(PatternId(id))
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError(format!("pattern {id:02X} does not exist"))
                    })?;
                let slot = pattern.slot_mut(row, track).ok_or_else(|| {
                    mlua::Error::RuntimeError(format!(
                        "slot {row}:{track} is outside pattern {id:02X}"
                    ))
                })?;
                slot.offset = if event.is_none() {
                    0
                } else {
                    offset.unwrap_or(0)
                };
                slot.value = event;
                app.repl_after_pattern_change();
                Ok(())
            },
        )?,
    )?;

    patterns.set(
        "exists",
        scope.create_function(|_, id: Value| {
            let id = value_to_byte(id, "pattern id")?;
            let app = app.borrow();
            Ok(app.project().composition.pattern(PatternId(id)).is_some())
        })?,
    )?;

    patterns.set(
        "events",
        scope.create_function(|lua, id: Value| {
            let id = value_to_byte(id, "pattern id")?;
            let app = app.borrow();
            let pattern = app
                .project()
                .composition
                .pattern(PatternId(id))
                .ok_or_else(|| {
                    mlua::Error::RuntimeError(format!("pattern {id:02X} does not exist"))
                })?;
            let events = lua.create_table()?;
            let mut index = 0;
            for (row, track, slot) in pattern.iter_slots() {
                if slot.is_empty() {
                    continue;
                }
                index += 1;
                let entry = lua.create_table()?;
                entry.set("row", row)?;
                entry.set("track", track)?;
                entry.set("offset", slot.offset)?;
                entry.set("event", crate::events::call_to_lua(lua, slot.value)?)?;
                events.set(index, entry)?;
            }
            Ok(events)
        })?,
    )?;

    patterns.set(
        "set-slots",
        scope.create_function(|_, (id, entries): (Value, Table)| {
            let id = value_to_byte(id, "pattern id")?;
            let mut updates = Vec::new();
            for entry in entries.sequence_values::<Table>() {
                let entry = entry?;
                let row = table_usize(&entry, "row")?.ok_or_else(|| {
                    mlua::Error::RuntimeError("each entry needs a row".to_string())
                })?;
                let track = table_usize(&entry, "track")?.ok_or_else(|| {
                    mlua::Error::RuntimeError("each entry needs a track".to_string())
                })?;
                let offset = table_u32(&entry, "offset")?.unwrap_or(0);
                let event = call_from_lua(entry.get("event")?)?;
                updates.push((row, track, event, offset));
            }
            let mut app = app.borrow_mut();
            {
                let pattern = app
                    .repl_project_mut()
                    .composition
                    .pattern_mut(PatternId(id))
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError(format!("pattern {id:02X} does not exist"))
                    })?;
                // Apply every entry to a clone so a bad index changes nothing.
                let mut candidate = pattern.clone();
                for (row, track, event, offset) in updates {
                    let slot = candidate.slot_mut(row, track).ok_or_else(|| {
                        mlua::Error::RuntimeError(format!(
                            "slot {row}:{track} is outside pattern {id:02X}"
                        ))
                    })?;
                    slot.offset = if event.is_none() { 0 } else { offset };
                    slot.value = event;
                }
                *pattern = candidate;
            }
            app.repl_after_pattern_change();
            Ok(())
        })?,
    )?;

    mtrak.set("patterns", patterns)?;
    Ok(())
}

/// Returns the name Fennel uses for a global in generated Lua code.
///
/// Valid Lua identifiers are left alone; anything else is prefixed with
/// `__fnl_global__` and has each non-alphanumeric byte escaped as `_XX`.
pub(crate) fn fennel_global_name(name: &str) -> String {
    if is_valid_lua_identifier(name) {
        return name.to_string();
    }
    let mut mangled = String::from("__fnl_global__");
    for byte in name.bytes() {
        if byte.is_ascii_alphanumeric() {
            mangled.push(byte as char);
        } else {
            mangled.push_str(&format!("_{byte:02x}"));
        }
    }
    mangled
}

/// Reverses [`fennel_global_name`] for names collected from session globals.
pub(crate) fn fennel_global_unmangle(name: &str) -> String {
    let Some(rest) = name.strip_prefix("__fnl_global__") else {
        return name.to_string();
    };
    let bytes = rest.as_bytes();
    let mut unmangled = String::new();
    let mut index = 0;
    while index < bytes.len() {
        let is_escape = bytes[index] == b'_'
            && index + 2 < bytes.len()
            && is_lower_hex(bytes[index + 1])
            && is_lower_hex(bytes[index + 2]);
        if is_escape {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("00");
            if let Ok(value) = u8::from_str_radix(hex, 16) {
                unmangled.push(value as char);
                index += 3;
                continue;
            }
        }
        unmangled.push(bytes[index] as char);
        index += 1;
    }
    unmangled
}

fn is_lower_hex(byte: u8) -> bool {
    byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)
}

fn is_valid_lua_identifier(name: &str) -> bool {
    let mut bytes = name.bytes();
    let Some(first) = bytes.next() else {
        return false;
    };
    if !(first.is_ascii_alphabetic() || first == b'_') {
        return false;
    }
    if !bytes.all(|byte| byte.is_ascii_alphanumeric() || byte == b'_') {
        return false;
    }
    !matches!(
        name,
        "and"
            | "break"
            | "do"
            | "else"
            | "elseif"
            | "end"
            | "false"
            | "for"
            | "function"
            | "goto"
            | "if"
            | "in"
            | "local"
            | "nil"
            | "not"
            | "or"
            | "repeat"
            | "return"
            | "then"
            | "true"
            | "until"
            | "while"
    )
}

fn value_to_source_string(value: Value) -> mlua::Result<String> {
    match value {
        Value::String(text) => Ok(text.to_str()?.to_string()),
        _ => Err(mlua::Error::RuntimeError(
            "prefix and replacement must be Fennel source strings".to_string(),
        )),
    }
}

/// Rejects IDs that are read-only. The setup module `00` and user modules
/// `40`–`FF` are writable; built-ins `01`–`3F` are not.
fn ensure_writable_module(id: u8) -> mlua::Result<()> {
    if (0x01..=0x3F).contains(&id) {
        return Err(mlua::Error::RuntimeError(format!(
            "module {id:02X} is a built-in and cannot be modified"
        )));
    }
    Ok(())
}

fn install_macros<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    lua: &'env Lua,
    mtrak: &Table,
    app: &'scope RefCell<&'env mut App>,
    compiler: &'env FennelCompiler,
) -> mlua::Result<()> {
    let macros = lua.create_table()?;

    macros.set(
        "list",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.project().modules.keys().copied().collect::<Vec<u8>>())
        })?,
    )?;

    macros.set(
        "get",
        scope.create_function(|_, id: Value| {
            let id = value_to_byte(id, "module id")?;
            let app = app.borrow();
            Ok(app.project().modules.get(&id).cloned())
        })?,
    )?;

    macros.set(
        "create",
        scope.create_function(|_, (id, source): (Value, String)| {
            let id = value_to_byte(id, "module id")?;
            let mut app = app.borrow_mut();
            if app.project().modules.contains_key(&id) {
                return Err(mlua::Error::RuntimeError(format!(
                    "module {id:02X} already exists"
                )));
            }
            if !(0x40..=0xFF).contains(&id) {
                return Err(mlua::Error::RuntimeError(format!(
                    "module {id:02X} is not a user module ID"
                )));
            }
            app.repl_apply_module_source(id, source.clone())
                .map_err(mlua::Error::RuntimeError)?;
            Ok(())
        })?,
    )?;

    macros.set(
        "update",
        scope.create_function(|_, (id, source): (Value, String)| {
            let id = value_to_byte(id, "module id")?;
            ensure_writable_module(id)?;
            let mut app = app.borrow_mut();
            if !app.project().modules.contains_key(&id) {
                return Err(mlua::Error::RuntimeError(format!(
                    "module {id:02X} does not exist"
                )));
            }
            app.repl_apply_module_source(id, source.clone())
                .map_err(mlua::Error::RuntimeError)?;
            Ok(())
        })?,
    )?;

    macros.set(
        "delete",
        scope.create_function(|_, id: Value| {
            let id = value_to_byte(id, "module id")?;
            if id == 0 {
                return Err(mlua::Error::RuntimeError(
                    "module 00 cannot be deleted".to_string(),
                ));
            }
            ensure_writable_module(id)?;
            let mut app = app.borrow_mut();
            if !app.project().modules.contains_key(&id) {
                return Err(mlua::Error::RuntimeError(format!(
                    "module {id:02X} does not exist"
                )));
            }
            let mut modules = app.project().modules.clone();
            modules.remove(&id);
            // Validate the removal (which reloads the host) before committing.
            app.repl_validate_modules(&modules)
                .map_err(mlua::Error::RuntimeError)?;
            app.repl_project_mut().modules.remove(&id);
            // Drop the graph on the audio thread too.
            app.repl_publish_runtime();
            app.repl_mark_mutated();
            Ok(())
        })?,
    )?;

    macros.set(
        "replace-form",
        scope.create_function(|_, (id, prefix, replacement): (Value, Value, Value)| {
            let id = value_to_byte(id, "module id")?;
            ensure_writable_module(id)?;
            // The compiler owns a separate Lua state; handing it a value from the
            // REPL state panics. Structural edits therefore take source strings.
            let prefix = value_to_source_string(prefix)?;
            let replacement = value_to_source_string(replacement)?;
            let mut app = app.borrow_mut();
            let source = app.project().modules.get(&id).cloned().ok_or_else(|| {
                mlua::Error::RuntimeError(format!("module {id:02X} does not exist"))
            })?;
            let replaced = compiler
                .replace_form(&source, &prefix, &replacement)
                .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
            app.repl_apply_module_source(id, replaced)
                .map_err(mlua::Error::RuntimeError)?;
            Ok(())
        })?,
    )?;

    macros.set(
        "reload-all",
        scope.create_function(|_, ()| {
            let mut app = app.borrow_mut();
            app.repl_reload_all().map_err(mlua::Error::RuntimeError)?;
            Ok(())
        })?,
    )?;

    macros.set(
        "exists",
        scope.create_function(|_, id: Value| {
            let id = value_to_byte(id, "module id")?;
            let app = app.borrow();
            Ok(app.project().modules.contains_key(&id))
        })?,
    )?;

    macros.set(
        "validate",
        scope.create_function(|_, (id, source): (Value, String)| {
            let id = value_to_byte(id, "module id")?;
            // Setup and user modules are writable; built-ins are not.
            if id != 0 && (0x01..0x40).contains(&id) {
                return Err(mlua::Error::RuntimeError(format!(
                    "module {id:02X} is a built-in and cannot be modified"
                )));
            }
            compiler
                .compile(&source, id, id == 0)
                .map_err(|error| mlua::Error::RuntimeError(error.message))?;
            Ok(true)
        })?,
    )?;

    mtrak.set("macros", macros)?;
    Ok(())
}

fn install_settings<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    lua: &'env Lua,
    mtrak: &Table,
    app: &'scope RefCell<&'env mut App>,
) -> mlua::Result<()> {
    let settings = lua.create_table()?;

    settings.set(
        "get",
        scope.create_function(|lua, key: String| {
            let app = app.borrow();
            settings_value(lua, app.project().composition.global_settings(), &key)
        })?,
    )?;

    settings.set(
        "set",
        scope.create_function(|_, (key, value): (String, Value)| {
            let mut app = app.borrow_mut();
            let settings = app.repl_project_mut().composition.global_settings_mut();
            match key.as_str() {
                "root" => {
                    settings.root = value_to_u8(value)?;
                }
                "scale" => {
                    settings.scale = value_to_scale(value)?;
                }
                "shift" => {
                    settings.shift = value_to_u8(value)?;
                }
                other => {
                    return Err(mlua::Error::RuntimeError(format!(
                        "unknown setting {other}"
                    )))
                }
            }
            app.repl_mark_mutated();
            Ok(())
        })?,
    )?;

    settings.set(
        "keys",
        scope.create_function(|lua, ()| {
            let keys = lua.create_table()?;
            for (index, key) in SETTING_KEYS.iter().enumerate() {
                keys.set(index + 1, *key)?;
            }
            Ok(keys)
        })?,
    )?;

    let settings_metatable = lua.create_table()?;
    settings_metatable.set(
        "__call",
        scope.create_function(|lua, (_self, key): (Table, String)| {
            let app = app.borrow();
            settings_value(lua, app.project().composition.global_settings(), &key)
        })?,
    )?;
    settings.set_metatable(Some(settings_metatable));
    mtrak.set("settings", settings)?;
    Ok(())
}

fn install_project<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    lua: &'env Lua,
    mtrak: &Table,
    app: &'scope RefCell<&'env mut App>,
) -> mlua::Result<()> {
    let project = lua.create_table()?;

    project.set(
        "bpm",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.project().composition.bpm().as_f64())
        })?,
    )?;

    project.set(
        "set-bpm",
        scope.create_function(|_, value: Value| {
            let bpm = value_to_u32(value, "BPM")?;
            let mut app = app.borrow_mut();
            let bpm = mtrak_core::timing::Bpm::from_int(bpm)
                .ok_or_else(|| mlua::Error::RuntimeError("invalid BPM".to_string()))?;
            app.repl_project_mut().composition.set_bpm(bpm);
            app.repl_mark_mutated();
            Ok(())
        })?,
    )?;

    project.set(
        "tpb",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.project().composition.tpb())
        })?,
    )?;

    project.set(
        "seed",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(format!("0x{:016X}", app.project().composition.seed()))
        })?,
    )?;

    project.set(
        "set-seed",
        scope.create_function(|_, seed: Value| {
            let mut app = app.borrow_mut();
            let seed = value_to_seed(seed)?;
            app.repl_project_mut().composition.set_seed(seed);
            app.repl_mark_mutated();
            Ok(())
        })?,
    )?;

    project.set(
        "selected-main",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.project().composition.selected_main().value())
        })?,
    )?;

    project.set(
        "set-selected-main",
        scope.create_function(|_, id: Value| {
            let id = value_to_byte(id, "pattern id")?;
            let mut app = app.borrow_mut();
            app.repl_project_mut()
                .composition
                .select_main(PatternId(id))
                .map_err(|error| mlua::Error::RuntimeError(error.to_string()))?;
            app.repl_mark_mutated();
            Ok(())
        })?,
    )?;

    project.set(
        "dirty",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.is_dirty())
        })?,
    )?;

    project.set(
        "revision",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.project_revision())
        })?,
    )?;

    project.set(
        "path",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.path().map(|path| path.display().to_string()))
        })?,
    )?;

    project.set(
        "patterns",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app
                .project()
                .composition
                .pattern_ids()
                .into_iter()
                .map(|id| id.value())
                .collect::<Vec<u8>>())
        })?,
    )?;

    project.set(
        "modules",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.project().modules.keys().copied().collect::<Vec<u8>>())
        })?,
    )?;

    project.set(
        "playing",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.is_playing())
        })?,
    )?;

    project.set(
        "seed-int",
        scope.create_function(|_, ()| {
            let app = app.borrow();
            Ok(app.project().composition.seed() as i64)
        })?,
    )?;

    mtrak.set("project", project)?;
    Ok(())
}

/// Installs `mtrak.audio`, the read-only view of the live audio runtime.
///
/// Triggering synthesis is only half of a test; these accessors report whether a
/// backend is attached, where the clock is, which graphs the runtime holds, the
/// peak level of the last quantum, and any faults — all without touching the
/// real-time path.
fn install_audio<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    lua: &'env Lua,
    mtrak: &Table,
    app: &'scope RefCell<&'env mut App>,
) -> mlua::Result<()> {
    let audio = lua.create_table()?;

    audio.set(
        "connected?",
        scope.create_function(|_, ()| Ok(app.borrow().audio_status().connected))?,
    )?;

    audio.set(
        "status",
        scope.create_function(|lua, ()| audio_status_table(lua, &app.borrow().audio_status()))?,
    )?;

    audio.set(
        "graphs",
        scope.create_function(|lua, ()| {
            let status = app.borrow().audio_status();
            graphs_table(lua, &status)
        })?,
    )?;

    audio.set(
        "faults",
        scope.create_function(|lua, ()| {
            let status = app.borrow().audio_status();
            let faults = lua.create_table()?;
            for (index, fault) in status.faults.iter().enumerate() {
                let entry = lua.create_table()?;
                entry.set("kind", fault.kind)?;
                entry.set("message", fault.message)?;
                faults.set(index + 1, entry)?;
            }
            Ok(faults)
        })?,
    )?;

    audio.set(
        "clear-faults",
        scope.create_function(|_, ()| {
            app.borrow().clear_audio_faults();
            Ok(())
        })?,
    )?;

    mtrak.set("audio", audio)?;
    Ok(())
}

pub(crate) fn audio_status_table(
    lua: &Lua,
    status: &mtrak_tui::AudioStatus,
) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("connected", status.connected)?;
    table.set("frames", to_integer(status.frames))?;
    table.set("quantum", to_integer(status.quantum))?;
    table.set("rate", i64::from(status.rate))?;
    table.set("peak", f64::from(status.peak))?;
    table.set("queue-capacity", to_integer(status.queue_capacity))?;
    table.set("queue-used", to_integer(status.queue_used))?;
    table.set("retired-versions", to_integer(status.retired_versions))?;
    table.set("runtime-version", i64::from(status.runtime_version))?;
    table.set("graph-count", to_integer(status.graphs.len()))?;
    let faults = lua.create_table()?;
    for (index, fault) in status.faults.iter().enumerate() {
        let entry = lua.create_table()?;
        entry.set("kind", fault.kind)?;
        entry.set("message", fault.message)?;
        faults.set(index + 1, entry)?;
    }
    table.set("faults", faults)?;
    Ok(table)
}

fn graph_table(lua: &Lua, graph: &mtrak_tui::GraphStatus) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    table.set("id", i64::from(graph.id))?;
    table.set("voices", to_integer(graph.voices))?;
    table.set("mode", graph.mode)?;
    table.set("polyphonic", graph.polyphonic)?;
    table.set("operations", to_integer(graph.operations))?;
    table.set("mono-buffers", i64::from(graph.mono_buffers))?;
    table.set("state-words", i64::from(graph.state_words))?;
    let inputs = lua.create_table()?;
    for (index, name) in graph.inputs.iter().enumerate() {
        inputs.set(index + 1, name.as_str())?;
    }
    table.set("inputs", inputs)?;
    Ok(table)
}

/// Every graph in the runtime. Shared by `mtrak.audio.graphs` and `/status`.
pub(crate) fn graphs_table(lua: &Lua, status: &mtrak_tui::AudioStatus) -> mlua::Result<Table> {
    let graphs = lua.create_table()?;
    for (index, graph) in status.graphs.iter().enumerate() {
        graphs.set(index + 1, graph_table(lua, graph)?)?;
    }
    Ok(graphs)
}

/// Widens an unsigned count to a Lua integer, saturating impossibly large values.
fn to_integer<T: TryInto<i64>>(value: T) -> i64 {
    value.try_into().unwrap_or(i64::MAX)
}

fn install_repl<'scope, 'env>(
    scope: &'scope Scope<'scope, 'env>,
    lua: &'env Lua,
    mtrak: &Table,
    globals: &'scope Table,
    compiler: &'env FennelCompiler,
) -> mlua::Result<()> {
    let repl = lua.create_table()?;
    repl.set(
        "reset",
        scope.create_function(|_, ()| {
            globals.clear()?;
            Ok(())
        })?,
    )?;
    repl.set(
        "info",
        scope.create_function(|lua, ()| {
            let info = lua.create_table()?;
            info.set("timeout-seconds", crate::session::TIMEOUT.as_secs())?;
            info.set("instruction-budget", crate::session::INSTRUCTION_BUDGET)?;
            info.set("memory-bytes", crate::session::MEMORY_LIMIT)?;
            info.set("max-request-bytes", crate::http::MAX_REQUEST_BYTES)?;
            info.set("max-response-bytes", crate::http::MAX_RESPONSE_BYTES)?;
            info.set(
                "response-timeout-seconds",
                crate::http::RESPONSE_TIMEOUT.as_secs(),
            )?;
            info.set("max-json-depth", crate::json::MAX_JSON_DEPTH)?;
            info.set("max-json-nodes", crate::json::MAX_JSON_NODES)?;
            info.set("fennel-version", compiler.version().unwrap_or_default())?;
            Ok(info)
        })?,
    )?;
    mtrak.set("repl", repl)?;
    mtrak.set("help", scope.create_function(|lua, ()| help_table(lua))?)?;
    Ok(())
}

/// Builds the discovery table returned by `mtrak.help` and `POST /help`.
pub fn help_table(lua: &Lua) -> mlua::Result<Table> {
    let table = lua.create_table()?;
    let routes = lua.create_table()?;
    for (index, route) in ROUTES.iter().enumerate() {
        routes.set(index + 1, *route)?;
    }
    table.set("routes", routes)?;
    let namespaces = lua.create_table()?;
    for (index, namespace) in NAMESPACES.iter().enumerate() {
        namespaces.set(index + 1, *namespace)?;
    }
    table.set("namespaces", namespaces)?;
    Ok(table)
}

fn settings_value(
    lua: &Lua,
    settings: &mtrak_core::settings::Settings,
    key: &str,
) -> mlua::Result<Value> {
    match key {
        "root" => Ok(Value::Integer(settings.root as i64)),
        "scale" => Ok(Value::String(
            lua.create_string(scale_name(settings.scale))?,
        )),
        "shift" => Ok(Value::Integer(settings.shift as i64)),
        other => Err(mlua::Error::RuntimeError(format!(
            "unknown setting {other}"
        ))),
    }
}

fn value_to_u8(value: Value) -> mlua::Result<u8> {
    value
        .as_integer()
        .and_then(|value| u8::try_from(value).ok())
        .ok_or_else(|| mlua::Error::RuntimeError("expected an integer 0-255".to_string()))
}

fn value_to_scale(value: Value) -> mlua::Result<Scale> {
    match value {
        Value::String(name) => {
            let name = name.to_str()?;
            mtrak_core::settings::lookup_builtin(name.as_ref())
                .ok_or_else(|| mlua::Error::RuntimeError(format!("unknown scale {name}")))
        }
        Value::Integer(mask) => {
            let mask = u16::try_from(mask).map_err(|_| {
                mlua::Error::RuntimeError("scale mask must be between 0 and 65535".to_string())
            })?;
            Ok(Scale::from_mask(mask))
        }
        _ => Err(mlua::Error::RuntimeError(
            "scale must be a name or a mask".to_string(),
        )),
    }
}

fn scale_name(scale: Scale) -> &'static str {
    if scale == mtrak_core::settings::CHROMATIC_SCALE {
        "chromatic"
    } else if Some(scale) == mtrak_core::settings::lookup_builtin("major") {
        "major"
    } else if Some(scale) == mtrak_core::settings::lookup_builtin("minor") {
        "minor"
    } else {
        "custom"
    }
}

/// Converts a Lua value to a whole `u64`, rejecting fractional numbers.
fn value_to_u64(value: Value, field: &str) -> mlua::Result<u64> {
    match value {
        Value::Integer(integer) => Ok(integer as u64),
        Value::Number(number) => {
            if !number.is_finite() || number.fract() != 0.0 {
                return Err(mlua::Error::RuntimeError(format!(
                    "{field} must be a whole number"
                )));
            }
            if number < 0.0 {
                return Err(mlua::Error::RuntimeError(format!(
                    "{field} must be non-negative"
                )));
            }
            Ok(number as u64)
        }
        _ => Err(mlua::Error::RuntimeError(format!(
            "{field} must be a number"
        ))),
    }
}

fn value_to_byte(value: Value, field: &str) -> mlua::Result<u8> {
    u8::try_from(value_to_u64(value, field)?)
        .map_err(|_| mlua::Error::RuntimeError(format!("{field} is out of range")))
}

fn value_to_u32(value: Value, field: &str) -> mlua::Result<u32> {
    u32::try_from(value_to_u64(value, field)?)
        .map_err(|_| mlua::Error::RuntimeError(format!("{field} is out of range")))
}

fn value_to_usize(value: Value, field: &str) -> mlua::Result<usize> {
    usize::try_from(value_to_u64(value, field)?)
        .map_err(|_| mlua::Error::RuntimeError(format!("{field} is out of range")))
}

/// Reads an optional whole-number field from a table.
fn table_u32(table: &Table, key: &str) -> mlua::Result<Option<u32>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        value => Ok(Some(value_to_u32(value, key)?)),
    }
}

fn table_usize(table: &Table, key: &str) -> mlua::Result<Option<usize>> {
    match table.get::<Value>(key)? {
        Value::Nil => Ok(None),
        value => Ok(Some(value_to_usize(value, key)?)),
    }
}

fn value_to_seed(value: Value) -> mlua::Result<u64> {
    match value {
        Value::Integer(seed) => Ok(seed as u64),
        Value::Number(seed) => {
            // Lua 5.4 turns literals above `i64::MAX` into floats, so accept
            // whole floats here and point at hex strings for the full range.
            if !seed.is_finite() || seed.fract() != 0.0 {
                return Err(mlua::Error::RuntimeError(
                    "seed must be a whole number or hex string".to_string(),
                ));
            }
            if seed < 0.0 {
                return Err(mlua::Error::RuntimeError(
                    "seed must be non-negative".to_string(),
                ));
            }
            if seed > 9_007_199_254_740_992.0 {
                return Err(mlua::Error::RuntimeError(
                    "seed is too large for a number; use a hex string".to_string(),
                ));
            }
            Ok(seed as u64)
        }
        Value::String(seed) => {
            let text = seed.to_str()?;
            let text = text.trim();
            let parsed =
                if let Some(hex) = text.strip_prefix("0x").or_else(|| text.strip_prefix("0X")) {
                    u64::from_str_radix(hex, 16)
                } else {
                    text.parse::<u64>()
                };
            parsed.map_err(|_| mlua::Error::RuntimeError("invalid seed".to_string()))
        }
        _ => Err(mlua::Error::RuntimeError(
            "seed must be an integer or hex string".to_string(),
        )),
    }
}
