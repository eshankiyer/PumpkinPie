pub mod context_provider_loader;
pub mod damage_type_loader;
pub mod dynamic_registry_loader;
pub mod function_loader;
pub mod loot_table_loader;
pub mod macro_function;
pub mod recipe_loader;
pub mod structure_loader;
pub mod test_loader;
pub mod trade_loader;

use std::cell::RefCell;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use tracing::{error, info, warn};

use pumpkin_data::damage::DamageType;
use pumpkin_data::game_rules::{GameRule, GameRuleRegistry, GameRuleValue};
use pumpkin_data::registry::RegistryEntryData;
use pumpkin_data::translation;
use pumpkin_nbt::compound::NbtCompound;
use pumpkin_nbt::nbt_compress::read_gzip_compound_tag;
use pumpkin_nbt::tag::NbtTag;
use pumpkin_protocol::codec::recipe::DynamicRecipe;
use pumpkin_util::loot_table::DynamicLootTable;
use pumpkin_util::text::TextComponent;

use crate::command::CommandSender;
use crate::command::context::command_source::{
    CommandSource, ResultValueTaker, ReturnValue, ReturnValueCallable,
};
use crate::server::Server;
use crate::server::recipe::RecipeManager;
use crate::world::loot::LootTableHandle;

use self::context_provider_loader::ContextProviderRegistry;
use self::damage_type_loader::{DamageTypeDefinition, DamageTypeEntry, DamageTypeRegistry};
use self::macro_function::{InstantiationCache, InstantiationError, LoadedFunction};
use self::test_loader::{
    TestInstance, TestInstanceRegistry, load_test_instances_from_dir, to_registry_entry,
};
use self::trade_loader::{DynamicVillagerTradeSet, TradeRegistry};

thread_local! {
    /// The function chain running on this thread, or `None` when no chain is running.
    ///
    /// Vanilla executes every function line through an `ExecutionContext` holding a
    /// `Deque<CommandQueueEntry>` and a `commandQuota` decremented once per queued
    /// command; when the quota reaches zero the whole chain stops
    /// (`ExecutionContext.java:88-92`, entries run at `:100-102`). The limit comes
    /// from the `max_command_sequence_length` gamerule, read when the outermost
    /// execution context is created (`Commands.java:399-403`). Vanilla keeps that
    /// context in a thread-local so nested calls join the ambient chain instead of
    /// getting a fresh quota (`Commands.java:396-414`). Command execution is
    /// synchronous, so every nesting level between `execute_function` and the
    /// dispatcher runs on the same thread and a thread-local is the direct analogue.
    static FUNCTION_CHAIN: RefCell<Option<FunctionChain>> = const { RefCell::new(None) };
}

/// How deep `execute if|unless function` conditions may nest. A condition needs its result
/// before the command can go on, so it runs on the native stack where vanilla queues it.
const MAX_CONDITION_DEPTH: u32 = 64;

/// How many called functions may wait to run. Vanilla allows 10,000,000
/// (`ExecutionContext.java`), but an entry here owns its source and lines, so that many would not
/// fit in memory.
const MAX_QUEUED_CALLS: usize = 500_000;

struct FunctionChain {
    /// Commands the chain may still run.
    remaining: i64,
    limit: i64,
    condition_depth: u32,
    /// What the line that is running has done so far.
    line: LineOutcome<CommandSource>,
    /// Calls waiting to run besides `line.called`, over all condition levels.
    waiting: usize,
    /// Too many calls were queued, so the whole chain ends.
    overflowed: bool,
}

impl FunctionChain {
    const fn new(limit: i64) -> Self {
        Self {
            remaining: limit,
            limit,
            condition_depth: 0,
            line: LineOutcome::new(),
            waiting: 0,
            overflowed: false,
        }
    }

    /// `ExecutionContext.queueNext`: a function that forks over many entities queues calls far
    /// faster than the quota ends them, so the queue has a limit of its own.
    fn queue(&mut self, calls: Vec<FunctionCall<CommandSource>>) {
        if self.overflowed {
            return;
        }
        if self.waiting + self.line.calls() + calls.len() > MAX_QUEUED_CALLS {
            error!(
                "Command execution stopped due to command queue overflow (max {MAX_QUEUED_CALLS})"
            );
            self.overflowed = true;
            self.line.called = Vec::new();
            return;
        }
        self.line.called.push(calls);
    }

    /// Takes one command from the quota, or stops the whole chain once it is spent
    /// (`ExecutionContext.java:88-92`).
    fn take_quota(&mut self) -> bool {
        if self.overflowed {
            return false;
        }
        if self.remaining <= 0 {
            // Vanilla logs the configured limit here (`ExecutionContext.java:89-91`).
            info!(
                "Command execution stopped due to limit (executed {} commands)",
                self.limit
            );
            return false;
        }
        self.remaining -= 1;
        true
    }
}

/// Runs `action` on the ambient chain. `None` when no chain is running on this thread.
fn with_chain<T>(action: impl FnOnce(&mut FunctionChain) -> T) -> Option<T> {
    FUNCTION_CHAIN.with(|chain| chain.borrow_mut().as_mut().map(action))
}

/// `return run`: ends the function that is running. What the rest of the line does decides the
/// value it returns.
pub fn return_run() {
    with_chain(|chain| chain.line.returning = true);
}

/// Ends the function that is running with `value`. Outside of a function there is nothing to end.
pub fn return_value(value: ReturnValue) {
    with_chain(|chain| {
        chain.line.value.get_or_insert(value);
    });
}

/// Returns the result of a command from the function that is running.
pub struct ReturnToFunction;

impl ReturnValueCallable for ReturnToFunction {
    fn call(&self, value: ReturnValue) {
        return_value(value);
    }
}

/// Clears the ambient chain when the outermost function call ends, including on unwind, so the
/// next chain on this thread starts fresh.
struct FunctionChainScope;

impl FunctionChainScope {
    fn enter(limit: i64) -> Self {
        FUNCTION_CHAIN.with(|chain| {
            *chain.borrow_mut() = Some(FunctionChain::new(limit));
        });
        Self
    }
}

impl Drop for FunctionChainScope {
    fn drop(&mut self) {
        FUNCTION_CHAIN.with(|chain| *chain.borrow_mut() = None);
    }
}

/// One function being run: the source of its commands and the lines still to run.
struct FunctionCall<S> {
    source: S,
    lines: std::vec::IntoIter<String>,
}

/// What one line of a function did besides its own effects.
struct LineOutcome<S> {
    /// The functions it called, in call order. Each `/function` that ran is a batch of its own:
    /// it runs once per source, and a tag holds several functions.
    called: Vec<Vec<FunctionCall<S>>>,
    /// Whether it was a `return run`: the function ends, and the called ones return for it.
    returning: bool,
    /// The value it returned, which ends the function.
    value: Option<ReturnValue>,
}

impl<S> LineOutcome<S> {
    const fn new() -> Self {
        Self {
            called: Vec::new(),
            returning: false,
            value: None,
        }
    }

    fn calls(&self) -> usize {
        self.called.iter().map(Vec::len).sum()
    }
}

/// Where `return` leads, vanilla's `Frame`.
#[derive(Clone, Copy)]
struct Frame {
    depth: usize,
    /// A `return` drops everything waiting at this depth or deeper.
    discard_depth: usize,
    /// Whether the returned value is the one [`run_function_calls`] reports.
    reports: bool,
}

impl Frame {
    /// The frame that `run_function_calls` itself calls functions from.
    const ROOT: Self = Self {
        depth: 0,
        discard_depth: 0,
        reports: true,
    };

    /// The frame of a function called from this one. If `returning`, its `return` also ends this
    /// frame (`CallFunction.returnParentFrame`).
    const fn call(self, returning: bool) -> Self {
        let depth = self.depth + 1;
        if returning {
            Self { depth, ..self }
        } else {
            Self {
                depth,
                discard_depth: depth,
                reports: false,
            }
        }
    }
}

enum QueueEntry<S> {
    /// A function that has not started, so it still belongs to its caller.
    Call(FunctionCall<S>, Frame),
    /// The rest of a function.
    Rest(FunctionCall<S>, Frame),
    /// Reached if none of the functions of a batch called by a `return run` returned
    /// (`FallthroughTask`), which drops the batches of the other sources.
    Fallthrough(Frame),
}

impl<S> QueueEntry<S> {
    const fn depth(&self) -> usize {
        match self {
            Self::Call(_, frame) => frame.depth - 1,
            Self::Rest(_, frame) | Self::Fallthrough(frame) => frame.depth,
        }
    }
}

/// `ExecutionContext.discardAtDepthOrHigher`
fn discard_frame<S>(queue: &mut Vec<QueueEntry<S>>, frame: Frame) {
    while queue
        .last()
        .is_some_and(|entry| entry.depth() >= frame.discard_depth)
    {
        queue.pop();
    }
}

/// Puts batches of calls made from `frame` on top of the queue, the first one uppermost.
fn queue_calls<S>(
    queue: &mut Vec<QueueEntry<S>>,
    batches: Vec<Vec<FunctionCall<S>>>,
    frame: Frame,
    returning: bool,
) {
    let called = frame.call(returning);
    for calls in batches.into_iter().rev() {
        if returning {
            queue.push(QueueEntry::Fallthrough(frame));
        }
        queue.extend(
            calls
                .into_iter()
                .rev()
                .map(|call| QueueEntry::Call(call, called)),
        );
    }
}

/// The result of [`run_function_calls`].
struct FunctionRun {
    /// How many lines of the functions that were asked for ran, without those they called.
    executed: usize,
    /// The value returned by a `returning` run, or `None` if it was cut off before that.
    value: Option<ReturnValue>,
}

/// Runs `calls` in order. A function called by a line runs right after that line, before the
/// rest of the caller, like vanilla's `ExecutionControl.queueNext`. It is not a native
/// recursion, so only the quota limits how deep functions can call each other.
///
/// With `returning`, the first function that returns ends the run and gives its value, which is
/// a failure if none does. `run_line` also gets the number of calls still waiting.
fn run_function_calls<S>(
    calls: Vec<FunctionCall<S>>,
    returning: bool,
    mut take_quota: impl FnMut() -> bool,
    mut run_line: impl FnMut(&S, &str, usize) -> LineOutcome<S>,
) -> FunctionRun {
    let mut run = FunctionRun {
        executed: 0,
        value: None,
    };
    let mut queue = Vec::new();
    queue_calls(&mut queue, vec![calls], Frame::ROOT, returning);
    while let Some(entry) = queue.pop() {
        let (mut call, frame) = match entry {
            QueueEntry::Call(call, frame) | QueueEntry::Rest(call, frame) => (call, frame),
            QueueEntry::Fallthrough(frame) => {
                if frame.reports {
                    run.value = Some(ReturnValue::Failure);
                }
                discard_frame(&mut queue, frame);
                continue;
            }
        };
        let Some(line) = call.lines.next() else {
            continue;
        };
        if !take_quota() {
            break;
        }
        let outcome = run_line(&call.source, &line, queue.len() + 1);
        run.executed += usize::from(frame.depth == Frame::ROOT.depth + 1);
        if outcome.returning || outcome.value.is_some() {
            if frame.reports {
                run.value = outcome.value;
            }
            discard_frame(&mut queue, frame);
        } else if call.lines.len() > 0 {
            // A finished caller is dropped, so a function ending in a call to itself does not
            // grow the queue.
            queue.push(QueueEntry::Rest(call, frame));
        }
        // With a value the called functions were a side effect of the returned command, such as an
        // enchantment that runs one.
        let returning = outcome.returning && outcome.value.is_none();
        queue_calls(&mut queue, outcome.called, frame, returning);
    }
    run
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KnownPackData {
    pub namespace: String,
    pub id: String,
    pub version: String,
}

#[derive(Clone, Debug)]
pub struct LoadedDatapack {
    pub id: String,
    pub name: String,
    pub description: String,
    pub pack_format: u32,
    pub root_path: PathBuf,
    pub recipe_count: usize,
    pub function_count: usize,
    pub known_packs: Vec<KnownPackData>,
}

/// Why [`DatapackManager::execute_function`] failed.
#[derive(Debug)]
pub enum ExecuteFunctionError {
    /// No function exists under this id (vanilla `arguments.function.unknown`, raised by
    /// `FunctionArgument`).
    Unknown(String),
    /// The function tag is unknown or holds no loaded function. Vanilla does not tell the two
    /// apart: `ServerFunctionLibrary.getTag` returns an empty list for an unknown tag.
    NoFunctions(String),
    /// Macro instantiation failed. Port of
    /// `ERROR_FUNCTION_INSTANTATION_FAILURE`
    /// (`FunctionCommand.java:49-51`, raised at `:139-141`) wrapping the
    /// translated `MacroFunction.instantiate` failure
    /// (`MacroFunction.java:52-82`).
    InstantiationFailure {
        function_id: String,
        reason: TextComponent,
    },
}

impl std::fmt::Display for ExecuteFunctionError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoFunctions(id) => write!(f, "No functions in tag: {id}"),
            Self::Unknown(id) => write!(f, "Unknown function: {id}"),
            Self::InstantiationFailure { reason, .. } => {
                write!(f, "{}", reason.clone().get_text())
            }
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DatapackInfo {
    pub id: String,
    pub name: String,
    pub description: String,
    pub pack_format: u32,
    pub is_enabled: bool,
    pub recipe_count: usize,
    pub function_count: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DatapackEnablePosition {
    First,
    Last,
    Before(String),
    After(String),
}

pub struct DatapackManager {
    loaded_packs: RwLock<Vec<LoadedDatapack>>,
    functions: RwLock<HashMap<String, LoadedFunction>>,
    function_tags: RwLock<HashMap<String, Vec<String>>>,
    /// Per-function LRU caches of instantiated command lines, cleared whenever
    /// datapacks reload — the analogue of the cache embedded in each vanilla
    /// `MacroFunction` object (`MacroFunction.java:36`), whose lifetime also
    /// ends on reload.
    instantiation_caches: Mutex<HashMap<String, InstantiationCache>>,
    /// A reload that a running function asked for. See [`Self::defer_reload`].
    reload_pending: AtomicBool,
    test_instances: RwLock<TestInstanceRegistry>,
    context_int_providers: RwLock<ContextProviderRegistry>,
    context_float_providers: RwLock<ContextProviderRegistry>,
    damage_types: RwLock<DamageTypeRegistry>,
    loot_tables: RwLock<HashMap<String, Arc<DynamicLootTable>>>,
    dynamic_registries: RwLock<HashMap<String, HashMap<String, RegistryEntryData>>>,
    trade_registry: RwLock<TradeRegistry>,
}

impl Default for DatapackManager {
    fn default() -> Self {
        Self::new()
    }
}

impl DatapackManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            loaded_packs: RwLock::new(Vec::new()),
            functions: RwLock::new(HashMap::new()),
            function_tags: RwLock::new(HashMap::new()),
            instantiation_caches: Mutex::new(HashMap::new()),
            reload_pending: AtomicBool::new(false),
            test_instances: RwLock::new(HashMap::new()),
            context_int_providers: RwLock::new(HashMap::new()),
            context_float_providers: RwLock::new(HashMap::new()),
            damage_types: RwLock::new(HashMap::new()),
            loot_tables: RwLock::new(HashMap::new()),
            dynamic_registries: RwLock::new(HashMap::new()),
            trade_registry: RwLock::new(TradeRegistry::new()),
        }
    }

    pub fn load_all(
        &self,
        world_path: &Path,
        enabled_packs: &[String],
        recipe_manager: &RecipeManager,
    ) {
        let datapacks_dir = world_path.join("datapacks");
        structure_loader::clear_dynamic_worldgen_data();
        let mut loaded_packs_vec = Vec::new();
        let mut all_recipes: Vec<DynamicRecipe> = Vec::new();
        let mut all_functions: HashMap<String, LoadedFunction> = HashMap::new();
        let mut all_function_tags: HashMap<String, Vec<String>> = HashMap::new();
        let mut all_test_instances: TestInstanceRegistry = HashMap::new();
        let mut all_context_int_providers: ContextProviderRegistry = HashMap::new();
        let mut all_context_float_providers: ContextProviderRegistry = HashMap::new();
        let mut all_damage_type_defs: HashMap<String, DamageTypeDefinition> = HashMap::new();
        let mut all_loot_tables: HashMap<String, Arc<DynamicLootTable>> = HashMap::new();

        // Embedded test instances are compile-time constants and always load,
        // so on-disk packs can override them by id.
        let embedded_count = test_loader::load_embedded_test_instances(&mut all_test_instances);
        if embedded_count > 0 {
            info!("Loaded {embedded_count} embedded test instance(s)");
        }
        let (embedded_ints, embedded_floats) =
            context_provider_loader::load_embedded_context_providers(
                &mut all_context_int_providers,
                &mut all_context_float_providers,
            );
        if embedded_ints > 0 || embedded_floats > 0 {
            info!(
                "Loaded {embedded_ints} int and {embedded_floats} float embedded context provider(s)"
            );
        }
        let mut all_dynamic_registries: HashMap<String, HashMap<String, RegistryEntryData>> =
            HashMap::new();
        let mut all_trade_registry = TradeRegistry::new();

        let mut acc = PackContentAccumulators {
            recipes: &mut all_recipes,
            functions: &mut all_functions,
            function_tags: &mut all_function_tags,
            test_instances: &mut all_test_instances,
            damage_types: &mut all_damage_type_defs,
            context_int_providers: &mut all_context_int_providers,
            context_float_providers: &mut all_context_float_providers,
            loot_tables: &mut all_loot_tables,
            dynamic_registries: &mut all_dynamic_registries,
            trade_registry: &mut all_trade_registry,
        };

        scan_datapacks_dir(
            &datapacks_dir,
            enabled_packs,
            &mut acc,
            &mut loaded_packs_vec,
        );

        let damage_type_registry = build_damage_type_registry(all_damage_type_defs);

        recipe_manager.set_recipes(all_recipes);
        *self
            .loaded_packs
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = loaded_packs_vec;
        *self
            .functions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_functions;
        *self
            .function_tags
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_function_tags;
        // Instantiations of the old function set are invalid now; vanilla gets
        // this for free because each reload builds fresh MacroFunction objects.
        self.instantiation_caches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clear();
        *self
            .test_instances
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_test_instances;
        *self
            .context_int_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_context_int_providers;
        *self
            .context_float_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_context_float_providers;
        *self
            .damage_types
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = damage_type_registry;
        *self
            .loot_tables
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_loot_tables;
        *self
            .dynamic_registries
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_dynamic_registries;
        *self
            .trade_registry
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = all_trade_registry;
    }

    pub fn get_loaded_packs(&self) -> Vec<LoadedDatapack> {
        self.loaded_packs
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get_functions(&self) -> HashMap<String, LoadedFunction> {
        self.functions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    pub fn get_test_instance(&self, name: &str) -> Option<TestInstance> {
        self.test_instances
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .cloned()
    }

    pub fn get_test_instance_names(&self) -> Vec<String> {
        let test_instances = self
            .test_instances
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = test_instances.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_context_int_provider(&self, id: &str) -> Option<NbtTag> {
        self.context_int_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    #[must_use]
    pub fn get_context_float_provider(&self, id: &str) -> Option<NbtTag> {
        self.context_float_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(id)
            .cloned()
    }

    #[must_use]
    pub fn get_context_int_provider_names(&self) -> Vec<String> {
        let providers = self
            .context_int_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = providers.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_context_float_provider_names(&self) -> Vec<String> {
        let providers = self
            .context_float_providers
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = providers.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    pub fn insert_context_int_provider(&self, id: String, tag: NbtTag) {
        self.context_int_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tag);
    }

    pub fn insert_context_float_provider(&self, id: String, tag: NbtTag) {
        self.context_float_providers
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(id, tag);
    }

    #[must_use]
    pub fn get_loot_table(&self, key: &str) -> Option<LootTableHandle> {
        let full_key = if key.contains(':') {
            key.to_string()
        } else {
            format!("minecraft:{key}")
        };

        let guard = self
            .loot_tables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);

        if let Some(table) = guard.get(&full_key).or_else(|| guard.get(key)) {
            return Some(LootTableHandle::Dynamic(table.clone()));
        }

        pumpkin_data::loot_table::get_loot_table(key)
            .or_else(|| pumpkin_data::loot_table::get_loot_table(&full_key))
            .map(LootTableHandle::Static)
    }

    #[must_use]
    pub fn get_loot_table_names(&self) -> Vec<String> {
        let guard = self
            .loot_tables
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = guard.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    pub fn insert_loot_table(&self, key: String, table: Arc<DynamicLootTable>) {
        self.loot_tables
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(key, table);
    }

    #[must_use]
    pub fn get_damage_type(&self, id: &str) -> Option<DamageType> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let full_id = if id.contains(':') {
            id.to_string()
        } else {
            format!("minecraft:{id}")
        };
        guard
            .get(&full_id)
            .or_else(|| guard.get(id))
            .map(|e| e.damage_type)
    }

    #[must_use]
    pub fn get_damage_type_names(&self) -> Vec<String> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names: Vec<_> = guard.keys().cloned().collect();
        names.sort_unstable();
        names
    }

    #[must_use]
    pub fn get_damage_type_registry_map(&self) -> HashMap<String, DamageTypeEntry> {
        self.damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[must_use]
    pub fn get_all_damage_type_registry_entries(&self) -> Vec<RegistryEntryData> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries: Vec<RegistryEntryData> = guard
            .values()
            .map(DamageTypeEntry::to_registry_entry)
            .collect();
        entries.sort_by(|a, b| a.entry_id.cmp(&b.entry_id));
        entries
    }

    #[must_use]
    pub fn merge_damage_type_entries(
        &self,
        vanilla_entries: &[RegistryEntryData],
    ) -> Vec<RegistryEntryData> {
        let guard = self
            .damage_types
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        merge_damage_type_entries(vanilla_entries, &guard)
    }

    #[must_use]
    pub fn merge_registry_entries(
        &self,
        registry_id: &str,
        vanilla_entries: &[RegistryEntryData],
    ) -> Vec<RegistryEntryData> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom = guard
            .get(registry_id)
            .or_else(|| guard.get(&format!("minecraft:{registry_id}")))
            .or_else(|| {
                registry_id
                    .strip_prefix("minecraft:")
                    .and_then(|r| guard.get(r))
            });
        custom.map_or_else(
            || vanilla_entries.iter().map(clone_registry_entry).collect(),
            |custom| {
                dynamic_registry_loader::merge_dynamic_registry_entries(vanilla_entries, custom)
            },
        )
    }

    #[must_use]
    pub fn get_custom_registry_entry(
        &self,
        registry_id: &str,
        entry_id: &str,
    ) -> Option<RegistryEntryData> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom_map = guard
            .get(registry_id)
            .or_else(|| guard.get(&format!("minecraft:{registry_id}")))
            .or_else(|| {
                registry_id
                    .strip_prefix("minecraft:")
                    .and_then(|r| guard.get(r))
            })?;
        custom_map.get(entry_id).map(clone_registry_entry)
    }

    #[must_use]
    pub fn get_custom_registry_entries(&self, registry_id: &str) -> Vec<RegistryEntryData> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let custom_map = guard
            .get(registry_id)
            .or_else(|| guard.get(&format!("minecraft:{registry_id}")))
            .or_else(|| {
                registry_id
                    .strip_prefix("minecraft:")
                    .and_then(|r| guard.get(r))
            });
        custom_map.map_or_else(Vec::new, |entries| {
            let mut list: Vec<_> = entries.values().map(clone_registry_entry).collect();
            list.sort_by(|a, b| a.entry_id.cmp(&b.entry_id));
            list
        })
    }

    #[must_use]
    pub fn get_dynamic_registry_ids(&self) -> Vec<String> {
        let guard = self
            .dynamic_registries
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut ids: Vec<_> = guard.keys().cloned().collect();
        ids.sort();
        ids
    }

    #[must_use]
    pub fn get_villager_trade_set(
        &self,
        profession: &str,
        level: i32,
    ) -> Option<DynamicVillagerTradeSet> {
        let registry = self
            .trade_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.get_villager_trade_set(profession, level)
    }

    #[must_use]
    pub fn get_wandering_trader_trade_set(&self, tier: &str) -> Option<DynamicVillagerTradeSet> {
        let registry = self
            .trade_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.get_wandering_trader_trade_set(tier)
    }

    #[must_use]
    pub fn get_trade_set(&self, key: &str) -> Option<DynamicVillagerTradeSet> {
        let registry = self
            .trade_registry
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        registry.resolve_trade_set(key)
    }

    /// Returns datapack test instances in the protocol's synced-registry entry format.
    /// The vanilla Test Instance Block renderer resolves required/padding/base rotation
    /// through this registry using the controller's `data.test` resource key.
    pub fn get_test_instance_registry_entries(&self) -> Vec<RegistryEntryData> {
        let test_instances = self
            .test_instances
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut entries: Vec<_> = test_instances
            .iter()
            .map(|(id, instance)| to_registry_entry(id.clone(), instance))
            .collect();
        entries.sort_unstable_by(|left, right| left.entry_id.cmp(&right.entry_id));
        entries
    }

    /// Returns the list of known packs for client configuration / pack synchronization,
    /// matching vanilla's `server.getResourceManager().listPacks().flatMap(p -> p.location().knownPackInfo().stream())`.
    pub fn get_known_packs<'a>(
        &self,
        server: &Server,
        server_version: &'a str,
        loaded_packs: &'a [LoadedDatapack],
    ) -> Vec<pumpkin_protocol::KnownPack<'a>> {
        use pumpkin_protocol::KnownPack;

        let mut known_packs = Vec::new();

        // 1. Primary vanilla core pack
        known_packs.push(KnownPack {
            namespace: "minecraft",
            id: "core",
            version: server_version,
        });

        // 2. Built-in feature packs that are enabled
        let enabled_packs = Self::get_enabled_packs(server);
        for pack_name in &enabled_packs {
            let id: &'static str = match pack_name.as_str() {
                "trade_rebalance" => "trade_rebalance",
                "minecart_improvements" => "minecart_improvements",
                "redstone_experiments" => "redstone_experiments",
                "bundle" => "bundle",
                _ => continue,
            };
            let pack = KnownPack {
                namespace: "minecraft",
                id,
                version: server_version,
            };
            if !known_packs
                .iter()
                .any(|p| p.namespace == pack.namespace && p.id == pack.id)
            {
                known_packs.push(pack);
            }
        }

        // 3. Loaded packs with known_pack info from pack.mcmeta
        for pack in loaded_packs {
            for kp in &pack.known_packs {
                let p = KnownPack {
                    namespace: &kp.namespace,
                    id: &kp.id,
                    version: &kp.version,
                };
                if !known_packs.iter().any(|existing| {
                    existing.namespace == p.namespace
                        && existing.id == p.id
                        && existing.version == p.version
                }) {
                    known_packs.push(p);
                }
            }
        }

        known_packs
    }

    /// Returns the enabled world feature flags (e.g. `minecraft:vanilla`, `minecraft:trade_rebalance`,
    /// `minecraft:minecart_improvements`, `minecraft:redstone_experiments`, `minecraft:bundle`).
    #[must_use]
    pub fn get_enabled_features(&self, server: &Server) -> Vec<&'static str> {
        let enabled_packs = Self::get_enabled_packs(server);
        Self::resolve_enabled_features(&enabled_packs)
    }

    /// Resolves enabled feature flag names given a list of enabled pack names.
    #[must_use]
    pub fn resolve_enabled_features(enabled_packs: &[String]) -> Vec<&'static str> {
        let mut features = vec!["minecraft:vanilla"];

        for pack_name in enabled_packs {
            let feature: &'static str = match pack_name.as_str() {
                "trade_rebalance" | "file/trade_rebalance" => "minecraft:trade_rebalance",
                "minecart_improvements" | "file/minecart_improvements" => {
                    "minecraft:minecart_improvements"
                }
                "redstone_experiments" | "file/redstone_experiments" => {
                    "minecraft:redstone_experiments"
                }
                "bundle" | "file/bundle" => "minecraft:bundle",
                _ => {
                    if let Some(stripped) = pack_name.strip_prefix("file/") {
                        match stripped {
                            "trade_rebalance" => "minecraft:trade_rebalance",
                            "minecart_improvements" => "minecraft:minecart_improvements",
                            "redstone_experiments" => "minecraft:redstone_experiments",
                            "bundle" => "minecraft:bundle",
                            _ => continue,
                        }
                    } else {
                        continue;
                    }
                }
            };
            if !features.contains(&feature) {
                features.push(feature);
            }
        }

        features
    }

    #[must_use]
    pub fn is_feature_enabled(&self, server: &Server, feature: &str) -> bool {
        self.get_enabled_features(server).contains(&feature)
    }

    /// Loads a Java Edition structure NBT from the currently enabled datapacks.
    ///
    /// Structure identifiers are resource locations such as
    /// `minecraft:village/plains/houses/plains_small_house_1`. Both the current
    /// `structure` directory and the legacy `structures` directory are checked.
    pub async fn load_structure(&self, resource_location: &str) -> Result<NbtCompound, String> {
        let (namespace, path) = parse_structure_resource_location(resource_location)?;

        let nbt_path = {
            let loaded_packs = self
                .loaded_packs
                .read()
                .unwrap_or_else(std::sync::PoisonError::into_inner);

            let mut nbt_path = None;

            // Runtime datapacks override embedded resources.
            'packs: for pack in loaded_packs.iter().rev() {
                for structure_dir in ["structure", "structures"] {
                    let candidate = pack
                        .root_path
                        .join("data")
                        .join(namespace)
                        .join(structure_dir)
                        .join(format!("{path}.nbt"));

                    if candidate.is_file() {
                        nbt_path = Some(candidate);
                        break 'packs;
                    }
                }
            }

            nbt_path
        };

        if let Some(nbt_path) = nbt_path {
            let display_path = nbt_path.display().to_string();

            return tokio::task::spawn_blocking(move || {
                let file = fs::File::open(&nbt_path).map_err(|error| {
                    format!("Failed to open structure '{display_path}': {error}")
                })?;

                read_gzip_compound_tag(file)
                    .map_err(|error| format!("Failed to parse structure '{display_path}': {error}"))
            })
            .await
            .map_err(|error| format!("Structure loader task failed: {error}"))?;
        }

        // Fall back to compile-time embedded structures.
        let structure_id = format!("{namespace}:{path}");

        if let Some(bytes) =
            pumpkin_world::generation::structure::template::template_bytes(&structure_id)
        {
            return read_gzip_compound_tag(std::io::Cursor::new(bytes)).map_err(|error| {
                format!("Failed to parse embedded structure '{structure_id}': {error}")
            });
        }

        Err(format!(
            "Structure '{resource_location}' was not found in any enabled datapack or embedded resources"
        ))
    }

    pub fn get_function_names(&self) -> Vec<String> {
        let fns = self
            .functions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let tags = self
            .function_tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut names = Vec::with_capacity(fns.len() + tags.len());
        names.extend(fns.keys().cloned());
        for tag in tags.keys() {
            names.push(format!("#{tag}"));
        }
        names
    }

    /// Looks up a function (`namespace:path`) or function tag (`#namespace:path`). Returns
    /// whether it is a function that needs macro arguments, or `None` if there is no such
    /// function. Every tag is found, because vanilla treats an unknown one as empty
    /// (`ServerFunctionLibrary.getTag`).
    #[must_use]
    pub fn find_function(&self, name: &str) -> Option<bool> {
        if name.starts_with('#') {
            return Some(false);
        }
        self.functions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(name)
            .map(LoadedFunction::is_macro)
    }

    /// Whether a reload has to wait because a function is running on this thread. If so, it is
    /// left for [`Self::take_deferred_reload`]: vanilla reloads asynchronously, so the running
    /// functions finish first, and a `#minecraft:load` function that reloads does not recurse.
    pub fn defer_reload(&self) -> bool {
        let in_function = with_chain(|_| ()).is_some();
        if in_function {
            self.reload_pending.store(true, Ordering::Relaxed);
        }
        in_function
    }

    /// Whether a function asked for a reload since the last call.
    pub fn take_deferred_reload(&self) -> bool {
        self.reload_pending.swap(false, Ordering::Relaxed)
    }

    /// Executes a function or function tag, optionally supplying macro
    /// arguments (vanilla `/function <name> <compound>`).
    ///
    /// Called by a function that is already running, it joins that chain: the lines run as soon
    /// as the calling line is done, like vanilla reuses the ambient `ExecutionContext`
    /// (`Commands.java:412-414`). Returns the number of lines run or queued.
    pub fn execute_function(
        &self,
        server: &Arc<Server>,
        source: &CommandSource,
        name: &str,
        arguments: Option<&NbtCompound>,
    ) -> Result<usize, ExecuteFunctionError> {
        let calls = self.instantiate_calls(source, name, arguments)?;
        let line_count = calls.iter().map(|call| call.lines.len()).sum();
        let mut calls = Some(calls);
        with_chain(|chain| chain.queue(calls.take().unwrap_or_default()));
        let Some(calls) = calls else {
            return Ok(line_count);
        };

        let _scope = FunctionChainScope::enter(command_limit(source));
        Ok(run_in_chain(server, calls, false).executed)
    }

    /// Runs every function of `tag` like `ServerFunctionManager.executeTagFunctions`: each one on
    /// its own, so a function that cannot be instantiated or that uses up the command limit does
    /// not affect the others.
    pub fn execute_game_loop_tag(&self, server: &Arc<Server>, tag: &str) {
        let ids = self.tagged_functions(tag);
        if ids.is_empty() {
            return;
        }
        let source = game_loop_source(CommandSender::Console.into_source(server));
        for id in ids {
            // Vanilla ignores `FunctionInstantiationException` here, and tags only hold functions
            // that exist.
            let _ = self.execute_function(server, &source, &id, None);
        }
    }

    fn tagged_functions(&self, tag: &str) -> Vec<String> {
        self.function_tags
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(tag)
            .cloned()
            .unwrap_or_default()
    }

    /// Runs a function or function tag for `execute if|unless function`. Unlike
    /// [`Self::execute_function`] it is finished when this returns.
    ///
    /// The result is what the function returned, a failure if it did not return anything, or
    /// `None` if the command limit cut it off.
    pub fn execute_function_condition(
        &self,
        server: &Arc<Server>,
        source: &CommandSource,
        name: &str,
    ) -> Result<Option<ReturnValue>, ExecuteFunctionError> {
        let calls = self.instantiate_calls(source, name, None)?;
        let outer = with_chain(|chain| {
            if chain.condition_depth >= MAX_CONDITION_DEPTH {
                return None;
            }
            chain.condition_depth += 1;
            let outer_line = std::mem::replace(&mut chain.line, LineOutcome::new());
            let outer_waiting = chain.waiting;
            chain.waiting += outer_line.calls();
            Some((outer_line, outer_waiting))
        });
        let Some(outer) = outer else {
            let _scope = FunctionChainScope::enter(command_limit(source));
            return Ok(run_in_chain(server, calls, true).value);
        };
        let Some((outer_line, outer_waiting)) = outer else {
            warn!(
                "Command execution stopped: function conditions nested deeper than {MAX_CONDITION_DEPTH}"
            );
            with_chain(|chain| chain.remaining = 0);
            return Ok(None);
        };

        let value = run_in_chain(server, calls, true).value;
        with_chain(|chain| {
            chain.condition_depth -= 1;
            chain.line = outer_line;
            chain.waiting = outer_waiting;
        });
        Ok(value)
    }

    /// Resolves a function or function tag and instantiates everything it runs. No lock is held
    /// afterwards, so the commands are free to reload datapacks.
    fn instantiate_calls(
        &self,
        source: &CommandSource,
        name: &str,
        arguments: Option<&NbtCompound>,
    ) -> Result<Vec<FunctionCall<CommandSource>>, ExecuteFunctionError> {
        // `FunctionCommand.modifySenderForExecution` suppresses output from commands dispatched
        // by a function (`FunctionCommand.java:106-108`). Keep the original source for the
        // caller's result/feedback and use the suppressed copy for every function line.
        let function_source = function_source_for_execution(source);
        let tag = name.strip_prefix('#');
        let ids = tag.map_or_else(|| vec![name.to_string()], |tag| self.tagged_functions(tag));

        let functions = self
            .functions
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut calls = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(function) = functions.get(&id) else {
                if tag.is_none() {
                    return Err(ExecuteFunctionError::Unknown(id));
                }
                continue;
            };
            calls.push(FunctionCall {
                source: function_source.clone(),
                lines: self
                    .instantiate_lines(&id, function, arguments)?
                    .into_iter(),
            });
        }
        drop(functions);

        if calls.is_empty() {
            return Err(ExecuteFunctionError::NoFunctions(name.to_string()));
        }
        Ok(calls)
    }

    /// Instantiates a function into the concrete command lines to dispatch.
    ///
    /// Plain functions pass their lines through unchanged (vanilla
    /// `PlainTextFunction.instantiate`). Macro functions require an argument
    /// compound and run through the LRU cache exactly like vanilla's
    /// `MacroFunction.instantiate` (`MacroFunction.java:52-82`): missing
    /// arguments raise an instantiation error which the caller surfaces as
    /// `commands.function.instantiationFailure`
    /// (`FunctionCommand.java:49-51`, `:139-141`), parameter values are pulled
    /// and stringified in parameter order (`:57-68`, stringify at `:84-94`),
    /// cached hits skip re-substitution (`:70-73`) and misses substitute all
    /// entries before being inserted, evicting the least-recently-used entry
    /// once 8 slots are occupied (`:75-81`).
    fn instantiate_lines(
        &self,
        fn_id: &str,
        function: &LoadedFunction,
        arguments: Option<&NbtCompound>,
    ) -> Result<Vec<String>, ExecuteFunctionError> {
        if !function.is_macro() {
            return Ok(function
                .lines
                .iter()
                .filter_map(|line| match line {
                    macro_function::FunctionLine::Plain(command) => Some(command.clone()),
                    // A function without parameters cannot contain macro lines;
                    // guaranteed by `LoadedFunction::from_lines`.
                    macro_function::FunctionLine::Macro(_) => None,
                })
                .collect());
        }

        let instantiation_error = |error| instantiation_failure(fn_id, error);

        let arguments =
            arguments.ok_or_else(|| instantiation_error(InstantiationError::MissingArguments))?;
        let values = function
            .extract_parameter_values(arguments)
            .map_err(instantiation_error)?;

        let mut caches = self
            .instantiation_caches
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let cache = caches.entry(fn_id.to_string()).or_default();
        cache
            .get_or_insert_with(&values, || function.substitute_all(&values))
            .map_err(|e| ExecuteFunctionError::InstantiationFailure {
                function_id: fn_id.to_string(),
                reason: TextComponent::text(e),
            })
    }

    #[must_use]
    pub fn is_embedded_pack(name: &str) -> bool {
        pumpkin_world::generation::structure::template::all_embedded_datapack_names()
            .contains(&name)
    }

    pub fn get_all_known_packs(server: &Server) -> Vec<String> {
        let mut packs: Vec<String> =
            pumpkin_world::generation::structure::template::all_embedded_datapack_names()
                .iter()
                .map(|name| (*name).to_owned())
                .collect();

        // Bundled feature packs that are known to the server independently of
        // the compile-time structure/test resource embeddings.
        for bundled in [
            "trade_rebalance",
            "minecart_improvements",
            "redstone_experiments",
        ] {
            if !packs.iter().any(|p| p == bundled) {
                packs.push(bundled.to_string());
            }
        }

        // World datapacks directory.
        let datapacks_dir = server.basic_config.get_world_path().join("datapacks");
        if let Ok(entries) = fs::read_dir(datapacks_dir) {
            for entry in entries.flatten() {
                let path = entry.path();
                let file_name = entry.file_name().to_string_lossy().to_string();

                if file_name.starts_with('.') {
                    continue;
                }

                if path.is_dir()
                    || path
                        .extension()
                        .is_some_and(|ext| ext.eq_ignore_ascii_case("zip"))
                {
                    let pack_name = format!("file/{file_name}");
                    if !packs.iter().any(|p| p == &pack_name) {
                        packs.push(pack_name);
                    }
                }
            }
        }

        let level_info = server.level_info.load();

        for pack in &level_info.data_packs.enabled {
            if !packs.iter().any(|p| p == pack) {
                packs.push(pack.clone());
            }
        }

        for pack in &level_info.data_packs.disabled {
            if !packs.iter().any(|p| p == pack) {
                packs.push(pack.clone());
            }
        }

        packs
    }

    pub fn get_enabled_packs(server: &Server) -> Vec<String> {
        // Compile-time embedded datapacks cannot be disabled at runtime, so
        // expose them as permanently enabled.
        let mut packs: Vec<String> =
            pumpkin_world::generation::structure::template::all_embedded_datapack_names()
                .iter()
                .map(|name| (*name).to_owned())
                .collect();

        for pack in &server.level_info.load().data_packs.enabled {
            if !packs.iter().any(|existing| existing == pack) {
                packs.push(pack.clone());
            }
        }

        packs
    }

    pub fn get_available_packs(server: &Server) -> Vec<String> {
        let enabled = Self::get_enabled_packs(server);
        let all = Self::get_all_known_packs(server);
        all.into_iter().filter(|p| !enabled.contains(p)).collect()
    }

    pub fn find_pack_name(server: &Server, input: &str) -> Option<String> {
        let known = Self::get_all_known_packs(server);
        if let Some(p) = known.iter().find(|p| *p == input) {
            return Some(p.clone());
        }
        let file_input = format!("file/{input}");
        if let Some(p) = known.iter().find(|p| **p == file_input) {
            return Some(p.clone());
        }
        if let Some(p) = known
            .iter()
            .find(|p| p.strip_prefix("file/") == Some(input))
        {
            return Some(p.clone());
        }
        None
    }

    pub fn get_pack_info(server: &Server, name_or_id: &str) -> Option<DatapackInfo> {
        let resolved_name = Self::find_pack_name(server, name_or_id)?;
        let enabled_packs = Self::get_enabled_packs(server);
        let is_enabled = enabled_packs.contains(&resolved_name);

        let loaded = server.datapack_manager.get_loaded_packs();
        if let Some(pack) = loaded
            .iter()
            .find(|p| p.id == resolved_name || p.name == resolved_name)
        {
            return Some(DatapackInfo {
                id: pack.id.clone(),
                name: pack.name.clone(),
                description: pack.description.clone(),
                pack_format: pack.pack_format,
                is_enabled,
                recipe_count: pack.recipe_count,
                function_count: pack.function_count,
            });
        }

        let (id, name, description, pack_format) = if resolved_name == "vanilla" {
            (
                "vanilla".to_string(),
                "vanilla".to_string(),
                "The default data pack".to_string(),
                61,
            )
        } else if Self::is_embedded_pack(&resolved_name) {
            (
                resolved_name.clone(),
                resolved_name.clone(),
                format!("Embedded datapack: {resolved_name}"),
                61,
            )
        } else if let Some(stripped) = resolved_name.strip_prefix("file/") {
            let pack_path = server
                .basic_config
                .get_world_path()
                .join("datapacks")
                .join(stripped);
            let (desc, format, _) = read_pack_mcmeta(&pack_path);
            (resolved_name.clone(), stripped.to_string(), desc, format)
        } else {
            (
                resolved_name.clone(),
                resolved_name.clone(),
                format!("Bundled datapack: {resolved_name}"),
                61,
            )
        };

        Some(DatapackInfo {
            id,
            name,
            description,
            pack_format,
            is_enabled,
            recipe_count: 0,
            function_count: 0,
        })
    }

    pub fn list_all_packs(server: &Server) -> Vec<DatapackInfo> {
        let all = Self::get_all_known_packs(server);
        all.into_iter()
            .filter_map(|p| Self::get_pack_info(server, &p))
            .collect()
    }

    pub fn list_enabled_packs(server: &Server) -> Vec<DatapackInfo> {
        let enabled = Self::get_enabled_packs(server);
        enabled
            .into_iter()
            .filter_map(|p| Self::get_pack_info(server, &p))
            .collect()
    }

    pub fn list_available_packs(server: &Server) -> Vec<DatapackInfo> {
        let available = Self::get_available_packs(server);
        available
            .into_iter()
            .filter_map(|p| Self::get_pack_info(server, &p))
            .collect()
    }

    pub fn is_pack_enabled(server: &Server, name: &str) -> bool {
        let Some(resolved) = Self::find_pack_name(server, name) else {
            return false;
        };
        Self::get_enabled_packs(server).contains(&resolved)
    }

    pub fn enable_pack(
        server: &Arc<Server>,
        name: &str,
        position: DatapackEnablePosition,
    ) -> Result<(), String> {
        let Some(resolved_name) = Self::find_pack_name(server, name) else {
            return Err(format!("Unknown datapack '{name}'"));
        };

        let enabled = Self::get_enabled_packs(server);
        if enabled.contains(&resolved_name) {
            return Err(format!("Datapack '{resolved_name}' is already enabled"));
        }

        let target = resolved_name;
        match position {
            DatapackEnablePosition::First => {
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.insert(0, target.clone());
                    new_info
                });
            }
            DatapackEnablePosition::Last => {
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.push(target.clone());
                    new_info
                });
            }
            DatapackEnablePosition::Before(existing_name) => {
                let Some(existing_pack) = Self::find_pack_name(server, &existing_name) else {
                    return Err(format!("Unknown existing datapack '{existing_name}'"));
                };
                if !enabled.contains(&existing_pack) {
                    return Err(format!("Datapack '{existing_pack}' is not enabled"));
                }
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    if let Some(idx) = new_info
                        .data_packs
                        .enabled
                        .iter()
                        .position(|p| p == &existing_pack)
                    {
                        new_info.data_packs.enabled.insert(idx, target.clone());
                    } else {
                        new_info.data_packs.enabled.push(target.clone());
                    }
                    new_info
                });
            }
            DatapackEnablePosition::After(existing_name) => {
                let Some(existing_pack) = Self::find_pack_name(server, &existing_name) else {
                    return Err(format!("Unknown existing datapack '{existing_name}'"));
                };
                if !enabled.contains(&existing_pack) {
                    return Err(format!("Datapack '{existing_pack}' is not enabled"));
                }
                server.level_info.rcu(|level_info| {
                    let mut new_info = (**level_info).clone();
                    new_info.data_packs.disabled.retain(|p| p != &target);
                    new_info.data_packs.enabled.retain(|p| p != &target);
                    if let Some(idx) = new_info
                        .data_packs
                        .enabled
                        .iter()
                        .position(|p| p == &existing_pack)
                    {
                        new_info.data_packs.enabled.insert(idx + 1, target.clone());
                    } else {
                        new_info.data_packs.enabled.push(target.clone());
                    }
                    new_info
                });
            }
        }

        if let Err(err) = server.save_world_info() {
            tracing::error!("Failed to save world info: {err}");
        }

        server.reload_datapacks(server);
        Ok(())
    }

    pub fn disable_pack(server: &Arc<Server>, name: &str) -> Result<(), String> {
        let Some(target_pack) = Self::find_pack_name(server, name) else {
            return Err(format!("Unknown datapack '{name}'"));
        };

        let enabled = Self::get_enabled_packs(server);
        if !enabled.contains(&target_pack) {
            return Err(format!("Datapack '{target_pack}' is not enabled"));
        }

        if Self::is_embedded_pack(&target_pack) {
            return Err(format!(
                "Cannot disable embedded datapack '{target_pack}' because it is compiled into the server"
            ));
        }

        let target = target_pack;
        server.level_info.rcu(|level_info| {
            let mut new_info = (**level_info).clone();
            new_info.data_packs.enabled.retain(|p| p != &target);
            if !new_info.data_packs.disabled.contains(&target) {
                new_info.data_packs.disabled.push(target.clone());
            }
            new_info
        });

        if let Err(err) = server.save_world_info() {
            tracing::error!("Failed to save world info: {err}");
        }

        server.reload_datapacks(server);
        Ok(())
    }

    pub fn reload(server: &Arc<Server>) -> Result<(), String> {
        server.reload_datapacks(server);
        Ok(())
    }

    pub fn execute_function_from_console(
        server: &Arc<Server>,
        name: &str,
    ) -> Result<usize, String> {
        let source = CommandSender::Console.into_source(server);
        server
            .datapack_manager
            .execute_function(server, &source, name, None)
            .map_err(|error| error.to_string())
    }
}

/// The `max_command_sequence_length` gamerule; vanilla clamps it to at least 1
/// (`Commands.java:400`).
fn command_limit(source: &CommandSource) -> i64 {
    let default_limit = GameRuleRegistry::default()
        .max_command_sequence_length
        .max(1);
    source.world.as_ref().map_or(default_limit, |world| {
        match world.get_game_rule(&GameRule::MaxCommandSequenceLength) {
            GameRuleValue::Int(v) => v.max(1),
            GameRuleValue::Bool(_) => default_limit,
        }
    })
}

/// Dispatches the lines of `calls`, and of every function they call, on the ambient chain.
fn run_in_chain(
    server: &Arc<Server>,
    calls: Vec<FunctionCall<CommandSource>>,
    returning: bool,
) -> FunctionRun {
    let outer_waiting = with_chain(|chain| chain.waiting).unwrap_or_default();
    run_function_calls(
        calls,
        returning,
        || with_chain(FunctionChain::take_quota).unwrap_or(false),
        |source, line, waiting| {
            with_chain(|chain| chain.waiting = outer_waiting + waiting);
            server
                .command_dispatcher
                .load()
                .handle_command(source, line);
            with_chain(|chain| std::mem::replace(&mut chain.line, LineOutcome::new()))
                .unwrap_or_else(LineOutcome::new)
        },
    )
}

/// `ServerFunctionManager.getGameLoopSender`: the server's source, silent and limited to game
/// master permissions. `CommandSender::Dummy` is the sender with exactly that level.
fn game_loop_source(server_source: CommandSource) -> CommandSource {
    let mut source = server_source.with_silent();
    source.output = CommandSender::Dummy;
    source
}

/// Builds the execution source used by `FunctionCommand.runGuarded` after
/// `modifySenderForExecution` (`FunctionCommand.java:235-264`, with source modification at
/// `:106-108`). The lines do not report to whoever waits for the result of the `/function`
/// command itself (`clearCallbacks`).
fn function_source_for_execution(source: &CommandSource) -> CommandSource {
    source
        .clone()
        .with_silent()
        .with_command_result_taker(ResultValueTaker::new())
}

/// Translates a macro instantiation failure into the user-facing component
/// vanilla produces before wrapping it in `ERROR_FUNCTION_INSTANTATION_FAILURE`
/// (`FunctionCommand.java:139-141`): "missing arguments to function %s"
/// (`MacroFunction.java:53-55`) or "missing argument for function %s, %s"
/// (`MacroFunction.java:61-65`).
fn instantiation_failure(fn_id: &str, error: InstantiationError) -> ExecuteFunctionError {
    let reason = match error {
        InstantiationError::MissingArguments => TextComponent::translate_cross(
            translation::java::COMMANDS_FUNCTION_ERROR_MISSING_ARGUMENTS,
            translation::java::COMMANDS_FUNCTION_ERROR_MISSING_ARGUMENTS,
            [TextComponent::text(fn_id.to_string())],
        ),
        InstantiationError::MissingArgument(parameter) => TextComponent::translate_cross(
            translation::java::COMMANDS_FUNCTION_ERROR_MISSING_ARGUMENT,
            translation::java::COMMANDS_FUNCTION_ERROR_MISSING_ARGUMENT,
            [
                TextComponent::text(fn_id.to_string()),
                TextComponent::text(parameter),
            ],
        ),
    };
    ExecuteFunctionError::InstantiationFailure {
        function_id: fn_id.to_string(),
        reason,
    }
}

fn parse_structure_resource_location(resource_location: &str) -> Result<(&str, &str), String> {
    let (namespace, raw_path) = resource_location
        .split_once(':')
        .unwrap_or(("minecraft", resource_location));

    if namespace.is_empty()
        || !namespace.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'_' | b'-' | b'.')
        })
    {
        return Err(format!(
            "Invalid structure namespace in '{resource_location}'"
        ));
    }

    let path = raw_path.strip_suffix(".nbt").unwrap_or(raw_path);
    if path.is_empty()
        || path
            .split('/')
            .any(|segment| segment.is_empty() || segment == "." || segment == "..")
        || !path.bytes().all(|byte| {
            byte.is_ascii_lowercase()
                || byte.is_ascii_digit()
                || matches!(byte, b'_' | b'-' | b'.' | b'/')
        })
    {
        return Err(format!("Invalid structure path in '{resource_location}'"));
    }

    Ok((namespace, path))
}

fn build_damage_type_registry(
    mut all_damage_type_defs: HashMap<String, DamageTypeDefinition>,
) -> DamageTypeRegistry {
    let mut damage_type_registry: DamageTypeRegistry = HashMap::new();
    let mut next_custom_id = 51u8;
    let mut static_map: HashMap<String, &'static DamageType> = HashMap::new();
    let mut names = Vec::new();

    let mut sorted_ids: Vec<String> = all_damage_type_defs.keys().cloned().collect();
    sorted_ids.sort();

    for id in sorted_ids {
        let Some(def) = all_damage_type_defs.remove(&id) else {
            continue;
        };
        // `pack:arrow` is a type of its own, only `minecraft:arrow` replaces the vanilla one.
        let vanilla_name = id.strip_prefix("minecraft:").map(str::to_string);
        let numeric_id = vanilla_name
            .as_deref()
            .and_then(pumpkin_data::damage::DamageType::from_name)
            .map_or_else(
                || {
                    let nid = next_custom_id;
                    next_custom_id = next_custom_id.saturating_add(1);
                    nid
                },
                |vanilla_dt| vanilla_dt.id,
            );

        let dt = damage_type_loader::to_damage_type(&id, numeric_id, &def);
        let nbt_data = damage_type_loader::to_registry_nbt_bytes(&def);
        let leaked_dt = Box::leak(Box::new(dt));
        static_map.insert(id.clone(), leaked_dt);
        if let Some(name) = vanilla_name {
            static_map.insert(name, leaked_dt);
        }
        names.push(id.clone());

        damage_type_registry.insert(
            id.clone(),
            DamageTypeEntry {
                id,
                numeric_id,
                definition: def,
                damage_type: dt,
                nbt_data,
            },
        );
    }

    pumpkin_command::argument_types::resource::register_dynamic_damage_types(
        Box::new(move |req_id: &str| static_map.get(req_id).copied()),
        names,
    );

    damage_type_registry
}

struct PackContentAccumulators<'a> {
    recipes: &'a mut Vec<DynamicRecipe>,
    functions: &'a mut HashMap<String, LoadedFunction>,
    function_tags: &'a mut HashMap<String, Vec<String>>,
    test_instances: &'a mut TestInstanceRegistry,
    damage_types: &'a mut HashMap<String, DamageTypeDefinition>,
    context_int_providers: &'a mut ContextProviderRegistry,
    context_float_providers: &'a mut ContextProviderRegistry,
    loot_tables: &'a mut HashMap<String, Arc<DynamicLootTable>>,
    dynamic_registries: &'a mut HashMap<String, HashMap<String, RegistryEntryData>>,
    trade_registry: &'a mut TradeRegistry,
}

#[derive(Default, Clone, Copy)]
struct PackContentCounts {
    recipes: usize,
    functions: usize,
    test_instances: usize,
    damage_types: usize,
    int_providers: usize,
    float_providers: usize,
    loot_tables: usize,
    structures: usize,
    template_pools: usize,
    processor_lists: usize,
    dynamic_registries: usize,
    trade_sets: usize,
    trades: usize,
    trade_tags: usize,
}

fn scan_datapacks_dir(
    datapacks_dir: &Path,
    enabled_packs: &[String],
    acc: &mut PackContentAccumulators<'_>,
    loaded_packs_vec: &mut Vec<LoadedDatapack>,
) {
    if !datapacks_dir.is_dir() {
        return;
    }
    let entries = match fs::read_dir(datapacks_dir) {
        Ok(entries) => entries,
        Err(error) => {
            warn!(
                "Failed to read datapacks directory '{}': {error}",
                datapacks_dir.display()
            );
            return;
        }
    };

    for entry in entries.flatten() {
        let pack_path = entry.path();
        let file_name = entry.file_name().to_string_lossy().to_string();

        if file_name.starts_with('.') || !pack_path.is_dir() {
            continue;
        }

        let pack_id = format!("file/{file_name}");
        let is_enabled = enabled_packs
            .iter()
            .any(|p| p == &pack_id || p == &file_name);
        if !is_enabled {
            continue;
        }

        let (description, pack_format, known_packs) = read_pack_mcmeta(&pack_path);
        let counts = load_pack_contents(&pack_path, acc);

        info!(
            "Loaded datapack '{file_name}': {} recipe(s), {} function(s), {} test instance(s), {} damage type(s), {} int provider(s), {} float provider(s), {} loot table(s), {} structure(s), {} template pool(s), {} processor list(s), {} dynamic registry entry/entries, {} trade set(s), {} trade(s)",
            counts.recipes,
            counts.functions,
            counts.test_instances,
            counts.damage_types,
            counts.int_providers,
            counts.float_providers,
            counts.loot_tables,
            counts.structures,
            counts.template_pools,
            counts.processor_lists,
            counts.dynamic_registries,
            counts.trade_sets,
            counts.trades,
        );

        loaded_packs_vec.push(LoadedDatapack {
            id: pack_id,
            name: file_name,
            description,
            pack_format,
            root_path: pack_path,
            recipe_count: counts.recipes,
            function_count: counts.functions,
            known_packs,
        });
    }
}

/// Loads recipes, functions, function tags, test instances, damage types, context number providers,
/// and loot tables from a single datapack directory, returning per-pack counts as [`PackContentCounts`].
#[allow(clippy::too_many_lines)]
fn load_pack_contents(
    pack_path: &Path,
    acc: &mut PackContentAccumulators<'_>,
) -> PackContentCounts {
    let data_dir = pack_path.join("data");
    let mut counts = PackContentCounts::default();

    if data_dir.is_dir()
        && let Ok(ns_entries) = fs::read_dir(&data_dir)
    {
        for ns_entry in ns_entries.flatten() {
            let ns_path = ns_entry.path();
            if !ns_path.is_dir() {
                continue;
            }
            let namespace = ns_entry.file_name().to_string_lossy().to_string();

            // Load recipes
            for recipe_sub in ["recipe", "recipes"] {
                let recipe_dir = ns_path.join(recipe_sub);
                if recipe_dir.is_dir() {
                    load_recipes_from_dir(
                        &namespace,
                        &recipe_dir,
                        acc.recipes,
                        &mut counts.recipes,
                    );
                }
            }

            // Load functions
            for fn_sub in ["function", "functions"] {
                let fn_dir = ns_path.join(fn_sub);
                if fn_dir.is_dir() {
                    let before = acc.functions.len();
                    function_loader::load_functions_from_dir(&namespace, &fn_dir, acc.functions);
                    counts.functions += acc.functions.len() - before;
                }
            }

            // Load tags
            let tags_dir = ns_path.join("tags");
            if tags_dir.is_dir() {
                function_loader::load_function_tags_from_dir(
                    &namespace,
                    &tags_dir,
                    acc.function_tags,
                );
            }
            // Load game test instances
            let test_instance_dir = ns_path.join("test_instance");
            if test_instance_dir.is_dir() {
                counts.test_instances += load_test_instances_from_dir(
                    &namespace,
                    &test_instance_dir,
                    acc.test_instances,
                );
            }

            // Load damage types
            for dt_sub in ["damage_type", "damage_types"] {
                let dt_dir = ns_path.join(dt_sub);
                if dt_dir.is_dir() {
                    counts.damage_types += damage_type_loader::load_damage_types_from_dir(
                        &namespace,
                        &dt_dir,
                        acc.damage_types,
                    );
                }
            }

            // Load context int providers
            for int_sub in ["context_int_provider", "context_int_providers"] {
                let provider_dir = ns_path.join(int_sub);
                if provider_dir.is_dir() {
                    counts.int_providers +=
                        context_provider_loader::load_context_providers_from_dir(
                            &namespace,
                            &provider_dir,
                            acc.context_int_providers,
                        );
                }
            }

            // Load context float providers
            for float_sub in ["context_float_provider", "context_float_providers"] {
                let provider_dir = ns_path.join(float_sub);
                if provider_dir.is_dir() {
                    counts.float_providers +=
                        context_provider_loader::load_context_providers_from_dir(
                            &namespace,
                            &provider_dir,
                            acc.context_float_providers,
                        );
                }
            }

            // Load loot tables
            for lt_sub in ["loot_table", "loot_tables"] {
                let lt_dir = ns_path.join(lt_sub);
                if lt_dir.is_dir() {
                    counts.loot_tables += loot_table_loader::load_loot_tables_from_dir(
                        &namespace,
                        &lt_dir,
                        acc.loot_tables,
                    );
                }
            }

            // Load structure templates
            for st_sub in ["structure", "structures"] {
                let st_dir = ns_path.join(st_sub);
                if st_dir.is_dir() {
                    counts.structures +=
                        structure_loader::load_structures_from_dir(&namespace, &st_dir);
                }
            }

            // Load worldgen template pools and processor lists
            let worldgen_dir = ns_path.join("worldgen");
            if worldgen_dir.is_dir() {
                let pool_dir = worldgen_dir.join("template_pool");
                if pool_dir.is_dir() {
                    counts.template_pools +=
                        structure_loader::load_template_pools_from_dir(&namespace, &pool_dir);
                }
                let proc_dir = worldgen_dir.join("processor_list");
                if proc_dir.is_dir() {
                    counts.processor_lists +=
                        structure_loader::load_processor_lists_from_dir(&namespace, &proc_dir);
                }
            }

            // Load dynamic registry entries (wolf_variant, cat_variant, frog_variant, instrument,
            // trim_material, trim_pattern, banner_pattern, decorated_pot_pattern, chat_type, etc.)
            counts.dynamic_registries += dynamic_registry_loader::load_dynamic_registries_from_ns(
                &namespace,
                &ns_path,
                acc.dynamic_registries,
            );

            // Load trade sets
            for ts_sub in ["trade_set", "trade_sets"] {
                let ts_dir = ns_path.join(ts_sub);
                if ts_dir.is_dir() {
                    counts.trade_sets += trade_loader::load_trade_sets_from_dir(
                        &namespace,
                        &ts_dir,
                        &mut acc.trade_registry.trade_sets,
                    );
                }
            }

            // Load villager trades
            for vt_sub in ["villager_trade", "villager_trades"] {
                let vt_dir = ns_path.join(vt_sub);
                if vt_dir.is_dir() {
                    counts.trades += trade_loader::load_trades_from_dir(
                        &namespace,
                        &vt_dir,
                        &mut acc.trade_registry.trades,
                    );
                }
            }

            // Load villager trade tags
            let tags_dir = ns_path.join("tags");
            if tags_dir.is_dir() {
                for vt_tag_sub in ["villager_trade", "villager_trades"] {
                    let vt_tag_dir = tags_dir.join(vt_tag_sub);
                    if vt_tag_dir.is_dir() {
                        counts.trade_tags += trade_loader::load_trade_tags_from_dir(
                            &namespace,
                            &vt_tag_dir,
                            &mut acc.trade_registry.trade_tags,
                        );
                    }
                }
            }
        }
    }

    counts
}

#[must_use]
pub fn clone_registry_entry(entry: &RegistryEntryData) -> RegistryEntryData {
    RegistryEntryData {
        entry_id: entry.entry_id.clone(),
        data: entry.data.clone(),
    }
}

#[must_use]
pub fn merge_damage_type_entries<S: std::hash::BuildHasher>(
    vanilla_entries: &[RegistryEntryData],
    custom_entries: &HashMap<String, DamageTypeEntry, S>,
) -> Vec<RegistryEntryData> {
    if custom_entries.is_empty() {
        return vanilla_entries.iter().map(clone_registry_entry).collect();
    }

    let mut merged = Vec::with_capacity(vanilla_entries.len() + custom_entries.len());
    let mut overridden = std::collections::HashSet::new();

    for entry in vanilla_entries {
        let full_id = if entry.entry_id.contains(':') {
            entry.entry_id.clone()
        } else {
            format!("minecraft:{}", entry.entry_id)
        };

        if let Some(custom) = custom_entries
            .get(&full_id)
            .or_else(|| custom_entries.get(&entry.entry_id))
        {
            let mut reg_entry = custom.to_registry_entry();
            reg_entry.entry_id.clone_from(&entry.entry_id);
            merged.push(reg_entry);
            overridden.insert(full_id);
            overridden.insert(entry.entry_id.clone());
        } else {
            merged.push(clone_registry_entry(entry));
        }
    }

    let mut sorted_custom: Vec<&DamageTypeEntry> = custom_entries
        .values()
        .filter(|e| !overridden.contains(&e.id))
        .collect();
    sorted_custom.sort_by_key(|e| e.numeric_id);

    for custom in sorted_custom {
        merged.push(custom.to_registry_entry());
    }

    merged
}

fn read_pack_mcmeta(pack_path: &Path) -> (String, u32, Vec<KnownPackData>) {
    let mcmeta_path = pack_path.join("pack.mcmeta");
    if let Ok(content) = fs::read_to_string(mcmeta_path)
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(&content)
    {
        let pack = val.get("pack");
        let description = pack
            .and_then(|p| p.get("description"))
            .map(|d| {
                d.as_str()
                    .map_or_else(|| d.to_string(), ToString::to_string)
            })
            .unwrap_or_default();
        let pack_format = pack
            .and_then(|p| p.get("pack_format"))
            .and_then(serde_json::Value::as_u64)
            .unwrap_or(61) as u32;

        let mut known_packs = Vec::new();
        let parse_item = |item: &serde_json::Value| -> Option<KnownPackData> {
            let ns = item.get("namespace").and_then(serde_json::Value::as_str)?;
            let id = item.get("id").and_then(serde_json::Value::as_str)?;
            let ver = item.get("version").and_then(serde_json::Value::as_str)?;
            Some(KnownPackData {
                namespace: ns.to_string(),
                id: id.to_string(),
                version: ver.to_string(),
            })
        };

        if let Some(packs_array) = val.get("known_packs").and_then(serde_json::Value::as_array) {
            for item in packs_array {
                if let Some(kp) = parse_item(item) {
                    known_packs.push(kp);
                }
            }
        } else if let Some(item) = val.get("known_pack") {
            if let Some(kp) = parse_item(item) {
                known_packs.push(kp);
            }
        } else if let Some(pack_obj) = pack {
            if let Some(packs_array) = pack_obj
                .get("known_packs")
                .and_then(serde_json::Value::as_array)
            {
                for item in packs_array {
                    if let Some(kp) = parse_item(item) {
                        known_packs.push(kp);
                    }
                }
            } else if let Some(item) = pack_obj.get("known_pack")
                && let Some(kp) = parse_item(item)
            {
                known_packs.push(kp);
            }
        }

        return (description, pack_format, known_packs);
    }
    (String::new(), 61, Vec::new())
}

fn load_recipes_recursive(
    namespace: &str,
    base_dir: &Path,
    current_dir: &Path,
    all_recipes: &mut Vec<DynamicRecipe>,
    count: &mut usize,
) {
    let Ok(entries) = fs::read_dir(current_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            load_recipes_recursive(namespace, base_dir, &path, all_recipes, count);
        } else if path
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        {
            let Ok(relative_path) = path.strip_prefix(base_dir) else {
                continue;
            };

            let recipe_name = relative_path
                .with_extension("")
                .to_string_lossy()
                .replace('\\', "/");

            if let Ok(content) = fs::read_to_string(&path)
                && let Some(recipe) = recipe_loader::parse_recipe(namespace, &recipe_name, &content)
            {
                all_recipes.push(recipe);
                *count += 1;
            }
        }
    }
}

fn load_recipes_from_dir(
    namespace: &str,
    dir: &Path,
    all_recipes: &mut Vec<DynamicRecipe>,
    count: &mut usize,
) {
    load_recipes_recursive(namespace, dir, dir, all_recipes, count);
}

/// Runs `line` as a line of a function. Returns whether it was a `return run`, and the value it
/// returned.
#[cfg(test)]
pub fn outcome_of_line(line: impl FnOnce()) -> (bool, Option<ReturnValue>) {
    let _scope = FunctionChainScope::enter(100);
    line();
    with_chain(|chain| (chain.line.returning, chain.line.value)).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::{
        CommandSource, DatapackManager, ExecuteFunctionError, FunctionCall, FunctionChain,
        LineOutcome, LoadedFunction, MAX_QUEUED_CALLS, ReturnValue, function_source_for_execution,
        game_loop_source, run_function_calls,
    };
    use crate::command::CommandSender;
    use pumpkin_util::PermissionLvl;

    fn insert_function(manager: &DatapackManager, name: &str, lines: &[&str]) {
        let lines: Vec<String> = lines.iter().map(|line| (*line).to_string()).collect();
        manager
            .functions
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                name.to_string(),
                LoadedFunction::from_lines(&lines).expect("valid function"),
            );
    }

    #[test]
    fn function_dispatch_releases_the_functions_lock() {
        let manager = DatapackManager::new();
        insert_function(
            &manager,
            "test:reentrant",
            &["first command", "second command"],
        );

        let calls = manager
            .instantiate_calls(&CommandSource::dummy(), "test:reentrant", None)
            .expect("instantiate function lines");
        let mut visited = Vec::new();
        for line in calls.into_iter().flat_map(|call| call.lines) {
            let functions = manager
                .functions
                .try_write()
                .expect("function dispatch must not hold the functions read lock");
            drop(functions);
            visited.push(line);
        }
        assert_eq!(visited, ["first command", "second command"]);
    }

    #[test]
    fn game_loop_functions_run_silently_with_game_master_permissions() {
        let mut server_source = CommandSource::dummy();
        server_source.output = CommandSender::Console;
        let source = game_loop_source(server_source);
        assert!(source.silent);
        assert!(source.output.has_permission_lvl(PermissionLvl::Two));
        assert!(!source.output.has_permission_lvl(PermissionLvl::Three));
    }

    #[test]
    fn function_resolution_preserves_unknown_errors_and_skips_missing_tag_entries() {
        let manager = DatapackManager::new();
        insert_function(&manager, "test:known", &["known command"]);
        manager
            .function_tags
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(
                "test:mixed".to_string(),
                vec!["test:missing".to_string(), "test:known".to_string()],
            );

        let resolve = |name| {
            manager
                .instantiate_calls(&CommandSource::dummy(), name, None)
                .map(|calls| {
                    calls
                        .into_iter()
                        .flat_map(|call| call.lines)
                        .collect::<Vec<_>>()
                })
        };
        assert_eq!(resolve("#test:mixed").unwrap(), ["known command"]);
        assert!(matches!(
            resolve("test:missing"),
            Err(ExecuteFunctionError::Unknown(id)) if id == "test:missing"
        ));
        assert!(matches!(
            resolve("#test:missing"),
            Err(ExecuteFunctionError::NoFunctions(id)) if id == "#test:missing"
        ));
    }

    fn called<S>(called: Vec<FunctionCall<S>>) -> LineOutcome<S> {
        LineOutcome {
            called: vec![called],
            ..LineOutcome::new()
        }
    }

    /// Runs `main` with the given functions. Lines are `return <n>`, `return fail`,
    /// `call <functions>`, `return run call <functions>`, or anything else, which is recorded.
    /// A slash separates the functions called for one source from those for the next.
    fn run(functions: &[(&str, &[&str])], returning: bool) -> (Vec<String>, Option<ReturnValue>) {
        let find = |name: &str| {
            let (_, lines) = functions.iter().find(|(id, _)| *id == name).unwrap();
            call(lines)
        };
        let mut ran = Vec::new();
        let mut quota = 1000;
        let run = run_function_calls(
            vec![find("main")],
            returning,
            || {
                quota -= 1;
                quota >= 0
            },
            |(), line, _| {
                let (line, is_return_run) = line
                    .strip_prefix("return run ")
                    .map_or((line, false), |rest| (rest, true));
                let mut outcome = LineOutcome::new();
                outcome.returning = is_return_run;
                if let Some(names) = line.strip_prefix("call ") {
                    outcome.called = names
                        .split(" / ")
                        .map(|batch| batch.split(' ').map(find).collect())
                        .collect();
                } else if line == "return fail" {
                    outcome.value = Some(ReturnValue::Failure);
                } else if let Some(value) = line.strip_prefix("return ") {
                    outcome.value = Some(ReturnValue::Success(value.parse().unwrap()));
                } else {
                    ran.push(line.to_string());
                }
                outcome
            },
        );
        (ran, run.value)
    }

    #[test]
    fn return_ends_only_the_function_it_is_in() {
        let functions: &[(&str, &[&str])] = &[
            ("main", &["m1", "call f g", "m2", "return fail", "m3"]),
            ("f", &["f1", "return 3", "f2"]),
            ("g", &["g1"]),
        ];
        let expected = ["m1", "f1", "g1", "m2"];
        assert_eq!(run(functions, true).0, expected);
        assert_eq!(run(functions, true).1, Some(ReturnValue::Failure));
        // A plain `/function` reports no value.
        assert_eq!(run(functions, false).0, expected);
        assert_eq!(run(functions, false).1, None);
    }

    /// `return run function`: the first function that returns does so for the caller too.
    #[test]
    fn return_run_passes_the_value_on() {
        let main: (&str, &[&str]) = ("main", &["return run call f g h", "m2"]);
        let f: (&str, &[&str]) = ("f", &["f1"]);
        let h: (&str, &[&str]) = ("h", &["h1", "return 1"]);
        let functions = [
            main,
            f,
            ("g", &["return run call i", "g2"]),
            h,
            ("i", &["return 7"]),
        ];
        assert_eq!(
            run(&functions, true),
            (vec!["f1".to_string()], Some(ReturnValue::Success(7)))
        );

        // Nothing returned, so the caller fails, and its rest does not run either.
        let functions = [main, f, ("g", &["g1"]), ("h", &["h1"])];
        let (ran, value) = run(&functions, true);
        assert_eq!(ran, ["f1", "g1", "h1"]);
        assert_eq!(value, Some(ReturnValue::Failure));

        // `return run execute as @e run function f`: the first source decides.
        let functions: &[(&str, &[&str])] = &[
            ("main", &["return run call f g / h", "m2"]),
            ("f", &["f1"]),
            ("g", &["g1"]),
            ("h", &["h1", "return 1"]),
        ];
        let (ran, value) = run(functions, true);
        assert_eq!(ran, ["f1", "g1"]);
        assert_eq!(value, Some(ReturnValue::Failure));
        let functions: &[(&str, &[&str])] =
            &[("main", &["call f / f", "m2"]), ("f", &["f1", "return 1"])];
        assert_eq!(run(functions, true).0, ["f1", "f1", "m2"]);

        // Only `inner` is ended by it, not the function that called `inner`.
        let functions: &[(&str, &[&str])] = &[
            ("main", &["call inner", "m2"]),
            ("inner", &["return run call f", "never"]),
            ("f", &["f1"]),
        ];
        assert_eq!(run(functions, true).0, ["f1", "m2"]);
    }

    #[test]
    fn a_function_without_return_fails_and_a_cut_off_one_has_no_value() {
        assert_eq!(
            run(&[("main", &["m1"])], true),
            (vec!["m1".to_string()], Some(ReturnValue::Failure))
        );
        assert_eq!(run(&[("main", &["return run call main"])], true).1, None);
    }

    fn call(lines: &[&str]) -> FunctionCall<()> {
        FunctionCall {
            source: (),
            lines: lines
                .iter()
                .map(ToString::to_string)
                .collect::<Vec<_>>()
                .into_iter(),
        }
    }

    /// `ExecutionControl.queueNext`: called functions run in call order, before the rest of the
    /// function that called them.
    #[test]
    fn called_functions_run_before_the_rest_of_the_caller() {
        let mut ran = Vec::new();
        let executed = run_function_calls(
            vec![call(&["a1", "call", "a2"]), call(&["b1"])],
            false,
            || true,
            |(), line, _| {
                ran.push(line.to_string());
                called(if line == "call" {
                    vec![call(&["c1", "c2"]), call(&["d1"])]
                } else {
                    Vec::new()
                })
            },
        )
        .executed;

        assert_eq!(ran, ["a1", "call", "c1", "c2", "d1", "a2", "b1"]);
        // Only the lines of the functions that were asked for count.
        assert_eq!(executed, 4);
    }

    /// `ExecutionContext.handleQueueOverflow`: an overflow drops the queue and ends the chain.
    #[test]
    fn a_queue_overflow_ends_the_chain() {
        let calls = || {
            vec![FunctionCall {
                source: CommandSource::dummy(),
                lines: Vec::new().into_iter(),
            }]
        };
        let mut chain = FunctionChain::new(10);
        chain.waiting = MAX_QUEUED_CALLS - 1;
        chain.queue(calls());
        assert_eq!(chain.line.called.len(), 1);
        assert!(chain.take_quota());

        chain.queue(calls());
        assert!(chain.overflowed && chain.line.called.is_empty());
        chain.queue(calls());
        assert!(chain.line.called.is_empty());
        assert!(!chain.take_quota());
    }

    /// A function that calls itself ends at the command limit instead of the stack's.
    #[test]
    fn endless_recursion_stops_at_the_quota() {
        let mut quota = 65536;
        let mut ran = 0;
        run_function_calls(
            vec![call(&["say hi", "function self", "say bye"])],
            false,
            || {
                quota -= 1;
                quota >= 0
            },
            |(), line, _| {
                ran += 1;
                called(if line == "function self" {
                    vec![call(&["say hi", "function self", "say bye"])]
                } else {
                    Vec::new()
                })
            },
        );
        assert_eq!(ran, 65536);
    }

    /// `FunctionCommand.modifySenderForExecution` (`FunctionCommand.java:106-108`) suppresses
    /// output on the function execution source while leaving the caller's source unchanged.
    #[test]
    fn function_execution_source_suppresses_output() {
        let source = CommandSource::dummy();
        let function_source = function_source_for_execution(&source);

        assert!(!source.silent);
        assert!(function_source.silent);
    }

    #[test]
    fn read_pack_mcmeta_parses_known_packs() {
        let temp_dir = tempfile::tempdir().expect("tempdir");
        let pack_path = temp_dir.path();

        // 1. Test root known_packs array
        let mcmeta_content = r#"{
            "pack": {
                "description": "Test Pack",
                "pack_format": 61
            },
            "known_packs": [
                {
                    "namespace": "example",
                    "id": "content",
                    "version": "1.0.0"
                }
            ]
        }"#;
        std::fs::write(pack_path.join("pack.mcmeta"), mcmeta_content).unwrap();

        let (desc, format, known_packs) = super::read_pack_mcmeta(pack_path);
        assert_eq!(desc, "Test Pack");
        assert_eq!(format, 61);
        assert_eq!(known_packs.len(), 1);
        assert_eq!(known_packs[0].namespace, "example");
        assert_eq!(known_packs[0].id, "content");
        assert_eq!(known_packs[0].version, "1.0.0");

        // 2. Test nested pack.known_packs
        let mcmeta_content_nested = r#"{
            "pack": {
                "description": "Nested Pack",
                "pack_format": 61,
                "known_packs": [
                    {
                        "namespace": "nested",
                        "id": "pack",
                        "version": "2.0.0"
                    }
                ]
            }
        }"#;
        std::fs::write(pack_path.join("pack.mcmeta"), mcmeta_content_nested).unwrap();

        let (_, _, known_packs) = super::read_pack_mcmeta(pack_path);
        assert_eq!(known_packs.len(), 1);
        assert_eq!(known_packs[0].namespace, "nested");
        assert_eq!(known_packs[0].id, "pack");
        assert_eq!(known_packs[0].version, "2.0.0");
    }

    #[test]
    fn load_pack_contents_loads_context_providers() {
        use std::collections::HashMap;

        use super::{PackContentAccumulators, load_pack_contents};
        use crate::data::datapack::context_provider_loader::ContextProviderRegistry;
        use crate::data::datapack::test_loader::TestInstanceRegistry;
        use pumpkin_nbt::tag::NbtTag;

        let temp_dir = tempfile::tempdir().expect("tempdir");
        let pack_path = temp_dir.path();
        let int_dir = pack_path.join("data/custom/context_int_providers/nested");
        let float_dir = pack_path.join("data/custom/context_float_provider");
        std::fs::create_dir_all(&int_dir).expect("create int provider dir");
        std::fs::create_dir_all(&float_dir).expect("create float provider dir");
        std::fs::write(
            int_dir.join("bonus.json"),
            r#"{"type": "minecraft:uniform", "min": 1, "max": 10}"#,
        )
        .expect("write int provider");
        std::fs::write(
            float_dir.join("roll.json"),
            r#"{"type": "minecraft:uniform", "min": 0.5, "max": 1.5}"#,
        )
        .expect("write float provider");

        let mut recipes = Vec::new();
        let mut functions = HashMap::new();
        let mut function_tags = HashMap::new();
        let mut test_instances: TestInstanceRegistry = HashMap::new();
        let mut damage_types = HashMap::new();
        let mut int_providers: ContextProviderRegistry = HashMap::new();
        let mut float_providers: ContextProviderRegistry = HashMap::new();
        let mut loot_tables = HashMap::new();
        let mut acc = PackContentAccumulators {
            recipes: &mut recipes,
            functions: &mut functions,
            function_tags: &mut function_tags,
            test_instances: &mut test_instances,
            damage_types: &mut damage_types,
            context_int_providers: &mut int_providers,
            context_float_providers: &mut float_providers,
            loot_tables: &mut loot_tables,
            dynamic_registries: &mut HashMap::new(),
            trade_registry: &mut super::TradeRegistry::new(),
        };

        let counts = load_pack_contents(pack_path, &mut acc);

        assert_eq!(counts.int_providers, 1);
        assert_eq!(counts.float_providers, 1);
        let NbtTag::Compound(int_compound) = int_providers
            .get("custom:nested/bonus")
            .expect("int provider loaded")
        else {
            panic!("Expected compound int provider");
        };
        assert_eq!(int_compound.get_int("max"), Some(10));
        let NbtTag::Compound(float_compound) = float_providers
            .get("custom:roll")
            .expect("float provider loaded")
        else {
            panic!("Expected compound float provider");
        };
        assert_eq!(float_compound.get_double("min"), Some(0.5));

        // The manager getters expose what load_all stores from these accumulators.
        let manager = DatapackManager::new();
        manager.insert_context_int_provider("custom:nested/bonus".to_string(), NbtTag::Int(7));
        manager.insert_context_float_provider("custom:roll".to_string(), NbtTag::Double(0.75));
        assert_eq!(
            manager.get_context_int_provider("custom:nested/bonus"),
            Some(NbtTag::Int(7))
        );
        assert_eq!(
            manager.get_context_float_provider("custom:roll"),
            Some(NbtTag::Double(0.75))
        );
        assert_eq!(
            manager.get_context_int_provider_names(),
            vec!["custom:nested/bonus".to_string()]
        );
        assert_eq!(
            manager.get_context_float_provider_names(),
            vec!["custom:roll".to_string()]
        );
    }

    #[test]
    fn resolve_enabled_features_works() {
        // Default only vanilla
        let default_features = DatapackManager::resolve_enabled_features(&[]);
        assert_eq!(default_features, ["minecraft:vanilla"]);

        // With minecart improvements
        let minecart_features =
            DatapackManager::resolve_enabled_features(&["file/minecart_improvements".to_string()]);
        assert_eq!(
            minecart_features,
            ["minecraft:vanilla", "minecraft:minecart_improvements"]
        );

        // Multiple experimental features
        let multi_features = DatapackManager::resolve_enabled_features(&[
            "trade_rebalance".to_string(),
            "redstone_experiments".to_string(),
            "file/bundle".to_string(),
        ]);
        assert_eq!(
            multi_features,
            [
                "minecraft:vanilla",
                "minecraft:trade_rebalance",
                "minecraft:redstone_experiments",
                "minecraft:bundle"
            ]
        );
    }
}
