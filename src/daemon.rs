//! A single event loop serializes admission, persistence and permission delivery.
use crate::{
    identity, ipc,
    platform::{Reading, Sampler},
    policy::{self, Decision, Input, Outcome, Reservation},
    protocol::{Phase, Reply, Request, Response},
    runtime,
    store::{Launch, State},
};
use std::{
    collections::BTreeMap,
    io,
    os::unix::net::{UnixListener, UnixStream},
    path::Path,
    sync::atomic::{AtomicBool, Ordering},
    thread,
    time::{Duration, Instant},
};

mod admission;
pub(crate) mod handoff;
pub use handoff::{HANDOFF_VERSION, resume};
mod fair;
mod settings;
/// How long an accepted peer may take to send its first request.
const PEER_PATIENCE: Duration = Duration::from_secs(2);

struct Peer {
    socket: UnixStream,
    pid: u32,
    accepted: Instant,
    frame: ipc::Incoming,
}
struct Queue {
    upgrade: Option<(UnixStream, String)>,
    incoming: Vec<Peer>,
    frames: BTreeMap<usize, ipc::Incoming>,
    strict_uncertain: bool,
    epoch: String,
    turns: fair::Turns,
    duplicates: crate::duplicates::Index,
    generation: u64,
    protection: crate::prevention::Protection,
    keys: BTreeMap<u64, crate::prevention::Key>,
    book: crate::learning::Book,
    measurements: BTreeMap<usize, crate::learning::Capture>,
    hints: BTreeMap<usize, crate::learning::Hint>,
    ignore_before: usize,
    config: crate::adaptive::Config,
    elastic: crate::elastic::Elastic,
    cpu: crate::cpu_gate::Gate,
    mild: crate::policy::MildPressure,
    overtakes: BTreeMap<u64, u32>,
    usage: crate::usage::Tracker,
    observations: BTreeMap<usize, crate::calibration::Observation>,
    state: State,
    streams: BTreeMap<usize, UnixStream>,
    reading: Reading,
    margin: u64,
    start: Instant,
    issued: BTreeMap<usize, Instant>,
    /// Queued jobs whose client has not answered an offer in time.
    unanswered: std::collections::BTreeSet<u64>,
    finishing: BTreeMap<usize, (Instant, Request)>,
}

fn respond(socket: &mut impl std::io::Write, host: &str, result: Reply) -> bool {
    ipc::send(
        socket,
        &Response {
            host: host.to_owned(),
            result,
        },
    )
    .is_ok()
}

// Save sampled telemetry even on disconnect. An uncertain launch may
// reconcile later. A peak never supplies evidence that the launch stopped.
fn flush_peak(
    state: &mut State,
    usage: &mut crate::usage::Tracker,
    ticket: u64,
    captured: Option<u64>,
) {
    let tree = usage
        .take_peak(ticket)
        .filter(|_| state.launches.get(&ticket).is_some_and(|l| !l.external));
    if let Some(peak) = captured.max(tree) {
        state.record_peak(ticket, peak);
    }
}

impl Queue {
    fn read_only(&self, host: &str, query: crate::integration::Query) -> Reply {
        use crate::integration::Query;
        use serde_json::json;
        if host != self.state.host {
            return Reply::Error("host mismatch".into());
        }
        let jobs = &self.state.jobs;
        let summary = |j: &crate::protocol::Job| {
            json!({
                "ticket":j.ticket,"phase":j.phase,"bytes":j.bytes,
                "source":self.state.attributions.get(&j.ticket).map(|a|a.source),
            })
        };
        Reply::Read(match query {
            Query::Grouped { .. } => {
                return Reply::Error("Grouped reads require the local client".into());
            }
            Query::Status => {
                let active: Vec<_> = jobs
                    .iter()
                    .filter(|j| {
                        matches!(j.phase, Phase::Running | Phase::Queued | Phase::Uncertain)
                    })
                    .map(summary)
                    .collect();
                json!({"host":host,"draining":self.state.draining,"jobs":active,"total":jobs.len(),"prevention":self.protection.status(self.now())})
            }
            Query::Why { ticket } => {
                let Some(j) = jobs.iter().find(|j| j.ticket == ticket) else {
                    return Reply::Error("unknown ticket".into());
                };
                let decision = (j.phase == Phase::Queued)
                    .then(|| self.explain(self.decision(j.bytes, j.ticket), j.ticket));
                let launch = self.state.launches.get(&ticket);
                json!({"host":host,"job":summary(j),"decision":decision,
                    "external":launch.map(|l|l.external),"oom":launch.and_then(|l|l.oom),
                    "main_exit":launch.and_then(|l|l.main_exit),"scoped":launch.map(|l|l.scoped)})
            }
            Query::Plan { profile } => {
                use crate::calibration::{Mode, Profile};
                let Ok(key) = <Profile as clap::ValueEnum>::from_str(&profile, false) else {
                    return Reply::Error("unknown profile".into());
                };
                let cold = self.state.history.estimate(key, Mode::Cold);
                let incremental = self.state.history.estimate(key, Mode::Incremental);
                json!({"host":host,"profile":profile,"decision":self.decision(cold.fixed_bytes,u64::MAX),
                    "adaptive":false,"cold":cold,"incremental":incremental})
            }
            Query::Events { after, limit } => {
                if !(1..=100).contains(&limit)
                    || after > self.state.events.last().map_or(0, |e| e.seq)
                {
                    return Reply::Error("invalid cursor".into());
                }
                if after != 0
                    && self
                        .state
                        .events
                        .first()
                        .is_some_and(|e| after.saturating_add(1) < e.seq)
                {
                    return Reply::Error(
                        crate::protocol::DaemonError::ExpiredCursor.message().into(),
                    );
                }
                let events: Vec<_> = self
                    .state
                    .events
                    .iter()
                    .filter(|e| e.seq > after)
                    .take(limit.into())
                    .collect();
                let next = events.last().map_or(after, |e| e.seq);
                json!({"host":host,"events":events,"next":next})
            }
        })
    }
    fn annotated(&self, original: &crate::protocol::Job) -> crate::protocol::Job {
        let mut job = original.clone();
        job.duplicate_of = self
            .duplicates
            .earlier(job.ticket, self.now(), &self.state.jobs);
        job
    }
    fn explain(&self, mut d: Decision, ticket: u64) -> Decision {
        let forecast = self.state.forecast(&d, ticket);
        if let Some(e) = &mut d.evidence {
            e.forecast = forecast;
        }
        d
    }
    fn view(&self, i: usize) -> Reply {
        let job = self.annotated(&self.state.jobs[i]);
        let decision = (job.phase == Phase::Queued)
            .then(|| self.explain(self.decision(job.bytes, job.ticket), job.ticket));
        Reply::Job { job, decision }
    }

    fn handle(&mut self, mut socket: UnixStream, peer: u32, request: Request) -> io::Result<()> {
        let capacity = self
            .reading
            .sample
            .filter(|_| self.config.adaptive && !self.reading.degraded)
            .map(|s| s.total);
        self.book
            .capacity(capacity, self.margin, self.config.max_active);
        let jobs = &self.state.jobs;
        let reply = match request {
            Request::Handoff {host, target} => {
                if host != self.state.host || self.upgrade.is_some() || target.is_empty() {
                    Reply::Error("invalid handoff or handoff already pending".into())
                } else {
                    self.upgrade = Some((socket,target));
                    return Ok(());
                }
            }
            Request::Settings(command) => match self.settings(command) {
                Ok(s) => Reply::Read(serde_json::to_value(s)?),
                Err(e) => Reply::Error(e.to_string()),
            },
            Request::Prevention(command) => {
                let changed = matches!(command, crate::prevention::Command::Set { yes: true, .. });
                match self.protection.control(command, self.now()) {
                    Ok(v) => {
                        if changed { self.generation += 1; self.record_epoch(); }
                        Reply::Read(v)
                    }
                    Err(e) => Reply::Error(e.to_string()),
                }
            }
            Request::Learning(command) => {
                use crate::learning::{Command, Setting};
                let clear = matches!(command, Command::Clear { yes: true });
                let changed = clear || matches!(command, Command::Set { yes: true, .. });
                let invalidate = clear || !self.book.enabled()
                    || matches!(command, Command::Set { mode: Setting::Off, yes: true });
                match self.book.control(command) {
                    Err(e) => Reply::Error(e.to_string()),
                    Ok(v) => {
                        if changed { self.generation += 1; self.record_epoch(); }
                        if invalidate {
                            self.measurements.clear();
                            self.ignore_before = self.state.jobs.len();
                            self.observations.clear();
                        }
                        if clear {
                            self.state.history = Default::default();
                            self.state.save()?;
                        }
                        Reply::Read(v)
                    }
                }
            }
            Request::Estimate { profile, mode } => {
                let estimate = self.state.history.estimate(profile, mode);
                Reply::Read(
                    serde_json::json!({"profile":profile,"mode":mode,"estimate":estimate,
                    "adaptive":false,"fixed":self.decision(estimate.fixed_bytes,u64::MAX),
                    "dry_run":self.decision(estimate.predicted_bytes,u64::MAX)}),
                )
            }
            Request::Read { host, query } => self.read_only(&host, query),
            Request::Submit {
                key,hint,warn_duplicates,
                id,
                bytes,
                attribution,
            } => {
                if attribution.as_ref().is_some_and(|a| !a.valid())
                    || bytes == 0
                    || id.is_empty()
                    || id.len() > 64
                    || !id
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
                {
                    Reply::Error("invalid reservation".into())
                } else if let Some(i) = jobs.iter().position(|j| j.id == id) {
                    // The size of a Docker machine changes between retries.
                    let measured = hint.is_some_and(|h| {
                        h.work == crate::learning::Work::Docker && !h.explicit
                    });
                    if !measured && self.state.requested(&jobs[i])? != bytes {
                        Reply::Error("request conflict".into())
                    } else {
                        self.view(i)
                    }
                } else if self.state.nested.contains_key(&id) || self.state.retired(&id)? {
                    Reply::Error("request ID already consumed or flagged by retired ID filter".into())
                } else if jobs.len()>=4352 || self.state.nested.len()>=4352 {
                    Reply::Error("retention limit reached, let active jobs finish".into())
                } else {
                    let raw = bytes;
                    let bytes = self.book.bytes(raw, hint);
                    if let Some((i,parent,membership)) = jobs.iter().enumerate()
                        .filter(|(_, job)| matches!(job.phase, Phase::Running | Phase::Uncertain))
                        .find_map(|(i, parent)| {
                            let launch = self.state.launches.get(&parent.ticket)?;
                            nested_membership(launch,peer).map(|verified|(i,parent,verified))
                        })
                    {
                        // A size given by hand has to fit in the real reservation.
                        // Otherwise sibling worktrees must not turn away work that
                        // fits by the evidence of this project alone.
                        let automatic = hint.filter(|h| !h.explicit);
                        let room = match self.hints.get(&i).filter(|_| automatic.is_some()) {
                            Some(&h) => parent.bytes.max(self.book.unlearned_bytes(self.state.requested(parent)?, h)),
                            None => parent.bytes,
                        };
                        let bytes = automatic.map_or(bytes, |h| {
                            bytes.min(self.book.bytes(raw, Some(crate::learning::Hint { family: None, ..h })))
                        });
                        if parent.phase != Phase::Running || matches!(membership, Nested::Unverified) {
                            Reply::Error("incompatible or unverifiable nested reservation".into())
                        } else if bytes > room {
                            Reply::Error(format!("nested reservation needs {} MiB but parent ticket {} reserves {} MiB. Reserve enough for the entire tree on the outer run or build separately before starting it.", bytes.div_ceil(1 << 20), parent.ticket, parent.bytes.div_ceil(1 << 20)))
                        } else {
                            let parent=parent.clone();
                            if let Nested::NewGroup(group) = membership {
                                let launch = self.state.launches.get_mut(&parent.ticket).expect("matched launch");
                                launch.child_groups.push(group);
                                self.state.save()?;
                            }
                            self.state.consume_nested(id,parent.ticket)?;
                            Reply::Reuse {
                                parent,
                            }
                        }
                    } else if self.state.draining || self.streams.len() >= 160 {
                        Reply::Error("admission paused or queue full".into())
                    } else {
                        if let Some(a) = attribution {
                            self.state.attributions.insert(self.state.next_ticket(), a);
                        }
                        let i = self.state.enqueue_request(id, bytes,hint.filter(|_|self.book.enabled()),raw)?;
                        let ticket=self.state.jobs[i].ticket;
                        self.turns.arrived.insert(ticket,self.now());
                        if warn_duplicates {
                            self.duplicates.insert(ticket,self.now(),&self.epoch,key,hint,
                                self.state.attributions.get(&ticket).and_then(|a|a.origin.as_deref()));
                        }
                        if let Some(k)=key{self.keys.insert(ticket,k);}
                        if let Some(hint)=hint {self.hints.insert(i,hint);}
                        if respond(
                            &mut socket,
                            &self.state.host,
                            Reply::Queued(self.annotated(&self.state.jobs[i])),
                        ) {
                            self.streams.insert(i, socket);
                        } else {
                            self.state.cancel(i,"disconnected")?;
                        }
                        return Ok(());
                    }
                }
            }
            Request::Status => {
                let mut visible: Vec<_> = jobs
                    .iter()
                    .filter(|j| {
                        matches!(j.phase, Phase::Queued | Phase::Running | Phase::Uncertain)
                    })
                    .map(|j|self.annotated(j))
                    .collect();
                visible.extend(
                    jobs.iter()
                        .rev()
                        .filter(|j| {
                            !matches!(j.phase, Phase::Queued | Phase::Running | Phase::Uncertain)
                        })
                        .take(32)
                        .cloned(),
                );
                Reply::Status {
                    draining: self.state.draining,
                    total: jobs.len(),
                    jobs: visible,
                }
            }
            Request::Recover {
                id,
                ticket,
                verified_stopped,
            } => {
                if verified_stopped
                    && let Some(i) = jobs.iter().position(|job| {
                        job.id == id && job.ticket == ticket && job.phase == Phase::Uncertain
                    })
                    && self.state.launches.get(&ticket).is_none_or(|launch| {
                        launch.stopped()
                    })
                {
                    self.state.recovered.push(ticket);
                    self.state.cancel(i,"recovered")?;
                    Reply::Ok
                } else {
                    Reply::Error("recovery requires matching uncertain ticket, verified stop and absent group".into())
                }
            }
            Request::GroupMetrics{after} => {
                let metrics: Vec<_> = jobs.iter().filter(|j|j.ticket>after && matches!(j.phase,Phase::Running|Phase::Uncertain|Phase::Queued)).take(128).map(|j|{
                    let usage=self.usage.tree(j.ticket);
                    let decision=(j.phase==Phase::Queued).then(||self.decision(j.bytes,j.ticket));
                    crate::views::Metric{
                        io:(j.phase==Phase::Running).then(||self.usage.io(j.ticket)),
                        duplicate_of:self.duplicates.earlier(j.ticket,self.now(),jobs),
                        ticket:j.ticket,phase:j.phase.clone(),rss_bytes:usage.and_then(|(_,v)|v),
                        age_ms:usage.map(|(at,_)|at.elapsed().as_millis() as u64),
                        reason:decision.map(|d|crate::views::reason(&d)).unwrap_or_default()
                    }
                }).collect();
                Reply::Read(serde_json::json!(metrics))
            }
            Request::ProcessRoots => {
                let roots = jobs
                    .iter()
                    .filter(|j| matches!(j.phase, Phase::Running | Phase::Uncertain))
                    .map(|j| self.state.launches.get(&j.ticket).map(|l| l.leader.clone()))
                    .collect::<Option<Vec<_>>>();
                match roots {
                    Some(ids) if ids.len() <= 128 => Reply::ProcessRoots(ids),
                    _ => Reply::Error("incomplete launch identities".into()),
                }
            }
            Request::Hello { .. } => crate::protocol::Hello::current().reply(),
            Request::Doctor => Reply::Doctor {
                degraded: self.reading.degraded || jobs.iter().any(|j| j.phase == Phase::Uncertain),
                diagnostics: self
                    .reading
                    .diagnostics
                    .iter()
                    .cloned()
                    .chain(self.book.diagnostics())
                    .chain([format!("prevention={}",self.protection.status(self.now()))])
                    .chain([
                        format!("daemon_version={}", crate::brand::VERSION),
                        "process_roots=v1".into(),
                        format!(
                            "active={}",
                            jobs.iter().filter(|j| j.phase == Phase::Running).count()
                        ),
                        format!("admission={} max_active={} cpu_gate={} cpu_high={} cpu_low={} backfill_mib={} max_bypasses={}",if self.config.adaptive {"adaptive"}else{"serial"},self.config.max_active,if !self.config.adaptive{"off"}else if self.cpu.open(){"open"}else{"closed"},self.config.cpu_high,self.config.cpu_low,self.config.backfill_mib,self.config.max_bypasses),
                        format!("protected={} MiB", self.margin >> 20),
                    ])
                    .chain(
                        jobs.iter()
                            .find(|job| job.phase == Phase::Queued)
                            .map(|job| {
                                let head = self.decision(job.bytes, job.ticket);
                                let blocked = head.reasons.iter().any(|r| {
                                    matches!(
                                        r,
                                        policy::Reason::InsufficientMemory
                                            | policy::Reason::StaleSample
                                            | policy::Reason::MissingSample
                                            | policy::Reason::Impossible
                                    )
                                });
                                format!("head_memory_blocked={blocked}")
                            }),
                    )
                    .chain(
                        jobs.iter()
                            .filter(|j| j.phase == Phase::Running)
                            .take(32)
                            .map(|j| self.usage.diagnostic(j.ticket)),
                    )
                    .chain(self.reading.sample.into_iter().flat_map(|sample| {
                        let age = (self.start.elapsed().as_millis() as u64)
                            .saturating_sub(sample.measured_ms);
                        [
                            format!("sample_age={age} ms"),
                            format!("sample_ms={}", sample.measured_ms),
                            format!("total_bytes={}", sample.total),
                            format!(
                                "pressure={}",
                                if sample.pressure_closed {
                                    "closed"
                                } else {
                                    "open"
                                }
                            ),
                            sample
                                .ancestor_free
                                .map_or("ancestor_limit=none".into(), |bytes| {
                                    format!("ancestor_free={} MiB", bytes >> 20)
                                }),
                        ]
                    }))
                    .chain(std::iter::once(if cfg!(target_os = "macos") {
                        "limits_advisory".into()
                    } else {
                        "systemd_scope_opt_in".into()
                    }))
                    .chain(
                        self.state
                            .jobs
                            .iter()
                            .filter(|j| j.phase == Phase::Uncertain)
                            .map(|j| {
                                match self.state.launches.get(&j.ticket) {
                                    Some(l) if l.external => "uncertain_external",
                                    Some(l) if l.scoped => "uncertain_scope",
                                    _ => "uncertain_reservation",
                                }
                                .to_owned()
                            }),
                    )
                    .collect(),
                available: self.reading.sample.map(|s| s.available),
            },
            Request::Plan { bytes,hint,key } => Reply::Plan(self.explain(self.preview(self.book.bytes(bytes,hint),key),u64::MAX)),
            Request::Why { id } => named(jobs, &id)
                .map_or_else(|| Reply::Error("unknown request".into()), |i| self.view(i)),
            Request::Cancel { id } => {
                if let Some(i) = named(jobs, &id).filter(|i| jobs[*i].phase == Phase::Queued) {
                    self.state.cancel(i,"requested")?;
                    if let Some(mut waiter) = self.streams.remove(&i) {
                        respond(&mut waiter, &self.state.host, self.view(i));
                    }
                    Reply::Ok
                } else {
                    Reply::Error("not queued".into())
                }
            }
            Request::Maintenance {
                host,
                expected,
                draining,
            } => {
                if host != self.state.host
                    || expected != self.state.draining
                    || jobs.iter().any(|j| {
                        matches!(j.phase, Phase::Running | Phase::Queued | Phase::Uncertain)
                    })
                {
                    Reply::Error("maintenance preconditions changed".into())
                } else {
                    self.state.draining = draining;
                    self.state.save()?;
                    Reply::Ok
                }
            }
            Request::Drain | Request::Resume => {
                if let Ok(_guard) = self.state.admission_guard() {
                    self.state.draining = matches!(request, Request::Drain);
                    self.state.save()?;
                    Reply::Ok
                } else {
                    Reply::Error("maintenance in progress".into())
                }
            }
            _ => Reply::Error(
                crate::protocol::DaemonError::ReservationRequired
                    .message()
                    .into(),
            ),
        };
        respond(&mut socket, &self.state.host, reply);
        Ok(())
    }

    /// Read the answer to an offer. Partial frames survive until a later call.
    fn answer(&mut self, i: usize, socket: &mut UnixStream, deadline: Instant) -> Answer {
        let job = &self.state.jobs[i];
        let frame = self.frames.entry(i).or_default();
        let answer = loop {
            let read = socket.set_nonblocking(true).and_then(|()| {
                let read = frame.poll::<Request>(socket);
                socket.set_nonblocking(false).and(read)
            });
            match read {
                Ok(None) => match ipc::readable(socket, deadline) {
                    Ok(true) => continue,
                    Ok(false) => return Answer::Pending,
                    Err(_) => break Answer::Lost,
                },
                Ok(Some(Request::Confirm { id, ticket }))
                    if id == job.id && ticket == job.ticket =>
                {
                    break Answer::Confirmed;
                }
                _ => break Answer::Lost,
            }
        };
        self.frames.remove(&i);
        if matches!(answer, Answer::Confirmed) && !ipc::connected(socket).unwrap_or(false) {
            return Answer::Lost;
        }
        answer
    }

    /// Keep a confirmed job in its place when it cannot start right now.
    fn requeue(&mut self, i: usize, mut socket: UnixStream) -> io::Result<()> {
        let job = self.annotated(&self.state.jobs[i]);
        if respond(&mut socket, &self.state.host, Reply::Queued(job)) {
            self.streams.insert(i, socket);
            Ok(())
        } else {
            self.state.cancel(i, "disconnected")
        }
    }

    fn reconcile(&mut self) -> io::Result<()> {
        let now = self.now();
        let healthy = self.reading.sample.is_some_and(|s| {
            now.checked_sub(s.measured_ms)
                .is_some_and(|age| age <= 1500)
                && !s.pressure_closed
        });
        self.state.reconcile(crate::store::unix_ms(), healthy)
    }

    fn advance(&mut self) -> io::Result<()> {
        if self.state.needs_trim() {
            let tickets: Vec<_> = self.state.jobs.iter().map(|j| j.ticket).collect();
            self.state.trim()?;
            let jobs = &self.state.jobs;
            let index = |i: usize| jobs.binary_search_by_key(&tickets[i], |j| j.ticket).ok();
            fn remap<T>(map: &mut BTreeMap<usize, T>, index: impl Fn(usize) -> Option<usize>) {
                *map = std::mem::take(map)
                    .into_iter()
                    .filter_map(|(i, v)| Some((index(i)?, v)))
                    .collect();
            }
            remap(&mut self.streams, index);
            remap(&mut self.measurements, index);
            remap(&mut self.hints, index);
            remap(&mut self.observations, index);
            remap(&mut self.issued, index);
            remap(&mut self.finishing, index);
            remap(&mut self.frames, index);
            self.ignore_before = tickets
                .get(self.ignore_before)
                .map_or(jobs.len(), |t| jobs.partition_point(|j| j.ticket < *t));
            self.overtakes
                .retain(|t, _| jobs.binary_search_by_key(t, |j| j.ticket).is_ok());
        }
        self.turns.arrived.retain(|t, _| {
            self.state
                .jobs
                .binary_search_by_key(t, |j| j.ticket)
                .is_ok_and(|i| self.state.jobs[i].phase == Phase::Queued)
        });
        self.duplicates.prune(self.now(), &self.state.jobs);
        self.keys.retain(|t, _| {
            self.streams
                .keys()
                .any(|i| self.state.jobs[*i].ticket == *t)
        });
        self.hints.retain(|i, _| self.streams.contains_key(i));
        self.unanswered.retain(|t| {
            self.streams
                .keys()
                .any(|i| self.state.jobs[*i].ticket == *t)
        });
        self.measurements
            .retain(|i, _| self.streams.contains_key(i));
        let now = self.now();
        let busy = self
            .state
            .jobs
            .iter()
            .any(|j| matches!(j.phase, Phase::Running | Phase::Uncertain));
        self.turns.idle(now, busy);
        let mut head = None;
        for i in self.streams.keys().copied().collect::<Vec<_>>() {
            let stream = &self.streams[&i];
            let job = &self.state.jobs[i];
            if job.phase == Phase::Running {
                if !self.state.launches.contains_key(&job.ticket)
                    && self
                        .issued
                        .get(&i)
                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
                {
                    self.state.cancel(i, "bind_expired")?;
                    self.streams.remove(&i);
                    self.frames.remove(&i);
                    self.issued.remove(&i);
                    continue;
                }
                let socket = stream;
                let pending = self.finishing.remove(&i);
                let since = pending.as_ref().map_or_else(Instant::now, |(t, _)| *t);
                let finish = if let Some((_, request)) = pending {
                    Some(request)
                } else {
                    let read = socket.set_nonblocking(true).and_then(|()| {
                        let read = self.frames.entry(i).or_default().poll::<Request>(socket);
                        socket.set_nonblocking(false).and(read)
                    });
                    match read {
                        Ok(None) => continue,
                        result => {
                            self.frames.remove(&i);
                            result.ok().flatten()
                        }
                    }
                };
                if let Some(Request::Bind {
                    id,
                    ticket,
                    pid,
                    external,
                    scoped,
                    scope_unit,
                }) = finish.as_ref()
                {
                    let peer = ipc::authenticate(socket).ok();
                    let leader =
                        peer.and_then(|peer| identity::gated_child(peer, *pid).ok().flatten());
                    if *id == job.id
                        && *ticket == job.ticket
                        && !self.state.launches.contains_key(ticket)
                        && self
                            .issued
                            .get(&i)
                            .is_some_and(|t| t.elapsed() < Duration::from_secs(10))
                        && let Some(leader) = leader
                    {
                        let host_pid = leader.pid;
                        if self.book.enabled()
                            && i >= self.ignore_before
                            && !*external
                            && let Some(h) = self.hints.get(&i)
                            && !h.unclassified
                        {
                            let mut capture = crate::learning::Capture::new(h.work);
                            capture.project = h.project;
                            capture.family = h.family;
                            self.measurements.insert(i, capture);
                        }
                        self.state.launches.insert(
                            *ticket,
                            Launch {
                                leader,
                                child_groups: Vec::new(),
                                external: *external,
                                scoped: *scoped,
                                scope_path: scope_unit.as_deref().filter(|_| *scoped).and_then(
                                    |unit| crate::scope::verified_path(host_pid, unit, job.bytes),
                                ),
                                identity_verified: false,
                                quarantine_until_ms: None,
                                main_exit: None,
                                oom: None,
                            },
                        );
                        self.state.save()?;
                        respond(&mut &*socket, &self.state.host, Reply::Ok);
                        continue;
                    }
                }
                if let Some(Request::MainExit {
                    observation,
                    id,
                    ticket,
                    code,
                    oom,
                }) = finish.as_ref()
                    && *id == job.id
                    && *ticket == job.ticket
                    && let Some(launch) = self.state.launches.get_mut(ticket)
                    && launch.main_exit.is_none()
                {
                    launch.main_exit = Some(*code);
                    launch.oom = *oom;
                    if self.book.enabled()
                        && i >= self.ignore_before
                        && *code == 0
                        && !launch.external
                        && *oom != Some(true)
                        && let Some(sample) = observation
                        && sample.profile != crate::calibration::Profile::Docker
                    {
                        self.observations.insert(i, *sample);
                    }
                    self.state.save()?;
                    respond(&mut &*socket, &self.state.host, Reply::Ok);
                    continue;
                }
                if let Some(Request::Finish { id, ticket, code }) = finish
                    && id == job.id
                    && ticket == job.ticket
                    && self
                        .state
                        .launches
                        .get(&ticket)
                        .is_none_or(|launch| launch.main_exit == Some(code))
                {
                    // Finish follows the original process group. A detached
                    // web server may still be exiting. Keep the reservation,
                    // recheck on subsequent ticks and never replay the work.
                    if self
                        .state
                        .launches
                        .get(&ticket)
                        .is_some_and(|l| !l.stopped())
                    {
                        if since.elapsed() < Duration::from_secs(3)
                            && ipc::connected(socket).unwrap_or(false)
                        {
                            self.finishing
                                .insert(i, (since, Request::Finish { id, ticket, code }));
                            continue;
                        }
                        flush_peak(&mut self.state, &mut self.usage, ticket, None);
                        self.state.transition(i, Phase::Uncertain)?;
                        respond(
                            &mut &*socket,
                            &self.state.host,
                            Reply::Error(
                                "process group still alive or unverified, reservation retained"
                                    .into(),
                            ),
                        );
                        self.streams.remove(&i);
                        self.frames.remove(&i);
                        self.issued.remove(&i);
                        self.observations.remove(&i);
                        continue;
                    }
                    let phase = if self.state.launches.get(&ticket).is_some_and(|l| l.external)
                        && code != 0
                    {
                        Phase::Uncertain
                    } else {
                        Phase::Finished(code)
                    };
                    let observed_peak = self.observations.remove(&i).map(|sample| {
                        self.state.history.observe(
                            sample.profile,
                            sample.mode,
                            sample.peak_bytes,
                            sample.duration_ms,
                        );
                        sample.peak_bytes
                    });
                    if let Some(key) = self.keys.get(&ticket)
                        && let Some(l) = self.state.launches.get(&ticket)
                        && !l.external
                    {
                        self.protection.finish(
                            self.now(),
                            *key,
                            code,
                            l.scoped && l.oom == Some(true),
                        );
                    }
                    let captured_peak = self.measurements.remove(&i).and_then(|mut capture| {
                        let peak = capture.peak_bytes();
                        let launch = self.state.launches.get(&ticket);
                        let oom = launch.is_some_and(|l| l.oom == Some(true));
                        let ok = code == 0 && launch.is_some() && !oom;
                        // Exit codes from 128 report a signal, such as an abort
                        // or a kill for lack of memory.
                        capture.exited = !oom && (1..128).contains(&code);
                        self.book.record(capture, ok);
                        peak
                    });
                    flush_peak(
                        &mut self.state,
                        &mut self.usage,
                        ticket,
                        captured_peak.or(observed_peak),
                    );
                    self.state.transition(i, phase)?;
                    respond(&mut &*socket, &self.state.host, Reply::Ok);
                } else if !self.state.launches.contains_key(&job.ticket) {
                    self.state.cancel(i, "never_started")?;
                } else {
                    let ticket = job.ticket;
                    flush_peak(&mut self.state, &mut self.usage, ticket, None);
                    self.state.transition(i, Phase::Uncertain)?;
                }
                self.streams.remove(&i);
                self.frames.remove(&i);
                self.issued.remove(&i);
                self.observations.remove(&i);
            } else if !ipc::connected(stream).unwrap_or(false) {
                self.unanswered.remove(&job.ticket);
                self.state.cancel(i, "disconnected")?;
                self.streams.remove(&i);
                self.frames.remove(&i);
            } else if self.unanswered.contains(&job.ticket) {
                // The offer lapsed while the client was stalled, often by swap.
                // Its late answer returns the job to its place in the queue.
                let ticket = job.ticket;
                let mut socket = self.streams.remove(&i).expect("live waiter");
                match self.answer(i, &mut socket, Instant::now()) {
                    Answer::Pending => {
                        self.streams.insert(i, socket);
                    }
                    Answer::Confirmed => {
                        self.unanswered.remove(&ticket);
                        self.requeue(i, socket)?;
                    }
                    Answer::Lost => {
                        self.unanswered.remove(&ticket);
                        self.state.cancel(i, "offer_failed")?;
                    }
                }
            } else if head.is_none() {
                head = Some(i);
            }
        }
        let Some(_) = head else {
            self.overtakes.clear();
            return Ok(());
        };
        let mut blockers = Vec::new();
        for &idx in self.streams.keys() {
            let j = &self.state.jobs[idx];
            if self.unanswered.contains(&j.ticket) {
                blockers.push((j.ticket, "queue"));
            } else if j.phase == Phase::Queued && !self.eligible(j) {
                blockers.push((j.ticket, "cooldown"));
            }
        }
        let Some(first) = self.state.jobs.iter().position(|j| self.eligible(j)) else {
            self.state.blocked(blockers);
            return Ok(());
        };
        let i = if let Some(f) = self.config.fairness {
            self.turn(f).map_or(first, |(i, _)| i)
        } else {
            self.backfill(None).unwrap_or(first)
        };
        let job = self.state.jobs[i].clone();
        let decision = self.decision(job.bytes, job.ticket);
        if decision.outcome == Outcome::Wait {
            use crate::policy::Reason;
            let evidence = decision.evidence.as_ref();
            let code = match evidence.and_then(|e| e.prevention.as_deref()) {
                Some(v) if v.contains("external") => "external",
                Some("repeated_failure" | "scope_oom") => "cooldown",
                _ if evidence.is_some_and(|e| e.cpu_blocked) => "cpu",
                _ => match decision.reasons.first() {
                    Some(Reason::Pressure) => "pressure",
                    Some(Reason::AtCapacity) => "capacity",
                    Some(Reason::InsufficientMemory) => "memory",
                    Some(Reason::Draining) => "draining",
                    Some(Reason::BehindHead) => "queue",
                    Some(Reason::MissingSample | Reason::StaleSample) => "sample",
                    _ => "unknown",
                },
            };
            blockers.push((job.ticket, code));
            for &idx in self.streams.keys() {
                let j = &self.state.jobs[idx];
                if j.ticket != job.ticket && self.eligible(j) {
                    blockers.push((j.ticket, "queue"));
                }
            }
            self.state.blocked(blockers);
            return Ok(());
        }
        self.state.blocked(blockers);
        let mut socket = self.streams.remove(&i).expect("live head");
        if decision.outcome == Outcome::Reject {
            self.state.transition(i, Phase::Rejected)?;
            respond(
                &mut socket,
                &self.state.host,
                Reply::Job {
                    job: self.state.jobs[i].clone(),
                    decision: Some(decision),
                },
            );
            return Ok(());
        }
        if !respond(&mut socket, &self.state.host, Reply::Offer(job.clone())) {
            self.state.cancel(i, "offer_failed")?;
            self.mild.reset();
            return Ok(());
        }
        match self.answer(i, &mut socket, Instant::now() + Duration::from_millis(500)) {
            Answer::Confirmed => (),
            Answer::Pending => {
                self.unanswered.insert(job.ticket);
                self.streams.insert(i, socket);
                self.mild.reset();
                return Ok(());
            }
            Answer::Lost => {
                self.state.cancel(i, "offer_failed")?;
                self.mild.reset();
                return Ok(());
            }
        }
        // The synchronous offer fixes ordering. Recheck all resource gates
        // without withdrawing the offer if only an age boundary elapsed.
        let recheck = if self.config.fairness.is_some() {
            self.raw(job.bytes, job.ticket, job.ticket, false)
        } else {
            self.decision(job.bytes, job.ticket)
        };
        if recheck.outcome != Outcome::Grant {
            self.mild.reset();
            return self.requeue(i, socket);
        }
        self.state.transition(i, Phase::Running)?;
        self.mild.reset();
        self.record_grant(i);
        self.issued.insert(i, Instant::now());
        if respond(
            &mut socket,
            &self.state.host,
            Reply::Permit(self.state.jobs[i].clone()),
        ) {
            self.streams.insert(i, socket);
        } else {
            self.state.cancel(i, "never_started")?;
            self.frames.remove(&i);
            self.issued.remove(&i);
        }
        Ok(())
    }

    fn accept(&mut self, listener: &UnixListener) -> io::Result<()> {
        for _ in 0..16 {
            if self.incoming.len() >= 64 {
                break;
            }
            let (socket, _) = match listener.accept() {
                Ok(pair) => pair,
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                // The peer can leave between the handshake and accept.
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::Interrupted | io::ErrorKind::ConnectionAborted
                    ) =>
                {
                    continue;
                }
                // Running jobs matter more than new peers. Retry next tick.
                Err(e)
                    if matches!(
                        e.raw_os_error(),
                        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
                    ) =>
                {
                    break;
                }
                Err(e) => return Err(e),
            };
            let Ok(pid) = ipc::authenticate(&socket) else {
                continue;
            };
            if socket.set_nonblocking(true).is_err() {
                continue;
            }
            self.incoming.push(Peer {
                socket,
                pid,
                accepted: Instant::now(),
                frame: Default::default(),
            });
        }
        let turn = Instant::now();
        for mut peer in std::mem::take(&mut self.incoming) {
            if turn.elapsed() >= Duration::from_millis(50) {
                self.incoming.push(peer);
                continue;
            }
            match peer.frame.poll::<Request>(&peer.socket) {
                // Only a peer that has not finished its request can expire. A slow
                // turn, such as a busy disk, must not drop a complete one.
                Ok(None) if peer.accepted.elapsed() >= PEER_PATIENCE => continue,
                Ok(None) => self.incoming.push(peer),
                Ok(Some(request)) => {
                    // macOS reports EINVAL here once the peer has closed.
                    // Only storage errors from handle may stop the service.
                    if peer.socket.set_nonblocking(false).is_err()
                        || peer
                            .socket
                            .set_write_timeout(Some(Duration::from_millis(250)))
                            .is_err()
                    {
                        continue;
                    }
                    self.handle(peer.socket, peer.pid, request)?;
                }
                Err(_) => continue,
            }
        }
        Ok(())
    }
}

/// Find a job by request ID, or by ticket when no request has that ID.
fn named(jobs: &[crate::protocol::Job], name: &str) -> Option<usize> {
    jobs.iter().position(|j| j.id == name).or_else(|| {
        let ticket: u64 = name.parse().ok()?;
        jobs.iter().position(|j| j.ticket == ticket)
    })
}

enum Answer {
    Confirmed,
    Pending,
    Lost,
}

enum Nested {
    Unverified,
    KnownGroup,
    NewGroup(identity::Identity),
}

// None means independent work. A group match without a live chain is
// insufficient for reuse, including when a group leader has exited.
fn nested_membership(launch: &Launch, peer: u32) -> Option<Nested> {
    use Nested::*;
    let leader = &launch.leader;
    let Ok(Some(p)) = identity::inspect(peer) else {
        return Some(Unverified);
    };
    if p.group == leader.group {
        return Some(match identity::member(leader, peer) {
            Ok(true) => KnownGroup,
            _ => Unverified,
        });
    }
    // Playwright may start its web server in a fresh session. Never grant
    // on a group number alone, or put a child behind its waiting parent.
    let known = launch.child_groups.iter().find(|g| g.group == p.group);
    match identity::ancestry(leader, peer) {
        Ok(identity::Descendant::No) if known.is_none() => return None,
        Ok(identity::Descendant::Yes) => (),
        _ => return Some(Unverified),
    }
    let Ok(Some(group)) = identity::inspect(p.group) else {
        return Some(Unverified);
    };
    if group.group != p.group
        || !matches!(identity::descendant(leader, group.pid), Ok(true))
        || !matches!(identity::member(&group, peer), Ok(true))
        || !matches!(identity::inspect(peer), Ok(Some(now)) if now == p)
    {
        return Some(Unverified);
    }
    Some(match known {
        Some(old) if identity::same_process(old, &group) => KnownGroup,
        Some(_) => Unverified,
        None if launch.child_groups.len() >= 64 => Unverified,
        None => NewGroup(group),
    })
}

pub fn serve(dir: &Path, monitor: impl Sampler, margin: u64, stop: &AtomicBool) -> io::Result<()> {
    serve_config(dir, monitor, margin, stop, Default::default())
}
pub fn serve_config(
    dir: &Path,
    monitor: impl Sampler,
    margin: u64,
    stop: &AtomicBool,
    config: crate::adaptive::Config,
) -> io::Result<()> {
    serve_inner(dir, monitor, margin, stop, || Ok(config))
}
pub fn serve_options(
    dir: &Path,
    monitor: impl Sampler,
    margin: u64,
    stop: &AtomicBool,
    options: crate::adaptive::Options,
) -> io::Result<()> {
    serve_inner(dir, monitor, margin, stop, || {
        crate::adaptive::resolve(options, dir)
    })
}
fn serve_inner(
    dir: &Path,
    mut monitor: impl Sampler,
    margin: u64,
    stop: &AtomicBool,
    load: impl FnOnce() -> io::Result<crate::adaptive::Config>,
) -> io::Result<()> {
    let lock = runtime::prepare(dir)?;
    let config = load()?;
    config.validate()?;

    let start = Instant::now();
    let mut metrics = crate::metrics::Meter::default();
    let mut reading = monitor.read(0);
    if monitor.native() {
        reading.diagnostics.extend(metrics.read(0));
    }
    let state = State::open(dir)?;
    let mut queue = Queue {
        upgrade: None,
        strict_uncertain: std::env::var("PUFFKIP_STRICT_UNCERTAIN").as_deref() == Ok("1"),
        turns: Default::default(),
        duplicates: Default::default(),
        epoch: crate::client::random_job_id()?,
        generation: 0,
        protection: crate::prevention::Protection::open(dir)?,
        keys: Default::default(),
        book: crate::learning::Book::open(dir)?,
        measurements: Default::default(),
        hints: Default::default(),
        ignore_before: 0,
        config,
        elastic: Default::default(),
        cpu: Default::default(),
        mild: Default::default(),
        overtakes: Default::default(),
        usage: Default::default(),
        observations: BTreeMap::new(),
        state,
        streams: BTreeMap::new(),
        issued: BTreeMap::new(),
        unanswered: Default::default(),
        incoming: Default::default(),
        frames: Default::default(),
        finishing: Default::default(),
        reading,
        start,
        margin,
    };
    queue.update_cpu(0);
    queue.reconcile()?;
    queue.record_epoch();
    // Clients resolve project and origin salts before submitting. Socket
    // readiness must imply SQLite migration and recovery have completed.
    let listener = UnixListener::bind(dir.join("socket"))?;
    listener.set_nonblocking(true)?;
    run_loop(queue, listener, lock, monitor, metrics, stop)
}

fn run_loop(
    mut queue: Queue,
    listener: UnixListener,
    lock: std::fs::File,
    mut monitor: impl Sampler,
    mut metrics: crate::metrics::Meter,
    stop: &AtomicBool,
) -> io::Result<()> {
    let start = queue.start;
    let mut last = queue.now();
    while !stop.load(Ordering::Acquire) {
        let now = start.elapsed().as_millis() as u64;
        if now - last >= 500 {
            if monitor.native() && std::env::var_os("PUFFKIP_NO_PROCESS_SCAN").is_none() {
                let roots = queue
                    .state
                    .jobs
                    .iter()
                    .filter(|j| j.phase == Phase::Running)
                    .filter_map(|j| {
                        queue
                            .state
                            .launches
                            .get(&j.ticket)
                            .map(|l| (j.ticket, l.leader.clone()))
                    })
                    .collect::<Vec<_>>();
                queue.usage.tick(&roots);
                for (i, capture) in &mut queue.measurements {
                    capture.observe(queue.usage.tree(queue.state.jobs[*i].ticket));
                }
            }
            queue.reading = monitor.read(now);
            if monitor.native() {
                queue.reading.diagnostics.extend(metrics.read(now));
            }
            queue.update_cpu(now);
            queue.reconcile()?;
            if monitor.native() && std::env::var_os("PUFFKIP_NO_PROCESS_SCAN").is_none() {
                let roots = queue
                    .state
                    .jobs
                    .iter()
                    .filter(|j| matches!(j.phase, Phase::Running | Phase::Uncertain))
                    .map(|j| {
                        queue
                            .state
                            .launches
                            .get(&j.ticket)
                            .map(|l| l.leader.clone())
                    })
                    .collect();
                queue
                    .protection
                    .poll(now, roots, |build| queue.state.record_external(build));
            }
            last = now;
        }
        queue.advance()?;
        queue.accept(&listener)?;
        if let Some((mut socket, target)) = queue.upgrade.take() {
            // Only switch between complete event-loop turns, never in the middle of a grant.
            let error = handoff::replace(&queue, &listener, &lock, &socket, &target);
            respond(
                &mut socket,
                &queue.state.host,
                Reply::Error(error.to_string()),
            );
        }
        thread::sleep(Duration::from_millis(if queue.streams.is_empty() {
            40
        } else {
            10
        }));
    }
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    fn queue(state: State) -> Queue {
        Queue {
            upgrade: None,
            strict_uncertain: false,
            turns: Default::default(),
            duplicates: Default::default(),
            epoch: String::new(),
            generation: 0,
            protection: Default::default(),
            keys: Default::default(),
            book: Default::default(),
            measurements: Default::default(),
            hints: Default::default(),
            ignore_before: 0,
            config: Default::default(),
            elastic: Default::default(),
            cpu: Default::default(),
            mild: Default::default(),
            overtakes: Default::default(),
            usage: Default::default(),
            observations: BTreeMap::new(),
            state,
            streams: BTreeMap::new(),
            issued: BTreeMap::new(),
            unanswered: Default::default(),
            incoming: Default::default(),
            frames: Default::default(),
            finishing: Default::default(),
            reading: Reading {
                sample: None,
                degraded: true,
                diagnostics: vec![],
            },
            margin: 0,
            start: Instant::now(),
        }
    }
    #[test]
    fn slow_turns_drop_silent_peers_but_never_complete_requests() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let listener = UnixListener::bind(dir.path().join("socket"))?;
        listener.set_nonblocking(true)?;
        let mut queue = queue(State::open(dir.path())?);
        let waited = Instant::now() - PEER_PATIENCE - Duration::from_secs(1);
        let mut clients = Vec::new();
        for complete in [true, false] {
            let (server, mut client) = UnixStream::pair()?;
            server.set_nonblocking(true)?;
            if complete {
                ipc::send(&mut client, &Request::Status)?;
            }
            client.set_read_timeout(Some(Duration::from_secs(5)))?;
            queue.incoming.push(Peer {
                socket: server,
                pid: std::process::id(),
                accepted: waited,
                frame: Default::default(),
            });
            clients.push(client);
        }
        queue.accept(&listener)?;
        assert!(queue.incoming.is_empty());
        let answer = ipc::receive::<Response>(&mut clients[0])?;
        assert!(matches!(answer.result, Reply::Status { .. }));
        assert_eq!(
            ipc::receive::<Response>(&mut clients[1])
                .expect_err("a silent peer expires")
                .kind(),
            io::ErrorKind::UnexpectedEof
        );
        Ok(())
    }
    #[test]
    fn stale_permission_closes_connection_before_binding() -> io::Result<()> {
        let dir = tempfile::tempdir()?;
        let mut state = State::open(dir.path())?;
        let index = state.enqueue("old".into(), 10)?;
        state.transition(index, Phase::Running)?;
        let (server, mut client) = UnixStream::pair()?;
        let mut queue = queue(state);
        queue.streams.insert(index, server);
        queue
            .issued
            .insert(index, Instant::now() - Duration::from_secs(11));
        ipc::send(
            &mut client,
            &Request::Bind {
                id: "old".into(),
                ticket: 1,
                pid: 1,
                external: false,
                scoped: false,
                scope_unit: None,
            },
        )?;
        queue.advance()?;
        assert!(queue.state.launches.is_empty());
        assert_eq!(queue.state.jobs[index].phase, Phase::Cancelled);
        assert!(ipc::receive::<Response>(&mut client).is_err());
        Ok(())
    }
}
