//! Fennel module source map shared by the model, I/O, and TUI layers.
//!
//! Project storage keeps every authored module in one ID-keyed map: module
//! `00` (the editable project/library module) plus the user modules in
//! `40`–`FF`. The built-in modules `01`–`3F` are embedded in the engine and are
//! never serialized.

use std::collections::BTreeMap;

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
];

/// Looks up an embedded built-in module source.
pub fn builtin_module(id: u8) -> Option<&'static str> {
    BUILTIN_MODULES
        .iter()
        .find(|(builtin, _)| *builtin == id)
        .map(|(_, source)| *source)
}

/// The setup/library module ID.
pub const SETUP: u8 = 0x00;

/// Whether `id` is the setup/library module.
pub fn is_setup(id: u8) -> bool {
    id == SETUP
}

/// Whether `id` is a user-authorable module (`40`–`FF`).
pub fn is_user_module(id: u8) -> bool {
    (0x40..=0xFF).contains(&id)
}

/// Whether `id` is in the built-in module range (`01`–`3F`).
pub fn is_builtin_module(id: u8) -> bool {
    (0x01..=0x3F).contains(&id)
}

/// The modules present in a brand-new project: just module `00`.
pub fn default_modules() -> BTreeMap<u8, String> {
    let mut modules = BTreeMap::new();
    modules.insert(SETUP, MODULE_TEMPLATE.to_string());
    modules
}
