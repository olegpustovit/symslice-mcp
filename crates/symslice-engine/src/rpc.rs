//! Blocking newline-delimited MCP transport. The coordinator owns request
//! lifetimes; a worker keeps its slot until dispatch actually returns.

use std::cell::RefCell;
use std::collections::HashMap;
use std::io::{self, BufRead, Read, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
    mpsc,
};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use serde::de::{Deserializer, IgnoredAny, MapAccess, Visitor};
use serde_json::{Value, json};

use crate::config::{BUILD_VERSION, defaults::DISPATCH_CONCURRENCY};
use crate::service::{
    CodeService,
    agent_v1::{registry, validate::tool_definitions},
    session_memory::SessionMemory,
};

#[path = "rpc_code/mod.rs"]
mod code;
#[path = "rpc_pages.rs"]
mod pages;

/// Tools exposed by one MCP connection.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum ToolProfile {
    Direct,
    Code,
    Both,
}

impl ToolProfile {
    fn tools(self, output_schema: bool) -> Vec<Value> {
        let direct = if self == Self::Code {
            &[]
        } else {
            tool_definitions()
        };
        let script = match self {
            Self::Direct => &[],
            Self::Code => code::TOOLS.as_slice(),
            Self::Both => &code::TOOLS[..1],
        };
        direct
            .iter()
            .chain(script)
            .map(|tool| describe_tool(tool, output_schema))
            .collect()
    }

    fn instructions(self) -> &'static str {
        match self {
            Self::Direct => INSTRUCTIONS,
            Self::Code => code::INSTRUCTIONS,
            Self::Both => {
                "Use the tools for single lookups and code.run to chain lookups in one call."
            }
        }
    }
}
pub(crate) use pages::record_reply_source;
use pages::{ReplyPages, ReplySource};

const PROTOCOLS: &[&str] = &["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const ROOTS_ID: &str = "symslice-roots";
const ROOTS_WAIT: Duration = Duration::from_secs(2);
const EOF_DRAIN: Duration = Duration::from_millis(250);
const CODE_WORKERS: usize = 2;
const MAX_CALLS: usize = DISPATCH_CONCURRENCY * 5;
const MAX_REPLY_BYTES: usize = 64 * 1024;
#[cfg(not(test))]
const MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;
#[cfg(test)]
const MAX_FRAME_BYTES: usize = 4096;
const INSTRUCTIONS: &str = "Search with a narrow scope, then batch-read the refs you need. Outline only when you need a file's declarations.";

pub(crate) struct Cancellation {
    stopped: AtomicBool,
    started: AtomicBool,
    deadline: OnceLock<Instant>,
}

impl Cancellation {
    fn new(deadline: Option<Instant>) -> Self {
        Self {
            stopped: AtomicBool::new(false),
            started: AtomicBool::new(false),
            deadline: deadline.map(OnceLock::from).unwrap_or_default(),
        }
    }

    fn stop(&self) {
        self.stopped.store(true, Ordering::Relaxed);
    }

    fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed) || self.deadline().is_some_and(|t| t <= Instant::now())
    }

    fn deadline(&self) -> Option<Instant> {
        self.deadline.get().copied()
    }

    fn enter(self: &Arc<Self>) -> CancelScope {
        CancelScope(CURRENT.with(|slot| slot.replace(Some(self.clone()))))
    }
}

thread_local! {
    static CURRENT: RefCell<Option<Arc<Cancellation>>> = const { RefCell::new(None) };
    static CHEAP_WORKER: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

struct CancelScope(Option<Arc<Cancellation>>);

impl Drop for CancelScope {
    fn drop(&mut self) {
        CURRENT.with(|slot| slot.replace(self.0.take()));
    }
}

/// Cooperative checkpoint for loops and phase boundaries inside a tool.
pub(crate) fn check_cancelled() -> anyhow::Result<()> {
    anyhow::ensure!(!request_stopped(), "request cancelled");
    Ok(())
}

pub(crate) fn request_stopped() -> bool {
    CURRENT.with(|slot| slot.borrow().as_ref().is_some_and(|flag| flag.stopped()))
}

/// Leave time for an incomplete search result to be formatted and delivered.
pub(crate) fn scan_deadline_near() -> bool {
    CURRENT.with(|slot| {
        slot.borrow()
            .as_ref()
            .and_then(|flag| flag.deadline())
            .is_some_and(|deadline| {
                deadline.saturating_duration_since(Instant::now()) <= Duration::from_millis(150)
            })
    })
}

#[derive(Debug, thiserror::Error)]
#[error("request needs a heavy worker")]
pub(crate) struct NeedsHeavyWorker;

pub(crate) fn require_heavy_worker() -> anyhow::Result<()> {
    if CHEAP_WORKER.get() {
        return Err(NeedsHeavyWorker.into());
    }
    Ok(())
}

pub(crate) fn run_background_analysis(job: Box<dyn FnOnce() + Send>) {
    #[cfg(target_os = "linux")]
    {
        unsafe extern "C" {
            fn nice(inc: std::ffi::c_int) -> std::ffi::c_int;
        }
        // SAFETY: nice adjusts the priority of this Linux worker thread.
        unsafe { nice(5) };
    }
    job();
}

struct Job {
    profile: ToolProfile,
    id: Value,
    tool: String,
    args: Value,
    cancel: Arc<Cancellation>,
}

struct Active {
    id: Value,
    tool: String,
    budget_ms: u64,
    received_at: Instant,
    remember_fresh: Option<bool>,
    cancel: Arc<Cancellation>,
    answered: bool,
    cheap: bool,
    keyword: bool,
}

impl Active {
    fn report_queue_wait(&self, payload: &mut Value) {
        if self.tool == "code.run"
            && let Some(deadline) = self.cancel.deadline()
        {
            let started = deadline - Duration::from_millis(self.budget_ms);
            payload["queue_wait_ms"] = json!(
                started
                    .saturating_duration_since(self.received_at)
                    .as_millis()
            );
        }
    }

    fn expire(&mut self, now: Instant) -> Option<Value> {
        if !self.answered && self.cancel.deadline().is_some_and(|d| d <= now) {
            self.cancel.stop();
            self.answered = true;
            if self.keyword && !self.cheap {
                return Some(tool_result(
                    &self.id,
                    &json!({
                        "ok": true,
                        "data": {"status":"incomplete", "truncated":true},
                        "_meta": {"confidence":"partial"},
                        "warnings": [crate::service::helpers::scan_budget_warning()],
                    }),
                ));
            }
            if !self.cheap && !self.cancel.started.load(Ordering::Acquire) {
                return Some(tool_result(
                    &self.id,
                    &tool_error(
                        &self.tool,
                        "BUSY",
                        "request expired in the worker queue; retry shortly".into(),
                        json!({"hint":"retry shortly"}),
                    ),
                ));
            }
            let mut payload = tool_error(
                &self.tool,
                "TIMEOUT",
                format!(
                    "handler '{}' exceeded {}ms timeout",
                    self.tool, self.budget_ms
                ),
                json!({"budget_ms": self.budget_ms, "hint":"narrow the query and retry"}),
            );
            self.report_queue_wait(&mut payload);
            Some(tool_result(&self.id, &payload))
        } else {
            None
        }
    }
}

enum Event {
    Input(Instant, Vec<u8>),
    OversizedInput(Value),
    Done(Value, Option<JobReply>),
    CodeStarted,
    NeedsHeavy(Job),
    Eof,
    Io(io::Error),
}

enum Output {
    Wire(Value),
    Tool {
        id: Value,
        tool: String,
        remember_fresh: Option<bool>,
        payload: Value,
        sources: Vec<ReplySource>,
    },
    Continuation {
        id: Value,
        tool: String,
        cursor: Value,
    },
}

/// Run one MCP session on blocking reader/writer streams.
pub fn serve(
    service: Arc<CodeService>,
    mut input: Box<dyn BufRead + Send>,
    mut output: Box<dyn Write + Send>,
    explicit_root: Option<PathBuf>,
    start: PathBuf,
    profile: ToolProfile,
    output_schema: bool,
) -> anyhow::Result<()> {
    service.install_arc_handle();
    let (events_tx, events_rx) = mpsc::sync_channel(MAX_CALLS * 3);
    let (output_tx, output_rx) = mpsc::channel::<Output>();
    let (jobs_tx, jobs_rx) = mpsc::sync_channel::<Job>(MAX_CALLS);
    let (code_tx, code_rx) = mpsc::sync_channel::<Job>(CODE_WORKERS);
    let (cheap_tx, cheap_rx) = mpsc::sync_channel::<Job>(MAX_CALLS);
    let (keyword_tx, keyword_rx) = mpsc::sync_channel::<Job>(MAX_CALLS);
    let input_tx = events_tx.clone();
    let reader = thread::spawn(move || {
        let mut line = Vec::new();
        loop {
            line.clear();
            let event = match input
                .by_ref()
                .take(MAX_FRAME_BYTES as u64 + 1)
                .read_until(b'\n', &mut line)
            {
                Ok(0) => Event::Eof,
                Ok(_) if line.len() > MAX_FRAME_BYTES => {
                    if input_tx
                        .send(Event::OversizedInput(prefix_id(&line)))
                        .is_err()
                    {
                        break;
                    }
                    if line.last() != Some(&b'\n')
                        && let Err(error) = input.skip_until(b'\n')
                    {
                        let _ = input_tx.send(Event::Io(error));
                        break;
                    }
                    continue;
                }
                Ok(_) => Event::Input(Instant::now(), std::mem::take(&mut line)),
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(err) => Event::Io(err),
            };
            let terminal = !matches!(event, Event::Input(..));
            if input_tx.send(event).is_err() || terminal {
                break;
            }
        }
    });
    let io_tx = events_tx.clone();
    let writer = thread::spawn(move || {
        let mut memory = SessionMemory::from_env();
        let mut pages = ReplyPages::default();
        for message in output_rx {
            let mut pending = None;
            let result = match message {
                Output::Wire(value) => encode_reply(value),
                Output::Continuation { id, tool, cursor } => {
                    encode_reply(tool_result(&id, &pages.resume(&tool, &cursor)))
                }
                Output::Tool {
                    id,
                    tool,
                    remember_fresh,
                    mut payload,
                    sources,
                } => {
                    pending =
                        remember_fresh.and_then(|fresh| memory.prepare(&tool, fresh, &mut payload));
                    let value = if tool == "code.run" && payload.get("error").is_none() {
                        code_result(&id, &payload)
                    } else {
                        tool_result(&id, &payload)
                    };
                    let bytes = serde_json::to_vec(&value);
                    match bytes {
                        Ok(bytes) if bytes.len() >= MAX_REPLY_BYTES => {
                            // Session memory may only remember complete items delivered to the client.
                            pending = None;
                            let first = (payload["ok"] == true)
                                .then(|| pages.start(&id, tool, payload, sources))
                                .flatten();
                            encode_reply(first.map_or(value, |page| tool_result(&id, &page)))
                        }
                        bytes => bytes,
                    }
                }
            }
            .map_err(io::Error::from)
            .and_then(|bytes| output.write_all(&bytes))
            .and_then(|()| output.write_all(b"\n"))
            .and_then(|()| output.flush());
            if let Err(err) = result {
                let kind = err.kind();
                let _ = io_tx.try_send(Event::Io(io::Error::new(kind, err.to_string())));
                return Err(err);
            }
            if let Some(pending) = pending {
                memory.commit(pending);
            }
        }
        Ok(())
    });
    let mut workers = Vec::new();
    let keyword_workers =
        thread::available_parallelism().map_or(2, |cores| cores.get().clamp(2, 4));
    for (cheap, count, jobs) in [
        (false, 2, jobs_rx),
        (
            false,
            if profile != ToolProfile::Direct {
                CODE_WORKERS
            } else {
                0
            },
            code_rx,
        ),
        (true, DISPATCH_CONCURRENCY - 2, cheap_rx),
        (false, keyword_workers, keyword_rx),
    ] {
        let jobs = Arc::new(Mutex::new(jobs));
        for _ in 0..count {
            let jobs = jobs.clone();
            let events = events_tx.clone();
            let svc = service.clone();
            workers.push(thread::spawn(move || {
                CHEAP_WORKER.set(cheap);
                loop {
                    let Ok(job) = jobs
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner)
                        .recv()
                    else {
                        break;
                    };
                    if job.tool == "code.run" && job.profile == ToolProfile::Code {
                        let _ = job
                            .cancel
                            .deadline
                            .set(Instant::now() + Duration::from_millis(code::REQUEST_MS));
                        if events.send(Event::CodeStarted).is_err() {
                            break;
                        }
                    }
                    let event = match run_job(&svc, &job) {
                        Some(JobReply::NeedsHeavy) => Event::NeedsHeavy(job),
                        response => Event::Done(job.id, response),
                    };
                    if events.send(event).is_err() {
                        break;
                    }
                }
            }));
        }
    }
    drop(events_tx);
    let mut session = Session {
        profile,
        output_schema,
        service: &service,
        output: output_tx,
        jobs: jobs_tx,
        code_jobs: code_tx,
        cheap_jobs: cheap_tx,
        keyword_jobs: keyword_tx,
        explicit_root,
        start,
        active: HashMap::new(),
        waiting: Vec::new(),
        roots_by: None,
        wants_roots: false,
        initialized: false,
        warm: None,
    };
    let io_result = session.run(&events_rx);
    for request in session.active.values() {
        request.cancel.stop();
    }
    let warm = session.warm.take();
    drop(session);
    drop(events_rx);
    for worker in workers {
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("MCP worker panicked"))?;
    }
    // A cold index build can outlast the client; stop it but do not wait.
    if let Some((cancel, _index)) = warm {
        cancel.stop();
    }
    if io_result.is_ok() {
        let _ = reader.join();
    }
    let out_result = writer
        .join()
        .map_err(|_| anyhow::anyhow!("MCP writer panicked"))?;
    service.config().checkpoint_all_wal();
    tracing::info!("shutdown_complete");
    match io_result.and(out_result) {
        Err(err) if err.kind() == io::ErrorKind::BrokenPipe => Ok(()),
        result => Ok(result?),
    }
}

struct Session<'a> {
    profile: ToolProfile,
    output_schema: bool,
    service: &'a Arc<CodeService>,
    output: mpsc::Sender<Output>,
    jobs: mpsc::SyncSender<Job>,
    code_jobs: mpsc::SyncSender<Job>,
    cheap_jobs: mpsc::SyncSender<Job>,
    keyword_jobs: mpsc::SyncSender<Job>,
    explicit_root: Option<PathBuf>,
    start: PathBuf,
    active: HashMap<String, Active>,
    waiting: Vec<Job>,
    roots_by: Option<Instant>,
    wants_roots: bool,
    initialized: bool,
    warm: Option<(Arc<Cancellation>, JoinHandle<()>)>,
}

impl Session<'_> {
    fn run(&mut self, events: &mpsc::Receiver<Event>) -> io::Result<()> {
        let mut eof_deadline = None;
        loop {
            let now = Instant::now();
            for call in self.active.values_mut() {
                if let Some(response) = call.expire(now) {
                    let _ = self.output.send(Output::Wire(response));
                }
            }
            if eof_deadline.is_some_and(|deadline| {
                deadline <= now || self.active.values().all(|call| call.answered)
            }) {
                return Ok(());
            }
            if self.roots_by.is_some_and(|when| when <= now) {
                self.select_root(None);
            }
            let next = self
                .active
                .values()
                .filter(|call| !call.answered)
                .filter_map(|call| call.cancel.deadline())
                .chain(self.roots_by)
                .chain(eof_deadline)
                .min();
            let event = match next {
                Some(t) => match events.recv_timeout(t.saturating_duration_since(Instant::now())) {
                    Ok(event) => event,
                    Err(mpsc::RecvTimeoutError::Timeout) => continue,
                    Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                },
                None => match events.recv() {
                    Ok(event) => event,
                    Err(_) => return Ok(()),
                },
            };
            match event {
                Event::Input(at, line) => self.message(at, &line),
                Event::NeedsHeavy(job) => {
                    let key = job.id.to_string();
                    if let Some(call) = self.active.get_mut(&key).filter(|call| !call.answered) {
                        call.cheap = false;
                        call.cancel.started.store(false, Ordering::Release);
                        if let Err(mpsc::TrySendError::Full(job)) = self.keyword_jobs.try_send(job)
                        {
                            self.active.remove(&key);
                            self.send(tool_result(
                                &job.id,
                                &tool_error(
                                    &job.tool,
                                    "BUSY",
                                    "tool queue is full; retry".into(),
                                    json!({}),
                                ),
                            ));
                        }
                    } else {
                        self.active.remove(&key);
                    }
                }
                Event::Done(id, response) => {
                    if let Some(mut call) = self.active.remove(&id.to_string())
                        && !call.answered
                    {
                        if let Some(reply) = call.expire(Instant::now()) {
                            self.send(reply);
                        } else if let Some(response) = response {
                            let output = match response {
                                JobReply::Tool(mut payload, sources) => {
                                    call.report_queue_wait(&mut payload);
                                    Output::Tool {
                                        id,
                                        tool: call.tool,
                                        remember_fresh: call.remember_fresh,
                                        payload,
                                        sources,
                                    }
                                }
                                JobReply::Rpc(reply) => Output::Wire(reply),
                                JobReply::NeedsHeavy => unreachable!(),
                            };
                            let _ = self.output.send(output);
                        }
                    }
                }
                Event::OversizedInput(id) => {
                    self.send(rpc_error(&id, -32700, "MCP request exceeds 8 MiB"))
                }
                Event::CodeStarted => {}
                Event::Eof => {
                    eof_deadline = Some(Instant::now() + EOF_DRAIN);
                    if self.roots_by.is_some() {
                        self.select_root(None);
                    }
                }
                Event::Io(err) => return Err(err),
            }
        }
    }

    fn message(&mut self, at: Instant, line: &[u8]) {
        let Ok(value) = serde_json::from_slice::<Value>(line) else {
            self.send(rpc_error(&Value::Null, -32700, "Parse error"));
            return;
        };
        let id = &value["id"];
        if value["jsonrpc"] != "2.0"
            || (!id.is_null() && !id.is_string() && !id.is_i64() && !id.is_u64())
        {
            self.send(rpc_error(&Value::Null, -32600, "Invalid Request"));
            return;
        }
        let Some(method) = value["method"].as_str() else {
            if self.roots_by.is_some() && id == ROOTS_ID {
                let root = value
                    .pointer("/result/roots")
                    .and_then(Value::as_array)
                    .and_then(|roots| pick_root(roots, &self.start));
                self.select_root(root);
            } else if value.get("method").is_some()
                || (value.get("result").is_none() && value.get("error").is_none())
            {
                self.send(rpc_error(id, -32600, "Invalid Request"));
            }
            return;
        };
        let params = &value["params"];
        if id.is_null() {
            match method {
                "notifications/initialized"
                    if self.initialized && self.warm.is_none() && self.roots_by.is_none() =>
                {
                    if self.wants_roots {
                        self.roots_by = Some(Instant::now() + ROOTS_WAIT);
                        self.send(json!({"jsonrpc":"2.0", "id":ROOTS_ID, "method":"roots/list"}));
                    } else {
                        self.select_root(None);
                    }
                }
                "notifications/cancelled" => {
                    if let Some(call) = self.active.get_mut(&params["requestId"].to_string()) {
                        call.cancel.stop();
                        call.answered = true;
                    }
                }
                _ => {}
            }
            return;
        }
        let response = match method {
            "initialize" if !self.initialized => {
                let Some(version) = params["protocolVersion"].as_str() else {
                    self.send(rpc_error(id, -32602, "initialize requires protocolVersion"));
                    return;
                };
                self.initialized = true;
                self.wants_roots = self.explicit_root.is_none()
                    && params
                        .pointer("/capabilities/roots")
                        .is_some_and(Value::is_object);
                result(
                    id,
                    json!({
                        "protocolVersion": if PROTOCOLS.contains(&version) { version } else { PROTOCOLS[0] },
                        "capabilities":{"tools":{"listChanged":false}},
                        "serverInfo":{"name":"symslice-engine", "version":BUILD_VERSION},
                        "instructions": self.profile.instructions(),
                    }),
                )
            }
            "initialize" => rpc_error(id, -32600, "Already initialized"),
            "ping" => result(id, json!({})),
            "tools/list" if self.initialized => {
                result(id, json!({"tools":self.profile.tools(self.output_schema)}))
            }
            "tools/call" if self.initialized => {
                self.submit(at, id, params);
                return;
            }
            "tools/list" | "tools/call" => rpc_error(id, -32002, "Server not initialized"),
            _ => rpc_error(id, -32601, "Method not found"),
        };
        self.send(response);
    }

    fn select_root(&mut self, client: Option<PathBuf>) {
        self.roots_by = None;
        // Clients often report the folder they started in; widen it to its git root.
        let root = self
            .explicit_root
            .take()
            .or_else(|| {
                client
                    .as_deref()
                    .map(nearest_workspace)
                    .filter(|root| !broad_root(root))
            })
            .or_else(|| project_workspace(&self.start));
        let cancel = Arc::new(Cancellation::new(None));
        let flag = cancel.clone();
        let svc = self.service.clone();
        svc.set_workspace(root);
        let job = thread::spawn(move || {
            let _scope = flag.enter();
            svc.warm_selected_workspace();
        });
        self.warm = Some((cancel, job));
        for job in std::mem::take(&mut self.waiting) {
            // active bounds the sum of waiting, queued and running jobs.
            let cheap = cheap_call(&job.tool, &job.args);
            self.enqueue(job, cheap);
        }
    }

    fn submit(&mut self, at: Instant, id: &Value, params: &Value) {
        let args = if params["arguments"].is_null() {
            json!({})
        } else {
            params["arguments"].clone()
        };
        let Some(tool) = params["name"].as_str().filter(|_| args.is_object()) else {
            self.send(rpc_error(
                id,
                -32602,
                "tools/call requires a name and object arguments",
            ));
            return;
        };
        let code_tool = (self.profile != ToolProfile::Direct && tool == "code.run")
            || (self.profile == ToolProfile::Code && tool == "describe");
        if self.profile == ToolProfile::Code && !code_tool {
            self.send(tool_result(
                id,
                &code::failed(
                    "NOT_FOUND",
                    "Unknown code-profile tool.",
                    "Call code.run or describe.",
                ),
            ));
            return;
        }
        let key = id.to_string();
        if self.active.contains_key(&key) {
            self.send(rpc_error(id, -32600, "Request id is already in use"));
            return;
        }
        if let Some(cursor) = args.get("reply_cursor")
            && tool_definitions().iter().any(|entry| entry["name"] == tool)
        {
            let _ = self.output.send(Output::Continuation {
                id: id.clone(),
                tool: tool.into(),
                cursor: cursor.clone(),
            });
            return;
        }
        let cheap = cheap_call(tool, &args);
        let code_run = code_tool && tool == "code.run";
        if (code_run
            && self
                .active
                .values()
                .filter(|call| call.tool == "code.run")
                .count()
                >= CODE_WORKERS)
            || self.active.len() >= MAX_CALLS
            || (!cheap && self.active.values().filter(|call| !call.cheap).count() >= MAX_CALLS - 1)
        {
            self.send(tool_result(
                id,
                &tool_error(tool, "BUSY", "tool queue is full; retry".into(), json!({})),
            ));
            return;
        }
        let budget_ms = if code_run {
            code::REQUEST_MS
        } else {
            budget(tool, &args)
        };
        let cancel = Arc::new(Cancellation::new(
            (!code_run && budget_ms > 0).then(|| at + Duration::from_millis(budget_ms)),
        ));
        self.active.insert(
            key,
            Active {
                id: id.clone(),
                tool: tool.into(),
                budget_ms,
                received_at: at,
                remember_fresh: (tool == "read" || (tool == "outline" && args["view"] == "file"))
                    .then(|| {
                        args["fresh"] == true
                            || (tool == "read" && args["full"] == true)
                            || args["fresh"]
                                .as_str()
                                .is_some_and(|s| s.eq_ignore_ascii_case("true"))
                    }),
                cancel: cancel.clone(),
                answered: false,
                cheap,
                keyword: keyword_search(tool, &args),
            },
        );
        let job = Job {
            profile: if code_tool {
                ToolProfile::Code
            } else {
                ToolProfile::Direct
            },
            id: id.clone(),
            tool: tool.into(),
            args,
            cancel,
        };
        if self.roots_by.is_some() {
            self.waiting.push(job);
        } else {
            if self.warm.is_none() {
                self.select_root(None);
            }
            self.enqueue(job, cheap);
        }
    }

    fn enqueue(&self, job: Job, cheap: bool) {
        let queue = if job.profile == ToolProfile::Code && job.tool == "code.run" {
            &self.code_jobs
        } else if cheap {
            &self.cheap_jobs
        } else if keyword_search(&job.tool, &job.args) {
            &self.keyword_jobs
        } else {
            &self.jobs
        };
        let _ = queue.try_send(job);
    }

    fn send(&self, value: Value) {
        let _ = self.output.send(Output::Wire(value));
    }
}

enum JobReply {
    NeedsHeavy,
    Tool(Value, Vec<ReplySource>),
    Rpc(Value),
}

fn keyword_search(tool: &str, args: &Value) -> bool {
    tool == "search" && (args["mode"].is_null() || args["mode"] == "keyword")
}

fn cheap_call(tool: &str, args: &Value) -> bool {
    let enabled = |key: &str| {
        args[key] == true
            || args[key]
                .as_str()
                .is_some_and(|s| s.eq_ignore_ascii_case("true"))
    };
    match tool {
        "read" => {
            !enabled("with_neighbors")
                && !enabled("full")
                && args["refs"].as_array().is_some_and(|refs| refs.len() <= 8)
        }
        "outline" => {
            (args["view"] == "file"
                || (args["view"].is_null()
                    && (args["path"].is_string() || args["paths"].is_array())))
                && args["paths"]
                    .as_array()
                    .is_none_or(|paths| paths.len() <= 8)
        }
        "search" => {
            (args["mode"].is_null() || args["mode"] == "keyword")
                && (args["exact_names"].is_null() || enabled("exact_names"))
                && !enabled("fuzzy")
                && !enabled("with_neighbors")
                && (args["compact"].is_null() || enabled("compact"))
                && (args["limit"].is_null()
                    || args["limit"]
                        .as_u64()
                        .or_else(|| args["limit"].as_str()?.parse().ok())
                        .is_some_and(|n| n <= 25))
                && args["cursor"].is_null()
                && args["query"].as_str().is_some_and(|query| {
                    let query = query.trim();
                    (3..=128).contains(&query.len())
                        && query
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b"_.:".contains(&b))
                })
        }
        "references" | "impact" | "health" | "code.run" => false,
        #[cfg(test)]
        "test_block" => false,
        _ => true,
    }
}

fn run_job(service: &CodeService, job: &Job) -> Option<JobReply> {
    let _scope = job.cancel.enter();
    let _storage = symslice_storage::cancellation::enter(request_stopped);
    if job.cancel.stopped() {
        return None;
    }
    job.cancel.started.store(true, Ordering::Release);
    pages::capture_sources(matches!(job.tool.as_str(), "read" | "outline"));
    let outcome = catch_unwind(AssertUnwindSafe(|| match job.profile {
        ToolProfile::Code => Ok(code::call(service, &job.tool, &job.args)),
        ToolProfile::Direct | ToolProfile::Both => dispatch(service, &job.tool, job.args.clone()),
    }));
    let sources = pages::take_sources();
    if job.cancel.stopped() {
        return None;
    }
    Some(match outcome {
        Ok(Ok(payload)) => JobReply::Tool(payload, sources),
        Ok(Err(err)) if err.is::<NeedsHeavyWorker>() => JobReply::NeedsHeavy,
        Ok(Err(err)) => JobReply::Rpc(rpc_error(
            &job.id,
            -32603,
            &format!("tool '{}' failed: {err:#}", job.tool),
        )),
        Err(_) => {
            tracing::error!(tool = %job.tool, "dispatch worker panicked");
            JobReply::Tool(
                tool_error(
                    &job.tool,
                    "HANDLER_PANIC",
                    "dispatch worker panicked".into(),
                    json!({}),
                ),
                Vec::new(),
            )
        }
    })
}

fn dispatch_public(service: &CodeService, tool: &str, args: Value) -> anyhow::Result<Value> {
    if tool_definitions().iter().any(|entry| entry["name"] == tool) {
        service.dispatch(tool, args)
    } else {
        registry::not_found(service, tool)
    }
}

#[cfg(not(test))]
use dispatch_public as dispatch;

#[cfg(not(test))]
fn budget(tool: &str, _args: &Value) -> u64 {
    registry::timeout_ms(tool)
}

#[cfg(test)]
#[path = "rpc_tests.rs"]
mod tests;
#[cfg(test)]
use tests::{budget, dispatch};

fn result(id: &Value, value: Value) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "result":value})
}

fn prefix_id(bytes: &[u8]) -> Value {
    struct RequestId<'a>(&'a mut Value);
    impl<'de> Visitor<'de> for RequestId<'_> {
        type Value = ();

        fn expecting(&self, out: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            out.write_str("a request object")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut map: M) -> Result<(), M::Error> {
            while let Some(key) = map.next_key::<String>()? {
                if key == "id" {
                    let id = map.next_value::<Value>()?;
                    if id.is_string() || id.is_i64() || id.is_u64() {
                        *self.0 = id;
                    }
                    return Ok(());
                }
                map.next_value::<IgnoredAny>()?;
            }
            Ok(())
        }
    }
    let mut id = Value::Null;
    // The rest of the frame is deliberately unavailable, including the closing brace.
    let _ = serde_json::Deserializer::from_slice(bytes).deserialize_map(RequestId(&mut id));
    id
}

fn describe_tool(tool: &Value, output_schema: bool) -> Value {
    let mut definition = json!({"name":tool["name"],"description":tool["description"],"inputSchema":tool["inputSchema"]});
    if output_schema && let Some(schema) = tool.get("outputSchema") {
        definition["outputSchema"] = schema.clone();
    }
    definition
}

fn rpc_error(id: &Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0", "id":id, "error":{"code":code,"message":message}})
}

fn encode_reply(value: Value) -> serde_json::Result<Vec<u8>> {
    let bytes = serde_json::to_vec(&value)?;
    if bytes.len() < MAX_REPLY_BYTES {
        return Ok(bytes);
    }
    let id = &value["id"];
    let id = if id.is_number() || id.as_str().is_some_and(|id| id.len() <= 1024) {
        id
    } else {
        &Value::Null
    };
    let message = "Reply exceeds 64 KiB. Narrow the scope or split the request.";
    let capped = if value["result"]["content"].is_array() {
        tool_result(
            id,
            &json!({"ok":false,"data":{"truncated":true},"error":{"code":"LIMIT_CAPPED","message":message},"warnings":["LIMIT_CAPPED"]}),
        )
    } else {
        rpc_error(id, -32603, message)
    };
    serde_json::to_vec(&capped)
}

#[tracing::instrument(level = "debug", name = "query_serialize", skip_all)]
fn tool_result(id: &Value, payload: &Value) -> Value {
    result(
        id,
        json!({"content":[{"type":"text","text":payload.to_string()}],"structuredContent":payload,"isError":payload.get("error").is_some()}),
    )
}

fn code_result(id: &Value, payload: &Value) -> Value {
    let text = match &payload["result"] {
        Value::String(s) => s.clone(),
        Value::Array(values) if values.iter().all(Value::is_string) => values
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n"),
        value => value.to_string(),
    };
    let mut content = vec![json!({"type":"text","text":text})];
    let mut structured = json!({"result":payload["result"]});
    if let Some(warnings) = payload["warnings"].as_array() {
        let text = warnings
            .iter()
            .filter_map(Value::as_str)
            .collect::<Vec<_>>()
            .join("\n");
        content.push(json!({"type":"text","text":text}));
        structured["warnings"] = payload["warnings"].clone();
    }
    result(
        id,
        json!({"content":content,"structuredContent":structured,"isError":false}),
    )
}

fn tool_error(tool: &str, code: &str, message: String, mut detail: Value) -> Value {
    if tool == "code.run" {
        let hint = if code == "BUSY" {
            "Retry when a script slot is available."
        } else {
            "Retry with a smaller script or less work per tool call."
        };
        return code::failed(code, &message, hint);
    }
    detail["tool"] = json!(tool);
    json!({"ok":false,"error":{"category":if code == "HANDLER_PANIC" {"internal"} else {"transient"},"code":code,"message":message,"detail":detail}})
}

pub(crate) fn project_workspace(start: &Path) -> Option<PathBuf> {
    let root = nearest_workspace(start);
    if broad_root(&root) {
        return None;
    }
    let markers = [
        ".git",
        "Cargo.toml",
        "go.mod",
        "package.json",
        "pyproject.toml",
        "pom.xml",
        "CMakeLists.txt",
        ".symslice.toml",
    ];
    markers
        .iter()
        .any(|marker| root.join(marker).exists())
        .then_some(root)
}

pub(crate) fn nearest_workspace(start: &Path) -> PathBuf {
    start
        .ancestors()
        .find(|dir| dir.join(".git").exists())
        .unwrap_or(start)
        .to_path_buf()
}

fn broad_root(root: &Path) -> bool {
    let canonical = root.canonicalize().ok();
    let root = canonical.as_deref().unwrap_or(root);
    root.parent().is_none()
        || dirs::home_dir().is_some_and(|home| home.canonicalize().unwrap_or(home) == root)
}

fn pick_root(roots: &[Value], start: &Path) -> Option<PathBuf> {
    let roots: Vec<PathBuf> = roots
        .iter()
        .filter_map(|r| file_uri(r["uri"].as_str()?))
        .filter(|root| !broad_root(root))
        .collect();
    roots
        .iter()
        .filter(|r| start.starts_with(r))
        .max_by_key(|r| r.components().count())
        .or_else(|| roots.first())
        .cloned()
}

fn file_uri(uri: &str) -> Option<PathBuf> {
    let path = uri.strip_prefix("file://")?;
    let path = path
        .strip_prefix("localhost/")
        .map(|_| &path[9..])
        .unwrap_or(path);
    if !path.starts_with('/') || path.contains(['?', '#']) {
        return None;
    }
    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.bytes();
    while let Some(b) = bytes.next() {
        decoded.push(if b == b'%' {
            (bytes.next()? as char).to_digit(16)? as u8 * 16
                + (bytes.next()? as char).to_digit(16)? as u8
        } else {
            b
        });
    }
    let decoded = String::from_utf8(decoded).ok()?;
    #[cfg(windows)]
    let decoded = decoded.strip_prefix('/').unwrap_or(&decoded);
    let path = PathBuf::from(decoded);
    path.is_absolute().then_some(path)
}
