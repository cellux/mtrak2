//! Structured Lua tables for pattern macro calls.
//!
//! The persistent pattern API stores only four-byte macro calls. The
//! `mtrak.events` constructors therefore build macro-call tables: the raw
//! `macro` form, and MIDI-channel shorthands that produce module-`00` calls.

use mlua::{Lua, Table, Value};

use mtrak_core::event::{ChannelKind, MacroCall};

/// The channel message names accepted by `:kind`.
pub const CHANNEL_KINDS: &[&str] = &[
    "note-off",
    "note-on",
    "poly-aftertouch",
    "control-change",
    "program-change",
    "channel-aftertouch",
    "pitch-bend",
];

/// The slot value types accepted by the pattern API.
pub const EVENT_TYPES: &[&str] = &["empty", "macro"];

/// Converts an optional macro call to a Lua table, or `nil` when empty.
pub fn call_to_lua(lua: &Lua, call: Option<MacroCall>) -> mlua::Result<Value> {
    let Some(call) = call else {
        return Ok(Value::Nil);
    };
    let table = lua.create_table()?;
    table.set("type", "macro")?;
    table.set("id", call.id)?;
    table.set("arg1", call.arg1)?;
    table.set("arg2", call.arg2)?;
    table.set("arg3", call.arg3)?;
    Ok(Value::Table(table))
}

/// Converts a Lua slot value back to an optional macro call.
///
/// `nil` and `{:type "empty"}` clear the slot; `{:type "macro" ...}` carries a
/// call directly.
pub fn call_from_lua(value: Value) -> mlua::Result<Option<MacroCall>> {
    let table = match value {
        Value::Table(table) => table,
        Value::Nil => return Ok(None),
        _ => {
            return Err(mlua::Error::RuntimeError(
                "slot value must be a macro table or nil".to_string(),
            ))
        }
    };
    let kind: String = table.get("type").unwrap_or_else(|_| "macro".to_string());
    match kind.as_str() {
        "empty" => Ok(None),
        "macro" => Ok(Some(MacroCall::new(
            table.get("id")?,
            table.get("arg1")?,
            table.get("arg2")?,
            table.get("arg3").unwrap_or(0),
        ))),
        other => Err(mlua::Error::RuntimeError(format!(
            "unknown slot type {other}"
        ))),
    }
}

fn channel_event(
    lua: &Lua,
    kind: ChannelKind,
    channel: u8,
    data1: u8,
    data2: u8,
) -> mlua::Result<Value> {
    if channel > 15 {
        return Err(mlua::Error::RuntimeError(format!(
            "MIDI channel {channel} is out of range (0-15)"
        )));
    }
    for (name, value) in [("data1", data1), ("data2", data2)] {
        if value > 127 {
            return Err(mlua::Error::RuntimeError(format!(
                "{name} {value} is out of range (0-127)"
            )));
        }
    }
    let status = (kind.status_nibble() << 4) | channel;
    call_to_lua(lua, Some(MacroCall::new(0x00, status, data1, data2)))
}

/// Installs the `mtrak.events` constructors.
pub fn install_events(lua: &Lua, mtrak: &Table) -> mlua::Result<()> {
    let events = lua.create_table()?;
    events.set("empty", lua.create_function(|_, ()| Ok(Value::Nil))?)?;
    events.set(
        "macro",
        lua.create_function(|lua, (id, arg1, arg2, arg3): (u8, u8, u8, Option<u8>)| {
            call_to_lua(lua, Some(MacroCall::new(id, arg1, arg2, arg3.unwrap_or(0))))
        })?,
    )?;
    events.set(
        "note-on",
        lua.create_function(|lua, (channel, note, velocity): (u8, u8, u8)| {
            channel_event(lua, ChannelKind::NoteOn, channel, note, velocity)
        })?,
    )?;
    events.set(
        "note-off",
        lua.create_function(|lua, (channel, note, velocity): (u8, u8, u8)| {
            channel_event(lua, ChannelKind::NoteOff, channel, note, velocity)
        })?,
    )?;
    events.set(
        "control-change",
        lua.create_function(|lua, (channel, controller, value): (u8, u8, u8)| {
            channel_event(lua, ChannelKind::ControlChange, channel, controller, value)
        })?,
    )?;
    events.set(
        "program-change",
        lua.create_function(|lua, (channel, program): (u8, u8)| {
            channel_event(lua, ChannelKind::ProgramChange, channel, program, 0)
        })?,
    )?;
    events.set(
        "kinds",
        lua.create_function(|lua, ()| {
            let kinds = lua.create_table()?;
            for (index, kind) in CHANNEL_KINDS.iter().enumerate() {
                kinds.set(index + 1, *kind)?;
            }
            Ok(kinds)
        })?,
    )?;
    events.set(
        "types",
        lua.create_function(|lua, ()| {
            let types = lua.create_table()?;
            for (index, kind) in EVENT_TYPES.iter().enumerate() {
                types.set(index + 1, *kind)?;
            }
            Ok(types)
        })?,
    )?;
    mtrak.set("events", events)?;
    Ok(())
}
