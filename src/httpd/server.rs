use std::borrow::Cow;
use std::cell::Cell;
use std::collections::VecDeque;
use std::fmt;
use std::io::{self, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::os::fd::{AsRawFd, RawFd};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

use super::bufio::BufReader;
use super::conn::{
    ConnHandle, ConnInner, ConnWriter, HijackConn, PrefixReader, ReadEnd, SEND_BLOCK, TryWriter,
    Unsent, timeout_error,
};
use super::ctx::{RequestCtx, next_conn_id};
use super::date::server_date;
use super::header::{ParseError, RequestHeader};
use super::intake::{Chunks, Heading, Stage, Verdict, with_scratch};
use super::listed::Feed;
use super::listener::{Wait, WakePipe, configure_accepted, set_stall_window, wait_readable};
use super::poller::{Host, Interest, Parked, Poller};
use super::received::{MAX_RECEIVED_BYTES, Received, ReceivedHold};
use super::request::{
    DEFAULT_MAX_REQUEST_BODY_SIZE, HeadError, MSG_REQUEST_TIMEOUT, RequestError, quiet_io,
};
use super::workers::{Job, Overload, Pool, PoolView, RESERVE_WORKERS, Turn, pool, started_pool};
use crate::kv;
use crate::log::{self, Logger, Throttle, ToValue, for_component};
use crate::metrics::{self, PathTimes};
use crate::sync::{Condvar, Mutex};

mod answers;

use answers::{Answers, Held};

pub(crate) use answers::{Rescue, Unsettled};

pub type Handler = Arc<dyn Fn(&mut RequestCtx) + Send + Sync>;
pub type HeaderReceived = fn(&mut RequestHeader) -> RequestConfig;
pub type Reserved = fn(&RequestHeader) -> bool;
pub type PathObserver = Arc<dyn Fn(&PathTimes) + Send + Sync>;

pub const DEFAULT_CONCURRENCY: usize = 256 * 1024;
pub const MSG_TOO_MANY_CONNECTIONS: &str = "too many connections";
pub const MSG_SERVER_BUSY: &str = r#"{"error":"server busy"}"#;
pub const DEFAULT_MAX_PENDING_WRITE_BYTES: usize = 256 << 20;
const SMALL_ANSWER_ROOM: usize = 64 << 20;

const NEW_CONN_CLOSABLE_AFTER: Duration = Duration::from_secs(5);
const WORKER_STACK_SIZE: usize = 8 << 20;
const RECEIVE_FIRST: usize = 4 << 10;
const RECEIVE_STEP: usize = 16 << 10;
const RECEIVE_EXACT: usize = 32 << 10;
const CHUNKED_SLACK: usize = 64 << 10;
const FEED_PASS: usize = 1 << 20;
const REFUSAL_WRITE_WINDOW: Duration = Duration::from_secs(1);
const STALL_WINDOW: Duration = Duration::from_secs(30);
const TRANSFER_PLACES: usize = 3;
const LONG_ANSWER_WORKERS: usize = 32;
const PLACES_KEPT_FROM_LISTS: usize = 4;
const PARKED_OVERHEAD: usize = 1024;
const CUT_LOG_INTERVAL: Duration = Duration::from_secs(60);
const CUT_NOT_READING: &str = "the client stopped reading";
const CUT_NO_PLACE: &str = "too many long responses";
const ACCEPT_RETRY_MIN: Duration = Duration::from_millis(5);
const ACCEPT_RETRY_MAX: Duration = Duration::from_secs(1);
const ADMISSION_QUEUE_PER_PERMIT: usize = 64;
const ADMISSION_QUEUE_BYTES: usize = 64 << 20;
const CONTINUE: &[u8] = b"HTTP/1.1 100 Continue\r\n\r\n";

static ACCEPT_THROTTLE: Throttle = Throttle::new(Duration::from_secs(60));

fn next_accept_delay(delay: Duration) -> Duration {
    if delay.is_zero() {
        return ACCEPT_RETRY_MIN;
    }

    (delay * 2).min(ACCEPT_RETRY_MAX)
}

fn http_log() -> Logger {
    for_component("http")
}

pub fn handler(f: impl Fn(&mut RequestCtx) + Send + Sync + 'static) -> Handler {
    Arc::new(f)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RequestConfig {
    pub read_timeout: Option<Duration>,
    pub write_timeout: Option<Duration>,
    pub max_request_body_size: Option<usize>,
    pub stall_window: Option<Duration>,
}

#[derive(Clone, Copy, Debug)]
pub struct Admission {
    pub classify: fn(&[u8]) -> bool,
    pub permits: fn() -> usize,
}

#[derive(Clone)]
pub struct ServerConfig {
    pub handler: Handler,
    pub header_received: Option<HeaderReceived>,
    pub reserved: Option<Reserved>,
    pub writes: Option<Reserved>,
    pub admission: Option<Admission>,
    pub workers: usize,
    pub queue_timeout: Duration,
    pub name: String,
    pub concurrency: usize,
    pub read_buffer_size: usize,
    pub write_buffer_size: usize,
    pub read_timeout: Duration,
    pub write_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_request_body_size: usize,
    pub max_pending_write_bytes: usize,
    pub stall_window: Duration,
    pub observe_path: Option<PathObserver>,
    pub refused: Option<fn()>,
    pub cut_labels: Option<fn(&RequestCtx) -> CutLabels>,
}

#[derive(Clone, Debug)]
pub struct CutLabels {
    pub method: String,
    pub route: String,
    pub request_id: String,
}

impl ServerConfig {
    pub fn new(handler: Handler) -> ServerConfig {
        ServerConfig {
            handler,
            header_received: None,
            reserved: None,
            writes: None,
            admission: None,
            workers: 0,
            queue_timeout: Duration::ZERO,
            name: String::new(),
            concurrency: DEFAULT_CONCURRENCY,
            read_buffer_size: 4096,
            write_buffer_size: 4096,
            read_timeout: Duration::ZERO,
            write_timeout: Duration::ZERO,
            idle_timeout: Duration::ZERO,
            max_request_body_size: DEFAULT_MAX_REQUEST_BODY_SIZE,
            max_pending_write_bytes: DEFAULT_MAX_PENDING_WRITE_BYTES,
            stall_window: STALL_WINDOW,
            observe_path: None,
            refused: None,
            cut_labels: None,
        }
    }
}

impl fmt::Debug for ServerConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ServerConfig")
            .field("name", &self.name)
            .field("concurrency", &self.concurrency)
            .field("read_buffer_size", &self.read_buffer_size)
            .field("read_timeout", &self.read_timeout)
            .field("write_timeout", &self.write_timeout)
            .field("idle_timeout", &self.idle_timeout)
            .field("max_request_body_size", &self.max_request_body_size)
            .field("max_pending_write_bytes", &self.max_pending_write_bytes)
            .finish()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ShutdownError {
    DeadlineExceeded,
}

impl fmt::Display for ShutdownError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            ShutdownError::DeadlineExceeded => f.write_str("drain timeout expired"),
        }
    }
}

impl std::error::Error for ShutdownError {}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PathView {
    pub waiting: i64,
    pub queued: i64,
    pub serving: i64,
    pub writing: i64,
    pub accepted: u64,
    pub pool: PoolView,
    pub accept_thread: Option<u64>,
    pub poller_thread: Option<u64>,
}

#[repr(align(128))]
#[derive(Default)]
struct PollerCounts {
    dispatched: AtomicU64,
}

#[repr(align(128))]
#[derive(Default)]
struct AcceptCounts {
    accepted: AtomicU64,
}

#[repr(align(128))]
#[derive(Default)]
struct WorkerCounts {
    picked: AtomicU64,
    left: AtomicU64,
    requeued: AtomicU64,
}

#[repr(align(128))]
#[derive(Default)]
struct ColdCounts {
    handed: AtomicU64,
    accept_thread: AtomicU64,
    poller_thread: AtomicU64,
}

#[derive(Default)]
struct Phases {
    poller: PollerCounts,
    accept: AcceptCounts,
    workers: WorkerCounts,
    cold: ColdCounts,
}

thread_local! {
    static WOKE_AT: Cell<Option<Instant>> = const { Cell::new(None) };
}

fn held_log_due(last: &Mutex<Option<Instant>>, now: Instant) -> bool {
    let mut last = last.lock();
    if last.is_some_and(|t| now.saturating_duration_since(t) <= Duration::from_secs(60)) {
        return false;
    }
    *last = Some(now);
    true
}

fn poller_now() -> Instant {
    WOKE_AT.with(Cell::get).unwrap_or_else(Instant::now)
}

fn mark_thread(slot: &AtomicU64) -> u64 {
    let tid = metrics::current_thread_id().unwrap_or(0);
    slot.store(tid, Ordering::Relaxed);
    tid
}

fn unmark_thread(slot: &AtomicU64, tid: u64) {
    let _ = slot.compare_exchange(tid, 0, Ordering::Relaxed, Ordering::Relaxed);
}

fn thread_of(slot: &AtomicU64) -> Option<u64> {
    match slot.load(Ordering::Relaxed) {
        0 => None,
        tid => Some(tid),
    }
}

struct ServingMark<'a> {
    counts: &'a WorkerCounts,
    active: Cell<bool>,
}

impl<'a> ServingMark<'a> {
    fn new(counts: &'a WorkerCounts) -> ServingMark<'a> {
        counts.picked.fetch_add(1, Ordering::Relaxed);
        ServingMark::resume(counts)
    }

    fn resume(counts: &'a WorkerCounts) -> ServingMark<'a> {
        ServingMark {
            counts,
            active: Cell::new(true),
        }
    }

    fn hand_over(&self) {
        self.active.set(false);
    }

    fn leave(&self) {
        if self.active.replace(false) {
            self.counts.left.fetch_add(1, Ordering::Relaxed);
        }
    }
}

impl Drop for ServingMark<'_> {
    fn drop(&mut self) {
        self.leave();
    }
}

#[derive(Default)]
struct PendingTotal {
    bytes: usize,
    writes: i64,
    lists: usize,
}

pub(crate) struct ConnState {
    pub(crate) inner: Arc<ConnInner>,
    leftover: Vec<u8>,
    request_num: u64,
    conn_id: u64,
    conn_time: Instant,
    previous_write_timeout: Duration,
    stage: Stage,
    end: Option<ReadEnd>,
    reserved: bool,
    hooked: bool,
    parked: (Option<Instant>, Option<Instant>),
    out: Option<Pending>,
    read_at: Option<Instant>,
    queued_at: Option<Instant>,
    whole: bool,
    pass: Option<Pass>,
    refused: bool,
    admission_wait: Duration,
    interim: Option<usize>,
    held: Option<ReceivedHold>,
    behind: bool,
    stall: Duration,
    labels: Option<Box<CutLabels>>,
}

impl ConnState {
    fn leads(&self) -> bool {
        self.held.as_ref().is_some_and(ReceivedHold::leads)
    }

    fn outgrows_first(&self) -> bool {
        match self.stage {
            Stage::Idle | Stage::Head(_) => self.leftover.len() >= RECEIVE_FIRST,
            Stage::Fixed { total } => total > RECEIVE_FIRST,
            Stage::Chunked(_) => self.interim.is_some() || self.leftover.len() >= RECEIVE_FIRST,
            Stage::Ready => false,
        }
    }

    fn keep_rest(&mut self, br: &mut BufReader<PrefixReader>) {
        self.leftover = br.take_buffered();
        let (rest, end) = br.get_mut().take_rest();
        self.leftover.reserve_exact(rest.len());
        self.leftover.extend_from_slice(&rest);
        self.end = end;
    }

    fn owes_interim(&self) -> bool {
        self.interim.is_some_and(|n| n < CONTINUE.len())
    }

    fn queue_times(&mut self, picked: Instant) -> (Duration, Duration) {
        let read_at = self.read_at.take();
        match self.queued_at.take() {
            Some(queued) => (
                read_at.map_or(Duration::ZERO, |r| queued.saturating_duration_since(r)),
                picked.saturating_duration_since(queued),
            ),
            None => (
                read_at.map_or(Duration::ZERO, |r| picked.saturating_duration_since(r)),
                Duration::ZERO,
            ),
        }
    }
}

pub(crate) struct Pass {
    server: Arc<ServerInner>,
    spent: bool,
}

impl Drop for Pass {
    fn drop(&mut self) {
        if !self.spent {
            self.server.leave_admission();
        }
    }
}

struct Deferred {
    st: ConnState,
    at: Instant,
    expires: Option<Instant>,
    size: usize,
}

#[derive(Default)]
struct GateState {
    running: usize,
    long_lists: usize,
    transfers: usize,
    queue: VecDeque<Deferred>,
    bytes: usize,
    started: bool,
    closed: bool,
}

impl GateState {
    fn list_room(&self, permits: usize, total: usize) -> usize {
        permits.min(total.saturating_sub(self.long_lists + self.transfers))
    }

    fn push(&mut self, d: Deferred) {
        self.bytes = self.bytes.saturating_add(d.size);
        self.queue.push_back(d);
    }

    fn pop_front(&mut self) -> Option<Deferred> {
        let d = self.queue.pop_front()?;
        self.bytes = self.bytes.saturating_sub(d.size);
        Some(d)
    }

    fn take_expired(&mut self, now: Instant, out: &mut Vec<Deferred>) {
        let mut kept = VecDeque::with_capacity(self.queue.len());
        while let Some(d) = self.pop_front() {
            if d.expires.is_some_and(|at| at <= now) {
                out.push(d);
            } else {
                self.bytes = self.bytes.saturating_add(d.size);
                kept.push_back(d);
            }
        }
        self.queue = kept;
    }

    fn next_due(&self) -> Option<Instant> {
        self.queue.iter().filter_map(|d| d.expires).min()
    }
}

enum Ticket {
    Free,
    Late,
    Held(Pass),
}

#[derive(Default)]
struct Gate {
    state: Mutex<GateState>,
    tick: Condvar,
}

impl Gate {
    fn close(&self) {
        self.state.lock().closed = true;
        self.tick.notify_all();
    }
}

#[derive(Default)]
struct Released {
    handed: Vec<Deferred>,
    expired: Vec<Deferred>,
}

struct Pending {
    bytes: Vec<u8>,
    fixed: &'static [u8],
    sent: usize,
    close_after: bool,
    rolling: bool,
    timeout: Duration,
    timing: Box<PendingTiming>,
    _hold: PendingHold,
    feed: Option<Box<Feed>>,
}

impl Pending {
    fn rest(&self) -> &[u8] {
        match self.sent.checked_sub(self.bytes.len()) {
            Some(sent) => self.fixed.get(sent..).unwrap_or_default(),
            None => self.bytes.get(self.sent..).unwrap_or_default(),
        }
    }

    fn deadline(&self, progressed: bool, parked: Option<Instant>, now: Instant) -> Option<Instant> {
        if progressed && self.rolling {
            Some(now + self.timeout)
        } else {
            parked
        }
    }
}

struct PendingTiming {
    times: PathTimes,
    write_from: Instant,
}

pub(crate) struct PendingHold {
    total: Arc<Mutex<PendingTotal>>,
    n: usize,
    list: bool,
    quiet: bool,
}

impl PendingHold {
    fn announce(&mut self) {
        if std::mem::replace(&mut self.quiet, false) {
            self.total.lock().writes += 1;
        }
    }

    fn resize(&mut self, n: usize) {
        let mut total = self.total.lock();
        total.bytes = total.bytes.saturating_sub(self.n).saturating_add(n);
        if self.list {
            total.lists = total.lists.saturating_sub(self.n).saturating_add(n);
        }
        self.n = n;
    }
}

impl Drop for PendingHold {
    fn drop(&mut self) {
        let mut total = self.total.lock();
        total.bytes = total.bytes.saturating_sub(self.n);
        if self.list {
            total.lists = total.lists.saturating_sub(self.n);
        }
        if !self.quiet {
            total.writes -= 1;
        }
    }
}

enum Next {
    Close,
    Idle,
    Partial,
    Ready,
}

impl Parked for ConnState {
    fn fd(&self) -> RawFd {
        self.inner.fd()
    }

    fn interest(&self) -> Interest {
        if self.out.is_some() || self.behind || self.owes_interim() {
            Interest::Write
        } else {
            Interest::Read
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Long {
    List,
    Transfer,
}

pub struct LongPlace {
    server: Arc<ServerInner>,
    long: Long,
}

impl fmt::Debug for LongPlace {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("LongPlace").field(&self.long).finish()
    }
}

impl Drop for LongPlace {
    fn drop(&mut self) {
        self.server.give_back(self.long);
    }
}

pub(crate) struct ServerInner {
    cfg: ServerConfig,
    open: AtomicI32,
    stopping: AtomicBool,
    accept_running: AtomicBool,
    wake: Mutex<Option<Arc<WakePipe>>>,
    poller: Mutex<Option<Arc<Poller<ConnState>>>>,
    last_overflow_log: Mutex<Option<Instant>>,
    last_held_log: Mutex<Option<Instant>>,
    own_pool: Option<Pool>,
    pending_bytes: Arc<Mutex<PendingTotal>>,
    small_bytes: Arc<Mutex<PendingTotal>>,
    cuts: Throttle,
    longest_feed_pass: AtomicUsize,
    received: Arc<Received>,
    received_limit: usize,
    phases: Phases,
    gate: Arc<Gate>,
    answers: Arc<Answers>,
}

impl Drop for ServerInner {
    fn drop(&mut self) {
        self.gate.close();
        self.answers.close();
    }
}

#[derive(Clone)]
pub struct Server {
    inner: Arc<ServerInner>,
}

impl fmt::Debug for Server {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Server")
            .field("cfg", &self.inner.cfg)
            .finish()
    }
}

struct OpenGuard<'a> {
    server: &'a ServerInner,
    counted: Cell<bool>,
}

impl Drop for OpenGuard<'_> {
    fn drop(&mut self) {
        if self.counted.get() && std::thread::panicking() {
            self.server.open.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

enum Sent {
    On(ConnState),
    Over(Outcome),
}

#[derive(Clone, Copy)]
struct Shape {
    connection_close: bool,
    write_timeout: Duration,
    times: PathTimes,
    write_from: Instant,
    hijacked: bool,
    hijack_no_response: bool,
}

enum Outcome {
    Idle(ConnState),
    Partial(ConnState),
    Requeue(ConnState),
    Writing(ConnState),
    Behind(ConnState),
    Close(ConnState),
    Deferred,
    Detached,
    Parked,
    Queue(ConnState),
}

enum Filled {
    Go,
    More,
    Wait,
    Held,
    Closed,
}

impl Server {
    pub fn new(cfg: ServerConfig) -> Server {
        let own_pool = (cfg.workers > 0).then(|| {
            Pool::new(
                "http-worker",
                WORKER_STACK_SIZE,
                cfg.workers,
                RESERVE_WORKERS,
            )
        });
        Server {
            inner: Arc::new(ServerInner {
                own_pool,
                cfg,
                open: AtomicI32::new(0),
                stopping: AtomicBool::new(false),
                accept_running: AtomicBool::new(false),
                wake: Mutex::new(None),
                poller: Mutex::new(None),
                last_overflow_log: Mutex::new(None),
                last_held_log: Mutex::new(None),
                pending_bytes: Arc::new(Mutex::new(PendingTotal::default())),
                small_bytes: Arc::new(Mutex::new(PendingTotal::default())),
                cuts: Throttle::new(CUT_LOG_INTERVAL),
                longest_feed_pass: AtomicUsize::new(0),
                received: Arc::new(Received::default()),
                received_limit: MAX_RECEIVED_BYTES,
                phases: Phases::default(),
                gate: Arc::new(Gate::default()),
                answers: Arc::default(),
            }),
        }
    }

    pub fn config(&self) -> &ServerConfig {
        &self.inner.cfg
    }

    pub fn open_connections(&self) -> i32 {
        self.inner.open.load(Ordering::SeqCst)
    }

    pub fn worker_threads(&self) -> usize {
        self.inner.pool().threads()
    }

    pub fn worker_counts(&self) -> (usize, usize) {
        self.inner.pool().counts()
    }

    pub fn long_exchanges(&self) -> (usize, usize) {
        let gate = self.inner.gate.state.lock();
        (gate.long_lists, gate.transfers)
    }

    pub fn parked_answers(&self) -> (usize, usize) {
        self.inner.answers.held()
    }

    pub fn pending_list_bytes(&self) -> usize {
        self.inner.pending_bytes.lock().lists
    }

    pub fn longest_feed_pass(&self) -> usize {
        self.inner.longest_feed_pass.load(Ordering::Relaxed)
    }

    pub fn path_view(&self) -> PathView {
        let phases = &self.inner.phases;
        let left = phases.workers.left.load(Ordering::Relaxed);
        let picked = phases.workers.picked.load(Ordering::Relaxed);
        let requeued = phases.workers.requeued.load(Ordering::Relaxed);
        let dispatched = phases.poller.dispatched.load(Ordering::Relaxed);
        let writing = self.inner.pending_bytes.lock().writes.max(0)
            + self.inner.small_bytes.lock().writes.max(0);
        let open = i64::from(self.inner.open.load(Ordering::SeqCst));
        let count = |n: u64| i64::try_from(n).unwrap_or(i64::MAX);
        let serving = count(picked.saturating_sub(left));
        let queued = count(dispatched.wrapping_add(requeued).saturating_sub(picked));
        PathView {
            waiting: open
                .saturating_sub(queued)
                .saturating_sub(serving)
                .saturating_sub(writing)
                .max(0),
            queued,
            serving,
            writing,
            accepted: phases
                .accept
                .accepted
                .load(Ordering::Relaxed)
                .wrapping_add(phases.cold.handed.load(Ordering::Relaxed)),
            pool: self
                .inner
                .started_pool()
                .map(Pool::view)
                .unwrap_or_default(),
            accept_thread: thread_of(&phases.cold.accept_thread),
            poller_thread: thread_of(&phases.cold.poller_thread),
        }
    }

    pub fn serve(&self, listener: TcpListener) -> io::Result<()> {
        self.inner.serve(listener)
    }

    pub fn serve_connection(&self, stream: TcpStream, peer_addr: SocketAddr) -> io::Result<()> {
        self.inner.serve_connection(stream, peer_addr)
    }

    pub fn shutdown(&self) -> Result<(), ShutdownError> {
        self.inner.shutdown(None)
    }

    pub fn shutdown_with_timeout(&self, timeout: Duration) -> Result<(), ShutdownError> {
        self.inner.shutdown(Some(timeout))
    }
}

impl Host<ConnState> for ServerInner {
    fn stopping(&self) -> bool {
        self.is_stopping()
    }

    fn woke(&self, now: Instant) {
        WOKE_AT.with(|w| w.set(Some(now)));
    }

    fn accept_finished(&self) -> bool {
        self.accept_done()
    }

    fn expired(self: &Arc<Self>, mut st: ConnState) {
        if st.out.is_some() || st.behind {
            self.log_cut(&st, st.labels.as_deref(), CUT_NOT_READING);
            self.close_conn(st);
            return;
        }
        if st.interim == Some(0) {
            self.answer_timed_out(st);
            return;
        }
        if st.leftover.is_empty() || st.owes_interim() {
            self.close_conn(st);
            return;
        }
        st.stage = Stage::Ready;
        self.phases
            .poller
            .dispatched
            .fetch_add(1, Ordering::Relaxed);
        self.submit_conn(st, poller_now(), false);
    }

    fn drained(&self, st: ConnState) {
        self.close_conn(st);
    }

    fn may_resume(&self) -> bool {
        self.has_room() || !self.received.led()
    }

    fn resumed(self: &Arc<Self>, mut st: ConnState) {
        if !self.has_room() {
            self.hold_of(&mut st).lead();
        }
        self.ready(st);
    }

    fn ready(self: &Arc<Self>, mut st: ConnState) {
        if st.out.is_some() {
            self.flush_pending(st);
            return;
        }
        if st.behind {
            if st.inner.caught_up() {
                st.behind = false;
                self.after_response(st);
            } else {
                let (deadline, closable_at) = st.parked;
                self.register(st, deadline, closable_at);
            }
            return;
        }
        let now = poller_now();
        match self.fill(&mut st, now) {
            Filled::Go => self.dispatch(st, now),
            Filled::Closed => self.close_conn(st),
            Filled::Wait => self.park_partial(st),
            Filled::Held => self.hold_back(st, now),
            Filled::More => {
                if st.leftover.is_empty() {
                    let (deadline, closable_at) = st.parked;
                    self.register(st, deadline, closable_at);
                } else {
                    self.park_partial(st);
                }
            }
        }
    }
}

impl ServerInner {
    pub(crate) fn is_stopping(&self) -> bool {
        self.stopping.load(Ordering::SeqCst)
    }

    pub(crate) fn accept_done(&self) -> bool {
        !self.accept_running.load(Ordering::SeqCst)
    }

    fn has_room(&self) -> bool {
        self.received.bytes() < self.received_limit
    }

    fn wake_poller(&self) {
        if let Some(poller) = self.poller.lock().clone() {
            poller.wake();
        }
    }

    fn concurrency(&self) -> usize {
        if self.cfg.concurrency == 0 {
            DEFAULT_CONCURRENCY
        } else {
            self.cfg.concurrency
        }
    }

    fn server_name(&self) -> &str {
        &self.cfg.name
    }

    fn pool(&self) -> &Pool {
        match &self.own_pool {
            Some(p) => p,
            None => pool(),
        }
    }

    fn observe_path(&self, times: &PathTimes) {
        match &self.cfg.observe_path {
            Some(f) => f(times),
            None => metrics::observe_http_path(times),
        }
    }

    fn started_pool(&self) -> Option<&Pool> {
        match &self.own_pool {
            Some(p) => Some(p),
            None => started_pool(),
        }
    }

    fn read_buffer_size(&self) -> usize {
        self.cfg.read_buffer_size.max(16)
    }

    fn max_body(&self) -> usize {
        if self.cfg.max_request_body_size > 0 {
            self.cfg.max_request_body_size
        } else {
            DEFAULT_MAX_REQUEST_BODY_SIZE
        }
    }

    fn start_request(&self, st: &mut ConnState, now: Instant) {
        st.read_at = Some(now);
        if !self.cfg.read_timeout.is_zero() {
            st.inner
                .set_read_deadline(Some(now + self.cfg.read_timeout));
        } else if !self.cfg.idle_timeout.is_zero() && st.request_num > 0 {
            st.inner.set_read_deadline(None);
        }
        st.stage = Stage::Head(Heading::default());
        st.reserved = false;
        st.hooked = false;
        st.whole = false;
        st.inner.writes.store(false, Ordering::Relaxed);
    }

    fn hold_of<'a>(&self, st: &'a mut ConnState) -> &'a mut ReceivedHold {
        st.held
            .get_or_insert_with(|| ReceivedHold::new(self.received.clone()))
    }

    fn count_received(&self, st: &mut ConnState) {
        let n = st.leftover.capacity().saturating_sub(RECEIVE_FIRST);
        if n > 0 || st.held.is_some() {
            self.hold_of(st).resize(n);
        }
    }

    fn hold_back(&self, st: ConnState, now: Instant) {
        let poller = self.poller.lock().clone();
        let Some(poller) = poller else {
            self.close_conn(st);
            return;
        };
        let deadline = st.inner.read_deadline();
        let since = st.read_at.unwrap_or(now);
        match poller.hold(st, deadline, since) {
            Ok(held) => {
                self.note_held(held, now);
            }
            Err(st) => self.close_conn(st),
        }
    }

    fn note_held(&self, held: usize, now: Instant) -> bool {
        if !held_log_due(&self.last_held_log, now) {
            return false;
        }
        http_log().warn(
            "http requests held, body memory full",
            kv!["held" => held, "received_bytes" => self.received.bytes()],
        );
        true
    }

    fn fill(&self, st: &mut ConnState, now: Instant) -> Filled {
        loop {
            let short = !self.has_room() && !st.leads();
            if short && st.outgrows_first() {
                return Filled::Held;
            }
            if let Some(waiting) = self.send_interim(st) {
                return waiting;
            }
            let limit = match st.stage {
                Stage::Idle | Stage::Head(_) => self.read_buffer_size(),
                Stage::Fixed { total } => total,
                Stage::Chunked(c) => c.limit,
                Stage::Ready => return Filled::Go,
            };
            let room = limit.saturating_sub(st.leftover.len());
            if room == 0 {
                st.whole = matches!(st.stage, Stage::Fixed { .. });
                st.stage = Stage::Ready;
                return Filled::Go;
            }
            let heading = matches!(st.stage, Stage::Idle | Stage::Head(_));
            let first = RECEIVE_FIRST.saturating_sub(st.leftover.len());
            let spare = st.leftover.capacity().saturating_sub(st.leftover.len());
            let step = if !heading && !short {
                RECEIVE_STEP
            } else if first > 0 {
                first
            } else if spare > 0 {
                spare.min(RECEIVE_FIRST)
            } else {
                RECEIVE_FIRST
            };
            let step = match st.stage {
                Stage::Chunked(c) => step.min(c.reach(st.leftover.len(), RECEIVE_FIRST)),
                _ => step,
            };
            let want = room.min(step);
            if st.leftover.len().saturating_add(want) <= RECEIVE_EXACT {
                st.leftover.reserve_exact(want);
            }
            let received = st.inner.receive_available(&mut st.leftover, want);
            let waits = matches!(&received, Err(e) if e.kind() == io::ErrorKind::WouldBlock);
            if waits && st.leftover.len() <= RECEIVE_FIRST {
                st.leftover.shrink_to(RECEIVE_FIRST);
            }
            self.count_received(st);
            let end = match received {
                Ok(0) => ReadEnd::Eof,
                Ok(n) => {
                    if st.leftover.len() == n {
                        st.inner.set_read_deadline(None);
                        self.start_request(st, now);
                    }
                    self.frame(st);
                    continue;
                }
                Err(e) => match e.kind() {
                    io::ErrorKind::WouldBlock => return Filled::More,
                    io::ErrorKind::TimedOut => ReadEnd::Failed(timeout_error()),
                    _ => ReadEnd::Failed(e),
                },
            };
            if st.leftover.is_empty() {
                return Filled::Closed;
            }
            st.end = Some(end);
            st.stage = Stage::Ready;
        }
    }

    fn send_interim(&self, st: &mut ConnState) -> Option<Filled> {
        let sent = st.interim.filter(|&n| n < CONTINUE.len())?;
        match st.inner.send_available(&CONTINUE[sent..]) {
            Ok(0) => Some(Filled::Closed),
            Ok(n) => {
                st.interim = Some(sent + n);
                st.owes_interim().then_some(Filled::Wait)
            }
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Some(Filled::Wait),
            Err(e) => {
                self.log_io_error(st, &e);
                Some(Filled::Closed)
            }
        }
    }

    fn frame(&self, st: &mut ConnState) -> Verdict {
        loop {
            let verdict = match st.stage {
                Stage::Idle | Stage::Head(_) => match self.frame_head(st) {
                    Some(v) => v,
                    None => continue,
                },
                Stage::Fixed { total } => {
                    if st.leftover.len() >= total {
                        st.whole = true;
                        Verdict::Go
                    } else {
                        Verdict::More
                    }
                }
                Stage::Chunked(mut c) => {
                    let v = c.scan(&st.leftover, self.read_buffer_size());
                    st.stage = Stage::Chunked(c);
                    v
                }
                Stage::Ready => Verdict::Go,
            };
            if verdict == Verdict::Go {
                st.stage = Stage::Ready;
            }
            return verdict;
        }
    }

    fn frame_head(&self, st: &mut ConnState) -> Option<Verdict> {
        let size = self.read_buffer_size();
        let seen = st.leftover.len().min(size);
        let mut heading = match st.stage {
            Stage::Head(h) => h,
            _ => Heading::default(),
        };
        let skip = seen < size && !heading.may_end(&st.leftover[..seen]);
        st.stage = Stage::Head(heading);
        if skip {
            return Some(Verdict::More);
        }
        #[cfg(test)]
        if let Stage::Head(h) = &mut st.stage {
            h.parsed += 1;
        }
        with_scratch(|h| {
            let head = match h.parse(&st.leftover[..seen]) {
                Ok(n) => n,
                Err(ParseError::NeedMore) if seen < size => return Some(Verdict::More),
                Err(_) => return Some(Verdict::Go),
            };
            let declared = h.content_length();
            let mut max = self.max_body();
            if let Some(hook) = self.cfg.header_received {
                let conf = hook(h);
                if let Some(rt) = conf.read_timeout.filter(|d| !d.is_zero()) {
                    st.inner.set_read_deadline(Some(Instant::now() + rt));
                }
                if let Some(m) = conf.max_request_body_size.filter(|&m| m > 0) {
                    max = m;
                }
                st.hooked = true;
            }
            st.reserved = self.cfg.reserved.is_some_and(|f| f(h));
            let writes = self.cfg.writes.is_some_and(|f| f(h));
            st.inner.writes.store(writes, Ordering::Relaxed);
            if h.may_continue() && st.interim.is_none() && !st.inner.write_deadline_passed() {
                st.interim = Some(0);
            }
            let length = h.content_length();
            if length != declared || (h.may_continue() && st.interim.is_none()) {
                return Some(Verdict::Go);
            }
            if length == -2 {
                st.whole = h.ignore_body();
                return Some(Verdict::Go);
            }
            if length >= 0 {
                let Ok(length) = usize::try_from(length) else {
                    return Some(Verdict::Go);
                };
                if length > max {
                    return Some(Verdict::Go);
                }
                st.stage = Stage::Fixed {
                    total: head + length,
                };
                return None;
            }
            st.stage = Stage::Chunked(Chunks {
                pos: head,
                body: 0,
                max,
                limit: head
                    .saturating_add(max.saturating_mul(2))
                    .saturating_add(CHUNKED_SLACK),
                last: false,
                ..Chunks::default()
            });
            None
        })
    }

    fn serve(self: &Arc<Self>, listener: TcpListener) -> io::Result<()> {
        self.pool();
        listener.set_nonblocking(true)?;
        let wake = Arc::new(WakePipe::new()?);
        let poller = Arc::new(Poller::new()?);
        *self.wake.lock() = Some(wake.clone());
        *self.poller.lock() = Some(poller.clone());
        self.accept_running.store(true, Ordering::SeqCst);
        if self.is_stopping() {
            self.accept_running.store(false, Ordering::SeqCst);
            return Ok(());
        }
        {
            let server = self.clone();
            let p = poller.clone();
            crate::sync::spawn("http-poller", move || server.run_poller(&p));
        }
        self.start_admission_watch();
        let tid = mark_thread(&self.phases.cold.accept_thread);
        let res = self.accept_loop(&listener, &wake);
        unmark_thread(&self.phases.cold.accept_thread, tid);
        drop(listener);
        self.accept_running.store(false, Ordering::SeqCst);
        poller.wake();
        res
    }

    fn serve_connection(
        self: &Arc<Self>,
        stream: TcpStream,
        peer_addr: SocketAddr,
    ) -> io::Result<()> {
        if self.is_stopping() {
            return Err(io::Error::from(io::ErrorKind::NotConnected));
        }
        let mut current = self.poller.lock();
        if current.is_none() {
            let poller = Arc::new(Poller::new()?);
            *current = Some(poller.clone());
            let server = self.clone();
            crate::sync::spawn("http-poller", move || server.run_poller(&poller));
        }
        drop(current);
        self.start_admission_watch();
        self.phases.cold.handed.fetch_add(1, Ordering::Relaxed);
        self.accepted(stream, peer_addr);
        Ok(())
    }

    fn run_poller(self: &Arc<Self>, poller: &Arc<Poller<ConnState>>) {
        let tid = mark_thread(&self.phases.cold.poller_thread);
        poller.run(self);
        unmark_thread(&self.phases.cold.poller_thread, tid);
    }

    fn accept_loop(self: &Arc<Self>, listener: &TcpListener, wake: &WakePipe) -> io::Result<()> {
        let fd = listener.as_raw_fd();
        let mut delay = Duration::ZERO;
        loop {
            if self.is_stopping() {
                return Ok(());
            }
            match wait_readable(fd, wake, None)? {
                Wait::Woken => {
                    wake.drain();
                    if self.is_stopping() {
                        return Ok(());
                    }
                    continue;
                }
                Wait::Ready => {}
            }
            loop {
                match listener.accept() {
                    Ok((stream, remote)) => {
                        delay = Duration::ZERO;
                        self.phases.accept.accepted.fetch_add(1, Ordering::Relaxed);
                        self.accepted(stream, remote);
                    }
                    Err(e) => match e.kind() {
                        io::ErrorKind::WouldBlock
                        | io::ErrorKind::Interrupted
                        | io::ErrorKind::ConnectionAborted => {
                            break;
                        }
                        io::ErrorKind::TimedOut => {
                            http_log().warn("http accept error", kv!["error" => e.to_string()]);
                            std::thread::sleep(Duration::from_secs(1));
                            break;
                        }
                        _ => {
                            if self.is_stopping() {
                                return Ok(());
                            }
                            delay = next_accept_delay(delay);
                            let (suppressed, ok) = ACCEPT_THROTTLE.allow("accept");
                            if ok {
                                http_log().warn(
                                    "http accept error",
                                    &log::with_suppressed(
                                        kv!["error" => e.to_string()],
                                        suppressed,
                                    ),
                                );
                            }
                            std::thread::sleep(delay);
                            break;
                        }
                    },
                }
            }
        }
    }

    fn accepted(self: &Arc<Self>, stream: std::net::TcpStream, remote: SocketAddr) {
        configure_accepted(&stream);
        let stall = self.stall_window(None);
        set_stall_window(stream.as_raw_fd(), stall);
        let local = stream.local_addr().unwrap_or(remote);
        let open = self.open.fetch_add(1, Ordering::SeqCst) + 1;
        if usize::try_from(open).unwrap_or(0) > self.concurrency() {
            self.open.fetch_sub(1, Ordering::SeqCst);
            self.count_refusal();
            self.write_fast_error(&stream, 503, MSG_TOO_MANY_CONNECTIONS);
            drop(stream);
            let mut last = self.last_overflow_log.lock();
            if last.is_none_or(|t| t.elapsed() > Duration::from_secs(60)) {
                http_log().warn(
                    "http connection limit reached",
                    kv!["limit" => self.concurrency()],
                );
                *last = Some(Instant::now());
            }
            return;
        }
        let now = Instant::now();
        let st = ConnState {
            inner: Arc::new(ConnInner::new(stream, remote, local)),
            leftover: Vec::new(),
            request_num: 0,
            conn_id: next_conn_id(),
            conn_time: now,
            previous_write_timeout: Duration::ZERO,
            stage: Stage::Idle,
            end: None,
            reserved: false,
            hooked: false,
            parked: (None, None),
            out: None,
            read_at: None,
            queued_at: None,
            whole: false,
            pass: None,
            refused: false,
            admission_wait: Duration::ZERO,
            interim: None,
            held: None,
            behind: false,
            stall,
            labels: None,
        };
        self.register(st, None, Some(now + NEW_CONN_CLOSABLE_AFTER));
    }

    fn write_fast_error(&self, mut stream: &std::net::TcpStream, status: u16, msg: &str) {
        let mut out = Vec::new();
        super::status::format_status_line(&mut out, b"HTTP/1.1", status, b"");
        out.extend_from_slice(b"Connection: close\r\n");
        if !self.server_name().is_empty() {
            out.extend_from_slice(b"Server: ");
            out.extend_from_slice(self.server_name().as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        out.extend_from_slice(b"Date: ");
        out.extend_from_slice(&server_date());
        out.extend_from_slice(b"\r\n");
        out.extend_from_slice(b"Content-Type: text/plain\r\n");
        out.extend_from_slice(format!("Content-Length: {}\r\n\r\n", msg.len()).as_bytes());
        out.extend_from_slice(msg.as_bytes());
        let _ = stream.write_all(&out);
    }

    fn register(&self, mut st: ConnState, deadline: Option<Instant>, closable_at: Option<Instant>) {
        self.count_received(&mut st);
        let poller = self.poller.lock().clone();
        let Some(poller) = poller else {
            self.close_conn(st);
            return;
        };
        st.parked = (deadline, closable_at);
        if let Err(st) = poller.register(st, deadline, closable_at) {
            self.close_conn(st);
        }
    }

    fn park_partial(&self, st: ConnState) {
        let deadline = st.inner.read_deadline();
        self.register(st, deadline, None);
    }

    pub(crate) fn close_conn(&self, st: ConnState) {
        st.inner.close();
        drop(st);
        self.open.fetch_sub(1, Ordering::SeqCst);
    }

    pub(crate) fn dispatch(self: &Arc<Self>, st: ConnState, now: Instant) {
        self.phases
            .poller
            .dispatched
            .fetch_add(1, Ordering::Relaxed);
        self.submit_conn(st, now, true);
    }

    fn requeue(self: &Arc<Self>, mut st: ConnState) {
        self.count_received(&mut st);
        self.phases.workers.requeued.fetch_add(1, Ordering::Relaxed);
        self.submit_conn(st, Instant::now(), true);
    }

    fn admission_permits(&self, admission: Admission) -> usize {
        (admission.permits)().clamp(1, self.long_total().max(1))
    }

    fn admit(
        self: &Arc<Self>,
        admission: Admission,
        mut st: ConnState,
    ) -> Option<(ConnState, Ticket)> {
        if st.refused {
            return Some((st, Ticket::Free));
        }
        if let Some(pass) = st.pass.take() {
            return Some((st, Ticket::Held(pass)));
        }
        if !(admission.classify)(&st.leftover) {
            return Some((st, Ticket::Free));
        }
        if !st.whole || st.interim.is_some() {
            return Some((st, Ticket::Late));
        }
        let permits = self.admission_permits(admission);
        let total = self.long_total();
        let now = Instant::now();
        let mut released = Released::default();
        let mut gate = self.gate.state.lock();
        let room = gate.list_room(permits, total);
        sweep(&mut gate, room, now, &mut released);
        let size = st.leftover.capacity();
        let admitted = if gate.running < room && gate.queue.is_empty() {
            gate.running += 1;
            Some((
                st,
                Ticket::Held(Pass {
                    server: self.clone(),
                    spent: false,
                }),
            ))
        } else if gate.queue.len() >= permits.saturating_mul(ADMISSION_QUEUE_PER_PERMIT)
            || gate.bytes.saturating_add(size) > ADMISSION_QUEUE_BYTES
        {
            st.refused = true;
            Some((st, Ticket::Free))
        } else {
            let expires = (!self.cfg.queue_timeout.is_zero())
                .then(|| st.queued_at.unwrap_or(now) + self.cfg.queue_timeout);
            self.phases.workers.requeued.fetch_add(1, Ordering::Relaxed);
            gate.push(Deferred {
                st,
                at: now,
                expires,
                size,
            });
            self.gate.tick.notify_all();
            None
        };
        drop(gate);
        self.resume(released);
        admitted
    }

    fn admit_now(self: &Arc<Self>, admission: Admission) -> Option<Pass> {
        let permits = self.admission_permits(admission);
        let total = self.long_total();
        let mut released = Released::default();
        let pass = {
            let mut gate = self.gate.state.lock();
            let room = gate.list_room(permits, total);
            sweep(&mut gate, room, Instant::now(), &mut released);
            if gate.running < room && gate.queue.is_empty() {
                gate.running += 1;
                true
            } else {
                false
            }
        };
        self.resume(released);
        pass.then(|| Pass {
            server: self.clone(),
            spent: false,
        })
    }

    fn leave_admission(self: &Arc<Self>) {
        let permits = self.cfg.admission.map_or(1, |a| self.admission_permits(a));
        let total = self.long_total();
        let mut released = Released::default();
        {
            let mut gate = self.gate.state.lock();
            gate.running = gate.running.saturating_sub(1);
            let room = gate.list_room(permits, total);
            sweep(&mut gate, room, Instant::now(), &mut released);
        }
        self.resume(released);
    }

    fn long_total(&self) -> usize {
        let started = self.pool().threads().saturating_sub(RESERVE_WORKERS);
        let workers = started.clamp(1, LONG_ANSWER_WORKERS);
        workers - workers / 4
    }

    pub(super) fn take_place(
        self: &Arc<Self>,
        long: Long,
        pass: Option<&mut Pass>,
    ) -> Option<LongPlace> {
        let permits = self.cfg.admission.map_or(1, |a| self.admission_permits(a));
        let total = self.long_total();
        let lists = total.saturating_sub(PLACES_KEPT_FROM_LISTS).max(1);
        let mut released = Released::default();
        {
            let mut gate = self.gate.state.lock();
            match long {
                Long::List if gate.long_lists < lists => gate.long_lists += 1,
                Long::Transfer if gate.transfers < TRANSFER_PLACES => gate.transfers += 1,
                _ => return None,
            }
            if let Some(pass) = pass.filter(|p| !p.spent) {
                pass.spent = true;
                gate.running = gate.running.saturating_sub(1);
                let room = gate.list_room(permits, total);
                sweep(&mut gate, room, Instant::now(), &mut released);
            }
        }
        self.resume(released);

        Some(LongPlace {
            server: self.clone(),
            long,
        })
    }

    fn give_back(self: &Arc<Self>, long: Long) {
        let permits = self.cfg.admission.map(|a| self.admission_permits(a));
        let total = self.long_total();
        let mut released = Released::default();
        {
            let mut gate = self.gate.state.lock();
            match long {
                Long::List => gate.long_lists = gate.long_lists.saturating_sub(1),
                Long::Transfer => gate.transfers = gate.transfers.saturating_sub(1),
            }
            if let Some(permits) = permits {
                let room = gate.list_room(permits, total);
                sweep(&mut gate, room, Instant::now(), &mut released);
            }
        }
        self.resume(released);
    }

    fn labels(&self, ctx: &RequestCtx) -> Option<Box<CutLabels>> {
        self.cfg.cut_labels.map(|labels| Box::new(labels(ctx)))
    }

    pub(super) fn reserve_list(&self, n: usize) -> Option<PendingHold> {
        let limit = self.cfg.max_pending_write_bytes;
        let mut total = self.pending_bytes.lock();
        let next = total.bytes.checked_add(n)?;
        let lists = total.lists.checked_add(n)?;
        if next > limit || lists > limit / 2 {
            return None;
        }
        total.bytes = next;
        total.lists = lists;
        total.writes += 1;
        Some(PendingHold {
            total: self.pending_bytes.clone(),
            n,
            list: true,
            quiet: false,
        })
    }

    fn log_cut(&self, st: &ConnState, labels: Option<&CutLabels>, reason: &str) {
        let (method, route, request_id) =
            labels.map_or(("", "", ""), |l| (&*l.method, &*l.route, &*l.request_id));
        let (suppressed, ok) = self.cuts.allow(format!("{route} {reason}"));
        if ok {
            http_log().warn(
                "response cut",
                &log::with_suppressed(
                    &[
                        ("method", method.to_value()),
                        ("route", route.to_value()),
                        ("reason", reason.to_value()),
                        ("request_id", request_id.to_value()),
                        ("remote_addr", st.inner.remote().ip().to_string().to_value()),
                    ],
                    suppressed,
                ),
            );
        }
    }

    fn log_response_failure(&self, st: &ConnState, labels: Option<&CutLabels>, e: &io::Error) {
        if e.kind() == io::ErrorKind::TimedOut {
            self.log_cut(st, labels, CUT_NOT_READING);
        } else {
            self.log_io_error(st, e);
        }
    }

    fn resume(self: &Arc<Self>, released: Released) {
        for d in released.expired.into_iter().rev() {
            self.hand_back(d, None);
        }
        for d in released.handed.into_iter().rev() {
            let pass = Pass {
                server: self.clone(),
                spent: false,
            };
            self.hand_back(d, Some(pass));
        }
    }

    fn hand_back(self: &Arc<Self>, d: Deferred, pass: Option<Pass>) {
        let now = Instant::now();
        let Deferred {
            mut st,
            at,
            expires,
            ..
        } = d;
        let waited = now.saturating_duration_since(at);
        st.admission_wait = st.admission_wait.saturating_add(waited);
        st.read_at = st.read_at.map(|r| r + waited);
        st.queued_at = Some(st.queued_at.map_or(now, |q| q + waited));
        let expires = match pass {
            Some(_) => expires,
            None => (!self.cfg.queue_timeout.is_zero()).then(|| now + self.cfg.queue_timeout),
        };
        st.refused = pass.is_none();
        st.pass = pass;
        let server = self.clone();
        self.pool()
            .submit_first(Box::new(move |turn| server.run_conn(st, &turn)), expires);
    }

    fn start_admission_watch(self: &Arc<Self>) {
        if self.cfg.admission.is_none() {
            return;
        }
        {
            let mut gate = self.gate.state.lock();
            if gate.started || gate.closed {
                return;
            }
            gate.started = true;
        }
        let gate = self.gate.clone();
        let server = Arc::downgrade(self);
        crate::sync::spawn("http-gate", move || watch_admissions(&gate, &server));
    }

    fn submit_conn(self: &Arc<Self>, mut st: ConnState, now: Instant, bounded: bool) {
        let server = self.clone();
        let reserved = st.reserved;
        st.queued_at = Some(now);
        let expires = if self.cfg.queue_timeout.is_zero() {
            None
        } else {
            Some(now + self.cfg.queue_timeout)
        };
        if reserved || !bounded {
            self.pool().submit(
                Box::new(move |turn| server.run_conn(st, &turn)),
                reserved,
                expires,
            );
            return;
        }
        let wrap = |st: ConnState| -> Job { Box::new(move |turn| server.run_conn(st, &turn)) };
        let submitted = if st.inner.writes.load(Ordering::Relaxed) {
            self.pool().submit_http_write(st, now, expires, wrap)
        } else {
            self.pool().submit_http(st, now, expires, wrap)
        };
        if let Err((st, overload)) = submitted {
            self.shed(st, overload);
        }
    }

    fn count_refusal(&self) {
        if let Some(refused) = self.cfg.refused {
            refused();
        }
    }

    fn busy_reply(&self) -> RequestCtx {
        let mut ctx = RequestCtx::new();
        ctx.response.header.set("Content-Type", "application/json");
        ctx.response.header.set("Retry-After", "1");
        ctx.set_status_code(503);
        ctx.set_body_string(MSG_SERVER_BUSY);
        if !self.server_name().is_empty() {
            ctx.response.header.set_server(self.server_name());
        }
        ctx.set_connection_close();
        ctx
    }

    fn shed(&self, mut st: ConnState, overload: Option<Overload>) {
        drop(st.held.take());
        let _serving = ServingMark::new(&self.phases.workers);
        if let Some(o) = overload {
            http_log().warn(
                "http requests shed, worker queue overloaded",
                kv![
                    "queued" => o.queued,
                    "oldest_wait_ms" => u64::try_from(o.oldest_wait.as_millis()).unwrap_or(u64::MAX)
                ],
            );
        }
        self.count_refusal();
        let picked = Instant::now();
        let (read, worker_wait) = st.queue_times(picked);
        let times = PathTimes {
            read,
            worker_wait,
            ..PathTimes::default()
        };
        let mut out = Vec::new();
        if self.busy_reply().response.write(&mut out).is_err() {
            self.close_conn(st);
            return;
        }
        let sent = match st.inner.send_available(&out) {
            Ok(n) if n > 0 => n,
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => 0,
            _ => {
                self.close_conn(st);
                return;
            }
        };
        if sent == out.len() {
            self.observe_path(&PathTimes {
                write: picked.elapsed(),
                ..times
            });
            self.close_conn(st);
            return;
        }
        if self.hold_refusal(&mut st, out, sent, times, picked) {
            self.park_writing(st);
        } else {
            self.close_conn(st);
        }
    }

    fn hold_refusal(
        &self,
        st: &mut ConnState,
        out: Vec<u8>,
        sent: usize,
        times: PathTimes,
        picked: Instant,
    ) -> bool {
        let Some(hold) = self.reserve(out.len().saturating_sub(sent)) else {
            return false;
        };
        st.out = Some(Pending {
            bytes: out,
            fixed: &[],
            sent,
            close_after: true,
            rolling: false,
            timeout: REFUSAL_WRITE_WINDOW,
            timing: Box::new(PendingTiming {
                times,
                write_from: picked,
            }),
            _hold: hold,
            feed: None,
        });
        st.leftover = Vec::new();
        true
    }

    fn refuse(&self, mut st: ConnState) {
        self.count_refusal();
        drop(st.pass.take());
        let picked = Instant::now();
        let (read, worker_wait) = st.queue_times(picked);
        let mut ctx = self.busy_reply();
        st.inner
            .set_write_deadline(Some(Instant::now() + REFUSAL_WRITE_WINDOW));
        let mut w = ConnWriter::new(st.inner.clone(), self.cfg.write_buffer_size);
        let wrote = ctx.response.write(&mut w);
        let flushed = w.flush();
        if wrote.is_ok() && flushed.is_ok() {
            self.observe_path(&PathTimes {
                read,
                worker_wait,
                write: picked.elapsed(),
                ..PathTimes::default()
            });
        }
        self.close_conn(st);
    }

    fn run_conn(self: &Arc<Self>, mut st: ConnState, turn: &Turn) {
        let led = st.leads();
        drop(st.held.take());
        if led {
            self.wake_poller();
        }
        let serving = ServingMark::new(&self.phases.workers);
        if turn.expired {
            self.refuse(st);
            return;
        }
        let guard = OpenGuard {
            server: self,
            counted: Cell::new(true),
        };
        let outcome = self.serve_conn(st, turn.reserve, &guard, &serving);
        guard.counted.set(false);
        serving.leave();
        self.proceed(outcome);
    }

    fn proceed(self: &Arc<Self>, outcome: Outcome) {
        match outcome {
            Outcome::Idle(st) => self.park_idle(st),
            Outcome::Partial(st) => self.park_partial(st),
            Outcome::Requeue(st) => self.requeue(st),
            Outcome::Queue(st) => self.queue_behind(st),
            Outcome::Writing(st) => self.park_writing(st),
            Outcome::Behind(st) => self.park_behind(st),
            Outcome::Close(st) => self.close_conn(st),
            Outcome::Deferred | Outcome::Detached | Outcome::Parked => {}
        }
    }

    fn park_idle(&self, st: ConnState) {
        if self.is_stopping() {
            self.close_conn(st);
            return;
        }
        let idle = self.cfg.idle_timeout;
        let idle = if idle.is_zero() {
            self.cfg.read_timeout
        } else {
            idle
        };
        let now = Instant::now();
        let deadline = if idle.is_zero() {
            None
        } else {
            Some(now + idle)
        };
        self.register(st, deadline, Some(now));
    }

    fn park_writing(&self, st: ConnState) {
        let deadline = st.out.as_ref().map(|out| Instant::now() + out.timeout);
        self.register(st, deadline, None);
    }

    fn park_behind(&self, mut st: ConnState) {
        if self.is_stopping() {
            self.close_conn(st);
            return;
        }
        st.behind = true;
        let now = Instant::now();
        let deadline = Some(now + st.stall);
        self.register(st, deadline, Some(now));
    }

    fn stall_window(&self, route: Option<Duration>) -> Duration {
        route
            .unwrap_or(self.cfg.stall_window)
            .max(self.cfg.stall_window)
            .max(self.cfg.write_timeout)
    }

    fn after_response(self: &Arc<Self>, mut st: ConnState) {
        let now = poller_now();
        match self.next_request(&mut st, Some(now)) {
            Next::Close => self.close_conn(st),
            Next::Idle => self.park_idle(st),
            Next::Partial => self.park_partial(st),
            Next::Ready => self.dispatch(st, now),
        }
    }

    fn reserve(&self, n: usize) -> Option<PendingHold> {
        self.reserve_as(n, false)
    }

    fn reserve_as(&self, n: usize, quiet: bool) -> Option<PendingHold> {
        let limit = self.cfg.max_pending_write_bytes;
        let mut total = self.pending_bytes.lock();
        let next = total.bytes.checked_add(n)?;
        if next > limit {
            return None;
        }
        total.bytes = next;
        total.writes += i64::from(!quiet);
        Some(PendingHold {
            total: self.pending_bytes.clone(),
            n,
            list: false,
            quiet,
        })
    }

    fn room_to_park(
        &self,
        ctx: &mut RequestCtx,
        write: &dyn Unsettled,
        write_timeout: Duration,
        received: usize,
    ) -> Option<(PendingHold, usize)> {
        if write.is_settled() || write_timeout.is_zero() || ctx.response.is_body_stream() {
            return None;
        }
        let answer = ctx.response.copied_len();
        let size = answer + received.max(ctx.request.body().len()) + PARKED_OVERHEAD;
        let hold = self.reserve_as(answer, true)?;
        self.answers.admit(size).then_some((hold, size))
    }

    fn follow_answered(self: &Arc<Self>, mut st: ConnState, ctx: RequestCtx) {
        if !st.inner.caught_up() {
            st.labels = self.labels(&ctx);
            self.park_behind(st);
            return;
        }
        drop(ctx);
        match self.next_request(&mut st, None) {
            Next::Close => self.close_conn(st),
            Next::Idle => self.park_idle(st),
            Next::Partial => self.park_partial(st),
            Next::Ready => self.queue_behind(st),
        }
    }

    fn queue_behind(self: &Arc<Self>, mut st: ConnState) {
        self.count_received(&mut st);
        self.phases.workers.requeued.fetch_add(1, Ordering::Relaxed);
        st.queued_at = Some(Instant::now());
        let server = self.clone();
        let reserved = st.reserved;
        let writes = st.inner.writes.load(Ordering::Relaxed);
        let job: Job = Box::new(move |turn| server.run_conn(st, &turn));
        if writes {
            self.pool().submit_write(job, None);
        } else {
            self.pool().submit(job, reserved, None);
        }
    }

    fn reserve_small(&self, n: usize) -> Option<PendingHold> {
        let mut total = self.small_bytes.lock();
        let next = total.bytes.checked_add(n)?;
        if next > SMALL_ANSWER_ROOM {
            return None;
        }
        total.bytes = next;
        total.writes += 1;
        Some(PendingHold {
            total: self.small_bytes.clone(),
            n,
            list: false,
            quiet: false,
        })
    }

    fn flush_pending(self: &Arc<Self>, mut st: ConnState) {
        let Some(mut out) = st.out.take() else {
            self.close_conn(st);
            return;
        };
        let mut progressed = false;
        let mut passed = 0usize;
        loop {
            let rest = out.rest();
            if rest.is_empty() {
                if let Some(feed) = out.feed.as_mut()
                    && feed.fill(&mut out.bytes)
                {
                    out.sent = 0;
                    continue;
                }
                break;
            }
            if passed >= FEED_PASS && out.feed.is_some() {
                let deadline = out.deadline(true, st.parked.0, Instant::now());
                st.out = Some(out);
                self.register(st, deadline, None);
                return;
            }
            match st.inner.send_available(rest) {
                Ok(0) => {
                    self.close_conn(st);
                    return;
                }
                Ok(n) => {
                    out.sent = out.sent.saturating_add(n);
                    progressed = true;
                    if out.feed.is_some() {
                        passed += n;
                        self.longest_feed_pass.fetch_max(passed, Ordering::Relaxed);
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                    let deadline = out.deadline(progressed, st.parked.0, Instant::now());
                    st.out = Some(out);
                    self.register(st, deadline, None);
                    return;
                }
                Err(e) => {
                    self.log_io_error(&st, &e);
                    self.close_conn(st);
                    return;
                }
            }
        }
        let close_after = out.close_after;
        self.observe_path(&PathTimes {
            write: out.timing.write_from.elapsed(),
            ..out.timing.times
        });
        drop(out);
        if close_after {
            self.close_conn(st);
            return;
        }
        if st.inner.caught_up() {
            self.after_response(st);
        } else {
            self.park_behind(st);
        }
    }

    fn next_request(&self, st: &mut ConnState, now: Option<Instant>) -> Next {
        if self.is_stopping() {
            return Next::Close;
        }
        if st.leftover.is_empty() {
            if st.end.is_some() {
                return Next::Close;
            }
            return Next::Idle;
        }
        self.start_request(st, now.unwrap_or_else(Instant::now));
        let verdict = self.frame(st);
        if st.owes_interim() || (verdict == Verdict::More && st.end.is_none()) {
            return Next::Partial;
        }
        st.stage = Stage::Ready;
        Next::Ready
    }

    fn log_conn_error(&self, st: &ConnState, reason: &str) {
        http_log().warn(
            "http connection error",
            kv!["remote_addr" => st.inner.remote().ip().to_string(), "error" => reason],
        );
    }

    fn log_io_error(&self, st: &ConnState, e: &io::Error) {
        if !quiet_io(e) {
            self.log_conn_error(st, &e.to_string());
        }
    }

    fn prepare_error(&self, ctx: &mut RequestCtx, status: u16, body: &str) {
        ctx.error(body, status);
        if !self.server_name().is_empty() {
            ctx.response.header.set_server(self.server_name());
        }
        ctx.set_connection_close();
    }

    fn answer_timed_out(&self, st: ConnState) {
        let mut ctx = RequestCtx::new();
        self.prepare_error(&mut ctx, 408, MSG_REQUEST_TIMEOUT);
        let mut out = Vec::new();
        if ctx.response.write(&mut out).is_ok() {
            let _ = st.inner.send_available(&out);
        }
        self.close_conn(st);
    }

    fn write_error_response(&self, st: &ConnState, ctx: &mut RequestCtx, status: u16, body: &str) {
        self.prepare_error(ctx, status, body);
        let mut w = ConnWriter::new(st.inner.clone(), self.cfg.write_buffer_size);
        let _ = ctx.response.write(&mut w);
        ctx.response.reset();
        let _ = w.flush();
    }

    fn serve_conn(
        self: &Arc<Self>,
        mut st: ConnState,
        reserve: bool,
        guard: &OpenGuard<'_>,
        serving: &ServingMark<'_>,
    ) -> Outcome {
        let writing = st.inner.writes.load(Ordering::Relaxed);
        let name = self.server_name().to_string();
        let mut ctx = RequestCtx::new();
        ctx.attach(
            ConnHandle {
                inner: st.inner.clone(),
            },
            st.inner.remote(),
            st.inner.local(),
            st.conn_id,
            st.conn_time,
        );
        let read_buffer_size = self.read_buffer_size();
        loop {
            let mut pass = None;
            let mut late = false;
            if let Some(admission) = self.cfg.admission {
                let Some((next, ticket)) = self.admit(admission, st) else {
                    return Outcome::Deferred;
                };
                st = next;
                match ticket {
                    Ticket::Free => {}
                    Ticket::Late => late = true,
                    Ticket::Held(granted) => pass = Some(granted),
                }
            }
            let interim = st.interim.take();
            let mut refused = std::mem::take(&mut st.refused);
            let admission_wait = std::mem::take(&mut st.admission_wait);
            let begin = Instant::now();
            let (queued_read, worker_wait) = st.queue_times(begin);
            st.request_num += 1;
            let first_request = st.request_num == 1;
            let hooked = st.hooked;
            st.stage = Stage::Idle;
            st.hooked = false;
            st.labels = None;
            st.reserved = false;

            let received = st.leftover.len();
            let mut br = BufReader::with_capacity(
                read_buffer_size,
                PrefixReader::new(
                    std::mem::take(&mut st.leftover),
                    st.end.take(),
                    st.inner.clone(),
                ),
            );

            let mut max_body = self.max_body();
            let mut route_window = None;
            let mut write_timeout = self.cfg.write_timeout;

            let mut result: Result<(), RequestError> = match ctx.request.read_header(&mut br, true)
            {
                Ok(()) => Ok(()),
                Err(e) => Err(HeadError::into_request_error(e, first_request)),
            };
            if result.is_ok() {
                if let Some(hook) = self.cfg.header_received {
                    let conf = hook(&mut ctx.request.header);
                    if !hooked && let Some(rt) = conf.read_timeout.filter(|d| !d.is_zero()) {
                        st.inner.set_read_deadline(Some(Instant::now() + rt));
                    }
                    max_body = match conf.max_request_body_size.filter(|&m| m > 0) {
                        Some(m) => m,
                        None => {
                            if self.cfg.max_request_body_size > 0 {
                                self.cfg.max_request_body_size
                            } else {
                                DEFAULT_MAX_REQUEST_BODY_SIZE
                            }
                        }
                    };
                    route_window = conf.stall_window;
                    write_timeout = conf
                        .write_timeout
                        .filter(|d| !d.is_zero())
                        .unwrap_or(self.cfg.write_timeout);
                }
                if ctx.request.header.content_length() == -1 {
                    br.get_mut().limit_reads(RECEIVE_FIRST);
                }
                result = ctx.request.read_limit_body(&mut br, max_body, true);
            }

            if let Err(e) = result {
                return self.fail(st, &mut ctx, e);
            }

            if ctx.request.may_continue() {
                let mut w = ConnWriter::new(st.inner.clone(), self.cfg.write_buffer_size);
                let from = interim.unwrap_or(0).min(CONTINUE.len());
                let continued = w.write_all(&CONTINUE[from..]).and_then(|()| w.flush());
                if let Err(e) = continued {
                    self.log_io_error(&st, &e);
                    return Outcome::Close(st);
                }
                if let Err(e) = ctx.request.continue_read_body(&mut br, max_body, true) {
                    return self.fail(st, &mut ctx, e);
                }
            }

            let stall = self.stall_window(route_window);
            if stall != st.stall {
                set_stall_window(st.inner.fd(), stall);
                st.stall = stall;
            }

            let connection_close = ctx.request.header.connection_close();

            if !name.is_empty() {
                ctx.response.header.set_server(&name);
            }
            ctx.start(st.request_num);
            if late && let Some(admission) = self.cfg.admission {
                pass = self.admit_now(admission);
                refused = pass.is_none();
            }
            if refused {
                ctx.refuse_admission();
            }

            metrics::slot_wait_take();
            let handler_from = Instant::now();
            ctx.set_server_places(self.clone());
            ctx.set_admission_pass(pass);
            ctx.allow_later_answer();
            (self.cfg.handler)(&mut ctx);
            let mut place = ctx.take_long_place();
            let handler_to = Instant::now();
            ctx.drop_admission_pass();
            let slot_wait = metrics::slot_wait_take();
            let times = PathTimes {
                read: queued_read.saturating_add(handler_from.saturating_duration_since(begin)),
                worker_wait,
                slot_wait: slot_wait.saturating_add(admission_wait),
                handler: handler_to
                    .saturating_duration_since(handler_from)
                    .saturating_sub(slot_wait),
                write: Duration::ZERO,
            };

            if ctx.is_head() {
                ctx.response.skip_body = true;
            }

            let (hijack_handler, hijack_no_response) = ctx.take_hijack();

            let mut shape = Shape {
                connection_close,
                write_timeout,
                times,
                write_from: handler_to,
                hijacked: hijack_handler.is_some(),
                hijack_no_response,
            };
            if let Some(write) = ctx.take_unsettled() {
                let plain = !shape.hijacked && !hijack_no_response && place.is_none();
                let room = plain
                    .then(|| self.room_to_park(&mut ctx, write.as_ref(), write_timeout, received))
                    .flatten();
                if let Some((hold, size)) = room {
                    st.keep_rest(&mut br);
                    serving.hand_over();
                    self.answers.park(Held {
                        server: self.clone(),
                        st,
                        ctx,
                        write,
                        shape,
                        hold,
                        size,
                    });
                    return Outcome::Parked;
                }
                let verdict = write.wait();
                write.finish(&mut ctx, verdict);
                let now = Instant::now();
                shape.times.handler += now.saturating_duration_since(shape.write_from);
                shape.write_from = now;
            }
            let br_left = Some(&mut br);
            st = match self.send_answer(st, &mut ctx, br_left, &shape, &mut place, None) {
                Sent::On(st) => st,
                Sent::Over(outcome) => return outcome,
            };

            st.keep_rest(&mut br);

            if let Some(h) = hijack_handler {
                if let Err(e) = st.inner.blocking() {
                    self.log_io_error(&st, &e);
                    return Outcome::Close(st);
                }
                let buffered = std::mem::take(&mut st.leftover);
                st.inner.set_read_deadline(None);
                st.inner.set_write_deadline(None);
                self.open.fetch_sub(1, Ordering::SeqCst);
                serving.leave();
                guard.counted.set(false);
                let mut hc = HijackConn::new(st.inner.clone(), buffered);
                h(&mut ctx, &mut hc);
                st.inner.close();
                return Outcome::Detached;
            }

            drop(place);
            if !st.inner.caught_up() {
                st.labels = self.labels(&ctx);
                return Outcome::Behind(st);
            }

            ctx.reset_for_next();

            match self.next_request(&mut st, None) {
                Next::Close => return Outcome::Close(st),
                Next::Idle => return Outcome::Idle(st),
                Next::Partial => return Outcome::Partial(st),
                Next::Ready => {}
            }
            if reserve && !st.reserved {
                return Outcome::Requeue(st);
            }
            if !writing && st.inner.writes.load(Ordering::Relaxed) {
                return Outcome::Queue(st);
            }
        }
    }

    fn send_answer(
        self: &Arc<Self>,
        mut st: ConnState,
        ctx: &mut RequestCtx,
        mut br: Option<&mut BufReader<PrefixReader>>,
        shape: &Shape,
        place: &mut Option<LongPlace>,
        early: Option<PendingHold>,
    ) -> Sent {
        let Shape {
            mut connection_close,
            write_timeout,
            times,
            write_from,
            hijacked,
            hijack_no_response,
        } = *shape;
        let name = self.server_name();

        if !write_timeout.is_zero() {
            st.inner
                .set_write_deadline(Some(Instant::now() + write_timeout));
            st.previous_write_timeout = write_timeout;
        } else if !st.previous_write_timeout.is_zero() {
            st.inner.set_write_deadline(None);
            st.previous_write_timeout = Duration::ZERO;
        }

        connection_close = connection_close || ctx.response.connection_close();
        if connection_close {
            ctx.response.header.set_connection_close();
        } else if !ctx.request.header.is_http11() {
            ctx.response
                .header
                .set_non_special(b"Connection", b"keep-alive");
        }

        if !name.is_empty() && ctx.response.header.server().is_empty() {
            ctx.response.header.set_server(name);
        }

        let list_hold = ctx.take_list_hold();
        if !hijack_no_response
            && !hijacked
            && let Some(hold) = list_hold
            && let Some((listed, head, tail)) = ctx.response.take_listed()
        {
            st.inner.send_whole(false);
            if !connection_close && let Some(br) = br.as_deref_mut() {
                st.keep_rest(br);
            }
            st.labels = self.labels(ctx);
            st.out = Some(Pending {
                bytes: head,
                fixed: &[],
                sent: 0,
                close_after: connection_close,
                rolling: true,
                timeout: write_timeout.max(st.stall),
                timing: Box::new(PendingTiming { times, write_from }),
                _hold: hold,
                feed: Some(Box::new(Feed::new(listed, tail))),
            });
            return Sent::Over(Outcome::Writing(st));
        }

        if !hijack_no_response {
            let parkable = !hijacked && !ctx.response.is_body_stream() && !write_timeout.is_zero();
            let mut rest = Unsent::default();
            st.inner.send_whole(!parkable);
            let mut held = early;
            if parkable && held.is_none() && ctx.response.copied_len() > SEND_BLOCK {
                held = self.reserve(ctx.response.copied_len());
                st.inner.send_whole(held.is_none());
            }
            let written = if parkable {
                let mut w = TryWriter::new(&st.inner, self.cfg.write_buffer_size);
                let mut fixed: &'static [u8] = &[];
                let written = ctx.response.write_with(&mut w, |w, body| match body {
                    Cow::Borrowed(body) => {
                        fixed = body;
                        Ok(())
                    }
                    Cow::Owned(body) => w.write_all(body),
                });
                match written {
                    Ok(()) => w.finish(fixed).map(|unsent| rest = unsent),
                    Err(e) => Err(e),
                }
            } else {
                let mut w = ConnWriter::new(st.inner.clone(), self.cfg.write_buffer_size)
                    .rolling(write_timeout);
                ctx.response.write(&mut w).and_then(|()| w.flush())
            };
            if let Err(e) = written {
                self.log_response_failure(&st, self.labels(ctx).as_deref(), &e);
                return Sent::Over(Outcome::Close(st));
            }
            if !rest.is_empty() {
                let mut hold = held
                    .take()
                    .map(|mut hold| {
                        hold.resize(rest.bytes.len());
                        hold
                    })
                    .or_else(|| self.reserve(rest.bytes.len()));
                if hold.is_none() {
                    st.inner.send_whole(true);
                    if let Err(e) = rest.send_now(&st.inner) {
                        self.log_io_error(&st, &e);
                        return Sent::Over(Outcome::Close(st));
                    }
                    if !rest.is_empty() {
                        hold = self.reserve(rest.bytes.len());
                        if hold.is_none()
                            && ctx.authenticated()
                            && rest.fixed.is_empty()
                            && ctx.response.copied_len() <= SEND_BLOCK
                        {
                            hold = self.reserve_small(rest.bytes.capacity());
                        }
                    }
                }
                if !rest.is_empty() {
                    if let Some(mut hold) = hold {
                        hold.announce();
                        if !connection_close && let Some(br) = br {
                            st.keep_rest(br);
                        }
                        st.labels = self.labels(ctx);
                        st.out = Some(Pending {
                            bytes: rest.bytes,
                            fixed: rest.fixed,
                            sent: 0,
                            close_after: connection_close,
                            rolling: true,
                            timeout: write_timeout.max(st.stall),
                            timing: Box::new(PendingTiming { times, write_from }),
                            _hold: hold,
                            feed: None,
                        });
                        return Sent::Over(Outcome::Writing(st));
                    }
                    if !ctx.authenticated() {
                        self.log_cut(&st, self.labels(ctx).as_deref(), CUT_NO_PLACE);
                        return Sent::Over(Outcome::Close(st));
                    }
                    if place.is_none() {
                        *place = self.take_place(Long::List, None);
                    }
                    if place.is_none() {
                        self.log_cut(&st, self.labels(ctx).as_deref(), CUT_NO_PLACE);
                        return Sent::Over(Outcome::Close(st));
                    }
                    let mut w = ConnWriter::new(st.inner.clone(), self.cfg.write_buffer_size)
                        .rolling(write_timeout);
                    let written = w
                        .write_all(&rest.bytes)
                        .and_then(|()| w.write_all(rest.fixed))
                        .and_then(|()| w.flush());
                    if let Err(e) = written {
                        self.log_response_failure(&st, self.labels(ctx).as_deref(), &e);
                        return Sent::Over(Outcome::Close(st));
                    }
                }
            }
            self.observe_path(&PathTimes {
                write: write_from.elapsed(),
                ..times
            });
            if connection_close {
                return Sent::Over(Outcome::Close(st));
            }
        }

        Sent::On(st)
    }

    fn fail(&self, st: ConnState, ctx: &mut RequestCtx, e: RequestError) -> Outcome {
        match e {
            RequestError::Silent => {}
            RequestError::Respond { status, body, log } => {
                self.write_error_response(&st, ctx, status, body);
                if let Some(reason) = log {
                    self.log_conn_error(&st, &reason);
                }
            }
        }
        Outcome::Close(st)
    }

    fn shutdown(self: &Arc<Self>, timeout: Option<Duration>) -> Result<(), ShutdownError> {
        self.stopping.store(true, Ordering::SeqCst);
        if let Some(w) = self.wake.lock().clone() {
            w.wake();
        }
        if let Some(p) = self.poller.lock().clone() {
            p.wake();
        }
        let deadline = timeout.map(|t| Instant::now() + t);
        loop {
            if self.open.load(Ordering::SeqCst) <= 0 && self.accept_done() {
                self.gate.close();
                return Ok(());
            }
            let now = Instant::now();
            if let Some(d) = deadline
                && now >= d
            {
                return Err(ShutdownError::DeadlineExceeded);
            }
            let tick = Duration::from_millis(100);
            let wait = deadline.map_or(tick, |d| tick.min(d - now));
            std::thread::sleep(wait);
        }
    }
}

fn sweep(gate: &mut GateState, permits: usize, now: Instant, out: &mut Released) {
    while let Some(front) = gate.queue.front() {
        if front.expires.is_some_and(|at| at <= now) {
            if let Some(d) = gate.pop_front() {
                out.expired.push(d);
            }
            continue;
        }
        if gate.running >= permits {
            break;
        }
        if let Some(d) = gate.pop_front() {
            gate.running += 1;
            out.handed.push(d);
        }
    }
}

fn watch_admissions(gate: &Gate, server: &Weak<ServerInner>) {
    let mut state = gate.state.lock();
    loop {
        if state.closed {
            return;
        }
        let now = Instant::now();
        let mut released = Released::default();
        if state.next_due().is_some_and(|at| at <= now) {
            state.take_expired(now, &mut released.expired);
        }
        if !released.expired.is_empty() {
            drop(state);
            match server.upgrade() {
                Some(server) => server.resume(released),
                None => return,
            }
            state = gate.state.lock();
            continue;
        }
        state = match state.next_due() {
            Some(at) => gate.tick.wait_until(state, at).0,
            None => gate.tick.wait(state),
        };
    }
}

#[cfg(test)]
mod received_tests;

#[cfg(test)]
mod static_body_tests;

#[cfg(test)]
mod interim_tests {
    use super::*;
    use crate::httpd::request::{MSG_BAD_REQUEST, MSG_BODY_TOO_LARGE};
    use std::io::Read;

    const HEAD: &[u8] =
        b"POST /upload HTTP/1.1\r\nHost: h\r\nExpect: 100-continue\r\nContent-Length: 5\r\n\r\n";

    fn server() -> Arc<ServerInner> {
        let mut cfg = ServerConfig::new(handler(|_| {}));
        cfg.workers = 1;
        cfg.read_timeout = Duration::from_secs(60);
        Server::new(cfg).inner
    }

    pub(super) fn pair() -> (ConnState, TcpStream) {
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let peer = TcpStream::connect(ln.local_addr().expect("local addr")).expect("connect");
        peer.set_read_timeout(Some(Duration::from_secs(5)))
            .expect("read timeout");
        let (stream, remote) = ln.accept().expect("accept");
        let local = stream.local_addr().expect("local addr");
        let now = Instant::now();
        let st = ConnState {
            inner: Arc::new(ConnInner::new(stream, remote, local)),
            leftover: Vec::new(),
            request_num: 0,
            conn_id: next_conn_id(),
            conn_time: now,
            previous_write_timeout: Duration::ZERO,
            stage: Stage::Idle,
            end: None,
            reserved: false,
            hooked: false,
            parked: (None, None),
            out: None,
            read_at: None,
            queued_at: None,
            whole: false,
            pass: None,
            refused: false,
            admission_wait: Duration::ZERO,
            interim: None,
            held: None,
            behind: false,
            stall: STALL_WINDOW,
            labels: None,
        };
        (st, peer)
    }

    pub(super) fn without_date(raw: &[u8]) -> String {
        String::from_utf8_lossy(raw)
            .split("\r\n")
            .filter(|line| !line.starts_with("Date: "))
            .collect::<Vec<_>>()
            .join("\r\n")
    }

    fn error_answer(server: &ServerInner, status: u16, body: &str) -> Vec<u8> {
        let (st, mut peer) = pair();
        let mut ctx = RequestCtx::new();
        server.write_error_response(&st, &mut ctx, status, body);
        st.inner.close();
        let mut got = Vec::new();
        peer.read_to_end(&mut got).expect("the answer");
        got
    }

    #[test]
    fn test_error_answers_keep_their_bytes() {
        let server = server();
        for (status, body, reason) in [
            (408, MSG_REQUEST_TIMEOUT, "Request Timeout"),
            (400, MSG_BAD_REQUEST, "Bad Request"),
            (413, MSG_BODY_TOO_LARGE, "Request Entity Too Large"),
        ] {
            let got = error_answer(&server, status, body);
            assert!(String::from_utf8_lossy(&got).contains("\r\nDate: "));
            assert_eq!(
                without_date(&got),
                format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: text/plain; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
            );
        }
    }

    #[test]
    fn test_a_whole_request_still_owing_its_interim_answer_goes_back_to_the_poller() {
        let server = server();
        let (mut st, _peer) = pair();
        st.leftover = [HEAD, b"hello"].concat();

        let next = server.next_request(&mut st, None);

        assert!(matches!(next, Next::Partial));
        assert_eq!(st.interim, Some(0));
    }

    #[test]
    fn test_an_expired_connection_still_owing_its_interim_answer_is_closed_without_work() {
        let server = server();
        let (mut st, mut peer) = pair();
        st.leftover = HEAD.to_vec();
        st.interim = Some(3);
        let inner = st.inner.clone();
        let dispatched = server.phases.poller.dispatched.load(Ordering::Relaxed);

        server.expired(st);

        assert!(inner.is_closed());
        assert_eq!(
            server.phases.poller.dispatched.load(Ordering::Relaxed),
            dispatched
        );
        let mut got = Vec::new();
        peer.read_to_end(&mut got).expect("the connection ends");
        assert!(got.is_empty(), "{}", String::from_utf8_lossy(&got));
    }

    #[test]
    fn test_an_expired_connection_owing_its_whole_interim_answer_gets_the_timeout_answer() {
        let server = server();
        let (mut st, mut peer) = pair();
        st.leftover = HEAD.to_vec();
        st.interim = Some(0);
        let inner = st.inner.clone();
        let dispatched = server.phases.poller.dispatched.load(Ordering::Relaxed);

        server.expired(st);

        assert!(inner.is_closed());
        assert_eq!(
            server.phases.poller.dispatched.load(Ordering::Relaxed),
            dispatched
        );
        let mut got = Vec::new();
        peer.read_to_end(&mut got).expect("the connection ends");
        assert_eq!(
            without_date(&got),
            without_date(&error_answer(&server, 408, MSG_REQUEST_TIMEOUT))
        );
    }
}

#[cfg(test)]
mod shed_tests {
    use super::*;
    use std::io::Read;

    fn pair() -> (ConnState, TcpStream) {
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let peer = TcpStream::connect(ln.local_addr().expect("local addr")).expect("connect");
        peer.set_read_timeout(Some(Duration::from_secs(10)))
            .expect("read timeout");
        let (stream, remote) = ln.accept().expect("accept");
        let local = stream.local_addr().expect("local addr");
        let now = Instant::now();
        let st = ConnState {
            inner: Arc::new(ConnInner::new(stream, remote, local)),
            leftover: Vec::new(),
            request_num: 0,
            conn_id: next_conn_id(),
            conn_time: now,
            previous_write_timeout: Duration::ZERO,
            stage: Stage::Idle,
            end: None,
            reserved: false,
            hooked: false,
            parked: (None, None),
            out: None,
            read_at: None,
            queued_at: Some(now),
            whole: false,
            pass: None,
            refused: false,
            admission_wait: Duration::ZERO,
            interim: None,
            held: None,
            behind: false,
            stall: STALL_WINDOW,
            labels: None,
        };
        (st, peer)
    }

    fn serving() -> (Server, std::thread::JoinHandle<io::Result<()>>) {
        serving_with(|_| {})
    }

    pub(super) fn serving_with(
        tune: impl FnOnce(&mut ServerConfig),
    ) -> (Server, std::thread::JoinHandle<io::Result<()>>) {
        let mut cfg = ServerConfig::new(handler(|_| {}));
        cfg.workers = 1;
        tune(&mut cfg);
        let server = Server::new(cfg);
        let ln = TcpListener::bind("127.0.0.1:0").expect("bind");
        let running = server.clone();
        let thread = std::thread::spawn(move || running.serve(ln));
        let deadline = Instant::now() + Duration::from_secs(10);
        while server.inner.poller.lock().is_none() {
            assert!(Instant::now() < deadline, "the poller starts");
            std::thread::sleep(Duration::from_millis(1));
        }
        (server, thread)
    }

    pub(super) fn fill(st: &ConnState) -> usize {
        let chunk = [b'x'; 64 << 10];
        let mut filler = 0;
        loop {
            let before = filler;
            loop {
                match st.inner.send_available(&chunk) {
                    Ok(n) => filler += n,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                    Err(e) => panic!("{e}"),
                }
            }
            if filler == before {
                return filler;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }

    #[test]
    fn test_a_silent_client_is_given_the_longest_of_its_delays() {
        let minutes = |m: u64| Duration::from_secs(m * 60);
        let of = |write: Duration, route: Option<Duration>| {
            let mut cfg = ServerConfig::new(handler(|_| {}));
            cfg.write_timeout = write;
            Server::new(cfg).inner.stall_window(route)
        };
        assert_eq!(of(Duration::from_secs(3), None), STALL_WINDOW);
        assert_eq!(of(minutes(10), None), minutes(10));
        assert_eq!(of(Duration::from_secs(3), Some(minutes(10))), minutes(10));
        assert_eq!(of(minutes(20), Some(minutes(10))), minutes(20));
    }

    pub(super) fn pending(inner: &ServerInner) -> (usize, i64) {
        let total = inner.pending_bytes.lock();
        (total.bytes, total.writes)
    }

    fn refused_and_pending(inner: &ServerInner) -> (TcpStream, usize) {
        refused_and_pending_after(inner, |_| {})
    }

    fn refused_and_pending_after(
        inner: &ServerInner,
        prepare: impl Fn(&mut ConnState),
    ) -> (TcpStream, usize) {
        for _ in 0..10 {
            let (mut st, peer) = pair();
            let filler = fill(&st);
            prepare(&mut st);
            inner.open.fetch_add(1, Ordering::SeqCst);
            inner.shed(st, None);
            if pending(inner).1 == 1 {
                return (peer, filler);
            }
            drop(peer);
            let deadline = Instant::now() + Duration::from_secs(10);
            while pending(inner) != (0, 0) {
                assert!(Instant::now() < deadline, "the refusal ends");
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        panic!("the refusal never had to wait for the socket");
    }

    #[test]
    fn test_a_refusal_keeps_its_deadline_while_an_answer_renews_it() {
        let server = Server::new(ServerConfig::new(handler(|_| {})));
        let (mut st, _peer) = pair();
        let picked = Instant::now();
        assert!(server.inner.hold_refusal(
            &mut st,
            vec![b'x'; 10],
            0,
            PathTimes::default(),
            picked
        ));
        let parked = Some(picked + REFUSAL_WRITE_WINDOW);
        let later = picked + Duration::from_millis(700);
        let mut out = st.out.expect("a pending refusal");

        assert_eq!(out.deadline(true, parked, later), parked);
        assert_eq!(out.deadline(false, parked, later), parked);
        out.rolling = true;
        assert_eq!(
            out.deadline(true, parked, later),
            Some(later + REFUSAL_WRITE_WINDOW)
        );
        assert_eq!(out.deadline(false, parked, later), parked);
    }

    #[test]
    fn test_a_held_refusal_keeps_no_request_bytes() {
        let server = Server::new(ServerConfig::new(handler(|_| {})));
        let (mut st, _peer) = pair();
        st.leftover = b"GET /next HTTP/1.1\r\nHost: h\r\n\r\n".to_vec();
        assert!(server.inner.hold_refusal(
            &mut st,
            vec![b'x'; 10],
            4,
            PathTimes::default(),
            Instant::now()
        ));

        assert!(st.leftover.is_empty());
        assert_eq!(st.leftover.capacity(), 0);
        assert!(st.out.as_ref().is_some_and(|o| !o.rolling && o.close_after));
    }

    fn counted_and_led(inner: &ServerInner, st: &mut ConnState, led: bool) {
        st.leftover = vec![b'x'; 20 << 10];
        inner.count_received(st);
        assert!(inner.received.bytes() > 0);
        if led {
            inner.hold_of(st).lead();
            assert!(inner.received.led());
        }
    }

    #[test]
    fn test_a_held_refusal_gives_back_its_received_bytes_and_its_turn() {
        let (server, thread) = serving();
        let inner = server.inner.clone();
        for led in [false, true] {
            let (peer, _) =
                refused_and_pending_after(&inner, |st| counted_and_led(&inner, st, led));

            assert_eq!(pending(&inner).1, 1);
            assert_eq!(inner.received.bytes(), 0);
            assert!(!inner.received.led());
            drop(peer);
            let deadline = Instant::now() + Duration::from_secs(10);
            while pending(&inner) != (0, 0) {
                assert!(Instant::now() < deadline, "the refusal ends");
                std::thread::sleep(Duration::from_millis(5));
            }
        }

        let _ = server.shutdown_with_timeout(Duration::from_secs(5));
        let _ = thread.join();
    }

    #[test]
    fn test_an_expired_turn_gives_back_its_received_bytes_and_its_turn_before_refusing() {
        let server = Server::new(ServerConfig::new(handler(|_| {})));
        let inner = server.inner.clone();
        for led in [false, true] {
            let mut seen = false;
            for _ in 0..10 {
                let (mut st, peer) = pair();
                fill(&st);
                counted_and_led(&inner, &mut st, led);
                inner.open.fetch_add(1, Ordering::SeqCst);
                let running = inner.clone();
                let worker = std::thread::spawn(move || {
                    running.run_conn(
                        st,
                        &Turn {
                            expired: true,
                            reserve: false,
                        },
                    );
                });
                let deadline = Instant::now() + Duration::from_millis(300);
                let freed = loop {
                    if inner.received.bytes() == 0 && !inner.received.led() {
                        break true;
                    }
                    if Instant::now() >= deadline {
                        break false;
                    }
                    std::thread::sleep(Duration::from_millis(1));
                };
                let refusing = !worker.is_finished();
                drop(peer);
                worker.join().expect("the worker");
                if refusing {
                    assert!(freed);
                    seen = true;
                    break;
                }
            }
            assert!(seen, "the refusal never had to wait for the socket");
        }
    }

    #[test]
    fn test_without_room_to_wait_a_refusal_sent_in_part_is_dropped_with_nothing_kept() {
        let (server, thread) = serving_with(|cfg| cfg.max_pending_write_bytes = 0);
        let inner = server.inner.clone();
        let mut whole = Vec::new();
        assert!(inner.busy_reply().response.write(&mut whole).is_ok());
        let mut cut = false;
        for _ in 0..10 {
            let (mut st, mut peer) = pair();
            let filler = fill(&st);
            counted_and_led(&inner, &mut st, true);
            let inner_conn = st.inner.clone();
            inner.open.fetch_add(1, Ordering::SeqCst);
            inner.shed(st, None);

            assert!(inner_conn.is_closed());
            assert_eq!(pending(&inner), (0, 0));
            assert_eq!(inner.received.bytes(), 0);
            assert!(!inner.received.led());
            let mut all = Vec::new();
            peer.read_to_end(&mut all).expect("the close");
            assert!(all.len() <= filler + whole.len());
            if all.len() < filler + whole.len() {
                cut = true;
                break;
            }
        }
        assert!(cut, "the refusal never had to wait for the socket");

        let _ = server.shutdown_with_timeout(Duration::from_secs(5));
        let _ = thread.join();
    }

    #[test]
    fn test_a_refusal_that_cannot_be_sent_at_once_is_sent_whole_before_the_close() {
        let (server, thread) = serving();
        let inner = server.inner.clone();
        let (mut peer, filler) = refused_and_pending(&inner);

        let mut all = Vec::new();
        peer.read_to_end(&mut all)
            .expect("the whole answer, then the close");
        assert_eq!(pending(&inner), (0, 0));
        assert!(all.len() > filler);
        assert!(all[..filler].iter().all(|&b| b == b'x'));
        let answer = String::from_utf8_lossy(&all[filler..]);
        assert!(
            answer.starts_with("HTTP/1.1 503 Service Unavailable\r\n"),
            "{answer}"
        );
        assert!(answer.ends_with(MSG_SERVER_BUSY), "{answer}");

        let _ = server.shutdown_with_timeout(Duration::from_secs(5));
        let _ = thread.join();
    }

    #[test]
    fn test_a_refusal_still_unsent_at_its_deadline_is_dropped_while_the_peer_reads_slowly() {
        let (server, thread) = serving();
        let inner = server.inner.clone();
        let (mut peer, _) = refused_and_pending(&inner);

        let reading = Arc::new(AtomicBool::new(true));
        let still = reading.clone();
        let reader = std::thread::spawn(move || {
            let mut b = [0u8; 1];
            while still.load(Ordering::SeqCst) && peer.read(&mut b).is_ok_and(|n| n == 1) {
                std::thread::sleep(Duration::from_millis(50));
            }
        });
        let deadline = Instant::now() + Duration::from_secs(10);
        while pending(&inner) != (0, 0) {
            assert!(Instant::now() < deadline, "the refusal is dropped");
            std::thread::sleep(Duration::from_millis(5));
        }
        reading.store(false, Ordering::SeqCst);
        let _ = reader.join();

        let _ = server.shutdown_with_timeout(Duration::from_secs(5));
        let _ = thread.join();
    }
}

#[cfg(test)]
mod long_place_tests {
    use super::*;

    #[test]
    fn test_more_than_32_workers_give_long_answers_the_places_of_32() {
        let places = |workers| {
            let mut cfg = ServerConfig::new(Arc::new(|_: &mut RequestCtx| {}));
            cfg.workers = workers;
            let server = Server::new(cfg);
            let permits = server.inner.admission_permits(Admission {
                classify: |_| true,
                permits: || usize::MAX,
            });
            (server.worker_threads(), server.inner.long_total(), permits)
        };
        assert_eq!(places(3), (5, 3, 3));
        assert_eq!(places(16), (18, 12, 12));
        assert_eq!(places(32), (34, 24, 24));
        assert_eq!(places(64), (66, 24, 24));
    }

    #[test]
    fn test_long_answers_count_against_the_total_and_not_the_reading_limit() {
        let mut gate = GateState::default();
        assert_eq!(gate.list_room(3, 12), 3);
        gate.long_lists = 8;
        assert_eq!(gate.list_room(3, 12), 3);
        assert_eq!(gate.list_room(16, 12), 4);
        gate.transfers = 3;
        assert_eq!(gate.list_room(3, 12), 1);
    }
}
