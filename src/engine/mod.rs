//! Multi-bot worker pool and thin bot manager above the synchronous single-bot runtime.

mod gateway;
mod worker;
mod world;

#[cfg(test)]
mod tests;

pub use gateway::{DisconnectReason, Gateway, GatewayConfig, GatewayError};
pub use worker::WorkerStats;
pub use world::SharedWorld;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;

use crate::ipc::proto::v1::{BotActionFrame, BotEventBatch, BotTickState};
use crate::operation::InterruptReason;
use crate::reflex::InterruptionReport;
use crate::runtime::{
    Advancement, BotActor, BotId, CancelError, ControlEpoch, ExecutionId, OperationRequest,
    OperationResult, RuntimeOutput, ScanSummary, StartError, StopError,
};

use worker::{WorkerCmd, WorkerInbox, spawn_worker};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineConfig {
    pub workers: usize,
    pub max_pending_events_per_bot: usize,
}

impl Default for EngineConfig {
    fn default() -> Self {
        Self {
            workers: 4,
            max_pending_events_per_bot: 64,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BotHandle {
    pub bot_id: BotId,
    pub actor_gen: u64,
}

#[derive(Debug)]
pub struct StateInput {
    pub state: Box<BotTickState>,
    pub advancement: Advancement,
}

#[derive(Debug)]
pub enum BotCommand {
    Start {
        handle: BotHandle,
        epoch: ControlEpoch,
        request: OperationRequest,
    },
    Cancel {
        handle: BotHandle,
        epoch: ControlEpoch,
        execution_id: ExecutionId,
    },
    Abort {
        handle: BotHandle,
        epoch: ControlEpoch,
    },
}

impl BotCommand {
    pub fn handle(&self) -> BotHandle {
        match *self {
            Self::Start { handle, .. }
            | Self::Cancel { handle, .. }
            | Self::Abort { handle, .. } => handle,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandReply {
    Started {
        execution_id: ExecutionId,
        control_epoch: ControlEpoch,
    },
    Stopped {
        control_epoch: ControlEpoch,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineError {
    InvalidConfig,
    AlreadyRegistered,
    UnknownBot,
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandError {
    UnknownBot,
    StaleActor,
    Start(StartError),
    Cancel(CancelError),
    Abort(StopError),
    Shutdown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RespawnError {
    UnknownBot,
    StaleActor,
    StaleEpoch,
    NotObservedDead,
    Shutdown,
}

#[derive(Debug, PartialEq)]
pub struct ActionOutput {
    pub session_id: u64,
    pub frame: BotActionFrame,
}

#[derive(Debug, PartialEq)]
pub struct EngineEvent {
    pub bot_id: BotId,
    pub actor_gen: u64,
    pub control_epoch: ControlEpoch,
    pub result: Option<OperationResult>,
    pub scan_summary: Option<ScanSummary>,
    pub reflex_started: Option<InterruptReason>,
    pub reflex_report: Option<InterruptionReport>,
}

/// Supplies the read-only world context for one actor tick on a worker thread.
pub trait WorldProvider: Send + Sync + 'static {
    fn tick_actor(
        &self,
        actor: &mut BotActor,
        state: Box<BotTickState>,
        advancement: Advancement,
    ) -> RuntimeOutput;
}

/// Cloneable routing handle for feeding inbound server events and states into workers.
#[derive(Clone)]
pub struct Router {
    routes: Arc<RwLock<HashMap<BotId, usize>>>,
    inboxes: Arc<[Arc<WorkerInbox>]>,
}

impl Router {
    pub fn route_events(&self, batch: BotEventBatch) -> bool {
        self.route(BotId(batch.bot_id), |inbox| inbox.push_events(batch))
    }

    pub fn route_state(&self, input: StateInput) -> bool {
        self.route(BotId(input.state.bot_id), |inbox| inbox.push_state(input))
    }

    fn route(&self, bot_id: BotId, enqueue: impl FnOnce(&WorkerInbox)) -> bool {
        // Keep lookup and enqueue on the same side of removal/session rotation.
        // Lifecycle writers never wait for a worker while holding this lock.
        let routes = self.routes.read().expect("route table poisoned");
        let Some(&idx) = routes.get(&bot_id) else {
            return false;
        };
        enqueue(&self.inboxes[idx]);
        true
    }
}

pub struct BotManager {
    inboxes: Arc<[Arc<WorkerInbox>]>,
    threads: Vec<JoinHandle<()>>,
    routes: Arc<RwLock<HashMap<BotId, usize>>>,
    loads: Vec<usize>,
    next_actor_gen: u64,
    session_id: Arc<AtomicU64>,
    stopped: bool,
}

impl BotManager {
    /// Keep both bounded outputs draining (or drop their receivers), including
    /// during synchronous commands, disconnect and shutdown. Workers never drop
    /// terminal events or stop frames to make space for newer outputs.
    pub fn new<W: WorldProvider>(
        config: EngineConfig,
        world: Arc<W>,
        actions_tx: SyncSender<ActionOutput>,
        events_tx: SyncSender<EngineEvent>,
    ) -> Result<Self, EngineError> {
        if config.workers == 0 || config.max_pending_events_per_bot == 0 {
            return Err(EngineError::InvalidConfig);
        }
        let session_id = Arc::new(AtomicU64::new(1));
        let inboxes: Vec<_> = (0..config.workers)
            .map(|_| Arc::new(WorkerInbox::new(config.max_pending_events_per_bot)))
            .collect();
        let threads = inboxes
            .iter()
            .enumerate()
            .map(|(idx, inbox)| {
                spawn_worker(
                    idx,
                    Arc::clone(inbox),
                    Arc::clone(&world),
                    actions_tx.clone(),
                    events_tx.clone(),
                    1,
                )
            })
            .collect();
        Ok(Self {
            inboxes: inboxes.into(),
            threads,
            routes: Arc::new(RwLock::new(HashMap::new())),
            loads: vec![0; config.workers],
            next_actor_gen: 0,
            session_id,
            stopped: false,
        })
    }

    pub fn router(&self) -> Router {
        Router {
            routes: Arc::clone(&self.routes),
            inboxes: Arc::clone(&self.inboxes),
        }
    }

    pub fn session_id(&self) -> Arc<AtomicU64> {
        Arc::clone(&self.session_id)
    }

    pub fn current_session(&self) -> u64 {
        self.session_id.load(Ordering::Acquire)
    }

    /// Independent snapshots in worker index order; does not wait for ticks to finish.
    pub fn worker_stats(&self) -> Vec<WorkerStats> {
        self.inboxes.iter().map(|inbox| inbox.stats()).collect()
    }

    pub fn worker_loads(&self) -> &[usize] {
        &self.loads
    }

    pub fn add_bot(&mut self, bot_id: BotId) -> Result<BotHandle, EngineError> {
        if self.stopped {
            return Err(EngineError::Shutdown);
        }
        if self
            .routes
            .read()
            .expect("route table poisoned")
            .contains_key(&bot_id)
        {
            return Err(EngineError::AlreadyRegistered);
        }
        let idx = self
            .loads
            .iter()
            .enumerate()
            .min_by_key(|(_, count)| **count)
            .map(|(i, _)| i)
            .expect("non-empty worker pool");
        self.next_actor_gen += 1;
        let actor_gen = self.next_actor_gen;
        // Enqueue Add (which purges any stale leftover inbox data) before exposing the route.
        if !self.inboxes[idx].push_cmd(WorkerCmd::Add { bot_id, actor_gen }) {
            return Err(EngineError::Shutdown);
        }
        self.loads[idx] += 1;
        self.routes
            .write()
            .expect("route table poisoned")
            .insert(bot_id, idx);
        Ok(BotHandle { bot_id, actor_gen })
    }

    pub fn remove_bot(&mut self, bot_id: BotId) -> Result<(), EngineError> {
        if self.stopped {
            return Err(EngineError::Shutdown);
        }
        let idx = {
            let mut routes = self.routes.write().expect("route table poisoned");
            let idx = routes.remove(&bot_id).ok_or(EngineError::UnknownBot)?;
            self.loads[idx] -= 1;
            idx
        };
        let (ack_tx, ack_rx) = mpsc::sync_channel(1);
        if !self.inboxes[idx].push_cmd(WorkerCmd::Remove {
            bot_id,
            ack: ack_tx,
        }) {
            return Err(EngineError::Shutdown);
        }
        ack_rx.recv().map_err(|_| EngineError::Shutdown)
    }

    pub fn reset_bot(&self, bot_id: BotId) -> Result<(), EngineError> {
        if self.stopped {
            return Err(EngineError::Shutdown);
        }
        let idx = self.worker_for(bot_id).ok_or(EngineError::UnknownBot)?;
        if !self.inboxes[idx].push_cmd(WorkerCmd::Reset { bot_id }) {
            return Err(EngineError::Shutdown);
        }
        Ok(())
    }

    pub fn send_command(&self, cmd: BotCommand) -> Result<CommandReply, CommandError> {
        if self.stopped {
            return Err(CommandError::Shutdown);
        }
        let idx = self
            .worker_for(cmd.handle().bot_id)
            .ok_or(CommandError::UnknownBot)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if !self.inboxes[idx].push_cmd(WorkerCmd::Command {
            cmd,
            reply: reply_tx,
        }) {
            return Err(CommandError::Shutdown);
        }
        reply_rx.recv().map_err(|_| CommandError::Shutdown)?
    }

    /// Queue an explicit respawn on the bot's normal FIFO after observing death.
    /// Success means enqueued, not alive: wait for a fresh live observation/epoch.
    pub fn request_respawn(
        &self,
        handle: BotHandle,
        epoch: ControlEpoch,
    ) -> Result<(), RespawnError> {
        if self.stopped {
            return Err(RespawnError::Shutdown);
        }
        let idx = self
            .worker_for(handle.bot_id)
            .ok_or(RespawnError::UnknownBot)?;
        let (reply, rx) = mpsc::sync_channel(1);
        if !self.inboxes[idx].push_cmd(WorkerCmd::Respawn {
            handle,
            epoch,
            reply,
        }) {
            return Err(RespawnError::Shutdown);
        }
        rx.recv().map_err(|_| RespawnError::Shutdown)?
    }

    /// Project a small, owned snapshot on the owning worker. The callback must
    /// not block, do I/O or re-enter the manager. No actor references escape.
    pub fn inspect<T: Send + 'static>(
        &self,
        bot_id: BotId,
        project: impl FnOnce(BotHandle, &BotActor, Option<OperationResult>) -> T + Send + 'static,
    ) -> Result<T, CommandError> {
        let idx = self.worker_for(bot_id).ok_or(CommandError::UnknownBot)?;
        let (tx, rx) = mpsc::sync_channel(1);
        let read = Box::new(move |handle, actor: &BotActor, last| {
            let _ = tx.send(project(handle, actor, last));
        });
        if !self.inboxes[idx].push_cmd(WorkerCmd::Inspect { bot_id, read }) {
            return Err(CommandError::Shutdown);
        }
        rx.recv().map_err(|_| CommandError::Shutdown)
    }

    pub fn query_epoch(&self, bot_id: BotId) -> Result<ControlEpoch, CommandError> {
        if self.stopped {
            return Err(CommandError::Shutdown);
        }
        let idx = self.worker_for(bot_id).ok_or(CommandError::UnknownBot)?;
        let (reply_tx, reply_rx) = mpsc::sync_channel(1);
        if !self.inboxes[idx].push_cmd(WorkerCmd::QueryEpoch {
            bot_id,
            reply: reply_tx,
        }) {
            return Err(CommandError::Shutdown);
        }
        reply_rx.recv().map_err(|_| CommandError::Shutdown)?
    }

    /// Rotates the session ID and clears all bots on every worker without sending stops
    /// to the lost connection. Returns the new session ID once all workers have cleared.
    pub fn on_disconnect(&mut self) -> Result<u64, EngineError> {
        if self.stopped {
            return Err(EngineError::Shutdown);
        }
        let next_session = self.session_id.fetch_add(1, Ordering::AcqRel) + 1;
        {
            let mut routes = self.routes.write().expect("route table poisoned");
            routes.clear();
            self.loads.fill(0);
        }
        let acks: Vec<_> = self
            .inboxes
            .iter()
            .filter_map(|inbox| inbox.clear_all(next_session))
            .collect();
        for ack in acks {
            ack.recv().map_err(|_| EngineError::Shutdown)?;
        }
        Ok(next_session)
    }

    /// Waits until all currently queued commands and states have been processed by every worker.
    pub fn sync(&self) {
        if self.stopped {
            return;
        }
        let waiters: Vec<_> = self
            .inboxes
            .iter()
            .filter_map(|inbox| inbox.sync())
            .collect();
        for waiter in waiters {
            let _ = waiter.recv();
        }
    }

    pub fn shutdown(&mut self) {
        if self.stopped {
            return;
        }
        self.stopped = true;
        {
            let mut routes = self.routes.write().expect("route table poisoned");
            routes.clear();
            self.loads.fill(0);
        }
        for inbox in self.inboxes.iter() {
            inbox.shutdown();
        }
        for thread in self.threads.drain(..) {
            let _ = thread.join();
        }
    }

    fn worker_for(&self, bot_id: BotId) -> Option<usize> {
        self.routes
            .read()
            .expect("route table poisoned")
            .get(&bot_id)
            .copied()
    }
}

impl Drop for BotManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}
