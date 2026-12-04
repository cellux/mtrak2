//! Macro/module identity: ID ranges, module templates, and built-in sources.
//!
//! Project storage keeps every authored module in one ID-keyed map: module
//! `00` (the setup/library module) plus the user modules in `40`–`FF`. The
//! built-in modules `01`–`3F` are embedded in the engine and are never
//! serialized.

use std::collections::BTreeMap;

/// The setup/library module plus the implicit raw-MIDI bridge.
pub const SETUP: u8 = 0x00;
/// The built-in pattern-trigger macro.
pub const BUILTIN_TRIGGER: u8 = 0x01;
/// The built-in Q8.8 tempo shorthand macro.
pub const BUILTIN_TEMPO: u8 = 0x02;
/// The built-in polyphonic sine synthesizer macro.
pub const BUILTIN_SINE: u8 = 0x03;
/// The lowest built-in module ID.
pub const BUILTIN_MIN: u8 = 0x01;
/// The highest built-in module ID.
pub const BUILTIN_MAX: u8 = 0x3F;
/// The lowest user module ID.
pub const USER_MIN: u8 = 0x40;
/// The highest user module ID.
pub const USER_MAX: u8 = 0xFF;

/// Whether `id` is in the built-in range.
pub fn is_builtin(id: u8) -> bool {
    (BUILTIN_MIN..=BUILTIN_MAX).contains(&id)
}

/// Whether `id` is in the user-authorable range.
pub fn is_user(id: u8) -> bool {
    (USER_MIN..=USER_MAX).contains(&id)
}

/// Whether `id` names a built-in that v1 defines.
pub fn is_defined_builtin(id: u8) -> bool {
    id == BUILTIN_TRIGGER || id == BUILTIN_TEMPO || id == BUILTIN_SINE
}

/// The module `00` template. It defines neither `run` nor `display`, so the
/// runtime supplies the default raw-MIDI bridge for both; a project may add
/// either function to override the default independently.
pub const MODULE_TEMPLATE: &str = "(local M {})\n\nM\n";

/// The template for a lazily created user module. It defines the required
/// `run` entry point while returning a module table for `require`.
pub const USER_MODULE_TEMPLATE: &str =
    "(local M {})\n\n(fn M.run [ctx arg1 arg2 arg3]\n  nil)\n\nM\n";

/// The embedded, read-only built-in module sources (`01`–`3F`), keyed by ID.
///
/// The Fennel sources live in `src/builtins/NN.fnl` and are compiled into the
/// executable. They are inspectable in the Code screen but never serialized.
pub const BUILTIN_MODULES: &[(u8, &str)] = &[
    (0x01, include_str!("builtins/01.fnl")),
    (0x02, include_str!("builtins/02.fnl")),
    (0x03, include_str!("builtins/03.fnl")),
];

/// Looks up an embedded built-in module source.
pub fn builtin_source(id: u8) -> Option<&'static str> {
    BUILTIN_MODULES
        .iter()
        .find(|(builtin, _)| *builtin == id)
        .map(|(_, source)| *source)
}

/// The modules present in a brand-new project: just module `00`.
pub fn default_modules() -> BTreeMap<u8, String> {
    let mut modules = BTreeMap::new();
    modules.insert(SETUP, MODULE_TEMPLATE.to_string());
    modules
}
