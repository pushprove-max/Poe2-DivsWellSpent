//! The private calculation worker boundary. The host runs one installed adapter process and
//! talks to it over newline-delimited JSON v1 on its stdio. A worker thread owns the process.
//! Callers only get an `Outcome`, so a missing, hung or broken adapter never yields a score.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdout, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rust_decimal::Decimal;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::domain::{BuildSnapshot, CombatInput, SetMetrics, combat_input, combat_key};

/// The only protocol version this host speaks.
pub const PROTOCOL_VERSION: u32 = 1;

/// The largest frame in either direction, not counting its newline.
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

/// How long the adapter may take to answer one request, in milliseconds.
pub const REPLY_DEADLINE_MS: u64 = 10_000;

/// The PoB 2 release the adapter is pinned to. Protocol compatibility with it is unverified: no
/// adapter has been checked against this pin, so this is a protocol probe only.
const PINNED_ADAPTER: &str = "PoB2 v0.28.0 e149e23ace8f0af29a50b385d0703c28b3b74701";

/// The adapter's file name, in the installation folder beside the program.
const ADAPTER_FILE: &str = if cfg!(windows) {
    "dws-pob2-adapter.exe"
} else {
    "dws-pob2-adapter"
};

/// Attempts per evaluation: the first run, and one restart that reloads the adapter.
const ATTEMPTS: u32 = 2;

/// Why an attempt failed. Each label is fixed text, so no path, payload or io detail reaches
/// diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The adapter could not be started.
    Start,
    /// A frame was oversized, cut short or unreadable.
    Frame,
    /// The adapter closed its output or stopped taking input.
    Closed,
    /// No reply came before the deadline.
    Deadline,
    /// A reply failed a check or did not have the expected shape.
    Protocol,
    /// The adapter could not be killed and reaped.
    Stop,
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Failure::Start => "the adapter did not start",
            Failure::Frame => "a frame was oversized or unreadable",
            Failure::Closed => "the adapter closed its output",
            Failure::Deadline => "the adapter missed its deadline",
            Failure::Protocol => "a reply failed the protocol checks",
            Failure::Stop => "the adapter could not be stopped",
        })
    }
}

/// One swap's paired metrics, with the key of the build they were computed for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SwapResult {
    pub combat_key: String,
    pub sets: Vec<SetMetrics>,
    pub violations: Vec<String>,
    pub unsupported: Vec<String>,
    pub warnings: Vec<String>,
}

/// A complete evaluation. `generation` counts published evaluations from 1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Published {
    pub generation: u64,
    pub engine: String,
    pub results: Vec<SwapResult>,
}

/// What an evaluation gave. Only `Complete` carries results.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    Complete(Published),
    /// The evaluation did not finish. `last_success` is the last complete evaluation, still shown.
    Incomplete {
        pending: usize,
        reason: Failure,
        last_success: Option<Published>,
    },
    /// A newer evaluation on the same host replaced this one. Nothing is published.
    Cancelled,
    /// No compatible adapter is installed, so nothing is calculated.
    Unavailable,
}

impl fmt::Display for Outcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Outcome::Complete(published) => {
                write!(f, "complete (generation {})", published.generation)
            }
            Outcome::Incomplete {
                pending,
                reason,
                last_success: Some(last),
            } => write!(
                f,
                "incomplete: {pending} evaluation(s) pending; {reason}; showing {} generation {}",
                last.engine, last.generation
            ),
            Outcome::Incomplete {
                pending,
                reason,
                last_success: None,
            } => write!(
                f,
                "incomplete: {pending} evaluation(s) pending; {reason}; no earlier result"
            ),
            Outcome::Cancelled => f.write_str("cancelled"),
            Outcome::Unavailable => {
                f.write_str("unavailable: no compatible calculation adapter is installed")
            }
        }
    }
}

/// One evaluation: a baseline, its marginal weights, and the swaps to compare against it.
#[derive(Clone, Debug)]
pub struct Request {
    baseline: BuildSnapshot,
    weights: BTreeMap<String, Decimal>,
    swaps: Vec<BuildSnapshot>,
}

/// Why a request was refused before anything was sent.
#[derive(Debug, PartialEq, Eq)]
pub enum RequestError {
    /// A swap was built under another engine or patch than its baseline.
    IdentityMismatch,
}

impl Request {
    pub fn new(
        baseline: BuildSnapshot,
        weights: BTreeMap<String, Decimal>,
        swaps: Vec<BuildSnapshot>,
    ) -> Result<Self, RequestError> {
        let same_identity = |build: &BuildSnapshot| {
            build.engine() == baseline.engine() && build.fields().patch == baseline.fields().patch
        };
        if !swaps.iter().all(same_identity) {
            return Err(RequestError::IdentityMismatch);
        }
        Ok(Self {
            baseline,
            weights,
            swaps,
        })
    }
}

/// What a started adapter gives the host: its handle, and the writer for its input. The writer runs
/// on its own thread, so a write that blocks cannot keep the owner from reaching its deadline.
type Started = (Box<dyn Session>, Box<dyn Write + Send>);

/// Starts one adapter process. The installed spawner runs the program; tests pass a scripted one.
trait Spawn: Send {
    fn start(&mut self, epoch: u64, events: Sender<Event>) -> Result<Started, Failure>;
}

/// One running adapter, as the host stops it.
trait Session: Send {
    /// Kills the adapter and waits for it, so no process is left behind.
    fn stop(self: Box<Self>) -> io::Result<()>;
}

/// Everything the worker thread reacts to.
enum Event {
    /// A new evaluation. If one is already waiting for its reply, this one supersedes it.
    Job(Box<Request>, Sender<Outcome>),
    /// A frame, or the end of output or its failure, from the adapter started as `epoch`.
    Read {
        epoch: u64,
        frame: Result<Option<Vec<u8>>, Failure>,
    },
    Shutdown,
}

/// Runs the installed adapter with its stdio piped and its stderr discarded.
struct Installed {
    path: PathBuf,
}

impl Spawn for Installed {
    fn start(&mut self, epoch: u64, events: Sender<Event>) -> Result<Started, Failure> {
        let mut child = Command::new(&self.path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            // The io error can name the path, so only the fixed label is kept.
            .map_err(|_| Failure::Start)?;
        let stdin = child.stdin.take().expect("stdin is piped");
        let stdout = child.stdout.take().expect("stdout is piped");
        thread::spawn(move || read_frames(stdout, epoch, events));
        Ok((Box::new(Process { child }), Box::new(stdin)))
    }
}

/// A running adapter process.
struct Process {
    child: Child,
}

impl Session for Process {
    fn stop(mut self: Box<Self>) -> io::Result<()> {
        self.child.kill()?;
        self.child.wait().map(|_| ())
    }
}

/// Writes each queued frame to the adapter's input, until the queue closes or a write fails. A write
/// blocks while the adapter does not read, so only this thread waits on it: the owner waits for the
/// reply under its deadline, and stopping the adapter ends the write.
fn write_frames(mut input: Box<dyn Write + Send>, queue: Receiver<Vec<u8>>) {
    for line in queue {
        // A failed write means the adapter closed its input. The owner reports that as a closed
        // adapter or a missed deadline, and its next send finds the queue closed.
        if input.write_all(&line).and_then(|()| input.flush()).is_err() {
            return;
        }
    }
}

/// Forwards each frame of one adapter's output to the worker, until its output ends or fails.
fn read_frames(stdout: ChildStdout, epoch: u64, events: Sender<Event>) {
    let mut reader = BufReader::new(stdout);
    loop {
        let frame = read_frame(&mut reader);
        let more = matches!(frame, Ok(Some(_)));
        // A closed channel means the host has shut down.
        if events.send(Event::Read { epoch, frame }).is_err() || !more {
            return;
        }
    }
}

/// Reads one newline-terminated frame. `Ok(None)` is a clean end of output. Reading stops one
/// byte past the limit, so an oversized frame is refused without being held in full.
fn read_frame(reader: &mut impl BufRead) -> Result<Option<Vec<u8>>, Failure> {
    let mut line = Vec::new();
    let read = reader
        .by_ref()
        .take(MAX_FRAME_BYTES as u64 + 1)
        .read_until(b'\n', &mut line)
        .map_err(|_| Failure::Frame)?;
    if read == 0 {
        return Ok(None);
    }
    // Without a newline the frame is over the limit, or the output ended partway through it.
    if line.last() != Some(&b'\n') {
        return Err(Failure::Frame);
    }
    line.pop();
    Ok(Some(line))
}

/// Serializes one frame with its newline. A frame over the limit is refused before it is sent.
fn encode<P: Serialize>(frame: &Outgoing<'_, P>) -> Result<Vec<u8>, Failure> {
    // The payload types hold only strings, numbers and maps with string keys, so this cannot fail.
    let mut line = serde_json::to_vec(frame).expect("frames serialize to JSON");
    if line.len() > MAX_FRAME_BYTES {
        return Err(Failure::Frame);
    }
    line.push(b'\n');
    Ok(line)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Op {
    Load,
    Baseline,
    Weights,
    Batch,
    Cancel,
}

/// The header every request carries. Each reply must repeat it exactly.
#[derive(Clone, Copy, Serialize)]
struct Head<'a> {
    id: u64,
    op: Op,
    engine: &'a str,
    patch: &'a str,
    deadline_ms: u64,
}

/// A request as written to the adapter.
#[derive(Serialize)]
struct Outgoing<'a, P> {
    v: u32,
    #[serde(flatten)]
    head: Head<'a>,
    payload: P,
}

/// A reply as read from the adapter. Unknown fields are refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Incoming {
    v: u32,
    id: u64,
    op: Op,
    engine: String,
    patch: String,
    deadline_ms: u64,
    payload: Value,
}

#[derive(Serialize)]
struct LoadPayload {
    pin: &'static str,
}

#[derive(Serialize)]
struct BaselinePayload<'a> {
    build: CombatInput<'a>,
}

#[derive(Serialize)]
struct WeightsPayload<'a> {
    weights: &'a BTreeMap<String, Decimal>,
}

#[derive(Serialize)]
struct BatchPayload<'a> {
    swaps: Vec<CombatInput<'a>>,
}

/// An empty reply payload. Any field is refused.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Ack {}

/// The load reply. It must name the release the adapter loaded.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LoadReply {
    pin: String,
}

/// Whether a load reply names the pinned release. Any other reply means no compatible adapter.
fn names_pinned_release(payload: Value) -> bool {
    serde_json::from_value::<LoadReply>(payload).is_ok_and(|reply| reply.pin == PINNED_ADAPTER)
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct BatchReply {
    results: Vec<SwapPayload>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SwapPayload {
    sets: Vec<SetMetrics>,
    violations: Vec<String>,
    unsupported: Vec<String>,
    warnings: Vec<String>,
}

/// Refuses a reply that does not answer `head`: another protocol version, id, operation, engine,
/// patch or deadline. A late reply carries an old id, so it is refused here too.
fn check_reply(head: &Head<'_>, reply: &Incoming) -> Result<(), Failure> {
    let answers = reply.v == PROTOCOL_VERSION
        && reply.id == head.id
        && reply.op == head.op
        && reply.engine == head.engine
        && reply.patch == head.patch
        && reply.deadline_ms == head.deadline_ms;
    if answers { Ok(()) } else { Err(Failure::Protocol) }
}

/// The host's handle to its worker thread.
struct Link {
    events: Sender<Event>,
    thread: JoinHandle<()>,
}

/// The calculation host. With no adapter it reports every evaluation as unavailable.
pub struct Host {
    link: Option<Link>,
}

impl Host {
    /// Starts a host on the installed adapter, or with `None` reports `Unavailable` and starts nothing.
    pub fn new(adapter: Option<PathBuf>, deadline_ms: u64) -> Self {
        match adapter {
            Some(path) => Self::spawn_with(Box::new(Installed { path }), deadline_ms),
            None => Self { link: None },
        }
    }

    fn spawn_with(spawner: Box<dyn Spawn>, deadline_ms: u64) -> Self {
        let (events, inbox) = mpsc::channel();
        let owner = Owner {
            spawner,
            events_tx: events.clone(),
            inbox,
            deadline_ms,
            next_id: 0,
            next_epoch: 0,
            child: None,
            last_success: None,
            superseding: None,
        };
        let thread = thread::spawn(move || owner.run());
        Self {
            link: Some(Link { events, thread }),
        }
    }

    /// Runs one evaluation on the worker thread and waits for its outcome. A newer evaluation on
    /// this host cancels this one while it waits, and this one returns `Cancelled`.
    pub fn evaluate(&self, request: &Request) -> Outcome {
        let Some(link) = &self.link else {
            return Outcome::Unavailable;
        };
        let (reply, answer) = mpsc::channel();
        link.events
            .send(Event::Job(Box::new(request.clone()), reply))
            .expect("the worker thread runs until the host is dropped");
        answer.recv().expect("the worker answers every job")
    }
}

impl Drop for Host {
    fn drop(&mut self) {
        if let Some(link) = self.link.take() {
            // The send fails only if the worker already ended; the join reports a panic in it.
            let _ = link.events.send(Event::Shutdown);
            link.thread.join().expect("the simulation worker thread panicked");
        }
    }
}

/// The adapter that is running now: the epoch its frames arrive under, and the queue to its writer.
struct Running {
    epoch: u64,
    session: Box<dyn Session>,
    frames: Sender<Vec<u8>>,
}

/// Why an attempt stopped before its batch reply.
enum Halt {
    Failed(Failure),
    /// A newer evaluation arrived. This one is cancelled and not retried.
    Cancelled,
    /// The adapter's load reply did not name the pinned release, or failed the protocol checks, so no
    /// compatible adapter is installed.
    Incompatible,
}

/// Owns the adapter process and the last success. It runs on the worker thread.
struct Owner {
    spawner: Box<dyn Spawn>,
    events_tx: Sender<Event>,
    inbox: Receiver<Event>,
    deadline_ms: u64,
    next_id: u64,
    next_epoch: u64,
    child: Option<Running>,
    last_success: Option<Published>,
    /// The newer evaluation that cancelled the one in flight. It runs next.
    superseding: Option<Event>,
}

impl Owner {
    fn run(mut self) {
        while let Some(event) = self.superseding.take().or_else(|| self.inbox.recv().ok()) {
            match event {
                Event::Job(request, reply) => {
                    let outcome = self.run_job(&request);
                    reply.send(outcome).expect("the caller waits for its outcome");
                }
                // Nothing is running, so a frame or end of output is stale. The next job finds a
                // dead adapter by its send or its deadline.
                Event::Read { .. } => {}
                Event::Shutdown => break,
            }
        }
        self.stop_child().expect("the adapter stops at shutdown");
    }

    /// Runs one evaluation in up to `ATTEMPTS` attempts. A failed attempt kills and reaps its adapter.
    fn run_job(&mut self, request: &Request) -> Outcome {
        let mut failure = None;
        for _ in 0..ATTEMPTS {
            match self.attempt(request) {
                Ok(results) => return Outcome::Complete(self.publish(request, results)),
                Err(Halt::Cancelled) => {
                    return match self.stop_child() {
                        Ok(()) => Outcome::Cancelled,
                        Err(stop) => self.incomplete(request, stop),
                    };
                }
                Err(Halt::Incompatible) => {
                    return match self.stop_child() {
                        Ok(()) => Outcome::Unavailable,
                        Err(stop) => self.incomplete(request, stop),
                    };
                }
                Err(Halt::Failed(reason)) => {
                    if let Err(stop) = self.stop_child() {
                        return self.incomplete(request, stop);
                    }
                    failure = Some(reason);
                }
            }
        }
        self.incomplete(request, failure.expect("every attempt failed"))
    }

    /// One pass over the adapter: start it if needed, load, set the baseline and weights, then batch.
    fn attempt(&mut self, request: &Request) -> Result<Vec<SwapResult>, Halt> {
        if self.child.is_none() {
            self.start_child()?;
        }
        let baseline = &request.baseline;
        // Only a load reply that names the pinned release confirms the adapter is compatible. A load
        // reply that fails the protocol checks does not confirm it either, so it is not retried.
        let loaded: Value = self
            .exchange(Op::Load, baseline, LoadPayload { pin: PINNED_ADAPTER })
            .map_err(|halt| match halt {
                Halt::Failed(Failure::Protocol) => Halt::Incompatible,
                other => other,
            })?;
        if !names_pinned_release(loaded) {
            return Err(Halt::Incompatible);
        }
        self.exchange::<_, Ack>(
            Op::Baseline,
            baseline,
            BaselinePayload {
                build: combat_input(baseline),
            },
        )?;
        self.exchange::<_, Ack>(
            Op::Weights,
            baseline,
            WeightsPayload {
                weights: &request.weights,
            },
        )?;
        let batch: BatchReply = self.exchange(
            Op::Batch,
            baseline,
            BatchPayload {
                swaps: request.swaps.iter().map(combat_input).collect(),
            },
        )?;
        if batch.results.len() != request.swaps.len() {
            return Err(Halt::Failed(Failure::Protocol));
        }
        Ok(batch
            .results
            .into_iter()
            .zip(&request.swaps)
            .map(|(result, swap)| SwapResult {
                combat_key: combat_key(swap),
                sets: result.sets,
                violations: result.violations,
                unsupported: result.unsupported,
                warnings: result.warnings,
            })
            .collect())
    }

    fn start_child(&mut self) -> Result<(), Halt> {
        self.next_epoch += 1;
        let (session, input) = self
            .spawner
            .start(self.next_epoch, self.events_tx.clone())
            .map_err(Halt::Failed)?;
        let (frames, queue) = mpsc::channel();
        thread::spawn(move || write_frames(input, queue));
        self.child = Some(Running {
            epoch: self.next_epoch,
            session,
            frames,
        });
        Ok(())
    }

    /// Kills the running adapter and reaps it. Does nothing when none is running.
    fn stop_child(&mut self) -> Result<(), Failure> {
        match self.child.take() {
            Some(running) => running.session.stop().map_err(|_| Failure::Stop),
            None => Ok(()),
        }
    }

    /// Sends one request and returns its payload once the reply passes `check_reply`.
    fn exchange<P: Serialize, R: DeserializeOwned>(
        &mut self,
        op: Op,
        baseline: &BuildSnapshot,
        payload: P,
    ) -> Result<R, Halt> {
        self.next_id += 1;
        let head = Head {
            id: self.next_id,
            op,
            engine: baseline.engine(),
            patch: baseline.fields().patch.as_str(),
            deadline_ms: self.deadline_ms,
        };
        self.send_frame(head, payload)?;
        let reply = self.await_reply(&head)?;
        serde_json::from_value(reply.payload).map_err(|_| Halt::Failed(Failure::Protocol))
    }

    /// Writes one request frame to the running adapter.
    fn send_frame<P: Serialize>(&mut self, head: Head<'_>, payload: P) -> Result<(), Halt> {
        let line = encode(&Outgoing {
            v: PROTOCOL_VERSION,
            head,
            payload,
        })
        .map_err(Halt::Failed)?;
        let running = self
            .child
            .as_ref()
            .expect("an attempt starts the adapter first");
        // The queue is closed once its writer has ended, which means the adapter closed its input.
        running
            .frames
            .send(line)
            .map_err(|_| Halt::Failed(Failure::Closed))
    }

    /// Waits for the reply to `head`. Events from an earlier adapter are skipped.
    fn await_reply(&mut self, head: &Head<'_>) -> Result<Incoming, Halt> {
        let epoch = self
            .child
            .as_ref()
            .expect("an attempt starts the adapter first")
            .epoch;
        let deadline = Duration::from_millis(self.deadline_ms);
        loop {
            match self.inbox.recv_timeout(deadline) {
                Err(RecvTimeoutError::Timeout) => return Err(Halt::Failed(Failure::Deadline)),
                Err(RecvTimeoutError::Disconnected) => unreachable!("the owner keeps a sender"),
                Ok(Event::Read {
                    epoch: from,
                    frame,
                }) if from == epoch => {
                    let line = frame
                        .map_err(Halt::Failed)?
                        .ok_or(Halt::Failed(Failure::Closed))?;
                    let reply: Incoming =
                        serde_json::from_slice(&line).map_err(|_| Halt::Failed(Failure::Protocol))?;
                    check_reply(head, &reply).map_err(Halt::Failed)?;
                    return Ok(reply);
                }
                Ok(Event::Read { .. }) => {}
                // A newer evaluation supersedes this one: it is kept to run next, and this one asks
                // the adapter to stop. The cancel frame is best effort, since the kill that follows
                // ends the adapter either way.
                Ok(job @ Event::Job(..)) => {
                    self.superseding = Some(job);
                    let cancel = Head {
                        op: Op::Cancel,
                        ..*head
                    };
                    let _ = self.send_frame(cancel, serde_json::Map::new());
                    return Err(Halt::Cancelled);
                }
                Ok(Event::Shutdown) => unreachable!("the host outlives every evaluation"),
            }
        }
    }

    fn publish(&mut self, request: &Request, results: Vec<SwapResult>) -> Published {
        let generation = self.last_success.as_ref().map_or(1, |last| last.generation + 1);
        let published = Published {
            generation,
            engine: request.baseline.engine().to_string(),
            results,
        };
        self.last_success = Some(published.clone());
        published
    }

    fn incomplete(&self, request: &Request, reason: Failure) -> Outcome {
        Outcome::Incomplete {
            pending: request.swaps.len(),
            reason,
            last_success: self.last_success.clone(),
        }
    }
}

/// The adapter installed beside this program. The path comes from the installation only, never
/// from a build file, a setting or a shell. `Ok(None)` means no adapter file is there; an error
/// means the lookup itself failed, so it says nothing about whether an adapter exists.
pub fn installed_adapter() -> io::Result<Option<PathBuf>> {
    adapter_beside(&std::env::current_exe()?)
}

/// The adapter file in the folder of `exe`. Only a missing file is `None`: any other failure to
/// read its metadata is an error, never an absent adapter.
fn adapter_beside(exe: &Path) -> io::Result<Option<PathBuf>> {
    let path = exe.with_file_name(ADAPTER_FILE);
    match fs::metadata(&path) {
        Ok(metadata) => Ok(metadata.is_file().then_some(path)),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{BuildFields, EXAMPLE_ENGINE, MetricPair, example};
    use crate::selection;
    use serde_json::json;
    use std::collections::{BTreeSet, VecDeque};
    use std::io::Cursor;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex};

    /// Short enough that a hung reply is noticed quickly, long enough that a healthy reply from the
    /// scripted writer thread always arrives in time.
    const DEADLINE_MS: u64 = 200;

    /// How the scripted adapter answers the next frame the host sends.
    #[derive(Clone, Copy)]
    enum Step {
        Reply,
        Hang,
        Close,
        LateId,
        UnknownVersion,
        /// The load reply names another release.
        OtherPin,
        /// A newer evaluation arrives while this frame is awaited.
        Supersede,
        /// The batch reply leaves out its last result.
        ShortBatch,
        /// The batch reply's first metric pair carries a field the host does not know.
        UnknownMetricField,
        /// The load reply carries a top-level key the protocol does not define.
        ExtraEnvelopeKey,
    }

    /// A scripted adapter. Each frame the host sends takes the next step, so a test lists the
    /// replies, failures and restarts in order.
    #[derive(Clone, Default)]
    struct Script {
        steps: Arc<Mutex<VecDeque<Step>>>,
        sent: Arc<Mutex<Vec<Value>>>,
        starts: Arc<AtomicUsize>,
        stops: Arc<AtomicUsize>,
        /// The newer evaluation that a `Supersede` step delivers.
        newer: Arc<Mutex<Option<Event>>>,
    }

    impl Script {
        fn new(steps: &[Step]) -> Self {
            let script = Self::default();
            script.steps.lock().unwrap().extend(steps.iter().copied());
            script
        }

        fn host(&self) -> Host {
            Host::spawn_with(Box::new(self.clone()), DEADLINE_MS)
        }

        /// Sets the newer evaluation that the next `Supersede` step delivers.
        fn supersede_with(&self, job: Event) {
            *self.newer.lock().unwrap() = Some(job);
        }

        /// The op of each frame sent, in order.
        fn ops(&self) -> Vec<String> {
            self.sent
                .lock()
                .unwrap()
                .iter()
                .map(|frame| frame["op"].as_str().expect("frames carry an op").to_string())
                .collect()
        }

        fn starts(&self) -> usize {
            self.starts.load(Ordering::SeqCst)
        }

        fn stops(&self) -> usize {
            self.stops.load(Ordering::SeqCst)
        }
    }

    impl Spawn for Script {
        fn start(&mut self, epoch: u64, events: Sender<Event>) -> Result<Started, Failure> {
            self.starts.fetch_add(1, Ordering::SeqCst);
            let input = ScriptedInput {
                script: self.clone(),
                epoch,
                events,
            };
            Ok((Box::new(ScriptedSession { script: self.clone() }), Box::new(input)))
        }
    }

    struct ScriptedSession {
        script: Script,
    }

    impl Session for ScriptedSession {
        fn stop(self: Box<Self>) -> io::Result<()> {
            self.script.stops.fetch_add(1, Ordering::SeqCst);
            Ok(())
        }
    }

    /// The scripted adapter's input. Each frame written takes the next step, and its reply is
    /// queued as a read, as a real adapter's output would be.
    struct ScriptedInput {
        script: Script,
        epoch: u64,
        events: Sender<Event>,
    }

    impl Write for ScriptedInput {
        fn write(&mut self, line: &[u8]) -> io::Result<usize> {
            let sent: Value = serde_json::from_slice(line).expect("the host sends JSON");
            self.script.sent.lock().unwrap().push(sent.clone());
            // A cancel frame gets no reply and takes no step: the adapter is killed right after it,
            // so whether its write lands first is not part of the script.
            if sent["op"] == "cancel" {
                return Ok(line.len());
            }
            let step = self
                .script
                .steps
                .lock()
                .unwrap()
                .pop_front()
                .expect("the script covers every frame");
            let reply = |value: Value| -> Result<Option<Vec<u8>>, Failure> {
                Ok(Some(serde_json::to_vec(&value).expect("reply JSON")))
            };
            let frame = match step {
                Step::Reply => reply(answer(&sent)),
                Step::LateId => {
                    let mut late = answer(&sent);
                    late["id"] = json!(sent["id"].as_u64().expect("the host numbers its ids") - 1);
                    reply(late)
                }
                Step::UnknownVersion => {
                    let mut other = answer(&sent);
                    other["v"] = json!(2);
                    reply(other)
                }
                Step::OtherPin => {
                    let mut other = answer(&sent);
                    other["payload"]["pin"] = json!("PoB2 v0.27.0 0000000000000000000000000000000000000000");
                    reply(other)
                }
                Step::Close => Ok(None),
                Step::Hang => return Ok(line.len()),
                Step::Supersede => {
                    let newer = self
                        .script
                        .newer
                        .lock()
                        .unwrap()
                        .take()
                        .expect("the test supplies the newer evaluation");
                    self.events.send(newer).expect("the worker is running");
                    return Ok(line.len());
                }
                Step::ShortBatch => {
                    let mut short = answer(&sent);
                    short["payload"]["results"]
                        .as_array_mut()
                        .expect("a batch reply carries its results")
                        .pop();
                    reply(short)
                }
                Step::UnknownMetricField => {
                    let mut extra = answer(&sent);
                    let life = &mut extra["payload"]["results"][0]["sets"][0]["metrics"]["life"];
                    life["unit"] = json!("percent");
                    reply(extra)
                }
                Step::ExtraEnvelopeKey => {
                    let mut extra = answer(&sent);
                    extra["note"] = json!("x");
                    reply(extra)
                }
            };
            self.events
                .send(Event::Read {
                    epoch: self.epoch,
                    frame,
                })
                .expect("the worker is running");
            Ok(line.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// An adapter that never reads its input: each write blocks until its session is stopped.
    struct StuckSpawn;

    impl Spawn for StuckSpawn {
        fn start(&mut self, _epoch: u64, _events: Sender<Event>) -> Result<Started, Failure> {
            let (gate, closed) = mpsc::channel();
            Ok((Box::new(StuckSession { _gate: gate }), Box::new(StuckInput { closed })))
        }
    }

    /// Holds the gate open until the session is stopped, which drops it and releases the write.
    struct StuckSession {
        _gate: Sender<()>,
    }

    impl Session for StuckSession {
        fn stop(self: Box<Self>) -> io::Result<()> {
            Ok(())
        }
    }

    struct StuckInput {
        closed: Receiver<()>,
    }

    impl Write for StuckInput {
        fn write(&mut self, _line: &[u8]) -> io::Result<usize> {
            // Returns once the gate is dropped, as a pipe fails once its reader is killed.
            let _ = self.closed.recv();
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    /// The healthy answer to a request: the same header, and the payload its op expects.
    fn answer(sent: &Value) -> Value {
        let payload = if sent["op"] == "batch" {
            batch_payload(sent)
        } else if sent["op"] == "load" {
            json!({ "pin": PINNED_ADAPTER })
        } else {
            json!({})
        };
        json!({
            "v": 1,
            "id": sent["id"],
            "op": sent["op"],
            "engine": sent["engine"],
            "patch": sent["patch"],
            "deadline_ms": sent["deadline_ms"],
            "payload": payload,
        })
    }

    /// One paired result per swap, in request order. The candidate's life is 4100, 4200, and so on.
    fn batch_payload(sent: &Value) -> Value {
        let swaps = sent["payload"]["swaps"].as_array().map_or(0, Vec::len);
        let results: Vec<Value> = (0..swaps)
            .map(|index| {
                json!({
                    "sets": [{"set": "main", "metrics": {"life": {
                        "original": "4000",
                        "candidate": (4100 + 100 * index).to_string(),
                    }}}],
                    "violations": [],
                    "unsupported": [],
                    "warnings": [],
                })
            })
            .collect();
        json!({ "results": results })
    }

    /// A synthetic swap under the example engine, at `level` and `patch`, with its own id. Its other
    /// fields are the synthetic ones set below.
    fn swap(level: u8, patch: &str) -> BuildSnapshot {
        BuildSnapshot::new(
            EXAMPLE_ENGINE,
            BuildFields {
                id: format!("example-swap-{level}"),
                source: "example".to_string(),
                selection: selection("Local", "Example League", "Example Character")
                    .expect("example selection is not blank"),
                level,
                class: "Example Class".to_string(),
                patch: patch.to_string(),
                tree: "example-tree".to_string(),
                gear: BTreeMap::new(),
                sets: Vec::new(),
                passives: BTreeSet::new(),
                skills: Vec::new(),
                assumptions: BTreeMap::new(),
                time: 1_800_000_300,
            },
        )
    }

    /// The example baseline and weights, with the given swaps.
    fn request(swaps: Vec<BuildSnapshot>) -> Request {
        let example = example();
        Request::new(example.build, example.goal.weights, swaps)
            .expect("test swaps share the example identity")
    }

    // Catches a batch that reorders, mis-pairs or mis-keys its results, or a baseline frame that
    // carries instance or art fields.
    #[test]
    fn healthy_batch_publishes_distinct_paired_results_in_request_order() {
        let script = Script::new(&[Step::Reply; 4]);
        let host = script.host();
        let request = request(vec![swap(91, "example-patch"), swap(92, "example-patch")]);

        let outcome = host.evaluate(&request);

        let Outcome::Complete(published) = outcome else {
            panic!("expected a complete evaluation, got {outcome}");
        };
        assert_eq!(published.generation, 1);
        assert_eq!(published.engine, EXAMPLE_ENGINE);
        assert_eq!(published.results.len(), 2);
        for (result, swap) in published.results.iter().zip(&request.swaps) {
            assert_eq!(result.combat_key, combat_key(swap));
        }
        assert_ne!(published.results[0], published.results[1]);
        let life = |index: usize| published.results[index].sets[0].metrics["life"].clone();
        assert_eq!(
            life(0),
            MetricPair {
                original: Some(Decimal::new(4000, 0)),
                candidate: Some(Decimal::new(4100, 0)),
            }
        );
        assert_eq!(life(1).candidate, Some(Decimal::new(4200, 0)));
        assert_eq!(script.ops(), ["load", "baseline", "weights", "batch"]);
        // The baseline record carries no instance, art, snapshot id or source.
        let baseline_frame = script.sent.lock().unwrap()[1].to_string();
        for leaked in ["example-helmet-1", "example-art-1", "example-build"] {
            assert!(!baseline_frame.contains(leaked), "{leaked} was sent: {baseline_frame}");
        }
    }

    // Catches a batch reply that answers fewer swaps than were sent: zipping would publish the rest
    // and drop the missing swap's result without any sign.
    #[test]
    fn batch_reply_missing_a_result_publishes_nothing() {
        let script = Script::new(&[
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::ShortBatch,
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::ShortBatch,
        ]);
        let host = script.host();

        let outcome = host.evaluate(&request(vec![
            swap(91, "example-patch"),
            swap(92, "example-patch"),
        ]));

        assert_eq!(
            outcome,
            Outcome::Incomplete {
                pending: 2,
                reason: Failure::Protocol,
                last_success: None,
            }
        );
        assert_eq!(script.stops(), 2);
    }

    // Catches a metric pair with a field the host does not know, which would be decoded and dropped
    // so that a changed adapter reply publishes a result unnoticed.
    #[test]
    fn batch_reply_with_an_unknown_metric_field_publishes_nothing() {
        let script = Script::new(&[
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::UnknownMetricField,
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::UnknownMetricField,
        ]);
        let host = script.host();

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));

        assert_eq!(
            outcome,
            Outcome::Incomplete {
                pending: 1,
                reason: Failure::Protocol,
                last_success: None,
            }
        );
        assert_eq!(script.stops(), 2);
    }

    // Catches a crash that is not restarted once, or a restart that skips the reload of the adapter.
    #[test]
    fn crash_restarts_and_reloads_once() {
        let script = Script::new(&[
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Close,
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Reply,
        ]);
        let host = script.host();

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));

        let Outcome::Complete(published) = outcome else {
            panic!("expected a complete evaluation after one restart, got {outcome}");
        };
        assert_eq!(published.generation, 1);
        assert_eq!(script.starts(), 2);
        assert_eq!(script.stops(), 1);
        assert_eq!(
            script.ops(),
            ["load", "baseline", "weights", "batch", "load", "baseline", "weights", "batch"]
        );
    }

    // Catches a batch that misses its deadline and is not restarted once with a reload of the adapter.
    #[test]
    fn deadline_restarts_and_reloads_once() {
        let script = Script::new(&[
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Hang,
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Reply,
        ]);
        let host = script.host();

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));

        let Outcome::Complete(published) = outcome else {
            panic!("expected a complete evaluation after a deadline restart, got {outcome}");
        };
        assert_eq!(published.generation, 1);
        assert_eq!(script.starts(), 2);
        assert_eq!(script.stops(), 1);
        assert_eq!(
            script.ops(),
            ["load", "baseline", "weights", "batch", "load", "baseline", "weights", "batch"]
        );
    }

    // Catches a second failure that publishes, or that hides the last complete evaluation.
    #[test]
    fn second_failure_leaves_the_last_success_visible() {
        let script = Script::new(&[
            // First evaluation completes.
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Reply,
            // Second evaluation: the batch misses its deadline, then the restart closes.
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Hang,
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Close,
        ]);
        let host = script.host();
        let request = request(vec![swap(91, "example-patch"), swap(92, "example-patch")]);
        let first = host.evaluate(&request);
        assert!(matches!(first, Outcome::Complete(_)), "{first}");

        let outcome = host.evaluate(&request);

        let Outcome::Incomplete {
            pending,
            reason,
            last_success,
        } = outcome
        else {
            panic!("expected an incomplete evaluation, got {outcome}");
        };
        assert_eq!(pending, 2);
        assert_eq!(reason, Failure::Closed);
        let last = last_success.expect("the first evaluation stays visible");
        assert_eq!((last.generation, last.engine.as_str()), (1, EXAMPLE_ENGINE));
        assert_eq!(script.starts(), 2);
        assert_eq!(script.stops(), 2);
    }

    // Catches a second evaluation that panics the worker while the first awaits its reply, and a
    // cancel that retries the batch or leaves the killed adapter running.
    #[test]
    fn newer_evaluation_cancels_the_running_one_and_runs_next() {
        let script = Script::new(&[
            // The first evaluation: load, baseline and weights are answered, then the batch waits.
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Supersede,
            // The newer evaluation runs on a fresh adapter.
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::Reply,
        ]);
        // The newer job arrives as `evaluate` sends it, while the first one waits for its reply.
        let (newer_reply, newer_outcome) = mpsc::channel();
        script.supersede_with(Event::Job(
            Box::new(request(vec![swap(92, "example-patch")])),
            newer_reply,
        ));
        let host = script.host();

        let first = host.evaluate(&request(vec![swap(91, "example-patch")]));

        assert_eq!(first, Outcome::Cancelled);
        let second = newer_outcome.recv().expect("the newer evaluation is answered");
        let Outcome::Complete(published) = second else {
            panic!("expected the newer evaluation to complete, got {second}");
        };
        // The cancelled evaluation published nothing, so the newer one is the first generation.
        assert_eq!(published.generation, 1);
        drop(host);
        assert_eq!(script.starts(), 2);
        assert_eq!(script.stops(), 2);
        // The cancel frame may or may not be written before the kill, so it is left out of the order.
        let ops: Vec<String> = script
            .ops()
            .into_iter()
            .filter(|op| op.as_str() != "cancel")
            .collect();
        assert_eq!(
            ops,
            ["load", "baseline", "weights", "batch", "load", "baseline", "weights", "batch"]
        );
    }

    // Catches a write that blocks the worker before its deadline check: with the adapter never
    // reading its input, evaluate would never return.
    #[test]
    fn unread_input_is_bounded_by_the_deadline() {
        let host = Host::spawn_with(Box::new(StuckSpawn), DEADLINE_MS);
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));
            done.send(outcome).expect("the test waits for the outcome");
        });

        let outcome = finished
            .recv_timeout(Duration::from_secs(10))
            .expect("evaluate returned although the adapter read nothing");
        assert_eq!(
            outcome,
            Outcome::Incomplete {
                pending: 1,
                reason: Failure::Deadline,
                last_success: None,
            }
        );
    }

    // Catches a load reply that is not checked against the pin, which let batch results publish
    // from an adapter that is not the pinned release.
    #[test]
    fn wrong_load_pin_is_unavailable() {
        let script = Script::new(&[Step::OtherPin]);
        let host = script.host();

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));

        assert_eq!(outcome, Outcome::Unavailable);
        drop(host);
        assert_eq!(script.ops(), ["load"]);
        assert_eq!(script.stops(), 1);
    }

    // Catches a load reply that fails the protocol checks being retried and reported as incomplete,
    // instead of reporting that no compatible adapter is installed.
    #[test]
    fn load_reply_that_fails_the_protocol_checks_is_unavailable() {
        // The second step answers the retry that an unfixed host would send.
        let script = Script::new(&[Step::ExtraEnvelopeKey, Step::ExtraEnvelopeKey]);
        let host = script.host();

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));

        assert_eq!(outcome, Outcome::Unavailable);
        drop(host);
        assert_eq!(script.ops(), ["load"]);
        assert_eq!(script.stops(), 1);
    }

    // Catches a reply with an unknown version or a late id that is published instead of refused.
    #[test]
    fn refused_replies_publish_nothing() {
        let script = Script::new(&[
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::UnknownVersion,
            Step::Reply,
            Step::Reply,
            Step::Reply,
            Step::LateId,
        ]);
        let host = script.host();

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));

        assert_eq!(
            outcome,
            Outcome::Incomplete {
                pending: 1,
                reason: Failure::Protocol,
                last_success: None,
            }
        );
        assert_eq!(script.stops(), 2);
    }

    // Catches a reply that is accepted with another version, id, operation, engine, patch or deadline.
    #[test]
    fn reply_must_repeat_version_id_op_engine_patch_and_deadline() {
        let head = Head {
            id: 7,
            op: Op::Batch,
            engine: EXAMPLE_ENGINE,
            patch: "example-patch",
            deadline_ms: 10,
        };
        let good = || Incoming {
            v: 1,
            id: 7,
            op: Op::Batch,
            engine: EXAMPLE_ENGINE.to_string(),
            patch: "example-patch".to_string(),
            deadline_ms: 10,
            payload: json!({}),
        };
        assert_eq!(check_reply(&head, &good()), Ok(()));
        let wrong = [
            ("version", Incoming { v: 2, ..good() }),
            ("id", Incoming { id: 6, ..good() }),
            ("operation", Incoming { op: Op::Weights, ..good() }),
            ("engine", Incoming { engine: "other-engine".to_string(), ..good() }),
            ("patch", Incoming { patch: "other-patch".to_string(), ..good() }),
            ("deadline", Incoming { deadline_ms: 11, ..good() }),
        ];
        for (field, reply) in &wrong {
            assert_eq!(
                check_reply(&head, reply),
                Err(Failure::Protocol),
                "a reply with another {field} was accepted"
            );
        }
    }

    // Catches a reader that holds an oversized frame in full, or refuses a frame at exactly the limit.
    #[test]
    fn frames_are_bounded_at_sixteen_mib() {
        let mut at_limit = vec![b'x'; MAX_FRAME_BYTES];
        at_limit.push(b'\n');
        let line = read_frame(&mut Cursor::new(at_limit))
            .expect("a frame at the limit is read")
            .expect("it is not the end of output");
        assert_eq!(line.len(), MAX_FRAME_BYTES);

        let over = vec![b'x'; MAX_FRAME_BYTES + 1];
        assert_eq!(read_frame(&mut Cursor::new(over)), Err(Failure::Frame));
        assert_eq!(read_frame(&mut Cursor::new(Vec::new())), Ok(None));
    }

    // Catches a request frame written over the limit, instead of being refused before it is sent.
    #[test]
    fn request_frame_over_sixteen_mib_is_refused_before_sending() {
        let head = Head {
            id: 1,
            op: Op::Batch,
            engine: EXAMPLE_ENGINE,
            patch: "example-patch",
            deadline_ms: 10,
        };
        let oversized = Outgoing {
            v: PROTOCOL_VERSION,
            head,
            payload: "x".repeat(MAX_FRAME_BYTES),
        };
        assert_eq!(encode(&oversized), Err(Failure::Frame));
    }

    // Catches a host that evaluates without an installed adapter, instead of reporting unavailable.
    #[test]
    fn no_installed_adapter_reports_unavailable() {
        let host = Host::new(None, DEADLINE_MS);

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch")]));

        assert_eq!(outcome, Outcome::Unavailable);
        assert_eq!(
            outcome.to_string(),
            "unavailable: no compatible calculation adapter is installed"
        );
    }

    // Catches a failed lookup reported as "no adapter": a stat error must be an error, while a
    // missing adapter file is still no adapter.
    #[test]
    fn failed_adapter_lookup_is_an_error_not_a_missing_adapter() {
        // A NUL byte makes the path invalid on every platform, so its stat fails with InvalidInput.
        // A path through a regular file is not used: Windows reports that one as not found.
        let invalid = PathBuf::from("/nonexistent/dws-path-marker\0/program");
        assert!(adapter_beside(&invalid).is_err());

        let missing = PathBuf::from("/nonexistent/dws-path-marker/program");
        assert_eq!(adapter_beside(&missing).expect("a missing file is not a failed lookup"), None);
    }

    // Catches a diagnostic that carries the adapter path or io text. Only fixed labels may show.
    #[test]
    fn missing_adapter_path_stays_out_of_diagnostics() {
        let path = PathBuf::from("/nonexistent/dws-path-marker/dws-pob2-adapter");
        let host = Host::new(Some(path), DEADLINE_MS);

        let outcome = host.evaluate(&request(vec![swap(91, "example-patch"), swap(92, "example-patch")]));

        assert_eq!(
            outcome.to_string(),
            "incomplete: 2 evaluation(s) pending; the adapter did not start; no earlier result"
        );
    }

    // Catches a batch that mixes a swap from another patch into the baseline's results.
    #[test]
    fn request_refuses_a_swap_from_another_patch() {
        let example = example();
        let refused = Request::new(example.build, example.goal.weights, vec![swap(91, "other-patch")]);
        assert_eq!(refused.map(|_| ()), Err(RequestError::IdentityMismatch));
    }
}
