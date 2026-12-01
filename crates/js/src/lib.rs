// SPDX-License-Identifier: MIT
// Copyright (c) 3va contributors

//! JavaScript engine crate — wraps V8 via the `v8` crate, exposes `JsEngine` and all built-in modules.

pub mod async_context;
pub mod builtins;
mod caller_scope;
pub mod esm;
pub mod gc;
pub mod inspector;
pub mod node_flags;
pub mod profiler;
pub mod rejection_tracker;
pub mod snapshot;
pub mod transpiler;

use std::net::SocketAddr;
use std::path::Path;
use std::rc::Rc;
use std::sync::{Arc, Mutex};
use v8::Isolate;
use vvva_core::Runtime;
use vvva_firewall::Firewall;
use vvva_permissions::PermissionState;

use builtins::TimerManager;
use profiler::Profiler;

static INSPECTOR_STATE_CELL: std::sync::OnceLock<Arc<inspector::InspectorState>> =
    std::sync::OnceLock::new();
static PROFILER_HANDLE_CELL: std::sync::OnceLock<Profiler> = std::sync::OnceLock::new();

// V8 only supports being initialized once per process; a second
// `v8::V8::initialize()` call (e.g. from a second `JsEngine` in the same
// process, as happens constantly across `#[tokio::test]` functions) corrupts
// global V8 state ("Invalid global state" panics deep in the v8 crate).
static V8_INIT: std::sync::Once = std::sync::Once::new();

// Retained so `run_event_loop`/`idle` can pump V8's own background→foreground
// task queue (used by e.g. async WebAssembly compilation). Without this,
// `WebAssembly.instantiate()`'s promise never settles: the microtask
// checkpoint alone does not run tasks V8 posts to the platform.
pub static V8_PLATFORM: std::sync::OnceLock<v8::SharedRef<v8::Platform>> =
    std::sync::OnceLock::new();

// Shared across every isolate instead of leaving `CreateParams::default()`
// to hand each one a fresh `new_default_allocator()`: same malloc/free
// behavior, but one native allocation for the process instead of one per
// isolate (relevant for `$262.agent` isolates and any short-lived `3va run`
// process that creates several engines).
static V8_ARRAY_BUFFER_ALLOCATOR: std::sync::OnceLock<v8::SharedPtr<v8::Allocator>> =
    std::sync::OnceLock::new();

fn shared_array_buffer_allocator() -> v8::SharedPtr<v8::Allocator> {
    V8_ARRAY_BUFFER_ALLOCATOR
        .get_or_init(|| {
            let unique: v8::SharedRef<v8::Allocator> = v8::new_default_allocator().into();
            unique.into()
        })
        .clone()
}

/// Initializes the V8 platform, if it hasn't been already. Safe to call any
/// number of times from any number of places in the process — e.g. once per
/// `JsEngine`, plus any standalone `v8::Isolate` created outside of one
/// (like the CJS export-name probe in `vvva_cli`).
/// When a script fails, which stage produced the exception — surfaced in the
/// error message as e.g. `"[parse] SyntaxError: ..."` so callers (like the
/// test262 runner, which must match tc39/test262's `negative.phase`) can tell
/// a compile-time failure from a runtime one without re-running the script.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvalPhase {
    Parse,
    Runtime,
}

impl std::fmt::Display for EvalPhase {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            EvalPhase::Parse => "parse",
            EvalPhase::Runtime => "runtime",
        })
    }
}

pub fn ensure_v8_initialized() {
    V8_INIT.call_once(|| {
        // Start the young generation at 2 MB semi-spaces instead of V8's
        // default 1 MB: bootstrapping the builtins filled the default one
        // past the minor-GC-task trigger, so every `3va run` ended with an
        // idle scavenge task (0.4-3.5 ms) run just before exiting. Also
        // measured faster under HTTP load (fewer early scavenges).
        v8::V8::set_flags_from_string("--min-semi-space-size=2");
        // `--expose-gc`: V8 aborts `RequestGarbageCollectionForTesting`
        // unless the flag is set, and flags are only read before V8 starts.
        if node_flags::expose_gc() {
            v8::V8::set_flags_from_string("--expose-gc");
        }
        // 4 background threads (concurrent GC/compilation), Node's default.
        // 0 meant one per core, all spawned on every start.
        let platform = v8::new_default_platform(4, false).make_shared();
        v8::V8::initialize_platform(platform.clone());
        v8::V8::initialize();
        let _ = V8_PLATFORM.set(platform);
    });
}

/// Runs the V8 platform tasks (foreground or background-completed) ready for
/// `isolate`, up to a small bound per call. Deliberately not looped to
/// exhaustion: a task that reposts more work could otherwise spin this call
/// forever. The caller (idle()/run_event_loop()) already runs repeatedly, so
/// anything left drains on the next turn, just like timers do.
fn pump_v8_platform_tasks(isolate: &v8::Isolate) {
    if let Some(platform) = V8_PLATFORM.get() {
        // A few per turn, not until empty (a task may repost itself).
        for _ in 0..8 {
            if !v8::Platform::pump_message_loop(platform, isolate, false) {
                break;
            }
        }
    }
}

/// Host hook for native dynamic `import()`.
///
/// 3va never uses `v8::Module`: ES modules are transpiled to CommonJS and run
/// through the `require()` shim in `builtins::modules`. Without this callback
/// V8 has no way to load the module a script's `import(x)` names, so every
/// dynamic import from a classic script fails with `Error: Not supported`.
/// Delegating to the same `globalThis.__importAsync` the transpiled ESM path
/// uses (which resolves via `requireFrom` and waits for top-level await) makes
/// `import()` behave identically in scripts and modules.
///
/// Set once per isolate at creation; the function is zero-sized and looks the
/// runtime helper up on the current context's global each call, so it never
/// captures engine state.
fn host_import_module_dynamically<'s, 'i>(
    scope: &mut v8::PinScope<'s, 'i>,
    _host_defined_options: v8::Local<'s, v8::Data>,
    resource_name: v8::Local<'s, v8::Value>,
    specifier: v8::Local<'s, v8::String>,
    _import_attributes: v8::Local<'s, v8::FixedArray>,
) -> Option<v8::Local<'s, v8::Promise>> {
    let context = scope.get_current_context();
    let global = context.global(scope);
    let recv: v8::Local<'s, v8::Value> = context.global(scope).into();

    // Resolve the specifier relative to the script that issued the import: the
    // resource name carries its path, so a required module's `import('./x')`
    // resolves from *its* directory, not the entry's. Fall back to the
    // entry-scoped helper when the per-path helper is absent (contexts without
    // the require shim, e.g. test262).
    let key = v8::String::new(scope, "__importAsyncFrom")?;
    if let Ok(func) = v8::Local::<v8::Function>::try_from(global.get(scope, key.into())?) {
        let spec: v8::Local<'s, v8::Value> = specifier.into();
        let result = func.call(scope, recv, &[spec, resource_name])?;
        if result.is_promise() {
            return Some(unsafe { v8::Local::<v8::Promise>::cast_unchecked(result) });
        }
        return None;
    }
    let key = v8::String::new(scope, "__importAsync")?;
    let func = global.get(scope, key.into())?;
    let func = v8::Local::<v8::Function>::try_from(func).ok()?;
    let arg: v8::Local<'s, v8::Value> = specifier.into();
    let result = func.call(scope, recv, &[arg])?;
    if result.is_promise() {
        // Safe: guarded by `is_promise()`.
        Some(unsafe { v8::Local::<v8::Promise>::cast_unchecked(result) })
    } else {
        None
    }
}

/// Realms created via `$262.createRealm()` (see `install_realm_support`),
/// keyed by index. Stored as isolate embedder data so the registry outlives
/// any single callback invocation, for as long as the isolate lives.
type RealmRegistry = std::cell::RefCell<Vec<v8::Global<v8::Context>>>;

/// Sets `globalThis.__native_createRealm` in the current context to a
/// function that creates a new `v8::Context` in the same isolate and
/// returns `{ global, evalScript }` for it.
fn install_realm_support(scope: &mut v8::ContextScope<v8::HandleScope>) {
    let context = scope.get_current_context();
    let global = context.global(scope);
    let create_fn = v8::Function::new(scope, create_realm_callback).unwrap();
    let key = v8::String::new(scope, "__native_createRealm").unwrap();
    global.set(scope, key.into(), create_fn.into());
}

fn create_realm_callback(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let new_ctx = v8::Context::new(scope, Default::default());
    // Match the caller's security token so cross-realm property access on
    // the new realm's global proxy (e.g. `other.Function`, `other.Array`)
    // isn't rejected by V8's default access checks — without this, every
    // access from outside the new context throws a bare "no access"
    // TypeError, defeating the entire point of exposing `.global`.
    let caller_token = scope.get_current_context().get_security_token(scope);
    new_ctx.set_security_token(caller_token);
    let global_handle = v8::Global::new(scope.as_ref(), new_ctx);

    if scope.get_slot::<RealmRegistry>().is_none() {
        scope.set_slot(RealmRegistry::default());
    }
    let idx = {
        let registry = scope.get_slot::<RealmRegistry>().unwrap();
        let mut list = registry.borrow_mut();
        list.push(global_handle);
        list.len() - 1
    };

    let result = v8::Object::new(scope);

    let global_key = v8::String::new(scope, "global").unwrap();
    let new_global = new_ctx.global(scope);
    result.set(scope, global_key.into(), new_global.into());

    let idx_num = v8::Number::new(scope, idx as f64);
    let eval_fn = v8::Function::builder(realm_eval_script_callback)
        .data(idx_num.into())
        .build(scope)
        .unwrap();
    let eval_key = v8::String::new(scope, "evalScript").unwrap();
    result.set(scope, eval_key.into(), eval_fn.into());

    rv.set(result.into());
}

/// `evalScript(src)` on a realm object returned by `$262.createRealm()`:
/// compiles and runs `src` inside that realm's own `v8::Context`. On
/// failure, rethrows the realm's own exception value as-is (not a copy or a
/// message string) so tests checking cross-realm identity (e.g.
/// `err.constructor === realm.global.SyntaxError`) see the real thing.
fn realm_eval_script_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let idx = args.data().number_value(scope).unwrap_or(-1.0);
    let src = args.get(0).to_rust_string_lossy(scope);

    let ctx_global = {
        let Some(registry) = scope.get_slot::<RealmRegistry>() else {
            let msg = v8::String::new(scope, "realm registry missing").unwrap();
            scope.throw_exception(msg.into());
            return;
        };
        let list = registry.borrow();
        let Some(g) = (idx >= 0.0).then(|| list.get(idx as usize)).flatten() else {
            let msg = v8::String::new(scope, "invalid realm handle").unwrap();
            scope.throw_exception(msg.into());
            return;
        };
        g.clone()
    };

    let context = v8::Local::new(scope, &ctx_global);
    let mut ctx_scope = v8::ContextScope::new(scope, context);
    v8::tc_scope!(let try_catch, &mut ctx_scope);
    let Some(source) = v8::String::new(try_catch, &src) else {
        return;
    };
    let script = match v8::Script::compile(try_catch, source, None) {
        Some(s) => s,
        None => {
            if let Some(exc) = try_catch.exception() {
                try_catch.throw_exception(exc);
            }
            return;
        }
    };
    match script.run(try_catch) {
        Some(result) => rv.set(result),
        None => {
            if let Some(exc) = try_catch.exception() {
                try_catch.throw_exception(exc);
            }
        }
    }
}

// ─── $262.agent support (test262's worker/shared-memory API) ──────────────
//
// Each agent is a real OS thread with its own `v8::Isolate` — isolates
// aren't `Send`, so this can't be simulated with async tasks the way
// createRealm's realms are (those stay in one isolate). What crosses
// threads is only the `SharedArrayBuffer`'s backing store; V8's own
// Atomics.wait/notify implementation already handles cross-isolate
// synchronization correctly once the same backing store is shared, so
// there's no wait/notify logic to reimplement here — just plumbing.

/// A `v8::SharedRef<v8::BackingStore>` derefs to `[Cell<u8>]`, so the v8
/// crate deliberately leaves it `!Sync` — callers must synchronize access
/// themselves. Test262's `SharedArrayBuffer`/`Atomics` contract *is* that
/// synchronization (same guarantee `Deno`/Node's `worker_threads` build on),
/// so this wrapper asserts it to let the handle cross a channel.
struct SendableBackingStore(v8::SharedRef<v8::BackingStore>);
unsafe impl Send for SendableBackingStore {}

type BroadcastMsg = (SendableBackingStore, i32);

/// Per-test-case `$262.agent` state: install a fresh one per
/// `install_test262_agent_support` call (i.e. per test262 case) so agents
/// from unrelated test files — each running on their own thread via
/// `test262::run_suite` — never cross-talk.
#[derive(Default)]
pub struct AgentHub {
    mailboxes: Mutex<Vec<std::sync::mpsc::Sender<BroadcastMsg>>>,
    reports: Mutex<std::collections::VecDeque<String>>,
}

/// Hard cap on how long a spawned agent thread waits for broadcasts before
/// giving up and exiting, in case a test never calls `$262.agent.leaving()`.
/// Matches the largest timeout test262's own harness uses
/// (`$262.agent.timeouts.huge`, see harness/atomicsHelper.js) with headroom.
const AGENT_MAX_LIFETIME: std::time::Duration = std::time::Duration::from_secs(15);

fn process_start() -> std::time::Instant {
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    *START.get_or_init(std::time::Instant::now)
}

fn install_agent_sleep_and_clock(scope: &mut v8::PinScope, target: v8::Local<v8::Object>) {
    let sleep_fn = v8::Function::new(scope, agent_sleep_callback).unwrap();
    let key = v8::String::new(scope, "sleep").unwrap();
    target.set(scope, key.into(), sleep_fn.into());

    let now_fn = v8::Function::new(scope, agent_monotonic_now_callback).unwrap();
    let key = v8::String::new(scope, "monotonicNow").unwrap();
    target.set(scope, key.into(), now_fn.into());
}

fn agent_sleep_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let ms = args.get(0).number_value(scope).unwrap_or(0.0);
    if ms > 0.0 {
        std::thread::sleep(std::time::Duration::from_millis(ms as u64));
    }
}

fn agent_monotonic_now_callback(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let ms = process_start().elapsed().as_secs_f64() * 1000.0;
    rv.set(v8::Number::new(scope, ms).into());
}

/// Installs the MAIN-thread-side `$262.agent` primitives (`start`,
/// `broadcast`, `getReport`, plus `sleep`/`monotonicNow`) onto `target`
/// (the JS object test262.rs's `$262.agent` literal will use), backed by a
/// fresh `AgentHub` stashed in this context's isolate slot.
fn install_agent_main(
    scope: &mut v8::ContextScope<v8::HandleScope>,
    target: v8::Local<v8::Object>,
) {
    scope.set_slot(Arc::new(AgentHub::default()));

    let start_fn = v8::Function::new(scope, agent_start_callback).unwrap();
    let key = v8::String::new(scope, "start").unwrap();
    target.set(scope, key.into(), start_fn.into());

    let broadcast_fn = v8::Function::new(scope, agent_broadcast_callback).unwrap();
    let key = v8::String::new(scope, "broadcast").unwrap();
    target.set(scope, key.into(), broadcast_fn.into());

    let get_report_fn = v8::Function::new(scope, agent_get_report_callback).unwrap();
    let key = v8::String::new(scope, "getReport").unwrap();
    target.set(scope, key.into(), get_report_fn.into());

    install_agent_sleep_and_clock(scope, target);
}

fn agent_start_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Some(hub) = scope.get_slot::<Arc<AgentHub>>().cloned() else {
        let msg = v8::String::new(scope, "$262.agent used before installation").unwrap();
        scope.throw_exception(msg.into());
        return;
    };
    let src = args.get(0).to_rust_string_lossy(scope);

    let (tx, rx) = std::sync::mpsc::channel::<BroadcastMsg>();
    hub.mailboxes.lock().unwrap().push(tx);

    std::thread::spawn(move || run_agent_thread(hub, rx, src));
}

fn agent_broadcast_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Some(hub) = scope.get_slot::<Arc<AgentHub>>().cloned() else {
        return;
    };
    let Ok(sab) = args.get(0).try_cast::<v8::SharedArrayBuffer>() else {
        let msg =
            v8::String::new(scope, "$262.agent.broadcast expects a SharedArrayBuffer").unwrap();
        scope.throw_exception(msg.into());
        return;
    };
    let id = args.get(1).number_value(scope).unwrap_or(0.0) as i32;
    let store = sab.get_backing_store();

    let mut mailboxes = hub.mailboxes.lock().unwrap();
    mailboxes.retain(|tx| tx.send((SendableBackingStore(store.clone()), id)).is_ok());
}

fn agent_get_report_callback(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Some(hub) = scope.get_slot::<Arc<AgentHub>>().cloned() else {
        return;
    };
    let next = hub.reports.lock().unwrap().pop_front();
    match next {
        Some(s) => {
            let v = v8::String::new(scope, &s).unwrap();
            rv.set(v.into());
        }
        None => rv.set_null(),
    }
}

/// Per-agent-isolate state for the callback registered via
/// `$262.agent.receiveBroadcast(fn)`, and the flag `$262.agent.leaving()`
/// sets to tell `run_agent_thread`'s loop to stop.
#[derive(Default)]
struct AgentSideState {
    receive_broadcast: std::cell::RefCell<Option<v8::Global<v8::Function>>>,
    leaving: std::cell::Cell<bool>,
}

/// Runs one `$262.agent.start(script)` agent: a bare isolate + context on
/// its own OS thread (isolates aren't `Send`, so this can't share the
/// caller's). Evaluates `script`, then services broadcasts (invoking any
/// `receiveBroadcast` callback the script registered) until `leaving()` is
/// called, the channel closes, or `AGENT_MAX_LIFETIME` elapses.
fn run_agent_thread(hub: Arc<AgentHub>, rx: std::sync::mpsc::Receiver<BroadcastMsg>, src: String) {
    ensure_v8_initialized();
    let mut isolate = v8::Isolate::new(
        v8::Isolate::create_params().array_buffer_allocator(shared_array_buffer_allocator()),
    );
    isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);

    let scope = std::pin::pin!(v8::HandleScope::new(&mut isolate));
    let mut scope = scope.init();
    let context = v8::Context::new(&scope, Default::default());
    let mut scope = v8::ContextScope::new(&mut scope, context);

    scope.set_slot(hub.clone());
    scope.set_slot(Rc::new(AgentSideState::default()));

    let global = scope.get_current_context().global(&scope);
    let dollar262 = v8::Object::new(&scope);
    let agent_obj = v8::Object::new(&scope);

    let recv_fn = v8::Function::new(&mut scope, agent_receive_broadcast_callback).unwrap();
    let key = v8::String::new(&scope, "receiveBroadcast").unwrap();
    agent_obj.set(&scope, key.into(), recv_fn.into());

    let report_fn = v8::Function::new(&mut scope, agent_report_callback).unwrap();
    let key = v8::String::new(&scope, "report").unwrap();
    agent_obj.set(&scope, key.into(), report_fn.into());

    let leaving_fn = v8::Function::new(&mut scope, agent_leaving_callback).unwrap();
    let key = v8::String::new(&scope, "leaving").unwrap();
    agent_obj.set(&scope, key.into(), leaving_fn.into());

    install_agent_sleep_and_clock(&mut scope, agent_obj);

    let key = v8::String::new(&scope, "agent").unwrap();
    dollar262.set(&scope, key.into(), agent_obj.into());
    let key = v8::String::new(&scope, "$262").unwrap();
    global.set(&scope, key.into(), dollar262.into());

    {
        v8::tc_scope!(let try_catch, &mut scope);
        if let Some(source) = v8::String::new(try_catch, &src) {
            match v8::Script::compile(try_catch, source, None) {
                Some(script) => {
                    if script.run(try_catch).is_none()
                        && let Some(exc) = try_catch.exception()
                    {
                        eprintln!(
                            "[test262 agent] script threw: {}",
                            exc.to_rust_string_lossy(try_catch)
                        );
                    }
                }
                None => {
                    if let Some(exc) = try_catch.exception() {
                        eprintln!(
                            "[test262 agent] parse error: {}",
                            exc.to_rust_string_lossy(try_catch)
                        );
                    }
                }
            }
        }
    }

    let deadline = std::time::Instant::now() + AGENT_MAX_LIFETIME;
    while let Some(remaining) = deadline.checked_duration_since(std::time::Instant::now()) {
        match rx.recv_timeout(remaining) {
            Ok((store, id)) => {
                let state = scope.get_slot::<Rc<AgentSideState>>().unwrap().clone();
                let callback = state.receive_broadcast.borrow().clone();
                if let Some(cb) = callback {
                    v8::tc_scope!(let try_catch, &mut scope);
                    let func = v8::Local::new(try_catch, &cb);
                    let sab = v8::SharedArrayBuffer::with_backing_store(try_catch, &store.0);
                    let id_val = v8::Number::new(try_catch, id as f64);
                    let recv = v8::undefined(try_catch);
                    if func
                        .call(try_catch, recv.into(), &[sab.into(), id_val.into()])
                        .is_none()
                        && let Some(exc) = try_catch.exception()
                    {
                        eprintln!(
                            "[test262 agent] receiveBroadcast threw: {}",
                            exc.to_rust_string_lossy(try_catch)
                        );
                    }
                }
                if scope
                    .get_slot::<Rc<AgentSideState>>()
                    .unwrap()
                    .leaving
                    .get()
                {
                    break;
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => break,
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

fn agent_receive_broadcast_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Some(state) = scope.get_slot::<Rc<AgentSideState>>().cloned() else {
        return;
    };
    let Ok(func) = args.get(0).try_cast::<v8::Function>() else {
        return;
    };
    *state.receive_broadcast.borrow_mut() = Some(v8::Global::new(scope.as_ref(), func));
}

fn agent_report_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    let Some(hub) = scope.get_slot::<Arc<AgentHub>>().cloned() else {
        return;
    };
    let msg = args.get(0).to_rust_string_lossy(scope);
    hub.reports.lock().unwrap().push_back(msg);
}

fn agent_leaving_callback(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    _rv: v8::ReturnValue,
) {
    if let Some(state) = scope.get_slot::<Rc<AgentSideState>>() {
        state.leaving.set(true);
    }
}

pub struct JsEngine {
    isolate: v8::OwnedIsolate,
    context: Option<v8::Global<v8::Context>>,
    _permissions: Arc<PermissionState>,
    timer_manager: Arc<TimerManager>,
    runtime_core: Mutex<Runtime>,
    inspector: Option<Arc<inspector::InspectorState>>,
    profiler: Option<Profiler>,
    profiler_interval_ms: u32,
    ws_pool: builtins::websocket::WsPool,
    server_mode: bool,
    // Whether caller_scope's promise hook is installed. Any installed
    // PromiseHook moves every promise in V8 off its fast path, so it is only
    // installed once a package-scoped rule exists (before that the hook
    // itself would return immediately anyway).
    promise_hook_installed: bool,
    // Whether the last run_event_loop() call found work beyond its first
    // turn (a `beforeExit` listener that scheduled something). See finish().
    had_work_after_before_exit: bool,
    // V8 manages its own heap independently of Rust's global allocator, so
    // switching that allocator (e.g. to mimalloc) has zero effect on V8's
    // memory footprint. Left unprompted, V8 grows its heap to whatever
    // high-water mark a burst of allocation reaches and never shrinks back
    // down on its own — measured as ~3.5KB of RSS retained per HTTP request
    // served, indefinitely, under sustained load (see bench/README.md).
    // `low_memory_notification()` is the only thing that tells V8 to
    // actually try to free memory; run_event_loop calls it on a throttle
    // (LOW_MEMORY_HINT_INTERVAL). While requests are being served it sends
    // a *moderate* pressure hint instead, which starts incremental marking
    // rather than a blocking full GC: the full GC stalled every connection
    // at once and was what pushed HTTP p99 latency past a second. The full
    // `low_memory_notification()` only runs once the loop is idle.
    last_low_memory_hint: std::time::Instant,
    // Backs the raw pointers handed to V8 `External` callback data (see
    // `builtins::NativeCtxRegistry`) so they're freed when the engine is.
    native_ctx: builtins::NativeCtxRegistry,
}

const LOW_MEMORY_HINT_INTERVAL: std::time::Duration = std::time::Duration::from_secs(1);

async fn sleep_or_wake(d: std::time::Duration, wake: &Option<Arc<tokio::sync::Notify>>) {
    match wake {
        Some(n) => {
            tokio::select! {
                _ = tokio::time::sleep(d) => {}
                _ = n.notified() => {}
            }
        }
        None => tokio::time::sleep(d).await,
    }
}

impl Drop for JsEngine {
    fn drop(&mut self) {
        caller_scope::uninstall(&self.isolate);
        gc::uninstall(&self.isolate);
        // Run Node-API finalizers for objects still alive and free the
        // per-function bridges, before the isolate is disposed (a disposed
        // isolate can no longer call into the addon). Environments that were
        // never torn down keep the addon library loaded, so this is safe.
        builtins::napi::teardown_isolate(&self.isolate);
    }
}

impl JsEngine {
    pub async fn new(permissions: Arc<PermissionState>) -> anyhow::Result<Self> {
        Self::new_full(permissions, None, None, None).await
    }

    pub async fn new_with_firewall(
        permissions: Arc<PermissionState>,
        firewall: Arc<Firewall>,
    ) -> anyhow::Result<Self> {
        Self::new_full(permissions, None, None, Some(firewall)).await
    }

    pub async fn new_with_inspector(
        permissions: Arc<PermissionState>,
        inspect_addr: Option<SocketAddr>,
    ) -> anyhow::Result<Self> {
        Self::new_full(permissions, inspect_addr, None, None).await
    }

    pub async fn new_with_firewall_and_inspector(
        permissions: Arc<PermissionState>,
        firewall: Arc<Firewall>,
        inspect_addr: Option<SocketAddr>,
    ) -> anyhow::Result<Self> {
        Self::new_full(permissions, inspect_addr, None, Some(firewall)).await
    }

    pub async fn new_with_profiler(
        permissions: Arc<PermissionState>,
        interval_ms: u32,
    ) -> anyhow::Result<Self> {
        Self::new_full(permissions, None, Some(interval_ms), None).await
    }

    async fn new_full(
        permissions: Arc<PermissionState>,
        inspect_addr: Option<SocketAddr>,
        prof_interval_ms: Option<u32>,
        firewall: Option<Arc<Firewall>>,
    ) -> anyhow::Result<Self> {
        let trace = std::env::var_os("VVVA_STARTUP_TRACE").is_some();
        let t0 = std::time::Instant::now();
        ensure_v8_initialized();
        if trace {
            eprintln!("[startup] ensure_v8_initialized: {:?}", t0.elapsed());
        }

        let t1 = std::time::Instant::now();
        let snapshot_blob = snapshot::load();
        let from_snapshot = snapshot_blob.is_some();
        let mut params =
            Isolate::create_params().array_buffer_allocator(shared_array_buffer_allocator());
        if let Some(blob) = snapshot_blob {
            params = params.snapshot_blob(blob.into());
        }
        let mut isolate = Isolate::new(params);
        if trace {
            eprintln!("[startup] Isolate::new: {:?}", t1.elapsed());
        }
        isolate.set_microtasks_policy(v8::MicrotasksPolicy::Explicit);
        // Native `import()` support for classic scripts (see the function's
        // docs). Must be registered before any context/script is created.
        isolate.set_host_import_module_dynamically_callback(host_import_module_dynamically);

        let timer_manager = TimerManager::new();
        let runtime_core = Mutex::new(Runtime::new((*permissions).clone()));

        let inspector = inspect_addr.map(inspector::start);
        let profiler = prof_interval_ms.map(|_| Profiler::new());

        let ws_pool: builtins::websocket::WsPool =
            std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));

        let mut engine = Self {
            isolate,
            context: None,
            _permissions: permissions.clone(),
            timer_manager: timer_manager.clone(),
            runtime_core,
            inspector,
            profiler,
            profiler_interval_ms: prof_interval_ms.unwrap_or(100),
            ws_pool: ws_pool.clone(),
            last_low_memory_hint: std::time::Instant::now(),
            server_mode: false,
            promise_hook_installed: false,
            had_work_after_before_exit: false,
            native_ctx: builtins::NativeCtxRegistry::default(),
        };

        engine.initialize(permissions, timer_manager, firewall, ws_pool, from_snapshot)?;

        Ok(engine)
    }

    fn initialize(
        &mut self,
        permissions: Arc<PermissionState>,
        timer_manager: Arc<TimerManager>,
        firewall: Option<Arc<Firewall>>,
        ws_pool: builtins::websocket::WsPool,
        from_snapshot: bool,
    ) -> anyhow::Result<()> {
        let inspector_state = self.inspector.clone();
        let interval_ms = self.profiler_interval_ms;
        let profiler = self.profiler.clone();

        rejection_tracker::install(&mut self.isolate);
        self.ensure_promise_hook();
        // SAFETY: cleared in Drop, before the isolate is disposed.
        let raw_isolate = unsafe { self.isolate.as_raw_isolate_ptr() };
        let mut handle_scope_storage = Box::pin(v8::HandleScope::new(&mut *self.isolate));
        let mut handle_scope = handle_scope_storage.as_mut().init();
        // The builtins context from the snapshot, when there is one; a clean
        // context (and the full bootstrap below) otherwise.
        let snapshot_context = if from_snapshot {
            v8::Context::from_snapshot(
                &handle_scope,
                snapshot::BUILTINS_CONTEXT,
                Default::default(),
            )
        } else {
            None
        };
        let from_snapshot = snapshot_context.is_some();
        let context =
            snapshot_context.unwrap_or_else(|| v8::Context::new(&handle_scope, Default::default()));
        self.context = Some(v8::Global::new(&handle_scope, context));
        caller_scope::install(raw_isolate, v8::Global::new(&handle_scope, context));
        let mut scope = v8::ContextScope::new(&mut handle_scope, context);
        caller_scope::install_bind_guard(&mut scope);

        let trace = std::env::var_os("VVVA_STARTUP_TRACE").is_some();
        let t = std::time::Instant::now();
        async_context::install(&mut scope, &permissions)?;
        if trace {
            eprintln!("[startup] async_context::install: {:?}", t.elapsed());
        }

        let t = std::time::Instant::now();
        // From a snapshot the context already holds the bootstrap scripts'
        // effects: install only natives and per-run state. Otherwise run
        // everything, recording the scripts if this process should build
        // the snapshot.
        let recording = !from_snapshot && snapshot::should_record();
        let mode = if from_snapshot {
            builtins::code_cache::BootMode::NativesOnly
        } else if recording {
            builtins::code_cache::BootMode::Record
        } else {
            builtins::code_cache::BootMode::Normal
        };
        let previous = builtins::code_cache::set_boot_mode(mode);
        let injected = builtins::inject_all(
            &mut scope,
            permissions,
            timer_manager,
            firewall,
            ws_pool,
            &mut self.native_ctx,
        );
        builtins::code_cache::set_boot_mode(previous);
        let recorded = builtins::code_cache::take_recorded();
        injected?;
        // `--expose-gc`: Node exposes `globalThis.gc()` with that flag.
        if node_flags::expose_gc() {
            gc::install(raw_isolate);
            gc::install_gc(&mut scope);
        }
        if recording {
            snapshot::build_in_background(recorded);
        }
        if trace {
            eprintln!("[startup] builtins::inject_all: {:?}", t.elapsed());
        }

        if let Some(state) = inspector_state {
            INSPECTOR_STATE_CELL.set(state).ok();
            let callback = v8::Function::new(
                &mut scope,
                move |_scope: &mut v8::PinScope,
                      _args: v8::FunctionCallbackArguments,
                      _rv: v8::ReturnValue| {
                    let s = INSPECTOR_STATE_CELL.get().unwrap().clone();
                    tokio::task::block_in_place(move || s.pause());
                },
            )
            .unwrap();
            let context = scope.get_current_context();
            let global = context.global(&scope);
            let key = v8::String::new(&scope, "__3va_debugger__").unwrap().into();
            global.set(&scope, key, callback.into());
        }

        if let (Some(js_src), Some(handle)) = (
            profiler
                .as_ref()
                .map(|_| profiler::profiler_js(interval_ms)),
            profiler.clone(),
        ) {
            PROFILER_HANDLE_CELL.set(handle).ok();
            let callback = v8::Function::new(
                &mut scope,
                move |scope: &mut v8::PinScope,
                      args: v8::FunctionCallbackArguments,
                      mut _rv: v8::ReturnValue| {
                    let ts = args.get(0).uint32_value(scope).unwrap_or(0);
                    let stack = args.get(1).to_rust_string_lossy(scope);
                    let label = args.get(2);
                    let lbl = if label.is_null_or_undefined() {
                        None
                    } else {
                        Some(label.to_rust_string_lossy(scope))
                    };
                    PROFILER_HANDLE_CELL
                        .get()
                        .unwrap()
                        .push_raw(ts as u64, &stack, lbl);
                },
            )
            .unwrap();
            let context = scope.get_current_context();
            let global = context.global(&scope);
            let key = v8::String::new(&scope, "__profilerPush").unwrap().into();
            global.set(&scope, key, callback.into());

            let src = v8::String::new(&scope, &js_src).unwrap();
            let _ = v8::Script::compile(&scope, src, None).and_then(|s| s.run(&scope));
        }

        Ok(())
    }

    pub async fn drain_ws_connections(&self) {
        let pool = self.ws_pool.clone();
        tokio::task::spawn_blocking(move || {
            builtins::websocket::drain_ws_pool(&pool, std::time::Duration::from_secs(30));
        })
        .await
        .ok();
    }

    pub async fn eval(&mut self, code: &str) -> anyhow::Result<()> {
        let code = code.to_string();
        let context_global = self.context.clone().expect("engine not initialized");
        let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &context_global);
        let mut scope = v8::ContextScope::new(&mut scope, context);
        v8::tc_scope!(let try_catch, &mut scope);
        let source = v8::String::new(try_catch, &code).unwrap();
        let script = match v8::Script::compile(try_catch, source, None) {
            Some(s) => s,
            None => {
                let text = try_catch
                    .exception()
                    .map(|e| e.to_rust_string_lossy(try_catch))
                    .unwrap_or_else(|| "unknown error".to_string());
                return Err(anyhow::anyhow!("[{}] {text}", EvalPhase::Parse));
            }
        };
        match script.run(try_catch) {
            Some(_) => Ok(()),
            None => {
                let text = try_catch
                    .exception()
                    .map(|e| e.to_rust_string_lossy(try_catch))
                    .unwrap_or_else(|| "unknown error".to_string());
                Err(anyhow::anyhow!("[{}] {text}", EvalPhase::Runtime))
            }
        }
    }

    /// Installs `globalThis.__native_createRealm`, the native primitive
    /// behind test262's `$262.createRealm()`: creates a brand new
    /// `v8::Context` in this same isolate — fresh intrinsics (its own
    /// Array/Object/Error/etc, distinct by identity from the caller's) —
    /// and returns `{ global, evalScript }` for it. Realms are kept alive
    /// in an isolate-slot registry for the engine's lifetime so returned
    /// handles don't dangle once this call returns.
    pub async fn install_test262_realm_support(&mut self) -> anyhow::Result<()> {
        let context_global = self.context.clone().expect("engine not initialized");
        let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &context_global);
        let mut scope = v8::ContextScope::new(&mut scope, context);
        install_realm_support(&mut scope);
        Ok(())
    }

    /// Installs `$262.agent` support for the test262 runner: creates a
    /// fresh `globalThis.__native_agent` object with `start`/`broadcast`/
    /// `getReport`/`sleep`/`monotonicNow` bound to real cross-thread
    /// primitives (see the `$262.agent` module comment near `AgentHub`).
    pub async fn install_test262_agent_support(&mut self) -> anyhow::Result<()> {
        let context_global = self.context.clone().expect("engine not initialized");
        let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &context_global);
        let mut scope = v8::ContextScope::new(&mut scope, context);

        let global = scope.get_current_context().global(&scope);
        let agent_obj = v8::Object::new(&scope);
        install_agent_main(&mut scope, agent_obj);
        let key = v8::String::new(&scope, "__native_agent").unwrap();
        global.set(&scope, key.into(), agent_obj.into());
        Ok(())
    }

    pub async fn eval_to_string(&mut self, code: &str) -> anyhow::Result<String> {
        let code = code.to_string();
        let context_global = self.context.clone().expect("engine not initialized");
        let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &context_global);
        let scope = v8::ContextScope::new(&mut scope, context);
        let source = v8::String::new(&scope, &code).unwrap();
        let script = v8::Script::compile(&scope, source, None)
            .ok_or_else(|| anyhow::anyhow!("compile error"))?;
        let result = script
            .run(&scope)
            .ok_or_else(|| anyhow::anyhow!("execution error"))?;
        Ok(result.to_rust_string_lossy(&scope))
    }

    pub async fn idle(&mut self) {
        pump_v8_platform_tasks(&self.isolate);
        self.isolate.perform_microtask_checkpoint();
    }

    /// Fires any expired `setTimeout`/`setInterval` callbacks a script
    /// registered, running the JS side of each timer. `idle()` only drains
    /// V8 platform tasks and microtasks — it never advances the timer wheel —
    /// so async work that is paced by `setTimeout` (common in
    /// test262 `flags: [async]` cases) needs this called in its own poll
    /// loop to make progress.
    pub async fn pump_timers(&mut self) -> anyhow::Result<()> {
        let tm = self.timer_manager.clone();
        let context_global = self.context.clone().expect("engine not initialized");
        let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &context_global);
        let mut scope = v8::ContextScope::new(&mut scope, context);
        builtins::timers::TimerManager::fire_pending(&mut scope, tm)
    }

    pub async fn with_scope<R>(
        &mut self,
        f: impl FnOnce(&mut v8::ContextScope<v8::HandleScope>, &mut builtins::NativeCtxRegistry) -> R,
    ) -> R {
        let context_global = self.context.clone().expect("engine not initialized");
        let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
        let mut scope = scope.init();
        let context = v8::Local::new(&scope, &context_global);
        let mut scope = v8::ContextScope::new(&mut scope, context);
        f(&mut scope, &mut self.native_ctx)
    }

    pub async fn eval_file_with_args(
        &mut self,
        path: &Path,
        args: &[String],
    ) -> anyhow::Result<()> {
        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let filename = canonical.to_string_lossy().to_string();
        let script_arg = filename.replace('\\', "\\\\").replace('"', "\\\"");
        let extra: String = args
            .iter()
            .map(|a| format!(", \"{}\"", a.replace('\\', "\\\\").replace('"', "\\\"")))
            .collect();
        let inject = format!(
            "if (globalThis.process && Array.isArray(globalThis.process.argv)) \
             {{ globalThis.process.argv = [globalThis.process.argv[0], \"{script_arg}\"{extra}]; }}"
        );
        self.eval(&inject).await?;
        self.eval_file(path).await
    }

    pub async fn eval_file(&mut self, path: &Path) -> anyhow::Result<()> {
        let source = std::fs::read_to_string(path)?;

        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("");
        // Like Node's module detection, a file whose only module syntax is a top-level
        // `await` is an ES module. Entry file only: parsing every required CJS file that
        // mentions `await` would cost startup time.
        let is_esm = ext == "mjs"
            || is_esm_source(&source)
            || (ext != "cjs" && transpiler::has_top_level_await(&source));
        let transpiled: String = if is_esm {
            // Top-level await is handled inside transpile_to_cjs (async IIFE).
            transpiler::transpile_to_cjs(&source, matches!(ext, "tsx" | "jsx"))
        } else {
            match ext {
                "tsx" | "jsx" => transpiler::transpile_jsx(&source),
                "ts" | "mts" | "cts" => transpiler::transpile(&source),
                _ => {
                    if transpiler::looks_like_jsx(&source) {
                        transpiler::transpile_js(&source)
                    } else {
                        source
                    }
                }
            }
        };

        // ES module entry: load its static imports first and, if one is still waiting on a
        // top-level await, run the body only once it settles (async module graph).
        let transpiled = if is_esm {
            let specs = transpiler::esm_top_requires(&transpiled);
            if specs.is_empty() {
                transpiled
            } else {
                let list = serde_json::to_string(&specs).unwrap_or_else(|_| "[]".into());
                format!(
                    "(function(){{ var __p = globalThis.__esmEntryPreload({list}); \
                     var __b = function(){{\n{transpiled}\n}}; if (__p) __p.then(__b); else __b(); }})();"
                )
            }
        } else {
            transpiled
        };

        let code = if self.inspector.is_some() {
            inspector::rewrite_debugger_statements(&transpiled).into_owned()
        } else {
            transpiled
        };

        let canonical = path.canonicalize().unwrap_or_else(|_| path.to_path_buf());
        let filename = canonical.to_string_lossy().to_string();
        let dirname = canonical
            .parent()
            .map(|p| p.to_string_lossy().to_string())
            .unwrap_or_default();

        let meta_url = url::Url::from_file_path(&canonical)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| format!("file://{}", filename.replace('\\', "/")));

        // The file passed to `3va run`/`3va start` is the program the user
        // explicitly chose to execute — even when it physically lives under
        // `node_modules/<pkg>` (e.g. a real npm/yarn `.bin` symlink target
        // like `node_modules/react-native/cli.js`). `__pkgScopeFor()` in
        // modules.rs derives permission scope purely from path shape, so
        // without this it would sandbox the entry script itself as if it
        // were merely a transitively-required dependency of some other app.
        // Record the entry's own node_modules package name (if any) so the
        // require() wrapper can treat that one scope as an alias for "."
        // — every *other* dependency the entry script pulls in is still
        // scoped normally.
        let entry_pkg_scope = entry_package_scope(&dirname);
        caller_scope::set_entry_scope(entry_pkg_scope.clone());

        let code = transpiler::replace_import_meta(&code);
        // A CommonJS entry is compiled as a module (see below): a shebang or a
        // BOM are only valid at the beginning of a script.
        let code = if is_esm {
            code
        } else {
            prepare_cjs_source(&code)
        };

        // CommonJS entry point: Node compiles the entry file as a *module* —
        // the file body is the body of a function with the module's
        // parameters (`exports, require, module, __filename, __dirname`).
        // Running it as a bare script leaks `var`/`const`/`let` into the global
        // scope, and a top-level `const` then shadows a global for *every*
        // dependency loaded afterwards (`const { setTimeout } = require('timers/promises')`
        // in `server.js` used to break `setTimeout` in every module it pulled in).
        // It also makes a top-level `return` a SyntaxError, which Node allows
        // in a CommonJS file. ES module entries keep the module semantics.

        {
            let context_global = self.context.clone().expect("engine not initialized");
            let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
            let mut scope = scope.init();
            let context = v8::Local::new(&scope, &context_global);
            let mut scope = v8::ContextScope::new(&mut scope, context);

            let f = filename.replace('\\', "\\\\").replace('\'', "\\'");
            let d = dirname.replace('\\', "\\\\").replace('\'', "\\'");
            let u = meta_url.replace('\\', "\\\\").replace('\'', "\\'");
            let entry_scope_js = match &entry_pkg_scope {
                Some(name) => format!("'{}'", name.replace('\\', "\\\\").replace('\'', "\\'")),
                None => "null".to_string(),
            };

            let setup = format!(
                "globalThis.__vvva_entry_scope = {entry_scope_js};\
             globalThis.__filename = '{f}'; globalThis.__dirname = '{d}';\
             globalThis.__vvva_meta_url__ = '{u}';\
             globalThis.__vvva_meta_env__ = (typeof process !== 'undefined' ? \
                Object.assign(Object.create(null), \
                 {{ MODE: (process.env && process.env.NODE_ENV) || 'production', \
                    PROD: (process.env && process.env.NODE_ENV) !== 'development', \
                    DEV:  (process.env && process.env.NODE_ENV) === 'development', \
                    SSR:  true, \
                    BASE_URL: '/' }}, (typeof globalThis.__vvva_env_raw__ !== 'undefined') \
                       ? globalThis.__vvva_env_raw__ : (process.env || {{}})) : \
                {{ MODE: 'production', PROD: true, DEV: false, SSR: true, BASE_URL: '/' }});\
             if (typeof globalThis.__vvva_meta_resolve__ === 'undefined') \
                globalThis.__vvva_meta_resolve__ = function(s) {{ return require.resolve(s); }};\
             if (typeof globalThis.__vvva_meta_glob__ === 'undefined') \
                globalThis.__vvva_meta_glob__ = function() {{ return {{}}; }};\
             globalThis.__vvva_import_meta__ = {{url: globalThis.__vvva_meta_url__, env: globalThis.__vvva_meta_env__, hot: undefined, glob: globalThis.__vvva_meta_glob__, resolve: globalThis.__vvva_meta_resolve__, require: globalThis.require, dirname: globalThis.__dirname, filename: globalThis.__filename, main: false}};\
             if (globalThis.process && Array.isArray(globalThis.process.argv) \
             && globalThis.process.argv.length < 2) \
             {{ globalThis.process.argv.push('{f}'); }}\
             if (typeof globalThis.require !== 'undefined') {{ \
               var __vvva_entry_module__ = {{ \
                 id: '.', filename: '{f}', path: '{d}', loaded: false, \
                 exports: {{}}, parent: null, children: [], \
                 paths: {paths_js}, \
                 require: function (id) {{ return globalThis.require(id); }} \
               }}; \
               globalThis.__vvva_entry_module__ = __vvva_entry_module__; \
               globalThis.require.main = __vvva_entry_module__; \
               globalThis.module = __vvva_entry_module__; \
               globalThis.exports = __vvva_entry_module__.exports; \
               if (globalThis.__loadedModules) {{ \
                 globalThis.__loadedModules['{f}'] = __vvva_entry_module__; \
               }} \
             }}",
                f = f,
                d = d,
                u = u,
                paths_js = module_paths_js(&dirname),
            );

            let setup_src = v8::String::new(&scope, &setup).unwrap();
            let _ = v8::Script::compile(&scope, setup_src, None).and_then(|s| s.run(&scope));

            // The module's arguments, read before the try/catch scope takes
            // the scope: `this === module.exports`, as in Node.
            let global = scope.get_current_context().global(&scope);
            let module_key = v8::String::new(&scope, "__vvva_entry_module__").unwrap();
            let module_value: v8::Local<v8::Value> = global
                .get(&scope, module_key.into())
                .unwrap_or_else(|| v8::undefined(&scope).into());
            let module_object = module_value.to_object(&scope);
            let exports_key = v8::String::new(&scope, "exports").unwrap();
            let exports_value: v8::Local<v8::Value> = module_object
                .as_ref()
                .and_then(|m| m.get(&scope, exports_key.into()))
                .unwrap_or_else(|| v8::undefined(&scope).into());
            let require_key = v8::String::new(&scope, "require").unwrap();
            let require_value: v8::Local<v8::Value> = global
                .get(&scope, require_key.into())
                .unwrap_or_else(|| v8::undefined(&scope).into());
            let filename_value: v8::Local<v8::Value> =
                v8::String::new(&scope, &filename).unwrap().into();
            let dirname_value: v8::Local<v8::Value> =
                v8::String::new(&scope, &dirname).unwrap().into();

            let code_src = v8::String::new(&scope, &code).unwrap();
            v8::tc_scope!(let try_catch, &mut scope);
            if is_esm {
                let script = match v8::Script::compile(try_catch, code_src, None) {
                    Some(s) => s,
                    None => {
                        let text = try_catch
                            .exception()
                            .map(|e| e.to_rust_string_lossy(try_catch))
                            .unwrap_or_else(|| "unknown error".to_string());
                        return Err(anyhow::anyhow!("[{}] {text}", EvalPhase::Parse));
                    }
                };
                if script.run(try_catch).is_none() {
                    let text = try_catch
                        .exception()
                        .map(|e| format_uncaught(try_catch, e))
                        .unwrap_or_else(|| "unknown error".to_string());
                    return Err(anyhow::anyhow!("[{}] {text}", EvalPhase::Runtime));
                }
            } else {
                // The CommonJS module function, compiled the way Node compiles
                // it: the file's own text is the body of a function with the
                // module's parameters, and the script origin carries the file
                // name. A stack trace then points at the file with the line
                // and column of the source, and the frame is the module's
                // (an anonymous function called on the module's exports, like
                // in Node: `Object.<anonymous>`).
                let params = ["exports", "require", "module", "__filename", "__dirname"];
                let param_handles: Vec<v8::Local<v8::String>> = params
                    .iter()
                    .map(|p| v8::String::new(try_catch, p).unwrap())
                    .collect();
                let resource: v8::Local<v8::Value> =
                    v8::String::new(try_catch, &filename).unwrap().into();
                let origin = v8::ScriptOrigin::new(
                    try_catch, resource, 0, 0, false, -1, None, false, false, false, None,
                );
                let mut source = v8::script_compiler::Source::new(code_src, Some(&origin));
                let compiled = v8::script_compiler::compile_function(
                    try_catch,
                    &mut source,
                    &param_handles,
                    &[],
                    v8::script_compiler::CompileOptions::EagerCompile,
                    v8::script_compiler::NoCacheReason::NoReason,
                );
                let Some(compiled) = compiled else {
                    let text = try_catch
                        .exception()
                        .map(|e| e.to_rust_string_lossy(try_catch))
                        .unwrap_or_else(|| "unknown error".to_string());
                    return Err(anyhow::anyhow!("[{}] {text}", EvalPhase::Parse));
                };
                let args = [
                    exports_value,
                    require_value,
                    module_value,
                    filename_value,
                    dirname_value,
                ];
                if compiled.call(try_catch, exports_value, &args).is_none() {
                    let text = try_catch
                        .exception()
                        .map(|e| format_uncaught(try_catch, e))
                        .unwrap_or_else(|| "unknown error".to_string());
                    return Err(anyhow::anyhow!("[{}] {text}", EvalPhase::Runtime));
                }
                // The module is loaded now, as in Node.
                if let Some(module_object) = &module_object {
                    let loaded_key = v8::String::new(try_catch, "loaded").unwrap();
                    let _ = module_object.set(
                        try_catch,
                        loaded_key.into(),
                        v8::Boolean::new(try_catch, true).into(),
                    );
                }
            }
        }

        let __t = std::time::Instant::now();
        self.run_event_loop().await?;
        if std::env::var_os("VVVA_STARTUP_TRACE").is_some() {
            eprintln!("[startup] eval_file run_event_loop: {:?}", __t.elapsed());
        }

        Ok(())
    }

    /// Call before eval_file_with_args for long-running servers (3va dev).
    /// Removes the iteration cap so the event loop runs until process.exit() or SIGINT.
    /// Ends a script run the way Node does once its event loop is empty:
    /// emits `beforeExit` (running the loop again for as long as listeners
    /// keep scheduling work), then `exit`, and returns `process.exitCode`.
    pub async fn finish(&mut self) -> anyhow::Result<i32> {
        const EMIT_BEFORE_EXIT: &str = "(function () { var p = globalThis.process; \
            if (!p || typeof p.emit !== 'function' || p._exiting) return 'false'; \
            if (typeof p.listenerCount === 'function' && p.listenerCount('beforeExit') === 0) return 'false'; \
            p.emit('beforeExit', p.exitCode | 0); return 'true'; })()";
        // Bounded like Node's own guard against a listener that always
        // reschedules: each round needs real new work to continue.
        for _ in 0..1000 {
            if self.eval_to_string(EMIT_BEFORE_EXIT).await? != "true" {
                break;
            }
            self.run_event_loop().await?;
            if !self.had_work_after_before_exit {
                break;
            }
        }
        let code = self
            .eval_to_string(
                "(globalThis.process && typeof process.__emitExit === 'function') \
                 ? String(process.__emitExit()) : '0'",
            )
            .await?;
        let code = code.trim().parse().unwrap_or(0);
        // Node's default `--unhandled-rejections=throw`: an unhandled rejection
        // makes the process fail even if the script left `exitCode` at 0.
        if code == 0 && rejection_tracker::had_unhandled() {
            return Ok(1);
        }
        Ok(code)
    }

    pub fn set_server_mode(&mut self, enabled: bool) {
        self.server_mode = enabled;
    }

    /// Delivers a process signal event (`SIGTERM`, `SIGINT`) to the listeners
    /// the script registered, as Node does when the signal arrives.
    ///
    /// Returns whether there was a listener. Node disables the default action
    /// of the signal when a listener exists: the application decides when to
    /// exit, and the runtime must keep its event loop running.
    pub async fn emit_process_signal(&mut self, signal: &str) -> anyhow::Result<bool> {
        let src = format!(
            "(function () {{ var p = globalThis.process; \
             if (!p || typeof p.listenerCount !== 'function' || \
             p.listenerCount({signal:?}) === 0) return 'false'; \
             if (typeof p.emit === 'function') p.emit({signal:?}, {signal:?}); \
             return 'true'; }})()"
        );
        Ok(self.eval_to_string(&src).await?.trim() == "true")
    }

    /// Installs caller_scope's promise hook the first time package-scoped
    /// rules are active. Rules are normally set before the engine is
    /// created; the event loop re-checks in case they are added later.
    fn ensure_promise_hook(&mut self) {
        if !self.promise_hook_installed && vvva_permissions::scoped_rules_active() {
            caller_scope::install_promise_hook(&mut self.isolate);
            self.promise_hook_installed = true;
        }
    }

    pub async fn run_event_loop(&mut self) -> anyhow::Result<()> {
        // An open `http.createServer()`/`net.createServer()` listener needs
        // to keep this loop alive indefinitely too, exactly like
        // `server_mode` — "waiting for the next connection" is real pending
        // work even though it never shows up as a timer or task.
        let has_listener = || {
            builtins::http_server::has_active_listeners() || builtins::tcp::has_active_listeners()
        };
        let has_child = builtins::child_process::has_active_children;
        // Bare cap for a script with no listener/child/server_mode at any
        // point — a runaway-timer safety net, not a budget for real work.
        const BOUNDED_MAX_ITERATIONS: usize = 100_000;
        let mut iterations = 0usize;
        let mut busy_since_hint = false;
        // Woken by HTTP connection tasks as soon as a request is parsed, so
        // the sleeps below end early instead of waiting out their timeout.
        let http_wake = builtins::http_server::wake_handle(&self.isolate);

        // A do-while, not a while: callers' eval()/eval_to_string() don't
        // perform their own microtask checkpoint, so this loop's body needs
        // to run at least once per call to flush microtasks queued by
        // synchronous script (e.g. a promise rejected by an AbortController
        // fired before this loop ever saw a pending timer). Looping further
        // is still gated on real pending work, not a hardcoded flag.
        loop {
            iterations += 1;
            self.ensure_promise_hook();

            let tm = self.timer_manager.clone();
            {
                let context_global = self.context.clone().expect("engine not initialized");
                let scope = std::pin::pin!(v8::HandleScope::new(&mut *self.isolate));
                let mut scope = scope.init();
                let context = v8::Local::new(&scope, &context_global);
                let mut scope = v8::ContextScope::new(&mut scope, context);
                // Node drains microtasks at the end of each JS stack turn,
                // before the next task. `eval()` doesn't checkpoint, so a
                // callback queued with `queueMicrotask()` during eval must be
                // drained here: otherwise a timer that is already due (fast
                // normal build, or a slow ASan build) observes the state before
                // the callback runs. Keep the checkpoint after the timers too,
                // for microtasks queued by the timer callbacks themselves.
                scope.perform_microtask_checkpoint();
                builtins::timers::TimerManager::fire_pending(&mut scope, tm)?;
                if builtins::http_server::dispatch_ready(&mut scope)? {
                    busy_since_hint = true;
                }
            }
            builtins::napi::drain_async_completions();
            pump_v8_platform_tasks(&self.isolate);
            self.isolate.perform_microtask_checkpoint();
            rejection_tracker::report_pending();

            if self.last_low_memory_hint.elapsed() >= LOW_MEMORY_HINT_INTERVAL {
                if busy_since_hint {
                    self.isolate
                        .memory_pressure_notification(v8::MemoryPressureLevel::Moderate);
                } else {
                    self.isolate.low_memory_notification();
                }
                busy_since_hint = false;
                self.last_low_memory_hint = std::time::Instant::now();
            }

            let expired = self.runtime_core.lock().unwrap().poll_timers();
            for timer in expired {
                (timer.callback)();
                if timer.repeating
                    && let Some(interval) = timer.interval
                {
                    self.runtime_core
                        .lock()
                        .unwrap()
                        .set_timeout(interval, timer.callback);
                }
            }

            tokio::task::yield_now().await;

            // Recomputed every iteration — a listener/child/server_mode that
            // only becomes true partway through the script (e.g. a CLI that
            // spawns a build subprocess after several awaited steps) must
            // still lift the iteration cap from here on. Computing this once
            // up front (the old `max_iterations`) let a slow-to-appear child
            // process get silently abandoned once the bounded cap was hit,
            // even while `still_pending` below was reporting real work —
            // exactly the `3va run .../cli.js -- run-android` bug where the
            // whole process exited cleanly mid-Gradle-build.
            // In-flight native async work (napi_queue_async_work) is real pending
            // work too: it must not be cut off by the iteration cap, or a script
            // whose only pending thing is e.g. `bcrypt.hash(..., 10)` exits
            // before its callback ever runs.
            let unlimited = self.server_mode
                || has_listener()
                || has_child()
                || builtins::napi::has_pending_native_async()
                || builtins::fetch::has_pending();
            // Not `has_pending_background_tasks()`: it counts any V8 job
            // (concurrent GC, compiles) and kept processes alive polling for
            // as long as one lingered. Async WebAssembly compiles keep the
            // loop alive with a timer instead (see timers.rs).
            let still_pending = self.timer_manager.has_pending()
                || self.runtime_core.lock().unwrap().pending_task_count() > 0
                || builtins::napi::has_pending_native_async()
                || builtins::fetch::has_pending()
                || has_listener()
                || has_child();
            if !still_pending || (!unlimited && iterations >= BOUNDED_MAX_ITERATIONS) {
                // More than one turn means something kept the loop alive.
                self.had_work_after_before_exit = iterations > 1;
                break;
            }

            // Checked before sleeping: a script with nothing left to do used
            // to sleep one more tick (1 ms or more) before noticing.
            let next_js = self.timer_manager.next_expiry();
            let next_rust = self.runtime_core.lock().unwrap().next_timer_duration();
            let wait = match (next_js, next_rust) {
                (Some(a), Some(b)) => Some(a.min(b)),
                (Some(a), None) => Some(a),
                (None, Some(b)) => Some(b),
                (None, None) => None,
            };

            if builtins::http_server::has_ready(&self.isolate) {
                // More queued requests than one batch: go straight round.
            } else if let Some(wait) = wait
                && wait > std::time::Duration::ZERO
            {
                sleep_or_wake(wait.min(std::time::Duration::from_millis(50)), &http_wake).await;
            } else if wait.is_none() {
                // Also while native async work is in flight: skipping the sleep
                // there made this loop spin at full speed (and burn through the
                // iteration cap) instead of waiting for the worker thread.
                sleep_or_wake(std::time::Duration::from_millis(1), &http_wake).await;
            }
        }

        Ok(())
    }

    pub async fn take_profiler(&self) -> Option<Profiler> {
        self.profiler.clone()
    }

    pub fn is_profiling(&self) -> bool {
        self.profiler.is_some()
    }

    pub async fn take_heap_snapshot(&mut self) -> anyhow::Result<String> {
        // V8's own heap profiler — real nodes/edges/strings for every live
        // object, not a hand-rolled stub. It streams the serialized
        // .heapsnapshot JSON (Chrome DevTools format) as byte chunks that
        // just need concatenating.
        let mut buf: Vec<u8> = Vec::new();
        self.isolate.take_heap_snapshot(|chunk| {
            buf.extend_from_slice(chunk);
            true
        });
        Ok(std::string::String::from_utf8(buf)?)
    }
}

/// Mirrors `__pkgScopeFor()` in `builtins/modules.rs`: the innermost
/// `node_modules/<pkg>` (or `node_modules/@scope/pkg`) segment in `dir`, or
/// `None` when `dir` isn't inside any `node_modules` (the app's own code —
/// `__pkgScopeFor` returns `'.'` in that case).
fn entry_package_scope(dir: &str) -> Option<std::string::String> {
    let mut last = None;
    let mut rest = dir;
    while let Some(idx) = rest
        .find("node_modules/")
        .or_else(|| rest.find("node_modules\\"))
    {
        let after = &rest[idx + "node_modules/".len()..];
        let mut seg = after.split(['/', '\\']);
        let first = seg.next().unwrap_or("");
        let pkg = if let Some(name) = first.strip_prefix('@') {
            let second = seg.next().unwrap_or("");
            if second.is_empty() {
                first.to_string()
            } else {
                format!("@{name}/{second}")
            }
        } else {
            first.to_string()
        };
        if !pkg.is_empty() {
            last = Some(pkg);
        }
        rest = after;
    }
    last
}

fn is_esm_source(code: &str) -> bool {
    let mut in_block_comment = false;
    for line in code.lines() {
        let trimmed = line.trim();
        if in_block_comment {
            if trimmed.contains("*/") {
                in_block_comment = false;
            }
            continue;
        }
        if trimmed.is_empty() || trimmed.starts_with("//") {
            continue;
        }
        if trimmed.starts_with("/*") {
            in_block_comment = true;
            continue;
        }
        if trimmed.starts_with("import ")
            || trimmed.starts_with("import{")
            || trimmed.starts_with("export ")
            || trimmed.starts_with("export{")
            || trimmed.starts_with("export default")
        {
            return true;
        }
    }
    false
}

/// Wrap a CommonJS entry file in Node's module wrapper.
///
/// Node compiles the entry point as a module: the file body is the body of
/// `(function (exports, require, module, __filename, __dirname) { … })`, called
/// with `this === module.exports`. The prefix is prepended to the *first line*
/// of the body (as Node does) so the line numbers of the original file survive
/// in stack traces.
/// The report of an uncaught exception, in Node's shape: the file and the
/// line, the line of code and the caret under it, then the error and its
/// stack.
///
/// ```text
/// /app/server.js:12
/// throw new Error('boom');
/// ^
///
/// Error: boom
///     at Object.<anonymous> (/app/server.js:12:7)
/// ```
fn format_uncaught(scope: &mut v8::PinScope, exception: v8::Local<v8::Value>) -> String {
    let text = exception.to_rust_string_lossy(scope);
    let message = v8::Exception::create_message(scope, exception);
    let mut out = String::new();
    if let Some(resource) = message.get_script_resource_name(scope) {
        let resource = resource.to_rust_string_lossy(scope);
        if let Some(line) = message.get_line_number(scope) {
            let column = message.get_start_column();
            // A transpiled module (an ES module, JSX, TypeScript) is compiled
            // from a rewritten source: map the position back to the file the
            // user wrote, so the report names its line and shows its text.
            let mapped =
                crate::transpiler::apply_source_map(&resource, line as u32, column as u32 + 1);
            let (report_file, report_line, report_column, mapped) = match mapped {
                Some((source, line, column)) => (source, line, column.saturating_sub(1), true),
                None => (resource, line as u32, column as u32, false),
            };
            out.push_str(&format!("{report_file}:{report_line}\n"));
            // The line of the file on disk, when the position is the one of
            // the file. A transpiled module has no accurate map (its
            // transformed source is re-printed), so V8's line is the honest
            // one there.
            let original_line = if mapped {
                std::fs::read_to_string(&report_file).ok().and_then(|text| {
                    text.lines()
                        .nth(report_line.saturating_sub(1) as usize)
                        .map(str::to_string)
                })
            } else {
                None
            };
            let source_line = original_line.or_else(|| {
                message
                    .get_source_line(scope)
                    .map(|line| line.to_rust_string_lossy(scope))
            });
            if let Some(source_line) = source_line {
                out.push_str(&source_line);
                out.push('\n');
                let caret: String = source_line
                    .chars()
                    .take(report_column as usize)
                    .map(|c| if c == '\t' { '\t' } else { ' ' })
                    .collect();
                out.push_str(&caret);
                out.push_str("^\n");
            }
            out.push('\n');
        }
    }
    out.push_str(&text);
    // The stack, like Node: the error's own `stack` (3va builds it in
    // `Error.prepareStackTrace`, with the file and the position of every
    // frame). It already starts with the message, so it replaces it.
    if let Some(object) = exception.to_object(scope) {
        let key = v8::String::new(scope, "stack").unwrap();
        if let Some(stack) = object.get(scope, key.into()) {
            let stack = stack.to_rust_string_lossy(scope);
            if !stack.is_empty() {
                out.truncate(out.len() - text.len());
                out.push_str(&stack);
            }
        }
    }
    out
}

/// Prepare a CommonJS source for the module wrapper: V8 only accepts `#!`
/// at the very beginning of a *script* and a UTF-8 BOM only at the very
/// beginning of a file, and the body of a module is neither. Node does the
/// same (`stripShebang`, `stripBOM`); the shebang becomes a comment, so the
/// line numbers do not shift.
fn prepare_cjs_source(code: &str) -> String {
    let code = code.strip_prefix('\u{feff}').unwrap_or(code);
    match code.strip_prefix("#!") {
        Some(rest) => format!("//{}", rest),
        None => code.to_string(),
    }
}

/// The `module.paths` of the entry module: the `node_modules` directories Node
/// would look up, from the file's own directory up to the root.
fn module_paths_js(dirname: &str) -> String {
    let mut dirs: Vec<String> = Vec::new();
    let mut cur = std::path::Path::new(dirname);
    loop {
        if let Some(name) = cur.file_name().and_then(|n| n.to_str())
            && name != "node_modules"
        {
            dirs.push(cur.join("node_modules").to_string_lossy().to_string());
        }
        match cur.parent() {
            Some(p) => cur = p,
            None => break,
        }
    }
    let list = dirs
        .iter()
        .map(|d| format!("'{}'", d.replace('\\', "\\\\").replace('\'', "\\'")))
        .collect::<Vec<_>>()
        .join(",");
    format!("[{list}]")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_engine_initialization() {
        let permissions = Arc::new(PermissionState::new());
        let engine = JsEngine::new(permissions).await;
        assert!(engine.is_ok(), "Engine failed to initialize");
    }

    #[tokio::test]
    async fn test_engine_evaluation() {
        let permissions = Arc::new(PermissionState::new());
        let mut engine = JsEngine::new(permissions).await.unwrap();

        let result = engine.eval("const x = 1 + 1;").await;
        assert!(result.is_ok());

        let error_result = engine.eval("const x = ;").await;
        assert!(error_result.is_err());
    }
}
