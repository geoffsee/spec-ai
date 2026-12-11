//! The session-bound guardian process (Unix).
//!
//! The parent starts one guardian per process and talks to it over the
//! guardian's stdin/stdout. The guardian launches every job as the leader of
//! its own process group, enforces startup and wall-clock deadlines,
//! escalates cancellation from `SIGTERM` to `SIGKILL`, and reports a job as
//! finished only after its group is gone (or says that it is not).
//!
//! Its stdin doubles as the parent's lifeline: end-of-file means the parent
//! is gone, so every job is stopped and the guardian exits. Workers get the
//! same treatment from the guardian: their stdin is the guardian's pipe.

use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::os::fd::AsRawFd;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;

use crate::contract::{ExitInfo, JobId, JobLimits, ReasonCode};
use crate::ipc::{self, SeqState};
use crate::output::{STDERR_LOG, STDOUT_LOG, StreamCounters, spawn_drain};
use crate::process;
use crate::protocol::*;
use crate::state::JobState;
use crate::workspace::create_private_dir;
use crate::{ENV_SUPERVISED_ROLE, PROTOCOL_VERSION};

const TICK: Duration = Duration::from_millis(25);
const OUTPUT_REPORT_EVERY: Duration = Duration::from_millis(500);
/// How long a group may take to empty after `SIGKILL` before the job is
/// reported with incomplete cleanup.
const GROUP_DRAIN_GRACE: Duration = Duration::from_secs(2);
/// How long a worker may stay alive after closing its control channel.
const EOF_EXIT_GRACE: Duration = Duration::from_secs(1);

enum Event {
    Parent(ParentMsg),
    ParentGone,
    Worker(JobId, WorkerMsg),
    WorkerBroken(JobId, String),
    WorkerEof(JobId),
    Exited(JobId, ExitInfo),
}

struct Outcome {
    state: JobState,
    reason: ReasonCode,
    message: Option<String>,
}

struct Kill {
    escalate_at: Instant,
    killed_at: Option<Instant>,
}

struct Live {
    pgid: i32,
    worker: bool,
    parent_job: Option<JobId>,
    launched_at: Instant,
    limits: JobLimits,
    started: bool,
    init: Option<Value>,
    to_worker: Option<mpsc::UnboundedSender<ToWorkerMsg>>,
    outcome: Option<Outcome>,
    kill: Option<Kill>,
    exit: Option<ExitInfo>,
    got_result: bool,
    worker_error: Option<String>,
    eof_at: Option<Instant>,
    stdout: Arc<StreamCounters>,
    stderr: Arc<StreamCounters>,
    reported: (u64, u64, bool),
}

struct Guardian {
    events: mpsc::Sender<Event>,
    to_parent: mpsc::UnboundedSender<GuardianMsg>,
    worker_program: Option<PathBuf>,
    worker_args: Vec<String>,
    heartbeat: Duration,
    live: HashMap<JobId, Live>,
    tombstones: HashSet<JobId>,
    shutting_down: bool,
    parent_gone: bool,
    last_heartbeat: Instant,
    last_output_report: Instant,
}

/// Entry point of the guardian role. Returns the process exit code.
pub fn run() -> i32 {
    let (rd, wr) = match ipc::take_stdio_channel() {
        Ok(pair) => pair,
        Err(_) => return 70,
    };
    process::close_inherited_fds(&[rd.as_raw_fd(), wr.as_raw_fd()]);
    process::enable_subreaper();
    let runtime = match tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .build()
    {
        Ok(rt) => rt,
        Err(_) => return 70,
    };
    runtime.block_on(serve(rd, wr));
    0
}

/// Runs the guardian protocol over `input`/`output` until shutdown or
/// lifeline loss.
pub async fn serve<R, W>(input: R, output: W)
where
    R: std::io::Read + Send + 'static,
    W: std::io::Write + Send + 'static,
{
    let (events_tx, mut events_rx) = mpsc::channel::<Event>(4096);
    let (parent_tx, parent_rx) = mpsc::unbounded_channel::<GuardianMsg>();
    let state = SeqState::new();
    let writer =
        ipc::spawn_writer_unbounded("guardian-to-parent", output, state.clone(), parent_rx);
    spawn_parent_reader(input, state, events_tx.clone());

    let now = Instant::now();
    let mut guardian = Guardian {
        events: events_tx,
        to_parent: parent_tx,
        worker_program: None,
        worker_args: Vec::new(),
        heartbeat: Duration::from_secs(2),
        live: HashMap::new(),
        tombstones: HashSet::new(),
        shutting_down: false,
        parent_gone: false,
        last_heartbeat: now,
        last_output_report: now,
    };
    let mut ticker = tokio::time::interval(TICK);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            event = events_rx.recv() => match event {
                Some(event) => guardian.handle(event),
                None => guardian.lifeline_lost(),
            },
            _ = ticker.tick() => guardian.tick(),
        }
        if guardian.shutting_down && guardian.live.is_empty() {
            if !guardian.parent_gone {
                guardian.send(GuardianMsg::ShutdownComplete);
            }
            break;
        }
    }
    drop(guardian);
    let _ = tokio::task::spawn_blocking(move || writer.join()).await;
}

fn spawn_parent_reader<R: std::io::Read + Send + 'static>(
    mut input: R,
    state: SeqState,
    events: mpsc::Sender<Event>,
) {
    std::thread::Builder::new()
        .name("guardian-from-parent".into())
        .spawn(move || {
            loop {
                match ipc::read_frame::<ParentMsg, _>(&mut input, &state) {
                    Ok(Some(frame)) => {
                        if events.blocking_send(Event::Parent(frame.msg)).is_err() {
                            return;
                        }
                    },
                    // A corrupt control channel is treated like a lost
                    // lifeline: the parent can no longer be trusted to steer.
                    Ok(None) | Err(_) => {
                        let _ = events.blocking_send(Event::ParentGone);
                        return;
                    },
                }
            }
        })
        .expect("spawn guardian reader thread");
}

fn spawn_worker_reader<R: std::io::Read + Send + 'static>(
    job_id: JobId,
    mut input: R,
    events: mpsc::Sender<Event>,
) {
    std::thread::Builder::new()
        .name(format!("worker-{}", job_id.short()))
        .spawn(move || {
            let state = SeqState::new();
            loop {
                match ipc::read_frame::<WorkerMsg, _>(&mut input, &state) {
                    Ok(Some(frame)) => {
                        if events
                            .blocking_send(Event::Worker(job_id.clone(), frame.msg))
                            .is_err()
                        {
                            return;
                        }
                    },
                    Ok(None) => {
                        let _ = events.blocking_send(Event::WorkerEof(job_id));
                        return;
                    },
                    Err(e) => {
                        let _ = events.blocking_send(Event::WorkerBroken(job_id, e.to_string()));
                        return;
                    },
                }
            }
        })
        .expect("spawn worker reader thread");
}

impl Guardian {
    fn send(&self, msg: GuardianMsg) {
        let _ = self.to_parent.send(msg);
    }

    fn handle(&mut self, event: Event) {
        match event {
            Event::Parent(msg) => self.handle_parent(msg),
            Event::ParentGone => self.lifeline_lost(),
            Event::Worker(id, msg) => self.handle_worker(id, msg),
            Event::WorkerBroken(id, message) => {
                self.stop(
                    &id,
                    JobState::Failed,
                    ReasonCode::MalformedIpc,
                    Some(message),
                );
            },
            Event::WorkerEof(id) => {
                if let Some(job) = self.live.get_mut(&id) {
                    job.eof_at = Some(Instant::now());
                    job.to_worker = None;
                }
            },
            Event::Exited(id, exit) => {
                if let Some(job) = self.live.get_mut(&id) {
                    job.exit = Some(exit);
                }
                self.check_finished(&id);
            },
        }
    }

    fn lifeline_lost(&mut self) {
        if self.parent_gone {
            return;
        }
        self.parent_gone = true;
        self.shutting_down = true;
        self.stop_all(ReasonCode::ParentLost);
    }

    fn stop_all(&mut self, reason: ReasonCode) {
        let ids: Vec<JobId> = self.live.keys().cloned().collect();
        for id in ids {
            self.stop(&id, JobState::Cancelled, reason, None);
        }
    }

    fn handle_parent(&mut self, msg: ParentMsg) {
        match msg {
            ParentMsg::Hello {
                worker_program,
                worker_args,
                heartbeat_ms,
            } => {
                self.worker_program = Some(worker_program);
                self.worker_args = worker_args;
                self.heartbeat = Duration::from_millis(heartbeat_ms.max(100));
                self.send(GuardianMsg::Ready);
            },
            ParentMsg::Launch(request) => self.launch(request),
            ParentMsg::Cancel { job_id, reason } => {
                if self.live.contains_key(&job_id) {
                    self.stop(&job_id, JobState::Cancelled, reason, None);
                } else {
                    // A cancel may overtake its launch; remember it so the
                    // launch is refused instead of started.
                    self.tombstones.insert(job_id);
                }
            },
            ParentMsg::WorkerReply {
                job_id,
                request_id,
                body,
            } => {
                if let Some(tx) = self.live.get(&job_id).and_then(|j| j.to_worker.as_ref()) {
                    let _ = tx.send(ToWorkerMsg::Reply { request_id, body });
                }
            },
            ParentMsg::Shutdown => {
                self.shutting_down = true;
                self.stop_all(ReasonCode::Shutdown);
            },
        }
    }

    fn finished_without_launch(
        &self,
        job_id: JobId,
        state: JobState,
        reason: ReasonCode,
        message: Option<String>,
    ) {
        self.send(GuardianMsg::Finished {
            job_id,
            state,
            reason,
            message,
            exit: None,
            cleanup_complete: true,
            stdout_bytes: 0,
            stderr_bytes: 0,
            truncated: false,
        });
    }

    fn launch(&mut self, request: LaunchRequest) {
        let job_id = request.job_id.clone();
        if self.tombstones.remove(&job_id) {
            return self.finished_without_launch(
                job_id,
                JobState::Cancelled,
                ReasonCode::CancelRequested,
                None,
            );
        }
        if self.shutting_down {
            return self.finished_without_launch(
                job_id,
                JobState::Cancelled,
                ReasonCode::Shutdown,
                None,
            );
        }
        if self.live.contains_key(&job_id) {
            return;
        }
        match self.spawn(&request) {
            Ok(live) => {
                let started = live.started;
                self.live.insert(job_id.clone(), live);
                if started {
                    self.send(GuardianMsg::Started { job_id });
                }
            },
            Err(message) => self.finished_without_launch(
                job_id,
                JobState::Failed,
                ReasonCode::LaunchFailed,
                Some(message),
            ),
        }
    }

    fn spawn(&self, request: &LaunchRequest) -> Result<Live, String> {
        create_private_dir(&request.log_dir).map_err(|e| format!("log directory: {e}"))?;
        let stdout = Arc::new(StreamCounters::default());
        let stderr = Arc::new(StreamCounters::default());
        let limit = request.limits.output_limit_bytes;
        let id = &request.job_id;
        let (mut child, worker, init, to_worker) = match &request.kind {
            LaunchKind::Command { program, args } => {
                let mut child = process::spawn_group(
                    program,
                    args,
                    &request.cwd,
                    &request.env,
                    Stdio::null(),
                    Stdio::piped(),
                    Stdio::piped(),
                )
                .map_err(|e| format!("failed to start '{program}': {e}"))?;
                if let Some(out) = child.stdout.take() {
                    spawn_drain(
                        format!("out-{}", id.short()),
                        out,
                        request.log_dir.join(STDOUT_LOG),
                        limit,
                        stdout.clone(),
                    );
                }
                (child, false, None, None)
            },
            LaunchKind::Worker { init } => {
                let program = self
                    .worker_program
                    .as_ref()
                    .ok_or_else(|| "guardian has no worker program configured".to_string())?;
                let mut env = request.env.clone();
                env.insert(ENV_SUPERVISED_ROLE.into(), "worker".into());
                let mut child = process::spawn_group(
                    &program.to_string_lossy(),
                    &self.worker_args,
                    &request.cwd,
                    &env,
                    Stdio::piped(),
                    Stdio::piped(),
                    Stdio::piped(),
                )
                .map_err(|e| format!("failed to start worker: {e}"))?;
                let (tx, rx) = mpsc::unbounded_channel();
                if let Some(stdin) = child.stdin.take() {
                    ipc::spawn_writer_unbounded(
                        &format!("to-worker-{}", id.short()),
                        stdin,
                        SeqState::new(),
                        rx,
                    );
                }
                if let Some(out) = child.stdout.take() {
                    spawn_worker_reader(id.clone(), out, self.events.clone());
                }
                (child, true, Some(init.clone()), Some(tx))
            },
        };
        if let Some(err) = child.stderr.take() {
            spawn_drain(
                format!("err-{}", id.short()),
                err,
                request.log_dir.join(STDERR_LOG),
                limit,
                stderr.clone(),
            );
        }
        let pgid = child.id() as i32;
        let events = self.events.clone();
        let wait_id = id.clone();
        std::thread::Builder::new()
            .name(format!("wait-{}", id.short()))
            .spawn(move || {
                let exit = match child.wait() {
                    Ok(status) => process::exit_info(status),
                    Err(_) => ExitInfo::default(),
                };
                let _ = events.blocking_send(Event::Exited(wait_id, exit));
            })
            .map_err(|e| format!("wait thread: {e}"))?;
        Ok(Live {
            pgid,
            worker,
            parent_job: request.parent_job.clone(),
            launched_at: Instant::now(),
            limits: request.limits.clone(),
            started: !worker,
            init,
            to_worker,
            outcome: None,
            kill: None,
            exit: None,
            got_result: false,
            worker_error: None,
            eof_at: None,
            stdout,
            stderr,
            reported: (0, 0, false),
        })
    }

    fn handle_worker(&mut self, id: JobId, msg: WorkerMsg) {
        let Some(job) = self.live.get_mut(&id) else {
            return;
        };
        if job.outcome.is_some() {
            return;
        }
        match msg {
            WorkerMsg::Hello { version } if !job.started => {
                if version != PROTOCOL_VERSION {
                    let message = format!("worker speaks protocol {version}");
                    return self.stop(
                        &id,
                        JobState::Failed,
                        ReasonCode::MalformedIpc,
                        Some(message),
                    );
                }
                job.started = true;
                if let Some(tx) = &job.to_worker {
                    let _ = tx.send(ToWorkerMsg::Init {
                        job_id: id.clone(),
                        body: job.init.take().unwrap_or(Value::Null),
                    });
                }
                self.send(GuardianMsg::Started { job_id: id });
            },
            _ if !job.started => {
                let message = "worker sent a message before its handshake".to_string();
                self.stop(
                    &id,
                    JobState::Failed,
                    ReasonCode::MalformedIpc,
                    Some(message),
                );
            },
            WorkerMsg::Hello { .. } => {
                let message = "duplicate worker handshake".to_string();
                self.stop(
                    &id,
                    JobState::Failed,
                    ReasonCode::MalformedIpc,
                    Some(message),
                );
            },
            WorkerMsg::Request { request_id, body } => self.send(GuardianMsg::WorkerRequest {
                job_id: id,
                request_id,
                body,
            }),
            WorkerMsg::Event { body } => self.send(GuardianMsg::WorkerEvent { job_id: id, body }),
            WorkerMsg::Result { body } => {
                job.got_result = true;
                self.send(GuardianMsg::WorkerResult { job_id: id, body });
            },
            WorkerMsg::Error { message } => {
                job.worker_error = Some(message);
            },
        }
    }

    /// Decides the job's outcome and starts tearing its group down. The
    /// first decision wins; later stops only keep escalation going.
    fn stop(&mut self, id: &JobId, state: JobState, reason: ReasonCode, message: Option<String>) {
        let Some(job) = self.live.get_mut(id) else {
            return;
        };
        if job.outcome.is_some() {
            return;
        }
        job.outcome = Some(Outcome {
            state,
            reason,
            message,
        });
        if matches!(state, JobState::Cancelled | JobState::TimedOut) {
            let _ = self.to_parent.send(GuardianMsg::Cancelling {
                job_id: id.clone(),
                reason,
            });
        }
        if job.exit.is_none() || process::group_alive(job.pgid) {
            begin_kill(job);
        }
        self.check_finished(id);
    }

    fn tick(&mut self) {
        let now = Instant::now();
        let ids: Vec<JobId> = self.live.keys().cloned().collect();
        for id in &ids {
            let Some(job) = self.live.get_mut(id) else {
                continue;
            };
            let elapsed = now.duration_since(job.launched_at);
            let mut decision = None;
            if job.outcome.is_none() {
                if job.worker
                    && !job.started
                    && elapsed >= Duration::from_millis(job.limits.startup_timeout_ms)
                {
                    decision = Some((JobState::Failed, ReasonCode::StartupTimeout));
                } else if job
                    .limits
                    .timeout_ms
                    .is_some_and(|t| elapsed >= Duration::from_millis(t))
                {
                    decision = Some((JobState::TimedOut, ReasonCode::WallClockTimeout));
                } else if job.exit.is_none()
                    && job
                        .eof_at
                        .is_some_and(|at| now.duration_since(at) >= EOF_EXIT_GRACE)
                {
                    decision = Some((JobState::Failed, ReasonCode::ControlChannelLost));
                }
            }
            if let Some(kill) = &mut job.kill {
                if kill.killed_at.is_none() && now >= kill.escalate_at {
                    process::signal_group(job.pgid, libc::SIGKILL);
                    kill.killed_at = Some(now);
                }
            }
            if let Some((state, reason)) = decision {
                self.stop(id, state, reason, None);
            } else {
                self.check_finished(id);
            }
        }
        if now.duration_since(self.last_output_report) >= OUTPUT_REPORT_EVERY {
            self.last_output_report = now;
            self.report_output();
        }
        if now.duration_since(self.last_heartbeat) >= self.heartbeat {
            self.last_heartbeat = now;
            self.send(GuardianMsg::Heartbeat {
                live_jobs: self.live.len() as u32,
            });
        }
    }

    fn report_output(&mut self) {
        let mut updates = Vec::new();
        for (id, job) in self.live.iter_mut() {
            let current = (
                job.stdout.bytes(),
                job.stderr.bytes(),
                job.stdout.truncated() || job.stderr.truncated(),
            );
            if current != job.reported {
                job.reported = current;
                updates.push(GuardianMsg::Output {
                    job_id: id.clone(),
                    stdout_bytes: current.0,
                    stderr_bytes: current.1,
                    truncated: current.2,
                });
            }
        }
        for update in updates {
            self.send(update);
        }
    }

    fn check_finished(&mut self, id: &JobId) {
        let Some(job) = self.live.get_mut(id) else {
            return;
        };
        if job.exit.is_none() {
            return;
        }
        process::reap_group(job.pgid);
        let cleanup_complete = if !process::group_alive(job.pgid) {
            true
        } else {
            match &job.kill {
                None => {
                    // The leader is gone but left processes behind: they
                    // belong to the job and are stopped with it.
                    begin_kill(job);
                    return;
                },
                Some(Kill {
                    killed_at: Some(at),
                    ..
                }) if at.elapsed() >= GROUP_DRAIN_GRACE => false,
                Some(_) => return,
            }
        };
        let Some(job) = self.live.remove(id) else {
            return;
        };
        let outcome = final_outcome(&job);
        self.send(GuardianMsg::Finished {
            job_id: id.clone(),
            state: outcome.state,
            reason: outcome.reason,
            message: outcome.message,
            exit: job.exit,
            cleanup_complete,
            stdout_bytes: job.stdout.bytes(),
            stderr_bytes: job.stderr.bytes(),
            truncated: job.stdout.truncated() || job.stderr.truncated(),
        });
        let children: Vec<JobId> = self
            .live
            .iter()
            .filter(|(_, j)| j.parent_job.as_ref() == Some(id))
            .map(|(child, _)| child.clone())
            .collect();
        for child in children {
            self.stop(
                &child,
                JobState::Cancelled,
                ReasonCode::ParentJobEnded,
                None,
            );
        }
    }
}

fn begin_kill(job: &mut Live) {
    if job.kill.is_some() {
        return;
    }
    let now = Instant::now();
    let grace = Duration::from_millis(job.limits.cancel_grace_ms);
    if grace.is_zero() {
        process::signal_group(job.pgid, libc::SIGKILL);
        job.kill = Some(Kill {
            escalate_at: now,
            killed_at: Some(now),
        });
    } else {
        process::signal_group(job.pgid, libc::SIGTERM);
        job.kill = Some(Kill {
            escalate_at: now + grace,
            killed_at: None,
        });
    }
}

fn final_outcome(job: &Live) -> Outcome {
    if let Some(outcome) = &job.outcome {
        return Outcome {
            state: outcome.state,
            reason: outcome.reason,
            message: outcome.message.clone(),
        };
    }
    let exit = job.exit.unwrap_or_default();
    let describe = || match (exit.code, exit.signal) {
        (Some(code), _) => format!("exit status {code}"),
        (None, Some(signal)) => format!("terminated by signal {signal}"),
        (None, None) => "unknown exit status".to_string(),
    };
    let (state, reason, message) = if job.worker {
        if let Some(err) = &job.worker_error {
            (JobState::Failed, ReasonCode::WorkerError, Some(err.clone()))
        } else if job.got_result && exit.code == Some(0) {
            (JobState::Succeeded, ReasonCode::Completed, None)
        } else {
            (
                JobState::Failed,
                ReasonCode::WorkerCrashed,
                Some(describe()),
            )
        }
    } else {
        match (exit.code, exit.signal) {
            (Some(0), _) => (JobState::Succeeded, ReasonCode::Completed, None),
            (Some(_), _) => (JobState::Failed, ReasonCode::NonZeroExit, Some(describe())),
            _ => (JobState::Failed, ReasonCode::Signaled, Some(describe())),
        }
    };
    Outcome {
        state,
        reason,
        message,
    }
}
