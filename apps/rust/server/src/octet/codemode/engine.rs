//! One QuickJS VM under wasmtime, driven the way PiG's codemode/vmdriver.go drives it under wazero: the same
//! quickjs.wasm and prelude.js, the same host imports, so a script means what it means in Go.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::Receiver;
use std::sync::{Arc, Mutex, OnceLock};
use tokio::sync::mpsc::UnboundedSender;
use wasmtime::{
    AsContext, AsContextMut, Caller, Config, Engine, Func, Linker, Memory, Module, ResourceLimiter,
    Store, UpdateDeadline, Val, ValType,
};

use super::js;

const QUICKJS: &[u8] = include_bytes!("assets/quickjs.wasm");
pub(crate) const PRELUDE: &str = include_str!("assets/prelude.js");

/// The QuickJS stack guard, which turns deep recursion into a catchable RangeError.
const MAX_STACK_SIZE: u64 = 512 * 1024;
/// What the instance needs beyond the QuickJS heap limit.
const HEADROOM: u64 = 64 << 20;
/// How many promise jobs run between two polls of the interrupt flag.
const JOBS_PER_POLL: usize = 50;
/// How long the interrupt flag has to stop a VM before the instance is halted.
pub(crate) const TERMINATION_GRACE: std::time::Duration = std::time::Duration::from_millis(500);

pub(crate) struct Compiled {
    engine: Engine,
    module: Module,
}

static COMPILED: OnceLock<Result<Compiled, String>> = OnceLock::new();
static ACTIVE: AtomicUsize = AtomicUsize::new(0);
static TICKER: Mutex<bool> = Mutex::new(false);

/// The module compiles once per process; its time is not the script's.
pub(crate) fn compiled() -> Result<&'static Compiled, String> {
    COMPILED
        .get_or_init(|| {
            let mut config = Config::new();
            config.epoch_interruption(true);
            config.max_wasm_stack(8 << 20);
            config.async_stack_size(16 << 20);
            let engine = Engine::new(&config).map_err(|e| e.to_string())?;
            let module = Module::new(&engine, QUICKJS).map_err(|e| e.to_string())?;
            Ok(Compiled { engine, module })
        })
        .as_ref()
        .map_err(Clone::clone)
}

/// Epochs tick while a VM runs, so a halted instance traps within a few milliseconds whatever native code it is in.
fn ensure_ticker(engine: &Engine) {
    let mut running = TICKER.lock().unwrap();
    if *running {
        return;
    }
    *running = true;
    let engine = engine.clone();
    std::thread::spawn(move || {
        loop {
            std::thread::sleep(std::time::Duration::from_millis(5));
            if ACTIVE.load(Ordering::SeqCst) == 0 {
                let mut running = TICKER.lock().unwrap();
                if ACTIVE.load(Ordering::SeqCst) == 0 {
                    *running = false;
                    return;
                }
            }
            engine.increment_epoch();
        }
    });
}

/// What a VM reports to the host: the strings are exactly as the prelude sent them.
#[derive(Debug)]
pub(crate) enum VmMsg {
    Call {
        id: i64,
        is_tool: bool,
        name: String,
        args: Option<String>,
    },
    Output(Output),
    Done {
        ok: bool,
        value: Option<String>,
        writes: Option<String>,
        error_text: String,
    },
    Crash(String),
    /// A kind the host does not know.
    Unknown,
    /// The VM could not be started at all.
    Failure(String),
}

#[derive(Clone, Debug)]
pub(crate) enum Output {
    Text { text: String, console: bool },
    Image { data: String, mime: String },
}

/// The answer to a nested call.
#[derive(Debug)]
pub(crate) struct CallResult {
    pub(crate) id: i64,
    pub(crate) ok: bool,
    pub(crate) payload: Option<String>,
}

pub(crate) struct StartData {
    pub(crate) code: String,
    /// name, jsName, description
    pub(crate) tools: Vec<(String, String, String)>,
    /// name, spread
    pub(crate) globals: Vec<(String, bool)>,
    pub(crate) memory_limit: u32,
    pub(crate) store: std::collections::BTreeMap<String, String>,
}

struct Fun {
    func: Func,
    params: Vec<ValType>,
    results: usize,
}

struct Exports {
    funcs: HashMap<String, Fun>,
    memory: Memory,
}

struct State {
    memory_limit: usize,
    exports: Option<Arc<Exports>>,
    tx: UnboundedSender<VmMsg>,
    interrupt: Arc<AtomicBool>,
    halt: Arc<AtomicBool>,
    rng: ring::rand::SystemRandom,
}

impl ResourceLimiter for State {
    fn memory_growing(
        &mut self,
        _current: usize,
        desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(desired <= self.memory_limit)
    }
    fn table_growing(
        &mut self,
        _current: usize,
        _desired: usize,
        _maximum: Option<usize>,
    ) -> wasmtime::Result<bool> {
        Ok(true)
    }
}

/// A failed call into the instance.
struct Trap(String);
type R<T> = Result<T, Trap>;

struct Vm<'a, C: AsContextMut<Data = State>> {
    cx: &'a mut C,
    ex: Arc<Exports>,
}

/// A QuickJS exception read out of the VM.
struct JsException {
    name: String,
    message: String,
    stack: String,
}

impl JsException {
    fn text(&self) -> String {
        if self.message.is_empty() {
            self.name.clone()
        } else {
            format!("{}: {}", self.name, self.message)
        }
    }
}

impl<'a, C: AsContextMut<Data = State>> Vm<'a, C> {
    fn new(cx: &'a mut C) -> Vm<'a, C> {
        let ex = cx.as_context().data().exports.clone().expect("exports set");
        Vm { cx, ex }
    }

    fn call(&mut self, name: &str, args: &[u64]) -> R<u64> {
        let fun = self
            .ex
            .funcs
            .get(name)
            .ok_or_else(|| Trap(format!("{name}: not an export")))?;
        let params: Vec<Val> = fun
            .params
            .iter()
            .enumerate()
            .map(|(i, ty)| {
                let a = args.get(i).copied().unwrap_or(0);
                match ty {
                    ValType::I64 => Val::I64(a as i64),
                    ValType::F64 => Val::F64(a),
                    _ => Val::I32(a as u32 as i32),
                }
            })
            .collect();
        let mut results = vec![Val::I32(0); fun.results];
        fun.func
            .call(self.cx.as_context_mut(), &params, &mut results)
            .map_err(|e| Trap(format!("{name}: {e}")))?;
        Ok(match results.first() {
            Some(Val::I32(v)) => *v as u32 as u64,
            Some(Val::I64(v)) => *v as u64,
            Some(Val::F64(v)) => *v,
            _ => 0,
        })
    }

    fn read(&mut self, offset: u32, n: u32) -> Option<Vec<u8>> {
        let data = self.ex.memory.data(self.cx.as_context());
        let start = offset as usize;
        data.get(start..start.checked_add(n as usize)?)
            .map(<[u8]>::to_vec)
    }

    fn write(&mut self, offset: u32, bytes: &[u8]) -> R<()> {
        let data = self.ex.memory.data_mut(self.cx.as_context_mut());
        let start = offset as usize;
        match start
            .checked_add(bytes.len())
            .and_then(|end| data.get_mut(start..end))
        {
            Some(slot) => {
                slot.copy_from_slice(bytes);
                Ok(())
            }
            None => Err(Trap(format!("memory write at {offset} out of range"))),
        }
    }

    fn free(&mut self, handle: u32) -> R<()> {
        self.call("qjs_free_value", &[handle as u64]).map(|_| ())
    }

    fn malloc(&mut self, n: usize) -> R<u32> {
        let p = self.call("wasm_malloc", &[n as u64])? as u32;
        if p == 0 {
            return Err(Trap(format!("wasm_malloc({n}) failed")));
        }
        Ok(p)
    }

    /// Copies text into guest memory as a NUL-terminated string; the caller frees the pointer.
    fn str(&mut self, text: &str) -> R<(u32, u32)> {
        let p = self.malloc(text.len() + 1)?;
        let mut bytes = text.as_bytes().to_vec();
        bytes.push(0);
        self.write(p, &bytes)?;
        Ok((p, text.len() as u32))
    }

    fn new_string(&mut self, text: &str) -> R<u32> {
        let (p, n) = self.str(text)?;
        let handle = self.call("qjs_new_string", &[p as u64, n as u64])? as u32;
        self.call("wasm_free", &[p as u64])?;
        Ok(handle)
    }

    fn new_number(&mut self, value: f64) -> R<u32> {
        Ok(self.call("qjs_new_number", &[value.to_bits()])? as u32)
    }

    fn to_number(&mut self, handle: u32) -> R<f64> {
        Ok(f64::from_bits(
            self.call("qjs_get_float64", &[handle as u64])?,
        ))
    }

    fn is_undefined(&mut self, handle: u32) -> R<bool> {
        Ok(self.call("qjs_is_undefined", &[handle as u64])? != 0)
    }

    fn to_bool(&mut self, handle: u32) -> R<bool> {
        Ok(self.call("qjs_get_bool", &[handle as u64])? != 0)
    }

    /// A QuickJS string. The engine stores unpaired surrogates as three-byte sequences, which text cannot hold.
    fn to_string(&mut self, handle: u32) -> R<String> {
        let len_ptr = self.malloc(4)?;
        let p = self.call("qjs_get_string_len", &[handle as u64, len_ptr as u64])? as u32;
        let size = self
            .read(len_ptr, 4)
            .map(|b| u32::from_le_bytes([b[0], b[1], b[2], b[3]]));
        self.call("wasm_free", &[len_ptr as u64])?;
        if p == 0 {
            return Ok("<null>".into());
        }
        let size = size.ok_or_else(|| Trap("string length read out of range".into()))?;
        let bytes = self
            .read(p, size)
            .ok_or_else(|| Trap("string read out of range".into()))?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    }

    fn get_prop(&mut self, handle: u32, name: &str) -> R<u32> {
        let (p, _) = self.str(name)?;
        let prop = self.call("qjs_get_prop_string", &[handle as u64, p as u64])? as u32;
        self.call("wasm_free", &[p as u64])?;
        Ok(prop)
    }

    fn take_exception(&mut self) -> R<JsException> {
        let exception = self.call("qjs_get_exception", &[])? as u32;
        let prop = |vm: &mut Self, name: &str| -> R<Option<String>> {
            let h = vm.get_prop(exception, name)?;
            let out = if vm.is_undefined(h)? {
                None
            } else {
                Some(vm.to_string(h)?)
            };
            vm.free(h)?;
            Ok(out)
        };
        let name = prop(self, "name")?.unwrap_or_else(|| "Error".into());
        let message = match prop(self, "message")? {
            Some(m) => m,
            None => self.to_string(exception)?,
        };
        let stack = prop(self, "stack")?.unwrap_or_default();
        self.free(exception)?;
        Ok(JsException {
            name,
            message,
            stack,
        })
    }

    /// The handle, or the pending exception if the handle is one.
    fn checked(&mut self, handle: u32) -> R<Result<u32, JsException>> {
        if self.call("qjs_is_exception", &[handle as u64])? == 0 {
            return Ok(Ok(handle));
        }
        self.free(handle)?;
        Ok(Err(self.take_exception()?))
    }

    fn eval(&mut self, code: &str, filename: &str) -> R<Result<u32, JsException>> {
        let (code_ptr, code_len) = self.str(code)?;
        let (file_ptr, _) = self.str(filename)?;
        let handle = self.call(
            "qjs_eval",
            &[code_ptr as u64, code_len as u64, file_ptr as u64, 0],
        )? as u32;
        self.call("wasm_free", &[code_ptr as u64])?;
        self.call("wasm_free", &[file_ptr as u64])?;
        self.checked(handle)
    }

    fn call_function(&mut self, func: u32, this: u32, args: &[u32]) -> R<Result<u32, JsException>> {
        let mut argv = 0u32;
        if !args.is_empty() {
            argv = self.malloc(4 * args.len())?;
            let bytes: Vec<u8> = args.iter().flat_map(|a| a.to_le_bytes()).collect();
            self.write(argv, &bytes)?;
        }
        let handle = self.call(
            "qjs_call",
            &[func as u64, this as u64, args.len() as u64, argv as u64],
        )? as u32;
        if argv != 0 {
            self.call("wasm_free", &[argv as u64])?;
        }
        self.checked(handle)
    }

    /// Runs the promise job queue one job at a time and polls the interrupt after every few jobs, so a script that
    /// only spins the queue still stops.
    fn execute_pending_jobs(&mut self, interrupt: &AtomicBool) -> R<Option<JsException>> {
        let mut jobs = 0usize;
        while self.call("qjs_is_job_pending", &[])? != 0 {
            if (self.call("qjs_execute_pending_job", &[])? as u32 as i32) < 0 {
                return Ok(Some(JsException {
                    name: "Error".into(),
                    message: "Promise job failed".into(),
                    stack: String::new(),
                }));
            }
            jobs += 1;
            if jobs % JOBS_PER_POLL == 0 && interrupt.load(Ordering::SeqCst) {
                return Ok(Some(JsException {
                    name: "Error".into(),
                    message: "Execution interrupted".into(),
                    stack: String::new(),
                }));
            }
        }
        Ok(None)
    }
}

fn send(cx: &impl AsContext<Data = State>, message: VmMsg) {
    let _ = cx.as_context().data().tx.send(message);
}

/// The prelude's call of the bridge function as a message.
fn bridge_message<C: AsContextMut<Data = State>>(vm: &mut Vm<C>, args: &[u32]) -> R<VmMsg> {
    let arg = |vm: &mut Vm<C>, i: usize| -> R<Option<String>> {
        if i >= args.len() || vm.is_undefined(args[i])? {
            return Ok(None);
        }
        Ok(Some(vm.to_string(args[i])?))
    };
    let kind = arg(vm, 0)?.unwrap_or_default();
    Ok(match kind.as_str() {
        "call" | "global" => {
            let id = vm.to_number(args[1])? as i64;
            let name = arg(vm, 2)?.unwrap_or_default();
            let call_args = arg(vm, 3)?;
            VmMsg::Call {
                id,
                is_tool: kind == "call",
                name,
                args: call_args,
            }
        }
        "output" => {
            let typ = arg(vm, 1)?.unwrap_or_default();
            let b = arg(vm, 2)?.unwrap_or_default();
            let c = arg(vm, 3)?.unwrap_or_default();
            VmMsg::Output(match typ.as_str() {
                "image" => Output::Image { data: b, mime: c },
                "console" => Output::Text {
                    text: b,
                    console: true,
                },
                _ => Output::Text {
                    text: b,
                    console: false,
                },
            })
        }
        "done" => {
            let text = arg(vm, 2)?;
            if !vm.to_bool(args[1])? {
                VmMsg::Done {
                    ok: false,
                    value: None,
                    writes: None,
                    error_text: text.unwrap_or_default(),
                }
            } else {
                let writes = arg(vm, 3)?;
                VmMsg::Done {
                    ok: true,
                    value: text,
                    writes,
                    error_text: String::new(),
                }
            }
        }
        _ => VmMsg::Unknown,
    })
}

fn linker(engine: &Engine) -> wasmtime::Result<Linker<State>> {
    let mut linker = Linker::new(engine);
    linker.func_wrap(
        "env",
        "host_call",
        |mut caller: Caller<'_, State>,
         name_ptr: u32,
         name_len: u32,
         _this: u32,
         argc: u32,
         argv: u32|
         -> wasmtime::Result<u32> {
            let mut vm = Vm::new(&mut caller);
            let name = vm.read(name_ptr, name_len).unwrap_or_default();
            let mut args = Vec::with_capacity(argc as usize);
            for i in 0..argc {
                let raw = vm.read(argv + i * 4, 4).unwrap_or_else(|| vec![0; 4]);
                args.push(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]));
            }
            if name != b"bridge" {
                return Ok(0);
            }
            let message = bridge_message(&mut vm, &args).map_err(|t| wasmtime::Error::msg(t.0))?;
            send(vm.cx, message);
            let undefined = vm
                .call("qjs_get_undefined", &[])
                .map_err(|t| wasmtime::Error::msg(t.0))?;
            let dup = vm
                .call("qjs_dup_value", &[undefined])
                .map_err(|t| wasmtime::Error::msg(t.0))?;
            Ok(dup as u32)
        },
    )?;
    linker.func_wrap(
        "env",
        "host_interrupt",
        |caller: Caller<'_, State>| -> u32 {
            u32::from(caller.data().interrupt.load(Ordering::SeqCst))
        },
    )?;
    linker.func_wrap(
        "env",
        "host_promise_rejection",
        |mut caller: Caller<'_, State>, promise: u32, reason: u32, _handled: u32| {
            let mut vm = Vm::new(&mut caller);
            let _ = vm.free(promise);
            let _ = vm.free(reason);
        },
    )?;
    linker.func_wrap("env", "host_module_normalize", |_: u32, _: u32| -> u32 {
        0
    })?;
    linker.func_wrap("env", "host_module_load", |_: u32, _: u32| -> u32 { 0 })?;
    linker.func_wrap(
        "env",
        "host_get_timezone_offset",
        |hi: u32, lo: u32| -> u32 {
            let seconds = (i64::from(hi as i32) << 32) | i64::from(lo);
            let offset = jiff::Timestamp::from_second(seconds)
                .map(|t| jiff::tz::TimeZone::system().to_offset(t).seconds())
                .unwrap_or(0);
            offset as u32
        },
    )?;
    // The module's WASI needs are the host clock, randomness and discarded output.
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "clock_time_get",
        |mut caller: Caller<'_, State>, _id: u32, _precision: u64, out: u32| -> u32 {
            let ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            let ex = caller.data().exports.clone();
            let Some(ex) = ex else { return 28 };
            let data = ex.memory.data_mut(&mut caller);
            match data.get_mut(out as usize..out as usize + 8) {
                Some(slot) => {
                    slot.copy_from_slice(&(ms * 1_000_000).to_le_bytes());
                    0
                }
                None => 21,
            }
        },
    )?;
    linker.func_wrap("wasi_snapshot_preview1", "fd_close", |_: u32| -> u32 { 0 })?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "fd_fdstat_get",
        |mut caller: Caller<'_, State>, fd: u32, out: u32| -> u32 {
            let Some(ex) = caller.data().exports.clone() else {
                return 28;
            };
            if fd > 2 {
                return 8;
            }
            let data = ex.memory.data_mut(&mut caller);
            match data.get_mut(out as usize..out as usize + 24) {
                Some(slot) => {
                    slot.fill(0);
                    // A character device that accepts writes.
                    slot[0] = 2;
                    slot[8..16].copy_from_slice(&0x40u64.to_le_bytes());
                    0
                }
                None => 21,
            }
        },
    )?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "fd_seek",
        |_: u32, _: u64, _: u32, _: u32| -> u32 { 70 },
    )?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "fd_write",
        |mut caller: Caller<'_, State>, _fd: u32, iovs: u32, count: u32, out: u32| -> u32 {
            let Some(ex) = caller.data().exports.clone() else {
                return 28;
            };
            let data = ex.memory.data_mut(&mut caller);
            let mut total = 0u32;
            for i in 0..count {
                let at = iovs as usize + i as usize * 8;
                let Some(raw) = data.get(at + 4..at + 8) else {
                    return 21;
                };
                total = total.wrapping_add(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]));
            }
            match data.get_mut(out as usize..out as usize + 4) {
                Some(slot) => {
                    slot.copy_from_slice(&total.to_le_bytes());
                    0
                }
                None => 21,
            }
        },
    )?;
    linker.func_wrap(
        "wasi_snapshot_preview1",
        "random_get",
        |mut caller: Caller<'_, State>, buf: u32, len: u32| -> u32 {
            let Some(ex) = caller.data().exports.clone() else {
                return 28;
            };
            let mut bytes = vec![0u8; len as usize];
            if ring::rand::SecureRandom::fill(&caller.data().rng, &mut bytes).is_err() {
                return 29;
            }
            let data = ex.memory.data_mut(&mut caller);
            match data.get_mut(buf as usize..buf as usize + len as usize) {
                Some(slot) => {
                    slot.copy_from_slice(&bytes);
                    0
                }
                None => 21,
            }
        },
    )?;
    Ok(linker)
}

/// A VM that failed outside the script is reported as a crash.
fn crash(tx: &UnboundedSender<VmMsg>, message: String) {
    let _ = tx.send(VmMsg::Crash(message));
}

/// The JSON the host decodes as a script error: a script that failed to parse.
fn describe_exception(x: &JsException) -> String {
    let head = if x.message.is_empty() {
        x.name.clone()
    } else {
        format!("{}: {}", x.name, x.message)
    };
    let stack = js::trim_end(&x.stack);
    let stack = if stack.is_empty() {
        head
    } else {
        format!("{head}\n{stack}")
    };
    format!(
        "{{\"name\":{},\"message\":{},\"stack\":{}}}",
        js::quote(&x.name),
        js::quote(&x.message),
        js::quote(&stack)
    )
}

struct Session {
    api: u32,
    settle: u32,
    stalled: u32,
    ready: bool,
}

#[derive(serde::Serialize)]
struct ToolJson<'a> {
    name: &'a str,
    #[serde(rename = "jsName")]
    js_name: &'a str,
    description: &'a str,
}

#[derive(serde::Serialize)]
struct GlobalJson<'a> {
    name: &'a str,
    spread: bool,
}

fn start<C: AsContextMut<Data = State>>(
    vm: &mut Vm<C>,
    session: &mut Session,
    data: &StartData,
) -> R<()> {
    let tx = vm.cx.as_context().data().tx.clone();
    let interrupt = vm.cx.as_context().data().interrupt.clone();
    let undefined = vm.call("qjs_get_undefined", &[])? as u32;
    let name = "bridge";
    let (p, n) = vm.str(name)?;
    let bridge = vm.call("qjs_new_host_function", &[p as u64, n as u64, 0])? as u32;
    vm.call("wasm_free", &[p as u64])?;
    let prelude = match vm.eval(PRELUDE, "codemode-prelude.js")? {
        Ok(handle) => handle,
        Err(x) => {
            crash(&tx, x.text());
            return Ok(());
        }
    };
    let tools: Vec<ToolJson> = data
        .tools
        .iter()
        .map(|(name, js_name, description)| ToolJson {
            name,
            js_name,
            description,
        })
        .collect();
    let globals: Vec<GlobalJson> = data
        .globals
        .iter()
        .map(|(name, spread)| GlobalJson {
            name,
            spread: *spread,
        })
        .collect();
    let tools_arg = vm.new_string(&serde_json::to_string(&tools).unwrap_or_default())?;
    let globals_arg = vm.new_string(&serde_json::to_string(&globals).unwrap_or_default())?;
    let store_arg = vm.new_string(&serde_json::to_string(&data.store).unwrap_or_default())?;
    let api = vm.call_function(
        prelude,
        undefined,
        &[bridge, tools_arg, globals_arg, store_arg],
    );
    for handle in [prelude, tools_arg, globals_arg, store_arg] {
        vm.free(handle)?;
    }
    let api = match api? {
        Ok(handle) => handle,
        Err(x) => {
            crash(&tx, x.text());
            return Ok(());
        }
    };
    session.api = api;
    session.settle = vm.get_prop(api, "settle")?;
    let run = vm.get_prop(api, "run")?;
    session.stalled = vm.get_prop(api, "stalled")?;

    // The prefix shares the first line with the script so reported line numbers match the script as written.
    let wrapped = format!("(async (tools, console) => {{{}\n}})", data.code);
    let function = match vm.eval(&wrapped, "codemode.js")? {
        Ok(handle) => handle,
        Err(x) => {
            let _ = tx.send(VmMsg::Done {
                ok: false,
                value: None,
                writes: None,
                error_text: describe_exception(&x),
            });
            return Ok(());
        }
    };
    let result = vm.call_function(run, api, &[function])?;
    if let Ok(handle) = result {
        vm.free(handle)?;
    }
    vm.free(function)?;
    if let Err(x) = result {
        crash(&tx, x.text());
        return Ok(());
    }
    session.ready = true;
    drain(vm, session, &interrupt)?;
    Ok(())
}

/// Runs queued jobs, then fails a script that waits on nothing that can ever resume it.
fn drain<C: AsContextMut<Data = State>>(
    vm: &mut Vm<C>,
    session: &Session,
    interrupt: &AtomicBool,
) -> R<bool> {
    let tx = vm.cx.as_context().data().tx.clone();
    if let Some(x) = vm.execute_pending_jobs(interrupt)? {
        crash(&tx, x.text());
        return Ok(false);
    }
    match vm.call_function(session.stalled, session.api, &[])? {
        Ok(handle) => {
            vm.free(handle)?;
            Ok(true)
        }
        Err(x) => {
            crash(&tx, x.text());
            Ok(false)
        }
    }
}

/// Hands the VM a tool result and runs the script until it waits again.
fn deliver<C: AsContextMut<Data = State>>(
    vm: &mut Vm<C>,
    session: &Session,
    result: &CallResult,
) -> R<()> {
    if !session.ready {
        return Ok(());
    }
    let tx = vm.cx.as_context().data().tx.clone();
    let interrupt = vm.cx.as_context().data().interrupt.clone();
    let id = vm.new_number(result.id as f64)?;
    let ok = vm.call(
        if result.ok {
            "qjs_get_true"
        } else {
            "qjs_get_false"
        },
        &[],
    )? as u32;
    let undefined = vm.call("qjs_get_undefined", &[])? as u32;
    let payload = match &result.payload {
        Some(text) => vm.new_string(text)?,
        None => undefined,
    };
    let settled = vm.call_function(session.settle, session.api, &[id, ok, payload, undefined])?;
    if let Ok(handle) = settled {
        vm.free(handle)?;
    }
    vm.free(id)?;
    if result.payload.is_some() {
        vm.free(payload)?;
    }
    match settled {
        Err(x) => crash(&tx, x.text()),
        Ok(_) => {
            drain(vm, session, &interrupt)?;
        }
    }
    Ok(())
}

/// The handle a host drives a running VM through.
pub(crate) struct Control {
    pub(crate) interrupt: Arc<AtomicBool>,
    pub(crate) halt: Arc<AtomicBool>,
    pub(crate) results: std::sync::mpsc::Sender<CallResult>,
}

/// Runs one script's VM on its own thread until its results channel closes. The thread owns the VM; stopping only
/// raises the interrupt flag and, after the grace period, halts the instance. on_exit runs when the VM is gone.
pub(crate) fn launch(
    data: StartData,
    tx: UnboundedSender<VmMsg>,
    on_exit: Box<dyn FnOnce() + Send>,
) -> Result<Control, String> {
    let compiled = compiled()?;
    let (results_tx, results_rx) = std::sync::mpsc::channel::<CallResult>();
    let interrupt = Arc::new(AtomicBool::new(false));
    let halt = Arc::new(AtomicBool::new(false));
    let control = Control {
        interrupt: interrupt.clone(),
        halt: halt.clone(),
        results: results_tx,
    };
    ACTIVE.fetch_add(1, Ordering::SeqCst);
    ensure_ticker(&compiled.engine);
    let spawned = std::thread::Builder::new()
        .name("codemode-vm".into())
        .stack_size(32 << 20)
        .spawn(move || {
            run(compiled, data, tx, interrupt, halt, results_rx);
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
            on_exit();
        });
    if let Err(e) = spawned {
        ACTIVE.fetch_sub(1, Ordering::SeqCst);
        return Err(e.to_string());
    }
    Ok(control)
}

fn run(
    compiled: &'static Compiled,
    data: StartData,
    tx: UnboundedSender<VmMsg>,
    interrupt: Arc<AtomicBool>,
    halt: Arc<AtomicBool>,
    results: Receiver<CallResult>,
) {
    let outcome = (|| -> Result<(), String> {
        let limit = if data.memory_limit == 0 {
            4u64 << 30
        } else {
            (u64::from(data.memory_limit) + HEADROOM + 65535) / 65536 * 65536
        };
        let state = State {
            memory_limit: limit.min(65536 * 65536) as usize,
            exports: None,
            tx: tx.clone(),
            interrupt: interrupt.clone(),
            halt: halt.clone(),
            rng: ring::rand::SystemRandom::new(),
        };
        let mut store = Store::new(&compiled.engine, state);
        store.limiter(|state| state);
        store.set_epoch_deadline(1);
        store.epoch_deadline_callback(|ctx| {
            if ctx.data().halt.load(Ordering::SeqCst) {
                Err(wasmtime::Error::msg("the instance was halted"))
            } else {
                Ok(UpdateDeadline::Continue(1))
            }
        });
        let linker = linker(&compiled.engine).map_err(|e| e.to_string())?;
        let instance = linker
            .instantiate(&mut store, &compiled.module)
            .map_err(|e| e.to_string())?;
        let memory = instance
            .get_memory(&mut store, "memory")
            .ok_or("the module does not export its memory")?;
        let mut funcs = HashMap::new();
        let exports: Vec<_> = instance.exports(&mut store).collect();
        let mut named: Vec<(String, Func)> = Vec::new();
        for export in exports {
            let name = export.name().to_owned();
            if let Some(func) = export.into_func() {
                named.push((name, func));
            }
        }
        for (name, func) in named {
            let ty = func.ty(&store);
            funcs.insert(
                name,
                Fun {
                    func,
                    params: ty.params().collect(),
                    results: ty.results().len(),
                },
            );
        }
        store.data_mut().exports = Some(Arc::new(Exports { funcs, memory }));
        // The module is a reactor: its initializer runs once.
        {
            let init = instance
                .get_func(&mut store, "_initialize")
                .ok_or("the module does not export _initialize")?;
            init.call(&mut store, &[], &mut [])
                .map_err(|e| e.to_string())?;
        }
        let mut vm = Vm::new(&mut store);
        let traps = |vm_result: R<()>| {
            if let Err(Trap(message)) = vm_result {
                crash(&tx, message);
            }
        };
        let setup = (|| -> R<()> {
            vm.call("qjs_init", &[])?;
            if data.memory_limit != 0 {
                vm.call("qjs_set_memory_limit", &[u64::from(data.memory_limit)])?;
            }
            vm.call("qjs_set_max_stack_size", &[MAX_STACK_SIZE])?;
            vm.call("qjs_set_interrupt_handler", &[1])?;
            Ok(())
        })();
        if let Err(Trap(message)) = setup {
            return Err(message);
        }
        let mut session = Session {
            api: 0,
            settle: 0,
            stalled: 0,
            ready: false,
        };
        traps(start(&mut vm, &mut session, &data));
        // The VM never decides on its own when it is finished: after done or crash it stays alive until the host
        // stops posting.
        while let Ok(result) = results.recv() {
            traps(deliver(&mut vm, &session, &result));
        }
        Ok(())
    })();
    if let Err(message) = outcome {
        let _ = tx.send(VmMsg::Failure(format!("Failed to start the VM: {message}")));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run_script(code: &str) -> Vec<String> {
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let data = StartData {
            code: code.into(),
            tools: Vec::new(),
            globals: Vec::new(),
            memory_limit: 256 << 20,
            store: Default::default(),
        };
        let control = launch(data, tx, Box::new(|| {})).unwrap();
        let mut seen = Vec::new();
        loop {
            let Some(message) = rx.blocking_recv() else {
                break;
            };
            let done = matches!(message, VmMsg::Done { .. } | VmMsg::Crash(_));
            seen.push(format!("{message:?}"));
            if done {
                break;
            }
        }
        drop(control);
        seen
    }

    #[test]
    fn runs_a_script_and_reports_its_value_and_console_output() {
        let started = std::time::Instant::now();
        let seen = run_script("console.log('hi', 1); text('t'); return {a: [1, 2]};");
        eprintln!("{seen:?} in {:?}", started.elapsed());
        assert!(
            seen.iter()
                .any(|m| m.contains("console: true") && m.contains("hi 1")),
            "{seen:?}"
        );
        assert!(
            seen.iter()
                .any(|m| m.contains("Done { ok: true, value: Some(\"{\\\"a\\\":[1,2]}\")")),
            "{seen:?}"
        );
    }

    /// Output that commonly differs between hosts: libm results, number formatting,
    /// JSON, Unicode, sorting and dates. QuickJS runs inside wasm, so every platform
    /// must print exactly this.
    #[test]
    fn a_script_prints_the_same_on_every_platform() {
        let seen = run_script(
            "return [Math.sin(1), Math.exp(1), Math.atan2(1, 3), Math.cbrt(7), Math.log10(2), \
             Math.pow(2, 0.5), 0.1 + 0.2, 1e21, 5e-324, -0, 2 ** 53 + 1, (123.456).toFixed(2), \
             (0.000001234).toPrecision(2), (255).toString(36), parseFloat('3.14abc'), \
             JSON.stringify({b: 1, a: [1.5, -0, null]}), ['b', 'a', 'C', 'é'].sort().join(), \
             'Ame\\u0301lie'.normalize('NFC').length, /\\p{L}+/u.test('é'), 'İ'.toLowerCase().length, \
             new Date(Date.UTC(2024, 1, 29, 12, 30)).toISOString(), Date.parse('2024-03-01T00:00:00Z'), \
             encodeURIComponent('a b/é'), [3, 1, 2].toString(), String(Symbol('s').description)].join('|');",
        );
        let done = seen
            .iter()
            .find(|m| m.starts_with("Done"))
            .expect("a result");
        // Recorded on macOS arm64.
        let want = r##"Done { ok: true, value: Some("\"0.8414709848078965|2.718281828459045|0.3217505543966422|1.9129311827723892|0.3010299956639812|1.4142135623730951|0.30000000000000004|1e+21|5e-324|0|9007199254740992|123.46|0.0000012|73|3.14|{\\\"b\\\":1,\\\"a\\\":[1.5,0,null]}|C,a,b,é|6|true|2|2024-02-29T12:30:00.000Z|1709251200000|a%20b%2F%C3%A9|3,1,2|s\""), writes: Some("[]"), error_text: "" }"##;
        assert_eq!(done, want);
    }

    #[test]
    fn a_thrown_error_and_a_syntax_error_come_back_as_script_errors() {
        let seen = run_script("throw new TypeError('boom');");
        assert!(
            seen.iter()
                .any(|m| m.contains("ok: false") && m.contains("boom")),
            "{seen:?}"
        );
        let seen = run_script("let = = ;");
        assert!(
            seen.iter()
                .any(|m| m.contains("ok: false") && m.contains("SyntaxError")),
            "{seen:?}"
        );
    }
}
