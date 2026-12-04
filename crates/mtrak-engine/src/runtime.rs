//! Sandboxed Fennel macro runtime.
//!
//! Every module is compiled from Fennel to correlated Lua by the separate,
//! restricted [`FennelCompiler`](crate::fennel::FennelCompiler) state, then the
//! generated Lua is evaluated in an empty `_ENV` that exposes only the injected
//! API and a curated standard library. There is therefore no filesystem,
//! network, process, `os`, `io`, `debug`, `package`, or FFI access (decision
//! D-004), and Fennel syntax cannot bypass the sandbox (D-102). Each macro runs
//! as a coroutine that the scheduler resumes once per tick; instruction and
//! memory limits keep a runaway macro from corrupting engine state (D-026).
//!
//! [`MacroRuntime`] owns both the compiler and the Lua execution state. The
//! built-in macros (`01` trigger, `02` Q8.8 tempo shorthand), the module `00`
//! setup/library module, and numeric-hexadecimal `require` with caching and
//! circular-dependency checks all keep their existing semantics.

use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;

use mlua::{Function, HookTriggers, Lua, MultiValue, Table, Thread, ThreadStatus, Value, VmState};

use mtrak_core::composition::PatternId;
use mtrak_core::event::{ChannelKind, ChannelMessage, Event, MacroCall, MetaEvent};
use mtrak_core::macros as core_macros;
use mtrak_core::settings::{Scale, Settings};
use mtrak_core::timing::Ticks;

use crate::dsp::DspContext;
use crate::fennel::{fennel_global_name, FennelCompiler};
use crate::macros::{Macro, MacroAction, MacroCtx, MacroFactory, SettingChange};
use crate::rng::{self, SplitMix64};
use mtrak_dsp::StealingMode;

/// Interval, in VM instructions, between instruction-budget hook checks.
const HOOK_INTERVAL: u32 = 1_000;

/// Globals copied into a module environment from the privileged state.
const SAFE_GLOBALS: &[&str] = &[
    "string", "table", "math", "pairs", "ipairs", "next", "type", "tostring", "tonumber", "error",
    "assert", "select", "pcall", "xpcall",
];

/// Errors from the Fennel/Lua macro runtime.
#[derive(Debug, thiserror::Error)]
pub enum MacroError {
    /// An error propagated from the embedded Lua state.
    #[error("lua error: {0}")]
    Lua(#[from] mlua::Error),
    /// The embedded Fennel compiler could not be initialized.
    #[error("fennel compiler initialization failed: {0}")]
    Compiler(String),
    /// The Fennel source could not be compiled for a module.
    #[error("fennel compile error in module {id:02X}: {message}")]
    Compile {
        /// The module whose source failed to compile.
        id: u8,
        /// The Fennel diagnostic, including the synthetic source name and line.
        message: String,
    },
    /// The macro ID is not a user module ID (`40`–`FF`).
    #[error("macro id {0:#04X} is not a user macro id")]
    NotUserMacro(u8),
    /// No module was loaded for the macro ID.
    #[error("no module is loaded for macro id {0:#04X}")]
    UnknownModule(u8),
    /// Too many live coroutines are already running.
    #[error("the live coroutine limit has been reached")]
    TooManyCoroutines,
    /// The macro ID is not the setup module, a defined built-in, or a user
    /// module.
    #[error("macro id {0:#04X} is undefined")]
    UndefinedMacro(u8),
}

/// A project command registered by the setup module.
#[derive(Clone, PartialEq, Eq, Debug)]
pub struct ProjectCommand {
    /// The command name (without the leading colon).
    pub name: String,
    /// An optional human-readable description.
    pub description: Option<String>,
}

/// Deterministic resource limits for the Lua execution state.
#[derive(Clone, Copy, Debug)]
pub struct MacroLimits {
    /// Maximum Lua heap in bytes.
    pub memory_bytes: usize,
    /// Maximum VM instructions a single macro may execute per resume.
    pub instructions_per_tick: u32,
    /// Maximum simultaneously live macro coroutines.
    pub max_live_coroutines: usize,
}

impl Default for MacroLimits {
    fn default() -> Self {
        MacroLimits {
            memory_bytes: 16 * 1024 * 1024,
            instructions_per_tick: 1_000_000,
            max_live_coroutines: 64,
        }
    }
}

#[derive(Default)]
struct RuntimeState {
    actions: Vec<MacroAction>,
    settings: Option<Settings>,
    track: usize,
    tick: Ticks,
    /// The tempo at the current tick, in microseconds per quarter note.
    tempo_micros: u32,
    /// The composition-seeded global series behind `math.random`.
    rng: Rc<RefCell<SplitMix64>>,
}

enum ResumeOutcome {
    Wait(Ticks),
    Finished,
}

struct Inner {
    sources: HashMap<u8, String>,
    modules: HashMap<u8, Function>,
    displays: HashMap<u8, Function>,
    cache: HashMap<u8, Value>,
    loading: HashSet<u8>,
    shared: Rc<RefCell<RuntimeState>>,
    commands: Rc<RefCell<Vec<ProjectCommand>>>,
    handlers: Rc<RefCell<HashMap<String, Function>>>,
    fuel: Rc<Cell<u64>>,
    limits: MacroLimits,
    live: usize,
    /// Cached display results, keyed by call and exposed context values.
    display_cache: HashMap<DisplayKey, DisplayResult>,
    /// The graph builder and compiled graphs for this runtime.
    dsp: Rc<RefCell<DspContext>>,
    /// The compiled Fennel DSP library environment, copied into each module.
    dsp_library: Option<Table>,
}

/// A cache key for one `display` invocation.
#[derive(Clone, PartialEq, Eq, Hash)]
struct DisplayKey {
    id: u8,
    args: [u8; 3],
    track: usize,
    tick: Ticks,
    seed: u64,
    root: u8,
    scale: u16,
    shift: u8,
}

/// The read-only context handed to a `display` function.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct DisplayCtx {
    /// The track whose slot is being displayed.
    pub track: usize,
    /// The slot's absolute tick.
    pub tick: Ticks,
    /// The composition's random seed.
    pub seed: u64,
    /// The effective settings visible to the module.
    pub settings: Settings,
}

/// The result of asking a module to display a macro call.
#[derive(Clone, PartialEq, Eq, Debug)]
pub enum DisplayResult {
    /// The module returned this string for the six-cell argument field.
    Text(String),
    /// The module defines no `display`; the grid falls back to raw bytes.
    NoDisplay,
    /// `display` errored or returned a non-string.
    Error,
}

/// The shared Fennel compiler and Lua execution runtime used to create macro
/// coroutines.
#[derive(Clone)]
pub struct MacroRuntime {
    lua: Lua,
    compiler: FennelCompiler,
    inner: Rc<RefCell<Inner>>,
}

impl MacroRuntime {
    /// Creates a new sandboxed runtime with the given limits and the built-in
    /// module sources pre-registered.
    pub fn new(limits: MacroLimits) -> Result<Self, MacroError> {
        let compiler =
            FennelCompiler::new().map_err(|error| MacroError::Compiler(error.message))?;
        let lua = Lua::new();
        lua.set_memory_limit(limits.memory_bytes)?;
        let mut sources = HashMap::new();
        for (id, source) in core_macros::BUILTIN_MODULES {
            sources.insert(*id, (*source).to_string());
        }
        let inner = Inner {
            sources,
            modules: HashMap::new(),
            displays: HashMap::new(),
            cache: HashMap::new(),
            loading: HashSet::new(),
            shared: Rc::new(RefCell::new(RuntimeState::default())),
            commands: Rc::new(RefCell::new(Vec::new())),
            handlers: Rc::new(RefCell::new(HashMap::new())),
            fuel: Rc::new(Cell::new(0)),
            limits,
            live: 0,
            display_cache: HashMap::new(),
            dsp: Rc::new(RefCell::new(DspContext::new())),
            dsp_library: None,
        };
        let inner = Rc::new(RefCell::new(inner));
        let library = build_dsp_library(&lua, &inner, &compiler)?;
        inner.borrow_mut().dsp_library = Some(library);
        Ok(MacroRuntime {
            lua,
            compiler,
            inner,
        })
    }

    /// Sets the runtime version stamped into new graph handles.
    pub fn set_dsp_version(&self, version: u32) {
        self.inner.borrow().dsp.borrow_mut().set_version(version);
    }

    /// The compiled graphs of the current runtime.
    pub fn dsp_graphs(&self) -> Vec<mtrak_dsp::GraphRuntime> {
        self.inner.borrow().dsp.borrow().graphs().to_vec()
    }

    /// Builds a publishable [`Runtime`](mtrak_dsp::Runtime) version.
    ///
    /// The version is stamped into new graph handles, so commands queued after
    /// this carry it and existing voices keep earlier versions.
    pub fn runtime(&self, version: u32) -> mtrak_dsp::Runtime {
        self.set_dsp_version(version);
        mtrak_dsp::Runtime::new(version, self.dsp_graphs())
    }

    /// Reseeds the global random series.
    ///
    /// Called once per render with the composition's seed, so a render is a
    /// pure function of the saved project.
    pub fn set_seed(&self, seed: u64) {
        let shared = self.inner.borrow().shared.clone();
        shared.borrow().rng.borrow_mut().reseed(seed);
    }

    /// Stores a module source without evaluating it. Used for lazy loading.
    pub fn set_module_source(&self, id: u8, source: &str) {
        let mut inner = self.inner.borrow_mut();
        inner.sources.insert(id, source.to_string());
        inner.cache.remove(&id);
        inner.modules.remove(&id);
        inner.displays.remove(&id);
        inner.display_cache.clear();
    }

    /// Loads a user macro module (`40`–`FF`) defining `run(ctx, arg1, arg2, arg3)`.
    ///
    /// The module is evaluated immediately so syntax errors surface at load.
    pub fn load_module(&self, id: u8, source: &str) -> Result<(), MacroError> {
        if !core_macros::is_user(id) {
            return Err(MacroError::NotUserMacro(id));
        }
        self.set_module_source(id, source);
        ensure_module(&self.lua, &self.inner, &self.compiler, id, false).map(|_| ())
    }

    /// Executes the project setup module (`00`), which may register commands and
    /// perform one-time side effects. Its returned value is cached for
    /// `require(0x00)`.
    pub fn run_setup(&self, source: &str) -> Result<(), MacroError> {
        self.set_module_source(core_macros::SETUP, source);
        ensure_module(
            &self.lua,
            &self.inner,
            &self.compiler,
            core_macros::SETUP,
            true,
        )
        .map(|_| ())
    }

    /// Clears every cached module value and re-evaluates all stored sources.
    ///
    /// Used by the explicit `F5` reload path in the Code screen.
    pub fn reload(&self) -> Result<(), MacroError> {
        {
            let mut inner = self.inner.borrow_mut();
            inner.cache.clear();
            inner.modules.clear();
            inner.displays.clear();
            inner.display_cache.clear();
            inner.loading.clear();
            inner.commands.borrow_mut().clear();
            inner.handlers.borrow_mut().clear();
            inner.dsp.borrow_mut().reset();
        }
        self.validate()
    }

    /// Evaluates every stored module source, surfacing the first error.
    pub fn validate(&self) -> Result<(), MacroError> {
        let ids: Vec<u8> = {
            let inner = self.inner.borrow();
            let mut ids: Vec<u8> = inner.sources.keys().copied().collect();
            ids.sort_unstable();
            ids
        };
        for id in ids {
            let allow_register = id == core_macros::SETUP;
            ensure_module(&self.lua, &self.inner, &self.compiler, id, allow_register)?;
        }
        Ok(())
    }

    /// The commands registered by the setup module.
    pub fn commands(&self) -> Vec<ProjectCommand> {
        self.inner.borrow().commands.borrow().clone()
    }

    /// The cached return value of module `id`, if it has been loaded.
    pub fn module_value(&self, id: u8) -> Option<Value> {
        self.inner.borrow().cache.get(&id).cloned()
    }

    /// Whether a module source is available for `id`.
    pub fn has_module(&self, id: u8) -> bool {
        self.inner.borrow().sources.contains_key(&id)
    }

    /// Creates a macro coroutine for a built-in, setup/bridge, or user call.
    pub fn create_macro(&self, call: MacroCall) -> Result<Box<dyn Macro>, MacroError> {
        let id = call.id;
        let setup = id == core_macros::SETUP;
        let defined_builtin = core_macros::is_defined_builtin(id);
        if !setup && !defined_builtin && !core_macros::is_user(id) {
            return Err(MacroError::UndefinedMacro(id));
        }
        let has_source = self.inner.borrow().sources.contains_key(&id);
        {
            let inner = self.inner.borrow();
            if inner.live >= inner.limits.max_live_coroutines {
                return Err(MacroError::TooManyCoroutines);
            }
            if !has_source && !setup {
                return Err(MacroError::UnknownModule(id));
            }
        }
        if has_source {
            ensure_module(&self.lua, &self.inner, &self.compiler, id, false)?;
        }
        let run = self.inner.borrow().modules.get(&id).cloned();
        let Some(run) = run else {
            if setup {
                // Module `00` did not author a `run`: use the implicit bridge.
                return Ok(Box::new(BridgeMacro::new(call)));
            }
            return Err(MacroError::UnknownModule(id));
        };
        let body: Function = self
            .lua
            .load(
                "local run = ...; return function(ctx, a1, a2, a3) return run(ctx, a1, a2, a3) end",
            )
            .call(run)?;
        let thread = self.lua.create_thread(body)?;
        if self.inner.borrow().limits.instructions_per_tick > 0 {
            let fuel = self.inner.borrow().fuel.clone();
            let triggers = HookTriggers::new().every_nth_instruction(HOOK_INTERVAL);
            thread.set_hook(triggers, move |_lua, _debug| {
                let remaining = fuel.get();
                if remaining == 0 {
                    return Err(mlua::Error::RuntimeError(
                        "macro instruction budget exceeded".to_string(),
                    ));
                }
                fuel.set(remaining - 1);
                Ok(VmState::Continue)
            });
        }
        self.inner.borrow_mut().live += 1;
        Ok(Box::new(LuaMacro {
            lua: self.lua.clone(),
            inner: self.inner.clone(),
            thread,
            arg1: call.arg1,
            arg2: call.arg2,
            arg3: call.arg3,
            started: false,
            done: false,
        }))
    }

    /// Returns the display text for `call`, invoking the module's `display`
    /// when needed and caching the result by call and exposed context.
    ///
    /// Display runs in the module's normal environment as a documented
    /// best-effort fallback: any actions it collects are discarded and the
    /// purity contract is enforced by the caller. Module `00` falls back to the
    /// implicit MIDI display when it defines no `display`.
    pub fn display(&self, call: MacroCall, ctx: DisplayCtx) -> DisplayResult {
        let key = DisplayKey {
            id: call.id,
            args: call.args(),
            track: ctx.track,
            tick: ctx.tick,
            seed: ctx.seed,
            root: ctx.settings.root,
            scale: ctx.settings.scale.mask(),
            shift: ctx.settings.shift,
        };
        if let Some(cached) = self.inner.borrow().display_cache.get(&key).cloned() {
            return cached;
        }
        let result = self.display_uncached(call, ctx);
        self.inner
            .borrow_mut()
            .display_cache
            .insert(key, result.clone());
        result
    }

    fn display_uncached(&self, call: MacroCall, ctx: DisplayCtx) -> DisplayResult {
        let id = call.id;
        let setup = id == core_macros::SETUP;
        if !setup && !core_macros::is_user(id) && !core_macros::is_defined_builtin(id) {
            return DisplayResult::Error;
        }
        let has_source = self.inner.borrow().sources.contains_key(&id);
        if has_source {
            let allow_register = setup;
            if ensure_module(&self.lua, &self.inner, &self.compiler, id, allow_register).is_err() {
                return DisplayResult::Error;
            }
        }
        let display = self.inner.borrow().displays.get(&id).cloned();
        match display {
            Some(function) => self.invoke_display(&function, call, ctx),
            None if setup => DisplayResult::Text(midi_display(call.args())),
            None => DisplayResult::NoDisplay,
        }
    }

    fn invoke_display(
        &self,
        function: &Function,
        call: MacroCall,
        ctx: DisplayCtx,
    ) -> DisplayResult {
        let shared = self.inner.borrow().shared.clone();
        {
            let mut state = shared.borrow_mut();
            state.actions.clear();
            state.settings = Some(ctx.settings);
            state.track = ctx.track;
            state.tick = ctx.tick;
        }
        let context = match context_table(&self.lua, ctx.settings, ctx.track, ctx.tick, ctx.seed) {
            Ok(context) => context,
            Err(_) => return DisplayResult::Error,
        };
        let result: mlua::Result<Value> = function.call((
            context,
            i64::from(call.arg1),
            i64::from(call.arg2),
            i64::from(call.arg3),
        ));
        shared.borrow_mut().actions.clear();
        match result {
            Ok(Value::String(text)) => match text.to_str() {
                Ok(text) => DisplayResult::Text(text.to_string()),
                Err(_) => DisplayResult::Error,
            },
            _ => DisplayResult::Error,
        }
    }
}

/// Compiles and evaluates a module source (once) and returns its cached value.
fn ensure_module(
    lua: &Lua,
    inner: &Rc<RefCell<Inner>>,
    compiler: &FennelCompiler,
    id: u8,
    allow_register: bool,
) -> Result<Value, MacroError> {
    {
        let state = inner.borrow();
        if let Some(value) = state.cache.get(&id) {
            return Ok(value.clone());
        }
        if state.loading.contains(&id) {
            return Err(MacroError::Lua(mlua::Error::RuntimeError(format!(
                "circular require of module {id:02X}"
            ))));
        }
        if !state.sources.contains_key(&id) {
            return Err(MacroError::UnknownModule(id));
        }
    }
    let source = inner
        .borrow()
        .sources
        .get(&id)
        .cloned()
        .ok_or(MacroError::UnknownModule(id))?;
    inner.borrow_mut().loading.insert(id);
    {
        let dsp = inner.borrow().dsp.clone();
        dsp.borrow_mut().begin_build();
    }

    let outcome = (|| -> Result<Value, MacroError> {
        // Compile first: a Fennel error is a load/validation error and must not
        // leave a cached module or a stale loading marker behind.
        let lua_source = compiler
            .compile(&source, id, allow_register)
            .map_err(|error| MacroError::Compile {
                id,
                message: error.message,
            })?;
        let env = make_env(lua, inner, compiler, allow_register)?;
        let value: Value = lua
            .load(&lua_source)
            .set_name(crate::fennel::source_name(id))
            .set_environment(env.clone())
            .eval()?;
        let run = match &value {
            Value::Function(function) => Some(function.clone()),
            Value::Table(table) => table.get::<Function>("run").ok(),
            Value::Nil => env.get::<Function>("run").ok(),
            _ => None,
        };
        let display = match &value {
            Value::Table(table) => table.get::<Function>("display").ok(),
            Value::Nil => env.get::<Function>("display").ok(),
            _ => None,
        };
        {
            let mut state = inner.borrow_mut();
            if let Some(run) = run {
                state.modules.insert(id, run);
            }
            if let Some(display) = display {
                state.displays.insert(id, display);
            }
            state.cache.insert(id, value.clone());
        }
        Ok(value)
    })();
    {
        let dsp = inner.borrow().dsp.clone();
        dsp.borrow_mut().end_build();
    }
    inner.borrow_mut().loading.remove(&id);
    outcome
}

/// The Fennel source of the user-facing DSP graph vocabulary.
const DSP_LIBRARY_SOURCE: &str = include_str!("dsp_library.fnl");

/// The globals the Fennel DSP library may reference.
const DSP_LIBRARY_GLOBALS: &[&str] = &["dsp", "type"];

fn dsp_error(error: crate::dsp::DspError) -> mlua::Error {
    mlua::Error::RuntimeError(error.to_string())
}

/// Compiles the Fennel DSP library over the injected `dsp` primitives.
fn build_dsp_library(
    lua: &Lua,
    inner: &Rc<RefCell<Inner>>,
    compiler: &FennelCompiler,
) -> Result<Table, MacroError> {
    let env = lua.create_table()?;
    install_dsp_primitives(lua, inner, &env)?;
    let globals = lua.globals();
    for name in SAFE_GLOBALS {
        if let Ok(value) = globals.get::<Value>(*name) {
            if !matches!(value, Value::Nil) {
                env.set(*name, value)?;
            }
        }
    }
    let source = compiler
        .compile_library(DSP_LIBRARY_SOURCE, DSP_LIBRARY_GLOBALS)
        .map_err(|error| MacroError::Compiler(error.message))?;
    let library: Table = lua
        .load(&source)
        .set_name("dsp-library.fnl")
        .set_environment(env)
        .eval()?;
    Ok(library)
}

/// Extracts a node id from a tagged node table.
fn node_id(value: &Value) -> mlua::Result<u32> {
    if let Value::Table(table) = value {
        if let Some(id) = table.get::<Option<i64>>("__node")? {
            return Ok(id as u32);
        }
    }
    Err(mlua::Error::RuntimeError(
        "expected a graph node".to_string(),
    ))
}

/// Extracts a graph id from a tagged graph table.
fn graph_id(value: &Value) -> mlua::Result<u32> {
    if let Value::Table(table) = value {
        if let Some(id) = table.get::<Option<i64>>("__graph")? {
            return Ok(id as u32);
        }
    }
    Err(mlua::Error::RuntimeError(
        "expected a graph handle".to_string(),
    ))
}

/// Wraps a node id as a tagged table.
fn node_value(lua: &Lua, id: u32) -> mlua::Result<Value> {
    let table = lua.create_table()?;
    table.set("__node", i64::from(id))?;
    Ok(Value::Table(table))
}

/// Wraps a graph id as a tagged table.
fn graph_value(lua: &Lua, id: u32) -> mlua::Result<Value> {
    let table = lua.create_table()?;
    table.set("__graph", i64::from(id))?;
    Ok(Value::Table(table))
}

/// Injects the low-level `dsp` primitives into `env`.
fn install_dsp_primitives(lua: &Lua, inner: &Rc<RefCell<Inner>>, env: &Table) -> mlua::Result<()> {
    let dsp = lua.create_table()?;
    let context = inner.borrow().dsp.clone();

    let c = context.clone();
    dsp.set(
        "const",
        lua.create_function(move |lua, value: f64| {
            let id = c.borrow_mut().constant(value).map_err(dsp_error)?;
            node_value(lua, id)
        })?,
    )?;

    let c = context.clone();
    dsp.set(
        "input",
        lua.create_function(move |lua, name: String| {
            let id = c.borrow_mut().input(&name).map_err(dsp_error)?;
            node_value(lua, id)
        })?,
    )?;

    for (name, method) in [
        (
            "seconds",
            DspContext::seconds as fn(&mut DspContext, u32) -> Result<u32, crate::dsp::DspError>,
        ),
        ("beats", DspContext::beats),
        ("ticks", DspContext::ticks),
        ("sine", DspContext::sine),
    ] {
        let c = context.clone();
        dsp.set(
            name,
            lua.create_function(move |lua, value: Value| {
                let id = method(&mut c.borrow_mut(), node_id(&value)?).map_err(dsp_error)?;
                node_value(lua, id)
            })?,
        )?;
    }

    let c = context.clone();
    dsp.set(
        "adsr",
        lua.create_function(
            move |lua, (a, d, s, sd, r): (Value, Value, Value, Value, Value)| {
                let id = c
                    .borrow_mut()
                    .adsr(
                        node_id(&a)?,
                        node_id(&d)?,
                        node_id(&s)?,
                        node_id(&sd)?,
                        node_id(&r)?,
                    )
                    .map_err(dsp_error)?;
                node_value(lua, id)
            },
        )?,
    )?;

    let c = context.clone();
    dsp.set(
        "mul",
        lua.create_function(move |lua, (left, right): (Value, Value)| {
            let id = c
                .borrow_mut()
                .mul(node_id(&left)?, node_id(&right)?)
                .map_err(dsp_error)?;
            node_value(lua, id)
        })?,
    )?;

    let c = context.clone();
    dsp.set(
        "graph",
        lua.create_function(move |lua, output: Value| {
            let id = c.borrow_mut().graph(node_id(&output)?).map_err(dsp_error)?;
            graph_value(lua, id)
        })?,
    )?;

    let c = context.clone();
    dsp.set(
        "poly",
        lua.create_function(move |lua, (graph, voices, mode): (Value, usize, String)| {
            let mode = StealingMode::parse(&mode).ok_or_else(|| {
                mlua::Error::RuntimeError(format!("unknown stealing mode {mode:?}"))
            })?;
            let id = c
                .borrow_mut()
                .poly(graph_id(&graph)?, voices, mode)
                .map_err(dsp_error)?;
            graph_value(lua, id)
        })?,
    )?;

    let c = context.clone();
    let shared = inner.borrow().shared.clone();
    dsp.set(
        "voice",
        lua.create_function(move |_, (graph, params): (Value, Table)| {
            let mut inputs = Vec::new();
            for pair in params.pairs::<Value, Value>() {
                let (key, value) = pair?;
                let name = key
                    .as_string()
                    .map(|s| s.to_string_lossy())
                    .ok_or_else(|| {
                        mlua::Error::RuntimeError("voice input keys must be strings".to_string())
                    })?;
                let number = match value {
                    Value::Integer(integer) => integer as f64,
                    Value::Number(number) => number,
                    _ => {
                        return Err(mlua::Error::RuntimeError(format!(
                            "voice input {name:?} must be a number"
                        )))
                    }
                };
                inputs.push((name, number));
            }
            let tempo = shared.borrow().tempo_micros;
            let command = c
                .borrow()
                .voice(graph_id(&graph)?, &inputs, tempo)
                .map_err(dsp_error)?;
            shared
                .borrow_mut()
                .actions
                .push(MacroAction::Voice(command));
            Ok(())
        })?,
    )?;

    env.set("dsp", dsp)?;
    Ok(())
}

fn make_env(
    lua: &Lua,
    inner: &Rc<RefCell<Inner>>,
    compiler: &FennelCompiler,
    allow_register: bool,
) -> Result<Table, MacroError> {
    let env = lua.create_table()?;
    install_api(lua, inner, compiler, &env, allow_register)?;
    Ok(env)
}

/// Binds an API value under both its Fennel name and its mangled global name.
///
/// Fennel compiles kebab-case globals such as `get-setting` to the mangled
/// identifier `__fnl_global__get_2dsetting`, so the execution environment must
/// expose the mangled spelling for generated Lua to resolve it.
fn bind<V>(env: &Table, name: &str, value: V) -> mlua::Result<()>
where
    V: mlua::IntoLua + Clone,
{
    env.set(name, value.clone())?;
    let mangled = fennel_global_name(name);
    if mangled != name {
        env.set(mangled, value)?;
    }
    Ok(())
}

fn install_api(
    lua: &Lua,
    inner: &Rc<RefCell<Inner>>,
    compiler: &FennelCompiler,
    env: &Table,
    allow_register: bool,
) -> mlua::Result<()> {
    let (shared, commands, handlers) = {
        let state = inner.borrow();
        (
            state.shared.clone(),
            state.commands.clone(),
            state.handlers.clone(),
        )
    };

    let shared_emit = shared.clone();
    env.set(
        "emit",
        lua.create_function(move |_, args: MultiValue| {
            let mut it = args.into_iter();
            let status = it.next().and_then(|v| v.as_integer()).unwrap_or(0) as u8;
            let data1 = it.next().and_then(|v| v.as_integer()).map(|v| v as u8);
            let data2 = it.next().and_then(|v| v.as_integer()).map(|v| v as u8);
            let mut state = shared_emit.borrow_mut();
            match wire_event(status, data1, data2) {
                Ok(event) => state.actions.push(MacroAction::Emit(event)),
                Err(message) => state.actions.push(MacroAction::Diagnostic(message)),
            }
            Ok(())
        })?,
    )?;

    let shared_sysex = shared.clone();
    bind(
        env,
        "emit-sysex",
        lua.create_function(move |_, data: Vec<u8>| {
            shared_sysex
                .borrow_mut()
                .actions
                .push(MacroAction::Emit(Event::SysEx(data)));
            Ok(())
        })?,
    )?;

    let shared_meta = shared.clone();
    bind(
        env,
        "emit-meta",
        lua.create_function(move |_, (kind, data): (u8, Vec<u8>)| {
            shared_meta
                .borrow_mut()
                .actions
                .push(MacroAction::Emit(Event::Meta(MetaEvent::from_parts(
                    kind, data,
                ))));
            Ok(())
        })?,
    )?;

    let shared_escape = shared.clone();
    bind(
        env,
        "emit-escape",
        lua.create_function(move |_, data: Vec<u8>| {
            shared_escape
                .borrow_mut()
                .actions
                .push(MacroAction::Emit(Event::SmfEscape(data)));
            Ok(())
        })?,
    )?;

    let shared_wire = shared.clone();
    bind(
        env,
        "emit-wire",
        lua.create_function(move |_, data: Vec<u8>| {
            shared_wire
                .borrow_mut()
                .actions
                .push(MacroAction::Emit(Event::Wire(data)));
            Ok(())
        })?,
    )?;

    let shared_trigger = shared.clone();
    env.set(
        "trigger",
        lua.create_function(move |_, id: i64| {
            shared_trigger
                .borrow_mut()
                .actions
                .push(MacroAction::Trigger(PatternId(id as u8)));
            Ok(())
        })?,
    )?;

    let shared_stop = shared.clone();
    bind(
        env,
        "stop-track",
        lua.create_function(move |_, include: Option<bool>| {
            shared_stop
                .borrow_mut()
                .actions
                .push(MacroAction::StopTrack {
                    include_current: include.unwrap_or(true),
                });
            Ok(())
        })?,
    )?;

    let shared_get = shared.clone();
    bind(
        env,
        "get-setting",
        lua.create_function(move |_, name: String| {
            let settings = shared_get.borrow().settings;
            Ok(settings
                .map(|s| read_setting(s, &name))
                .unwrap_or(Value::Nil))
        })?,
    )?;

    let shared_set = shared.clone();
    bind(
        env,
        "set-setting",
        lua.create_function(move |_, (name, value): (String, Value)| {
            let Some(change) = setting_change(&name, &value) else {
                return Ok(false);
            };
            let mut state = shared_set.borrow_mut();
            // Reflect the change immediately so later reads in the same resume
            // observe it; the engine applies it authoritatively.
            if let Some(settings) = state.settings.as_mut() {
                apply_change(settings, &change);
            }
            state.actions.push(MacroAction::SetSetting { change });
            Ok(true)
        })?,
    )?;

    let wait: Function = lua
        .load("return function(n) return coroutine.yield(n) end")
        .eval()?;
    env.set("wait", wait)?;

    let require_inner = inner.clone();
    let require_compiler = compiler.clone();
    env.set(
        "require",
        lua.create_function(move |lua, id: i64| {
            if !(0..=255).contains(&id) {
                return Err(mlua::Error::RuntimeError(
                    "require id must be in 0x00..=0xFF".to_string(),
                ));
            }
            ensure_module(lua, &require_inner, &require_compiler, id as u8, false)
                .map_err(|error| mlua::Error::RuntimeError(error.to_string()))
        })?,
    )?;

    // The RNG lives in the shared state so every module draws from the same
    // composition-seeded series.
    let global_rng = shared.borrow().rng.clone();
    rng::install(lua, env, global_rng)?;

    let globals = lua.globals();
    for name in SAFE_GLOBALS {
        // `math` is installed by `rng::install` with its random entries
        // replaced, so the stock table must not be copied over it.
        if *name == "math" {
            continue;
        }
        if let Ok(value) = globals.get::<Value>(*name) {
            if !matches!(value, Value::Nil) {
                env.set(*name, value)?;
            }
        }
    }

    if allow_register {
        let commands = commands.clone();
        let handlers = handlers.clone();
        bind(
            env,
            "register-command",
            lua.create_function(move |_, args: MultiValue| {
                let mut it = args.into_iter();
                let name = it.next().and_then(|v| v.as_string_lossy()).ok_or_else(|| {
                    mlua::Error::RuntimeError("register_command requires a name".to_string())
                })?;
                let description = it.next().and_then(|v| v.as_string_lossy());
                if let Some(Value::Function(handler)) = it.next() {
                    handlers.borrow_mut().insert(name.clone(), handler);
                }
                commands
                    .borrow_mut()
                    .push(ProjectCommand { name, description });
                Ok(())
            })?,
        )?;
    }

    // The Fennel DSP vocabulary is shared across modules: its functions close
    // over the shared `dsp` primitives, so one compiled copy serves every env.
    if let Some(library) = inner.borrow().dsp_library.clone() {
        for pair in library.pairs::<Value, Value>() {
            let (key, value) = pair?;
            if let Some(name) = key.as_string() {
                // Bind both the Fennel name and its mangled Lua spelling.
                bind(env, &name.to_string_lossy(), value)?;
            }
        }
    }

    Ok(())
}

/// A macro coroutine backed by a Lua `Thread`.
pub struct LuaMacro {
    lua: Lua,
    inner: Rc<RefCell<Inner>>,
    thread: Thread,
    arg1: u8,
    arg2: u8,
    arg3: u8,
    started: bool,
    done: bool,
}

impl Macro for LuaMacro {
    fn resume(&mut self, ctx: &mut MacroCtx) -> Option<Ticks> {
        if self.done {
            return None;
        }
        let outcome = self.resume_inner(ctx);
        self.started = true;
        match outcome {
            Ok((ResumeOutcome::Wait(ticks), actions)) => {
                for action in actions {
                    ctx.push(action);
                }
                Some(ticks)
            }
            Ok((ResumeOutcome::Finished, actions)) => {
                self.done = true;
                for action in actions {
                    ctx.push(action);
                }
                None
            }
            Err(error) => {
                self.done = true;
                ctx.push(MacroAction::Diagnostic(error.to_string()));
                None
            }
        }
    }
}

impl LuaMacro {
    fn resume_inner(
        &mut self,
        ctx: &mut MacroCtx,
    ) -> Result<(ResumeOutcome, Vec<MacroAction>), MacroError> {
        let shared = {
            let state = self.inner.borrow();
            state.shared.clone()
        };
        {
            let mut state = shared.borrow_mut();
            state.actions.clear();
            state.settings = Some(ctx.settings());
            state.track = ctx.track;
            state.tick = ctx.tick;
            state.tempo_micros = ctx.tempo_micros();
        }
        let steps = {
            let inner = self.inner.borrow();
            let fuel = inner.fuel.clone();
            let steps = (inner.limits.instructions_per_tick / HOOK_INTERVAL).max(1) as u64;
            fuel.set(steps);
            steps
        };
        let _ = steps;

        let result = if self.started {
            self.thread.resume::<MultiValue>(())
        } else {
            let context =
                context_table(&self.lua, ctx.settings(), ctx.track, ctx.tick, ctx.seed())?;
            self.thread.resume::<MultiValue>((
                context,
                i64::from(self.arg1),
                i64::from(self.arg2),
                i64::from(self.arg3),
            ))
        };
        let actions = std::mem::take(&mut shared.borrow_mut().actions);
        let finish = |inner: &Rc<RefCell<Inner>>| {
            let live = inner.borrow().live.saturating_sub(1);
            inner.borrow_mut().live = live;
        };
        match result {
            Ok(values) => {
                if self.thread.status() == ThreadStatus::Finished {
                    finish(&self.inner);
                    Ok((ResumeOutcome::Finished, actions))
                } else {
                    Ok((
                        ResumeOutcome::Wait(yield_ticks(&values, ctx.tpb())),
                        actions,
                    ))
                }
            }
            Err(mlua::Error::CoroutineUnresumable) => {
                finish(&self.inner);
                Ok((ResumeOutcome::Finished, actions))
            }
            Err(error) => {
                finish(&self.inner);
                Err(MacroError::Lua(error))
            }
        }
    }
}

/// A [`MacroFactory`] that creates Lua macro coroutines.
pub struct RuntimeMacroFactory {
    runtime: MacroRuntime,
}

impl RuntimeMacroFactory {
    /// Creates a factory backed by `runtime`.
    pub fn new(runtime: MacroRuntime) -> Self {
        RuntimeMacroFactory { runtime }
    }
}

impl MacroFactory for RuntimeMacroFactory {
    fn set_seed(&mut self, seed: u64) {
        self.runtime.set_seed(seed);
    }

    fn create(&mut self, call: MacroCall) -> Option<Box<dyn Macro>> {
        self.runtime.create_macro(call).ok()
    }
}

fn context_table(
    lua: &Lua,
    settings: Settings,
    track: usize,
    tick: Ticks,
    seed: u64,
) -> mlua::Result<Table> {
    let context = lua.create_table()?;
    context.set("track", track as i64)?;
    context.set("tick", tick as i64)?;
    context.set("seed", seed as i64)?;
    let s = lua.create_table()?;
    s.set("root", i64::from(settings.root))?;
    s.set("scale", i64::from(settings.scale.mask()))?;
    s.set("shift", i64::from(settings.shift))?;
    context.set("settings", s)?;
    Ok(context)
}

/// Converts a `wait` argument from beats into ticks.
///
/// `wait(n)` counts *beats*, not ticks, so a macro's timing is independent of
/// the file's TPB: the same source behaves identically in a TPB=24 project and
/// a TPB=960 one. Fractional beats are allowed, so `wait(0.25)` is a sixteenth
/// note in 4/4. The result is clamped to at least one tick, because a zero wait
/// would resume the coroutine forever within the same tick.
fn yield_ticks(values: &MultiValue, tpb: u32) -> Ticks {
    let beats = values
        .front()
        .and_then(|value| match value {
            Value::Integer(beats) => Some(*beats as f64),
            Value::Number(beats) => Some(*beats),
            _ => None,
        })
        .unwrap_or(1.0);
    let ticks = (beats * f64::from(tpb)).round();
    if ticks >= 1.0 {
        ticks as Ticks
    } else {
        1
    }
}

/// The complete wire length of `status`, if the byte starts a known form.
fn wire_len(status: u8) -> Option<usize> {
    match status {
        0x80..=0xEF => Some(1 + ChannelKind::from_status_nibble(status >> 4)?.data_len()),
        0xF0 => Some(3), // `F0 payload F7`
        0xF1 => Some(2),
        0xF2 => Some(3),
        0xF3 => Some(2),
        0xF6 | 0xF7 | 0xF8 | 0xFA | 0xFB | 0xFC | 0xFE | 0xFF => Some(1),
        _ => None,
    }
}

/// Builds a runtime event from a raw status and up to three argument bytes.
///
/// The status and framing determine how many argument bytes are meaningful;
/// padding is ignored and malformed forms are rejected with a diagnostic.
fn wire_event(status: u8, data1: Option<u8>, data2: Option<u8>) -> Result<Event, String> {
    let len = wire_len(status).ok_or_else(|| format!("invalid MIDI status {status:#04X}"))?;
    let mut bytes = vec![status];
    if len >= 2 {
        bytes.push(data1.ok_or_else(|| "missing MIDI data byte".to_string())?);
    }
    if len >= 3 {
        bytes.push(data2.ok_or_else(|| "missing MIDI data byte".to_string())?);
    }
    if status == 0xF0 {
        if bytes[2] != 0xF7 {
            return Err("sysex must be framed by F0 and F7".to_string());
        }
        if bytes[1] >= 0x80 {
            return Err("sysex data byte out of range".to_string());
        }
        return Ok(Event::SysEx(vec![bytes[1]]));
    }
    if bytes[1..].iter().any(|byte| *byte >= 0x80) {
        return Err(format!(
            "MIDI data byte out of range for status {status:#04X}"
        ));
    }
    if status <= 0xEF {
        let message = ChannelMessage::decode(status, &bytes[1..]).map_err(|e| e.to_string())?;
        Ok(Event::Channel(message))
    } else {
        Ok(Event::Wire(bytes))
    }
}

/// The implicit module-`00` display: uppercase MIDI bytes, `·` for unused ones.
fn midi_display(args: [u8; 3]) -> String {
    let len = wire_len(args[0]).unwrap_or(3);
    let mut out = String::with_capacity(6);
    for (index, byte) in args.iter().enumerate() {
        if index < len {
            out.push_str(&format!("{byte:02X}"));
        } else {
            out.push_str("··");
        }
    }
    out
}

/// The implicit module-`00` run: emit its three bytes as one MIDI event.
struct BridgeMacro {
    call: MacroCall,
    emitted: bool,
}

impl BridgeMacro {
    fn new(call: MacroCall) -> Self {
        BridgeMacro {
            call,
            emitted: false,
        }
    }
}

impl Macro for BridgeMacro {
    fn resume(&mut self, ctx: &mut MacroCtx) -> Option<Ticks> {
        if !self.emitted {
            self.emitted = true;
            match wire_event(self.call.arg1, Some(self.call.arg2), Some(self.call.arg3)) {
                Ok(event) => ctx.emit(event),
                Err(message) => ctx.push(MacroAction::Diagnostic(message)),
            }
        }
        None
    }
}

fn read_setting(settings: Settings, name: &str) -> Value {
    match name {
        "root" => Value::Integer(i64::from(settings.root)),
        "scale" => Value::Integer(i64::from(settings.scale.mask())),
        "shift" => Value::Integer(i64::from(settings.shift)),
        _ => Value::Nil,
    }
}

fn setting_change(name: &str, value: &Value) -> Option<SettingChange> {
    Some(match name {
        "root" => SettingChange::Root(value.as_integer()? as u8),
        "scale" => SettingChange::Scale(value.as_integer()? as u16),
        "shift" => SettingChange::Shift(value.as_integer()? as u8),
        _ => return None,
    })
}

/// Applies a [`SettingChange`] to a settings value.
pub fn apply_change(settings: &mut Settings, change: &SettingChange) {
    match change {
        SettingChange::Root(value) => settings.root = *value,
        SettingChange::Scale(mask) => settings.scale = Scale::from_mask(*mask),
        SettingChange::Shift(value) => settings.shift = *value,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::scheduler::Engine;
    use mtrak_core::composition::Composition;

    fn pattern_with_macro(id: u8, arg1: u8, arg2: u8) -> Composition {
        pattern_with_call(MacroCall::new(id, arg1, arg2, 0))
    }

    fn run(composition: Composition, runtime: &MacroRuntime) -> Engine {
        let mut engine = Engine::new(composition);
        engine.set_macro_factory(Box::new(RuntimeMacroFactory::new(runtime.clone())));
        engine.start(PatternId(0));
        engine.run();
        engine
    }

    fn notes(engine: &Engine) -> Vec<(Ticks, u8, u8)> {
        engine
            .output()
            .iter()
            .filter_map(|te| match &te.event {
                Event::Channel(m) if m.kind == ChannelKind::NoteOn => {
                    Some((te.tick, m.channel.unwrap_or(0), m.data1.unwrap_or(0)))
                }
                _ => None,
            })
            .collect()
    }

    fn midi_hz(note: u8) -> f64 {
        440.0 * 2f64.powf((f64::from(note) - 69.0) / 12.0)
    }

    #[test]
    fn builtin_sine_macro_starts_a_voice() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        let engine = run(pattern_with_macro(0x03, 60, 100), &runtime);
        let voices = engine.voices();
        assert_eq!(voices.len(), 1, "diagnostics: {:?}", engine.diagnostics());
        let command = &voices[0].command;
        assert!((command.get(0).unwrap() - midi_hz(60)).abs() < 1e-6);
        assert!((command.get(1).unwrap() - 100.0 / 127.0).abs() < 1e-9);
        // The internal voice is separate from external MIDI output.
        assert!(engine.output().is_empty());
    }

    #[test]
    fn builtin_sine_macro_rejects_out_of_range_arguments() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        let engine = run(pattern_with_macro(0x03, 200, 100), &runtime);
        assert!(engine.voices().is_empty());
        assert!(
            engine
                .diagnostics()
                .iter()
                .any(|d| d.contains("MIDI range")),
            "{:?}",
            engine.diagnostics()
        );
    }

    #[test]
    fn graph_construction_from_run_is_rejected() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(0x50, "(fn run [ctx a b c] (graph (sine (input :freq))))")
            .unwrap();
        let engine = run(pattern_with_macro(0x50, 0, 0), &runtime);
        assert!(
            engine
                .diagnostics()
                .iter()
                .any(|d| d.contains("only allowed while a module is loaded")),
            "{:?}",
            engine.diagnostics()
        );
        assert!(engine.voices().is_empty());
    }

    #[test]
    fn user_module_builds_a_graph_and_starts_a_voice() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x51,
                r#"
                (local voice-graph (graph (mul (sine (input :freq)) (input :amp))))
                (local poly-voice (poly 4 :oldest voice-graph))
                (fn run [ctx a b c] (voice poly-voice {:freq 440 :amp 0.5}))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x51, 0, 0), &runtime);
        let voices = engine.voices();
        assert_eq!(voices.len(), 1, "diagnostics: {:?}", engine.diagnostics());
        assert_eq!(voices[0].command.get(0), Some(440.0));
        assert_eq!(voices[0].command.get(1), Some(0.5));
    }

    #[test]
    fn a_macro_plays_a_tune_inside_run_with_waits() {
        // One call, one poly pool: `run` itself sequences the notes with `wait`,
        // resuming the coroutine once per beat (TPB 24).
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x54,
                r#"
                (local g (graph (mul (sine (input :freq)) (input :amp))))
                (local pool (poly 4 :oldest g))
                (local tune [60 64 67])
                (fn run [ctx a b c]
                  (each [_ n (ipairs tune)]
                    (voice pool {:freq (midi->hz n) :amp 0.5})
                    (wait 1)))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x54, 0, 0), &runtime);
        let voices = engine.voices();
        assert_eq!(voices.len(), 3, "diagnostics: {:?}", engine.diagnostics());
        // One beat apart, in tune order, all from the one call at row 0.
        assert_eq!(
            voices.iter().map(|voice| voice.tick).collect::<Vec<_>>(),
            vec![0, 24, 48]
        );
        let freqs: Vec<f64> = voices
            .iter()
            .map(|voice| voice.command.get(0).unwrap())
            .collect();
        for (frequency, note) in freqs.iter().zip([60u8, 64, 67]) {
            assert!((frequency - midi_hz(note)).abs() < 1e-6, "{freqs:?}");
        }
        assert!(
            engine.diagnostics().is_empty(),
            "{:?}",
            engine.diagnostics()
        );
    }

    #[test]
    fn bare_graph_is_triggerable_as_a_monophonic_pool() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x53,
                r#"
                (local mono (graph (mul (sine (input :freq)) (input :amp))))
                (fn run [ctx a b c] (voice mono {:freq 440 :amp 0.5}))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x53, 0, 0), &runtime);
        let voices = engine.voices();
        assert_eq!(voices.len(), 1, "diagnostics: {:?}", engine.diagnostics());
        assert_eq!(voices[0].command.get(0), Some(440.0));
        assert_eq!(voices[0].command.get(1), Some(0.5));
    }

    #[test]
    fn voice_rejects_an_unknown_input() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x52,
                r#"
                (local voice-graph (graph (sine (input :freq))))
                (local poly-voice (poly 2 :reject voice-graph))
                (fn run [ctx a b c] (voice poly-voice {:nope 1}))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x52, 0, 0), &runtime);
        assert!(engine.voices().is_empty());
        assert!(
            engine
                .diagnostics()
                .iter()
                .any(|d| d.contains("not declared")),
            "{:?}",
            engine.diagnostics()
        );
    }

    #[test]
    fn sandbox_rejects_and_hides_dangerous_globals() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        // A forbidden global is rejected during compilation, not at runtime.
        let error = runtime
            .load_module(0x40, r#"(fn run [ctx arg1 arg2 arg3] (os.execute "ls"))"#)
            .unwrap_err()
            .to_string();
        assert!(error.contains("unknown identifier: os"), "{error}");

        // And it is not visible in the execution environment either.
        runtime
            .load_module(
                0x40,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (var leaked 0)
                  (each [_ n (ipairs ["os" "io" "debug" "package" "load"
                                      "loadfile" "dofile" "collectgarbage" "_G"])]
                    (when (. _ENV n) (set leaked (+ leaked 1))))
                  (emit 0x90 leaked 1))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x40, 60, 0), &runtime);
        assert_eq!(
            notes(&engine),
            vec![(0, 0, 0)],
            "no forbidden global may be visible"
        );
    }

    #[test]
    fn compile_errors_report_the_fennel_source_and_cache_nothing() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        let error = runtime
            .load_module(0x40, "(fn run [arg1]\n  (emit 0x90 arg1")
            .unwrap_err()
            .to_string();
        assert!(error.contains("module 40.fnl"), "{error}");
        assert!(error.contains("Parse error"), "{error}");
        // A failed compilation must not leave a cached value behind.
        assert!(runtime.module_value(0x40).is_none());

        // The same module id can be loaded successfully afterwards.
        runtime
            .load_module(0x40, "(fn run [ctx arg1 arg2 arg3] (emit 0x90 arg1 100))")
            .unwrap();
        let engine = run(pattern_with_macro(0x40, 60, 0), &runtime);
        assert_eq!(notes(&engine), vec![(0, 0, 60)]);
    }

    #[test]
    fn macros_emit_and_wait_in_beats() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x41,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (emit 0x90 arg1 100)
                  (wait 4)
                  (emit 0x91 arg2 100))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x41, 60, 62), &runtime);
        // TPB is 24, so wait(4) is four beats, i.e. 96 ticks.
        assert_eq!(notes(&engine), vec![(0, 0, 60), (96, 1, 62)]);
        assert!(engine.diagnostics().is_empty());
    }

    #[test]
    fn wait_is_independent_of_tpb() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x44,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (emit 0x90 arg1 100)
                  (wait 1)
                  (emit 0x91 arg2 100))
                "#,
            )
            .unwrap();
        let mut positions = Vec::new();
        for tpb in [24u32, 96] {
            let mut composition = pattern_with_macro(0x44, 60, 62);
            composition.raise_tpb(tpb).unwrap();
            let engine = run(composition, &runtime);
            positions.push(
                notes(&engine)
                    .into_iter()
                    .map(|(tick, _, _)| tick)
                    .collect::<Vec<_>>(),
            );
        }
        // One beat apart in both projects, so the tick gap scales with TPB
        // instead of the wait shrinking as the resolution grows.
        assert_eq!(positions[0], vec![0, 24]);
        assert_eq!(positions[1], vec![0, 96]);
    }

    #[test]
    fn stop_track_false_keeps_the_macro_caller_alive() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x42,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (stop-track false)
                  (wait 2)
                  (emit 0x90 99 1))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x42, 0, 0), &runtime);
        // wait(2) is two beats, i.e. 48 ticks at TPB 24.
        assert_eq!(notes(&engine), vec![(48, 0, 99)]);
    }

    #[test]
    fn stop_track_true_stops_the_macro_caller() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x43,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (stop-track true)
                  (wait 2)
                  (emit 0x90 99 1))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x43, 0, 0), &runtime);
        assert!(notes(&engine).is_empty());
        assert!(!engine.overflowed());
    }

    #[test]
    fn math_random_is_deterministic_per_seed() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x7A,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (for [_ 1 8]
                    (emit 0x90 (math.random 0 127) 100)))
                "#,
            )
            .unwrap();
        let mut first = pattern_with_macro(0x7A, 0, 0);
        first.set_seed(7);
        let mut second = pattern_with_macro(0x7A, 0, 0);
        second.set_seed(7);
        let a = run(first, &runtime);
        let b = run(second, &runtime);
        assert_eq!(notes(&a).len(), 8);
        assert_eq!(notes(&a), notes(&b), "same seed must reproduce the series");
        assert!(a.diagnostics().is_empty());
    }

    #[test]
    fn different_seeds_change_the_output() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x7B,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (for [_ 1 8]
                    (emit 0x90 (math.random 0 127) 100)))
                "#,
            )
            .unwrap();
        let mut first = pattern_with_macro(0x7B, 0, 0);
        first.set_seed(1);
        let mut second = pattern_with_macro(0x7B, 0, 0);
        second.set_seed(2);
        let a = run(first, &runtime);
        let b = run(second, &runtime);
        assert_ne!(notes(&a), notes(&b), "different seeds must diverge");
    }

    #[test]
    fn random_generator_is_independent_of_the_global_series() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x7C,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (let [rng (random-generator 99)]
                    (for [_ 1 4]
                      (emit 0x90 (rng:next 0 127) 100))
                    (emit 0x91 (rng 0 127) 100)))
                "#,
            )
            .unwrap();
        // The composition seed changes the global series but must not touch an
        // explicitly constructed generator.
        let mut first = pattern_with_macro(0x7C, 0, 0);
        first.set_seed(1);
        let mut second = pattern_with_macro(0x7C, 0, 0);
        second.set_seed(2);
        let a = run(first, &runtime);
        let b = run(second, &runtime);
        assert_eq!(notes(&a).len(), 5);
        assert_eq!(
            notes(&a),
            notes(&b),
            "random-generator ignores the global seed"
        );
        assert!(a.diagnostics().is_empty());
    }

    #[test]
    fn random_generator_reproduces_across_renders() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x7D,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (let [rng (random-generator 1234)]
                    (for [_ 1 4]
                      (emit 0x90 (rng.next 0 127) 100))))
                "#,
            )
            .unwrap();
        let a = run(pattern_with_macro(0x7D, 0, 0), &runtime);
        let b = run(pattern_with_macro(0x7D, 0, 0), &runtime);
        assert_eq!(notes(&a), notes(&b));
    }

    #[test]
    fn math_random_follows_lua_conventions() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x7E,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (when (not= (math.type (math.random)) :float)
                    (error "no-argument random should return a float"))
                  (when (not= (math.type (math.random 0)) :integer)
                    (error "zero-argument random should return an integer"))
                  (emit 0x90 (math.random 5 5) 100)
                  (emit 0x91 (math.random 1) 100)
                  (emit 0x92 (math.random 0 0) 100))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x7E, 0, 0), &runtime);
        assert!(
            engine.diagnostics().is_empty(),
            "{:?}",
            engine.diagnostics()
        );
        let keys: Vec<u8> = notes(&engine).into_iter().map(|(_, _, key)| key).collect();
        assert_eq!(keys, vec![5, 1, 0]);
    }

    #[test]
    fn math_randomseed_is_refused() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x7F,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (math.randomseed 1))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x7F, 0, 0), &runtime);
        assert!(
            engine
                .diagnostics()
                .iter()
                .any(|d| d.contains("math.randomseed")),
            "{:?}",
            engine.diagnostics()
        );
    }

    #[test]
    fn setup_module_registers_commands() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .run_setup(r#"(register-command :hello "says hi")"#)
            .unwrap();
        let commands = runtime.commands();
        assert_eq!(commands.len(), 1);
        assert_eq!(commands[0].name, "hello");
        assert_eq!(commands[0].description.as_deref(), Some("says hi"));
    }

    #[test]
    fn macro_errors_are_isolated_and_reported() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(0x44, r#"(fn run [ctx arg1 arg2 arg3] (error "boom"))"#)
            .unwrap();
        let engine = run(pattern_with_macro(0x44, 0, 0), &runtime);
        assert!(engine.diagnostics().iter().any(|d| d.contains("boom")));
        assert!(!engine.overflowed());
    }

    #[test]
    fn runaway_macro_hits_the_instruction_budget() {
        let limits = MacroLimits {
            instructions_per_tick: 20_000,
            ..MacroLimits::default()
        };
        let runtime = MacroRuntime::new(limits).unwrap();
        runtime
            .load_module(0x45, r#"(fn run [ctx arg1 arg2 arg3] (while true nil))"#)
            .unwrap();
        let engine = run(pattern_with_macro(0x45, 0, 0), &runtime);
        assert!(engine
            .diagnostics()
            .iter()
            .any(|d| d.contains("instruction budget")));
        assert!(!engine.overflowed());
    }

    #[test]
    fn macros_can_read_and_write_settings() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x46,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (let [root (get-setting :root)]
                    (set-setting :root (+ root 2))
                    (emit 0x90 (get-setting :root) 1)))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x46, 0, 0), &runtime);
        assert_eq!(notes(&engine), vec![(0, 0, 62)]);
    }

    #[test]
    fn scale_aware_is_no_longer_a_setting() {
        let settings = Settings::new();
        assert!(matches!(read_setting(settings, "scale_aware"), Value::Nil));
        assert!(setting_change("scale_aware", &Value::Boolean(true)).is_none());
    }

    #[test]
    fn registering_commands_needs_setup() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        // A macro module may not reference the setup-only name at all.
        let error = runtime
            .load_module(0x47, "(fn run [ctx arg1 arg2 arg3] (register-command :x))")
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("unknown identifier: register-command"),
            "{error}"
        );
    }

    #[test]
    fn builtin_trigger_and_tempo_modules_work() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        // Build a parent with a built-in trigger to a child pattern.
        let mut composition = Composition::new();
        let child = composition.create_pattern(4).unwrap();
        {
            let p = composition.pattern_mut(child).unwrap();
            p.resize_rows(1).unwrap();
            p.set_value(0, 0, Some(MacroCall::new(0x00, 0x90, 72, 100)));
        }
        {
            let p = composition.pattern_mut(PatternId(0)).unwrap();
            p.resize_rows(2).unwrap();
            p.set_value(0, 0, Some(MacroCall::new(1, child.value(), 0, 0)));
            p.set_value(1, 0, Some(MacroCall::new(2, 240, 0, 0)));
        }
        let engine = run(composition, &runtime);
        assert!(notes(&engine).iter().any(|(_, _, key)| *key == 72));
        assert!(engine
            .output()
            .iter()
            .any(|te| matches!(&te.event, Event::Meta(MetaEvent::Tempo(m)) if *m == 250_000)));
    }

    #[test]
    fn require_loads_and_caches_modules_and_detects_cycles() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime.set_module_source(0x50, "{:value 7}");
        runtime
            .load_module(
                0x51,
                r#"
                (local util (require 0x50))
                (fn run [ctx arg1 arg2 arg3] (emit 0x90 util.value 1))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x51, 0, 0), &runtime);
        assert_eq!(notes(&engine), vec![(0, 0, 7)]);

        // Circular dependency is a deterministic diagnostic.
        let cyclic = MacroRuntime::new(MacroLimits::default()).unwrap();
        cyclic.set_module_source(0x52, "(require 0x53)");
        cyclic.set_module_source(0x53, "(require 0x52)");
        let error = cyclic.validate().unwrap_err().to_string();
        assert!(error.contains("circular"), "{error}");
    }

    #[test]
    fn require_reports_unavailable_ids() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime.load_module(0x54, "(require 0x7E)").unwrap_err();
        // The error is raised during module evaluation, so load_module errors.
        assert!(!runtime.has_module(0x7E));
    }

    #[test]
    fn module_zero_setup_side_effects_run_once() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .run_setup(
                r#"
                (register-command :hello)
                {:greeting "hi"}
                "#,
            )
            .unwrap();
        assert_eq!(runtime.commands().len(), 1);
        let value = runtime.module_value(0).expect("cached");
        assert!(matches!(value, Value::Table(_)));
    }

    #[test]
    fn kebab_case_api_names_resolve_through_mangling() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x48,
                r#"(fn run [ctx arg1 arg2 arg3] (emit-sysex [0xF0 0x7D 0xF7]))"#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x48, 0, 0), &runtime);
        assert!(engine.output().iter().any(|te| matches!(
            &te.event,
            Event::SysEx(data) if data == &vec![0xF0, 0x7D, 0xF7]
        )));
    }

    #[test]
    fn default_module_template_compiles_and_loads() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime.run_setup(core_macros::MODULE_TEMPLATE).unwrap();
        let value = runtime.module_value(0).expect("the template must cache");
        assert!(matches!(value, Value::Table(_)));
    }

    #[test]
    fn require_returns_any_cached_value() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime.set_module_source(0x55, "42");
        runtime
            .load_module(
                0x56,
                r#"
                (local n (require 0x55))
                (fn run [ctx arg1 arg2 arg3] (emit 0x90 n 1))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_macro(0x56, 0, 0), &runtime);
        assert_eq!(notes(&engine), vec![(0, 0, 42)]);
    }

    fn dctx(track: usize, tick: Ticks, settings: Settings) -> DisplayCtx {
        DisplayCtx {
            track,
            tick,
            seed: 0,
            settings,
        }
    }

    fn pattern_with_call(call: MacroCall) -> Composition {
        let mut composition = Composition::new();
        let p = composition.pattern_mut(PatternId(0)).unwrap();
        p.resize_rows(8).unwrap();
        p.resize_tracks(2).unwrap();
        p.set_value(0, 0, Some(call));
        composition
    }

    #[test]
    fn module_zero_default_run_is_the_midi_bridge() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        // No authored module `00`: the bridge emits the three bytes directly.
        let engine = run(
            pattern_with_call(MacroCall::new(0x00, 0x90, 60, 100)),
            &runtime,
        );
        assert_eq!(notes(&engine), vec![(0, 0, 60)]);
        assert!(
            engine.diagnostics().is_empty(),
            "{:?}",
            engine.diagnostics()
        );
    }

    #[test]
    fn module_zero_authored_run_overrides_the_bridge() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .run_setup(
                r#"
                (local M {})
                (fn M.run [ctx arg1 arg2 arg3] (emit 0x91 arg2 arg3))
                M
                "#,
            )
            .unwrap();
        let engine = run(
            pattern_with_call(MacroCall::new(0x00, 0x90, 62, 80)),
            &runtime,
        );
        // The override shifts to channel 1 instead of the default channel 0.
        assert_eq!(notes(&engine), vec![(0, 1, 62)]);
    }

    #[test]
    fn emit_is_a_direct_effect_without_recursion() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x40,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (emit 0x90 60 100)
                  (emit 0x90 61 100))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_call(MacroCall::new(0x40, 0, 0, 0)), &runtime);
        assert_eq!(notes(&engine), vec![(0, 0, 60), (0, 0, 61)]);
    }

    #[test]
    fn default_display_renders_midi_bytes_and_dots() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        let settings = Settings::new();
        let show = |call| runtime.display(call, dctx(0, 0, settings));
        assert_eq!(
            show(MacroCall::new(0x00, 0x90, 0x3C, 0x64)),
            DisplayResult::Text("903C64".to_string())
        );
        assert_eq!(
            show(MacroCall::new(0x00, 0xC0, 0x05, 0x00)),
            DisplayResult::Text("C005··".to_string())
        );
        assert_eq!(
            show(MacroCall::new(0x00, 0xF8, 0x00, 0x00)),
            DisplayResult::Text("F8····".to_string())
        );
    }

    #[test]
    fn custom_display_overrides_and_is_cached() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .run_setup(
                r#"
                (local M {})
                (var n 0)
                (fn M.display [ctx arg1 arg2 arg3]
                  (set n (+ n 1))
                  (string.format "%06d" n))
                M
                "#,
            )
            .unwrap();
        let settings = Settings::new();
        let call = MacroCall::new(0x00, 0x90, 0x3C, 0x64);
        assert_eq!(
            runtime.display(call, dctx(0, 0, settings)),
            DisplayResult::Text("000001".to_string())
        );
        // The second lookup is served from the cache, so `n` stays at one.
        assert_eq!(
            runtime.display(call, dctx(0, 0, settings)),
            DisplayResult::Text("000001".to_string())
        );
        // A different context is a different key.
        assert_eq!(
            runtime.display(call, dctx(1, 0, settings)),
            DisplayResult::Text("000002".to_string())
        );
    }

    #[test]
    fn missing_and_broken_displays_are_reported() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(0x40, "(fn run [ctx arg1 arg2 arg3] nil)")
            .unwrap();
        let settings = Settings::new();
        assert_eq!(
            runtime.display(MacroCall::new(0x40, 1, 2, 3), dctx(0, 0, settings)),
            DisplayResult::NoDisplay
        );
        runtime
            .load_module(
                0x41,
                r#"
                (local M {})
                (fn M.run [ctx arg1 arg2 arg3] nil)
                (fn M.display [ctx arg1 arg2 arg3] (error "bad"))
                M
                "#,
            )
            .unwrap();
        assert_eq!(
            runtime.display(MacroCall::new(0x41, 1, 2, 3), dctx(0, 0, settings)),
            DisplayResult::Error
        );
        runtime
            .load_module(
                0x42,
                r#"
                (local M {})
                (fn M.run [ctx arg1 arg2 arg3] nil)
                (fn M.display [ctx arg1 arg2 arg3] 42)
                M
                "#,
            )
            .unwrap();
        assert_eq!(
            runtime.display(MacroCall::new(0x42, 1, 2, 3), dctx(0, 0, settings)),
            DisplayResult::Error
        );
    }

    #[test]
    fn display_cache_is_invalidated_when_a_module_changes() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        let settings = Settings::new();
        runtime
            .load_module(
                0x43,
                r#"
                (local M {})
                (fn M.run [ctx arg1 arg2 arg3] nil)
                (fn M.display [ctx arg1 arg2 arg3] "AAAAAA")
                M
                "#,
            )
            .unwrap();
        let call = MacroCall::new(0x43, 1, 2, 3);
        assert_eq!(
            runtime.display(call, dctx(0, 0, settings)),
            DisplayResult::Text("AAAAAA".to_string())
        );
        runtime
            .load_module(
                0x43,
                r#"
                (local M {})
                (fn M.run [ctx arg1 arg2 arg3] nil)
                (fn M.display [ctx arg1 arg2 arg3] "BBBBBB")
                M
                "#,
            )
            .unwrap();
        assert_eq!(
            runtime.display(call, dctx(0, 0, settings)),
            DisplayResult::Text("BBBBBB".to_string())
        );
    }

    #[test]
    fn emit_handles_short_system_messages_and_rejects_malformed_ones() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        runtime
            .load_module(
                0x40,
                r#"
                (fn run [ctx arg1 arg2 arg3]
                  (emit 0xF8 0 0)
                  (emit 0xF2 0x01 0x02)
                  (emit 0xF0 0x7D 0xF7))
                "#,
            )
            .unwrap();
        let engine = run(pattern_with_call(MacroCall::new(0x40, 0, 0, 0)), &runtime);
        assert!(
            engine.diagnostics().is_empty(),
            "{:?}",
            engine.diagnostics()
        );
        assert!(engine
            .output()
            .iter()
            .any(|te| matches!(&te.event, Event::Wire(bytes) if bytes == &vec![0xF8])));
        assert!(engine
            .output()
            .iter()
            .any(|te| matches!(&te.event, Event::Wire(bytes) if bytes == &vec![0xF2, 1, 2])));
        assert!(engine
            .output()
            .iter()
            .any(|te| matches!(&te.event, Event::SysEx(data) if data == &vec![0x7D])));

        // An undefined status is a diagnostic, not a panic or a bad event.
        let bad = MacroRuntime::new(MacroLimits::default()).unwrap();
        bad.load_module(0x40, "(fn run [ctx arg1 arg2 arg3] (emit 0xF4 0 0))")
            .unwrap();
        let engine = run(pattern_with_call(MacroCall::new(0x40, 0, 0, 0)), &bad);
        assert!(engine
            .diagnostics()
            .iter()
            .any(|d| d.contains("invalid MIDI status")));
    }

    #[test]
    fn undefined_builtins_and_reserved_ranges_are_rejected() {
        let runtime = MacroRuntime::new(MacroLimits::default()).unwrap();
        assert!(runtime.create_macro(MacroCall::new(0x04, 0, 0, 0)).is_err());
        // `0x80` is now an ordinary (unloaded) user module.
        assert!(runtime.create_macro(MacroCall::new(0x80, 0, 0, 0)).is_err());
        // Module `00` always resolves, even with no authored source.
        assert!(runtime
            .create_macro(MacroCall::new(0x00, 0x90, 0, 0))
            .is_ok());
    }
}
