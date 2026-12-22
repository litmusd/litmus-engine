use std::collections::{HashMap, VecDeque};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::BotEventBatch;
use crate::runtime::{BotActor, BotId, ControlEpoch, OperationResult, RuntimeOutput};

type Inspect = Box<dyn FnOnce(BotHandle, &BotActor, Option<OperationResult>) + Send>;

use super::{
    ActionOutput, BotCommand, BotHandle, CommandError, CommandReply, EngineEvent, RespawnError,
    StateInput, WorldProvider,
};

pub(super) enum WorkerCmd {
    Add {
        bot_id: BotId,
        actor_gen: u64,
    },
    Remove {
        bot_id: BotId,
        ack: SyncSender<()>,
    },
    Reset {
        bot_id: BotId,
    },
    Command {
        cmd: BotCommand,
        reply: SyncSender<Result<CommandReply, CommandError>>,
    },
    Respawn {
        handle: BotHandle,
        epoch: ControlEpoch,
        reply: SyncSender<Result<(), RespawnError>>,
    },
    Inspect {
        bot_id: BotId,
        read: Inspect,
    },
    QueryEpoch {
        bot_id: BotId,
        reply: SyncSender<Result<ControlEpoch, CommandError>>,
    },
}

/// Cumulative since worker creation (including previous sessions). Queue
/// gauges exclude in-flight work. Timings include output channel backpressure.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WorkerStats {
    pub ticks: u64,
    pub coalesced_states: u64,
    pub folded_event_batches: u64,
    pub pending_commands: usize,
    pub pending_states: usize,
    pub peak_pending_states: usize,
    pub max_service: Duration,
    pub max_latency: Duration,
    /// Latest accepted state enqueue through end of processing, over 50 ms.
    pub late_states: u64,
}

struct InboxState {
    stats: WorkerStats,
    commands: VecDeque<WorkerCmd>,
    events: HashMap<BotId, Vec<BotEventBatch>>,
    states: HashMap<BotId, (StateInput, Instant)>,
    state_order: VecDeque<BotId>,
    sync_waiters: Vec<SyncSender<()>>,
    pending_clear: Option<(u64, SyncSender<()>)>,
    shutdown: bool,
}

impl InboxState {
    fn new() -> Self {
        Self {
            stats: WorkerStats::default(),
            commands: VecDeque::new(),
            events: HashMap::new(),
            states: HashMap::new(),
            state_order: VecDeque::new(),
            sync_waiters: Vec::new(),
            pending_clear: None,
            shutdown: false,
        }
    }

    fn purge_bot(&mut self, bot_id: BotId) {
        self.events.remove(&bot_id);
        if self.states.remove(&bot_id).is_some() {
            self.state_order.retain(|&id| id != bot_id);
        }
    }

    fn has_work(&self) -> bool {
        self.pending_clear.is_some() || !self.commands.is_empty() || !self.state_order.is_empty()
    }
}

pub(super) struct WorkerInbox {
    state: Mutex<InboxState>,
    wake: Condvar,
    max_pending_events: usize,
}

impl WorkerInbox {
    pub(super) fn new(max_pending_events: usize) -> Self {
        Self {
            state: Mutex::new(InboxState::new()),
            wake: Condvar::new(),
            max_pending_events,
        }
    }

    pub(super) fn stats(&self) -> WorkerStats {
        let guard = self.state.lock().expect("worker inbox poisoned");
        WorkerStats {
            pending_commands: guard.commands.len(),
            pending_states: guard.states.len(),
            ..guard.stats
        }
    }

    pub(super) fn push_cmd(&self, cmd: WorkerCmd) -> bool {
        let mut guard = self.state.lock().expect("worker inbox poisoned");
        if guard.shutdown {
            return false;
        }
        match &cmd {
            WorkerCmd::Add { bot_id, .. }
            | WorkerCmd::Remove { bot_id, .. }
            | WorkerCmd::Reset { bot_id } => {
                guard.purge_bot(*bot_id);
            }
            _ => {}
        }
        guard.commands.push_back(cmd);
        self.wake.notify_one();
        true
    }

    pub(super) fn push_events(&self, batch: BotEventBatch) {
        let mut guard = self.state.lock().expect("worker inbox poisoned");
        if guard.shutdown {
            return;
        }
        let bot_id = BotId(batch.bot_id);
        let queue = guard.events.entry(bot_id).or_default();
        if queue.len() < self.max_pending_events {
            queue.push(batch);
        } else if let Some(last) = queue.last_mut() {
            // Bound memory when states stall without discarding critical signal types.
            last.server_tick = last.server_tick.max(batch.server_tick);
            for ev in batch.events {
                if !last
                    .events
                    .iter()
                    .any(|existing| existing.r#type == ev.r#type)
                {
                    last.events.push(ev);
                }
            }
            guard.stats.folded_event_batches += 1;
        }
    }

    pub(super) fn push_state(&self, input: StateInput) {
        let mut guard = self.state.lock().expect("worker inbox poisoned");
        if guard.shutdown {
            return;
        }
        let bot_id = BotId(input.state.bot_id);
        if let Some((old, queued)) = guard.states.get_mut(&bot_id) {
            if input.state.server_tick < old.state.server_tick {
                return;
            }
            coalesce_state(old, input);
            *queued = Instant::now();
            guard.stats.coalesced_states += 1;
        } else {
            guard.states.insert(bot_id, (input, Instant::now()));
            guard.state_order.push_back(bot_id);
            guard.stats.peak_pending_states =
                guard.stats.peak_pending_states.max(guard.states.len());
        }
        self.wake.notify_one();
    }

    pub(super) fn clear_all(&self, next_session: u64) -> Option<mpsc::Receiver<()>> {
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        let mut guard = self.state.lock().expect("worker inbox poisoned");
        if guard.shutdown {
            return None;
        }
        guard.commands.clear();
        guard.events.clear();
        guard.states.clear();
        guard.state_order.clear();
        guard.pending_clear = Some((next_session, ack_tx));
        self.wake.notify_one();
        Some(ack_rx)
    }

    pub(super) fn sync(&self) -> Option<mpsc::Receiver<()>> {
        let (tx, rx) = mpsc::sync_channel(1);
        let mut guard = self.state.lock().expect("worker inbox poisoned");
        if guard.shutdown {
            return None;
        }
        guard.sync_waiters.push(tx);
        self.wake.notify_one();
        Some(rx)
    }

    pub(super) fn shutdown(&self) {
        let mut guard = self.state.lock().expect("worker inbox poisoned");
        guard.shutdown = true;
        guard.commands.clear();
        guard.events.clear();
        guard.states.clear();
        guard.state_order.clear();
        self.wake.notify_one();
    }
}

fn coalesce_state(old: &mut StateInput, mut new: StateInput) {
    if old.state.is_alive
        && new.state.is_alive
        && new.state.inventory.is_none()
        && new.state.inventory_hash != 0
        && old.state.inventory_hash == new.state.inventory_hash
    {
        new.state.inventory = old.state.inventory.take();
    }
    *old = new;
}

struct BotEntry {
    actor_gen: u64,
    actor: BotActor,
    last_result: Option<OperationResult>,
}

enum WorkItem {
    ClearAll {
        next_session: u64,
        ack: SyncSender<()>,
    },
    Cmd(WorkerCmd),
    Tick {
        bot_id: BotId,
        events: Vec<BotEventBatch>,
        state: StateInput,
        queued: Instant,
    },
    Shutdown,
}

struct Worker<W> {
    inbox: Arc<WorkerInbox>,
    world: Arc<W>,
    actions_tx: SyncSender<ActionOutput>,
    events_tx: SyncSender<EngineEvent>,
    session_id: u64,
    bots: HashMap<BotId, BotEntry>,
}

pub(super) fn spawn_worker<W: WorldProvider>(
    index: usize,
    inbox: Arc<WorkerInbox>,
    world: Arc<W>,
    actions_tx: SyncSender<ActionOutput>,
    events_tx: SyncSender<EngineEvent>,
    session_id: u64,
) -> JoinHandle<()> {
    thread::Builder::new()
        .name(format!("litmus-worker-{index}"))
        .spawn(move || {
            let mut worker = Worker {
                inbox,
                world,
                actions_tx,
                events_tx,
                session_id,
                bots: HashMap::new(),
            };
            worker.run();
        })
        .expect("spawn litmus worker thread")
}

impl<W: WorldProvider> Worker<W> {
    fn run(&mut self) {
        let mut timings = None;
        loop {
            match self.next_item(timings.take()) {
                WorkItem::ClearAll { next_session, ack } => {
                    self.clear_all(next_session);
                    let _ = ack.send(());
                }
                WorkItem::Cmd(cmd) => self.handle_cmd(cmd),
                WorkItem::Tick {
                    bot_id,
                    events,
                    state,
                    queued,
                } => {
                    let start = Instant::now();
                    self.handle_tick(bot_id, events, state);
                    let end = Instant::now();
                    timings = Some((end - start, end - queued));
                }
                WorkItem::Shutdown => {
                    self.finalize_all(true);
                    break;
                }
            }
        }
    }

    fn next_item(&self, timings: Option<(Duration, Duration)>) -> WorkItem {
        let mut guard = self.inbox.state.lock().expect("worker inbox poisoned");
        // Publish before sync acks without adding a lock acquisition per tick.
        if let Some((service, latency)) = timings {
            let stats = &mut guard.stats;
            stats.ticks += 1;
            stats.max_service = stats.max_service.max(service);
            stats.max_latency = stats.max_latency.max(latency);
            stats.late_states += u64::from(latency > Duration::from_millis(50));
        }
        loop {
            if let Some((next_session, ack)) = guard.pending_clear.take() {
                return WorkItem::ClearAll { next_session, ack };
            }
            if let Some(cmd) = guard.commands.pop_front() {
                return WorkItem::Cmd(cmd);
            }
            if let Some(bot_id) = guard.state_order.pop_front()
                && let Some((state, queued)) = guard.states.remove(&bot_id)
            {
                let events = guard.events.remove(&bot_id).unwrap_or_default();
                return WorkItem::Tick {
                    bot_id,
                    events,
                    state,
                    queued,
                };
            }
            // All queued work is drained: notify any sync waiters before sleeping or exiting.
            for waiter in guard.sync_waiters.drain(..) {
                let _ = waiter.send(());
            }
            if guard.shutdown {
                return WorkItem::Shutdown;
            }
            guard = self
                .inbox
                .wake
                .wait_while(guard, |s| {
                    !s.has_work() && !s.shutdown && s.sync_waiters.is_empty()
                })
                .expect("worker inbox poisoned");
        }
    }

    fn handle_cmd(&mut self, cmd: WorkerCmd) {
        match cmd {
            WorkerCmd::Add { bot_id, actor_gen } => {
                self.bots.insert(
                    bot_id,
                    BotEntry {
                        actor_gen,
                        actor: BotActor::new(bot_id),
                        last_result: None,
                    },
                );
            }
            WorkerCmd::Remove { bot_id, ack } => {
                if let Some(mut entry) = self.bots.remove(&bot_id) {
                    let output = entry.actor.reset();
                    emit_output(
                        &self.actions_tx,
                        &self.events_tx,
                        self.session_id,
                        &entry,
                        output,
                        true,
                    );
                }
                let _ = ack.send(());
            }
            WorkerCmd::Reset { bot_id } => {
                if let Some(entry) = self.bots.get_mut(&bot_id) {
                    let output = entry.actor.reset();
                    entry.last_result = output.result;
                    emit_output(
                        &self.actions_tx,
                        &self.events_tx,
                        self.session_id,
                        entry,
                        output,
                        true,
                    );
                }
            }
            WorkerCmd::Command { cmd, reply } => {
                let res = self.apply_command(cmd);
                let _ = reply.send(res);
            }
            WorkerCmd::Respawn {
                handle,
                epoch,
                reply,
            } => {
                let _ = reply.send(self.request_respawn(handle, epoch));
            }
            WorkerCmd::Inspect { bot_id, read } => {
                if let Some(entry) = self.bots.get(&bot_id) {
                    read(
                        BotHandle {
                            bot_id,
                            actor_gen: entry.actor_gen,
                        },
                        &entry.actor,
                        entry.last_result,
                    );
                }
            }
            WorkerCmd::QueryEpoch { bot_id, reply } => {
                let res = self
                    .bots
                    .get(&bot_id)
                    .map(|entry| entry.actor.control_epoch())
                    .ok_or(CommandError::UnknownBot);
                let _ = reply.send(res);
            }
        }
    }

    fn request_respawn(&self, handle: BotHandle, epoch: ControlEpoch) -> Result<(), RespawnError> {
        let entry = self
            .bots
            .get(&handle.bot_id)
            .ok_or(RespawnError::UnknownBot)?;
        if entry.actor_gen != handle.actor_gen {
            return Err(RespawnError::StaleActor);
        }
        if entry.actor.control_epoch() != epoch {
            return Err(RespawnError::StaleEpoch);
        }
        if entry
            .actor
            .observation()
            .is_none_or(|obs| obs.state.is_alive)
        {
            return Err(RespawnError::NotObservedDead);
        }
        self.actions_tx
            .send(ActionOutput {
                session_id: self.session_id,
                frame: BotActionBuilder::new(handle.bot_id.0).respawn().build(),
            })
            .map_err(|_| RespawnError::Shutdown)
    }

    fn apply_command(&mut self, cmd: BotCommand) -> Result<CommandReply, CommandError> {
        let handle = cmd.handle();
        let Some(entry) = self.bots.get_mut(&handle.bot_id) else {
            return Err(CommandError::UnknownBot);
        };
        if entry.actor_gen != handle.actor_gen {
            return Err(CommandError::StaleActor);
        }
        match cmd {
            BotCommand::Start { epoch, request, .. } => {
                let execution_id = entry
                    .actor
                    .start_operation(epoch, request)
                    .map_err(CommandError::Start)?;
                Ok(CommandReply::Started {
                    execution_id,
                    control_epoch: entry.actor.control_epoch(),
                })
            }
            BotCommand::Cancel {
                epoch,
                execution_id,
                ..
            } => {
                let output = entry
                    .actor
                    .cancel_operation(epoch, execution_id)
                    .map_err(CommandError::Cancel)?;
                entry.last_result = output.result;
                let control_epoch = entry.actor.control_epoch();
                emit_output(
                    &self.actions_tx,
                    &self.events_tx,
                    self.session_id,
                    entry,
                    output,
                    true,
                );
                Ok(CommandReply::Stopped { control_epoch })
            }
            BotCommand::Abort { epoch, .. } => {
                let output = entry
                    .actor
                    .abort_control_epoch(epoch)
                    .map_err(CommandError::Abort)?;
                entry.last_result = output.result.or(entry.last_result);
                let control_epoch = entry.actor.control_epoch();
                emit_output(
                    &self.actions_tx,
                    &self.events_tx,
                    self.session_id,
                    entry,
                    output,
                    true,
                );
                Ok(CommandReply::Stopped { control_epoch })
            }
        }
    }

    fn handle_tick(&mut self, bot_id: BotId, events: Vec<BotEventBatch>, state: StateInput) {
        let Some(entry) = self.bots.get_mut(&bot_id) else {
            return;
        };
        for batch in &events {
            entry.actor.ingest_events(batch);
        }
        let output = self
            .world
            .tick_actor(&mut entry.actor, state.state, state.advancement);
        entry.last_result = output.result.or(entry.last_result);
        emit_output(
            &self.actions_tx,
            &self.events_tx,
            self.session_id,
            entry,
            output,
            true,
        );
    }

    fn clear_all(&mut self, next_session: u64) {
        self.finalize_all(false);
        self.session_id = next_session;
    }

    fn finalize_all(&mut self, emit_stops: bool) {
        for (_, mut entry) in self.bots.drain() {
            let output = entry.actor.reset();
            emit_output(
                &self.actions_tx,
                &self.events_tx,
                self.session_id,
                &entry,
                output,
                emit_stops,
            );
        }
    }
}

fn emit_output(
    actions_tx: &SyncSender<ActionOutput>,
    events_tx: &SyncSender<EngineEvent>,
    session_id: u64,
    entry: &BotEntry,
    output: RuntimeOutput,
    emit_control: bool,
) {
    if emit_control && let Some(frame) = output.control {
        let _ = actions_tx.send(ActionOutput { session_id, frame });
    }
    if output.result.is_some()
        || output.scan_summary.is_some()
        || output.reflex_started.is_some()
        || output.reflex_report.is_some()
    {
        let _ = events_tx.send(EngineEvent {
            bot_id: entry.actor.id(),
            actor_gen: entry.actor_gen,
            control_epoch: entry.actor.control_epoch(),
            result: output.result,
            scan_summary: output.scan_summary,
            reflex_started: output.reflex_started,
            reflex_report: output.reflex_report,
        });
    }
}
