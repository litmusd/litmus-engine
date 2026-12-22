use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::*;
use crate::ipc::proto::v1::{
    BotActionFrame, BotEvent, BotEventBatch, BotEventType, BotTickState, InventoryState,
};
use crate::nav::BlockPos;
use crate::operation::{
    InterruptReason, LookAtRequest, MoveToRequest, OperationStatus, ScanPattern, ScanRequest,
    WaitRequest,
};
use crate::runtime::{Advancement, BotActor, BotId, Observation, OperationRequest, RuntimeOutput};
use crate::vision::{BlockFace, HitGrid, NavCell, RayHit};

struct SyntheticWorld {
    hits: HitGrid,
    cells: Vec<(BlockPos, NavCell)>,
}

impl SyntheticWorld {
    fn corridor() -> Self {
        let mut hits = HitGrid::new(1, 1);
        hits.as_mut_slice()[0] = RayHit {
            hit: true,
            face: BlockFace::PosY,
            block_y: 63,
            block_z: 2,
            ..RayHit::miss(8.0)
        };
        let cells = (0..=2)
            .flat_map(|z| {
                [
                    (BlockPos::new(0, 63, z), NavCell::Solid),
                    (BlockPos::new(0, 64, z), NavCell::Passable),
                    (BlockPos::new(0, 65, z), NavCell::Passable),
                ]
            })
            .collect();
        Self { hits, cells }
    }
}

impl WorldProvider for SyntheticWorld {
    fn tick_actor(
        &self,
        actor: &mut BotActor,
        state: Box<BotTickState>,
        advancement: Advancement,
    ) -> RuntimeOutput {
        actor.tick(Observation {
            state,
            hits: &self.hits,
            cells: &self.cells,
            advancement,
        })
    }
}

fn state_input(bot_id: u32, tick: u64, advancement: Advancement) -> StateInput {
    StateInput {
        advancement,
        state: Box::new(BotTickState {
            bot_id,
            server_tick: tick,
            x: 0.5,
            y: 64.0,
            z: 0.5,
            is_alive: true,
            on_ground: true,
            health: 20.0,
            air: 300,
            ..Default::default()
        }),
    }
}

fn damage_batch(bot_id: u32, tick: u64) -> BotEventBatch {
    BotEventBatch {
        bot_id,
        server_tick: tick,
        events: vec![BotEvent {
            r#type: BotEventType::BotEventDamageTaken as i32,
            ..Default::default()
        }],
    }
}

fn wait_req(ticks: u32) -> OperationRequest {
    OperationRequest::Wait(WaitRequest { ticks })
}

fn drain_all<T>(rx: &Receiver<T>) -> Vec<T> {
    let mut out = Vec::new();
    while let Ok(item) = rx.try_recv() {
        out.push(item);
    }
    out
}

fn setup(
    workers: usize,
) -> (
    BotManager,
    Receiver<ActionOutput>,
    Receiver<EngineEvent>,
    Arc<SyntheticWorld>,
) {
    let (actions_tx, actions_rx) = mpsc::sync_channel(4096);
    let (events_tx, events_rx) = mpsc::sync_channel(4096);
    let world = Arc::new(SyntheticWorld::corridor());
    let config = EngineConfig {
        workers,
        max_pending_events_per_bot: 64,
    };
    let manager = BotManager::new(config, Arc::clone(&world), actions_tx, events_tx).unwrap();
    (manager, actions_rx, events_rx, world)
}

#[test]
fn config_validation_and_least_loaded_assignment() {
    let (atx, _arx) = mpsc::sync_channel(8);
    let (etx, _erx) = mpsc::sync_channel(8);
    let world = Arc::new(SyntheticWorld::corridor());
    assert!(
        BotManager::new(
            EngineConfig {
                workers: 0,
                max_pending_events_per_bot: 8,
            },
            Arc::clone(&world),
            atx.clone(),
            etx.clone(),
        )
        .is_err()
    );
    assert!(
        BotManager::new(
            EngineConfig {
                workers: 2,
                max_pending_events_per_bot: 0,
            },
            Arc::clone(&world),
            atx,
            etx,
        )
        .is_err()
    );

    let (mut mgr, _arx, _erx, _) = setup(3);
    for id in 1..=7 {
        mgr.add_bot(BotId(id)).unwrap();
    }
    assert_eq!(mgr.worker_loads(), &[3, 2, 2]);
    assert_eq!(mgr.add_bot(BotId(1)), Err(EngineError::AlreadyRegistered));

    mgr.remove_bot(BotId(1)).unwrap();
    assert_eq!(mgr.worker_loads(), &[2, 2, 2]);
    assert_eq!(mgr.remove_bot(BotId(1)), Err(EngineError::UnknownBot));

    mgr.add_bot(BotId(1)).unwrap();
    assert_eq!(mgr.worker_loads(), &[3, 2, 2]);
    mgr.shutdown();
}

#[test]
fn inspect_tracks_current_and_last_execution_only_for_this_actor() {
    let (mut mgr, _actions, _events, _) = setup(2);
    let id = BotId(5);
    let handle = mgr.add_bot(id).unwrap();
    let snapshot = |mgr: &BotManager| {
        mgr.inspect(id, |h, a, last| {
            (
                h,
                a.observation().map(|o| o.server_tick),
                a.active_execution(),
                last,
            )
        })
        .unwrap()
    };
    assert_eq!(snapshot(&mgr), (handle, None, None, None));
    mgr.router()
        .route_state(state_input(5, 1, Advancement::Realtime));
    mgr.sync();
    let CommandReply::Started {
        execution_id,
        control_epoch,
    } = mgr
        .send_command(BotCommand::Start {
            handle,
            epoch: mgr.query_epoch(id).unwrap(),
            request: wait_req(10),
        })
        .unwrap()
    else {
        panic!("not started")
    };
    assert_eq!(snapshot(&mgr), (handle, Some(1), Some(execution_id), None));
    mgr.send_command(BotCommand::Cancel {
        handle,
        epoch: control_epoch,
        execution_id,
    })
    .unwrap();
    mgr.router()
        .route_state(state_input(5, 2, Advancement::Realtime));
    mgr.sync();
    assert_eq!(snapshot(&mgr).3.unwrap().status, OperationStatus::Cancelled);
    mgr.remove_bot(id).unwrap();
    let next = mgr.add_bot(id).unwrap();
    assert_ne!(handle, next);
    assert_eq!(snapshot(&mgr), (next, None, None, None));
}

#[test]
fn multi_worker_replay_matches_direct_actor_per_bot() {
    for workers in [1, 4] {
        let (mut mgr, actions_rx, events_rx, world) = setup(workers);
        let router = mgr.router();
        let bot_ids: Vec<u32> = (1..=8).collect();

        let mut handles = HashMap::new();
        let mut direct_actors = HashMap::new();
        let mut expected_actions: HashMap<u32, Vec<BotActionFrame>> = HashMap::new();
        let mut expected_events: HashMap<u32, Vec<EngineEvent>> = HashMap::new();

        for &id in &bot_ids {
            let h = mgr.add_bot(BotId(id)).unwrap();
            handles.insert(id, h);
            direct_actors.insert(id, BotActor::new(BotId(id)));
            expected_actions.insert(id, Vec::new());
            expected_events.insert(id, Vec::new());
        }

        let record_direct =
            |id: u32,
             handle: BotHandle,
             actor: &BotActor,
             output: RuntimeOutput,
             exp_a: &mut HashMap<u32, Vec<BotActionFrame>>,
             exp_e: &mut HashMap<u32, Vec<EngineEvent>>| {
                if let Some(frame) = output.control {
                    exp_a.get_mut(&id).unwrap().push(frame);
                }
                if output.result.is_some()
                    || output.scan_summary.is_some()
                    || output.reflex_started.is_some()
                    || output.reflex_report.is_some()
                {
                    exp_e.get_mut(&id).unwrap().push(EngineEvent {
                        bot_id: BotId(id),
                        actor_gen: handle.actor_gen,
                        control_epoch: actor.control_epoch(),
                        result: output.result,
                        scan_summary: output.scan_summary,
                        reflex_started: output.reflex_started,
                        reflex_report: output.reflex_report,
                    });
                }
            };

        // Run a varied sequence across all 8 bots simultaneously.
        let schedule: &[(u64, Advancement)] = &[
            (1, Advancement::Realtime),
            (2, Advancement::Realtime),
            (3, Advancement::Frozen),
            (4, Advancement::Step),
            (5, Advancement::Realtime),
            (6, Advancement::Realtime),
            (7, Advancement::Realtime),
            (10, Advancement::Realtime),
            (11, Advancement::Realtime),
            (15, Advancement::Realtime),
        ];

        let mut active_exec: HashMap<u32, ExecutionId> = HashMap::new();

        for &(tick, mode) in schedule {
            for &id in &bot_ids {
                let handle = handles[&id];
                let actor = direct_actors.get_mut(&id).unwrap();

                if tick == 6 && id % 2 == 0 {
                    let batch = damage_batch(id, 6);
                    actor.ingest_events(&batch);
                    assert!(router.route_events(batch));
                }

                let mut input = state_input(id, tick, mode);
                if tick == 10 && id % 3 == 0 {
                    input.state.in_water = true;
                    input.state.air = 40;
                }
                let direct_state = input.state.clone();
                let out = world.tick_actor(actor, direct_state, mode);
                record_direct(
                    id,
                    handle,
                    actor,
                    out,
                    &mut expected_actions,
                    &mut expected_events,
                );
                assert!(router.route_state(input));
            }
            mgr.sync();

            // Issue commands after ticks 1, 5, and 11.
            for &id in &bot_ids {
                let handle = handles[&id];
                let actor = direct_actors.get_mut(&id).unwrap();
                let epoch = mgr.query_epoch(BotId(id)).unwrap();
                assert_eq!(epoch, actor.control_epoch());

                if tick == 1 {
                    let req = match id % 4 {
                        0 => wait_req(3),
                        1 => OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(
                            0, 64, 2,
                        ))),
                        2 => OperationRequest::LookAt(LookAtRequest::angles(90.0, 0.0)),
                        _ => OperationRequest::Scan(ScanRequest {
                            pattern: ScanPattern::Horizon,
                            dwell_ticks: 1,
                            restore_orientation: false,
                        }),
                    };
                    let direct_res = actor.start_operation(epoch, req);
                    let mgr_res = mgr.send_command(BotCommand::Start {
                        handle,
                        epoch,
                        request: req,
                    });
                    match (direct_res, mgr_res) {
                        (
                            Ok(d_id),
                            Ok(CommandReply::Started {
                                execution_id,
                                control_epoch,
                            }),
                        ) => {
                            assert_eq!(d_id, execution_id);
                            assert_eq!(control_epoch, actor.control_epoch());
                            active_exec.insert(id, d_id);
                        }
                        (Err(d_err), Err(CommandError::Start(m_err))) => assert_eq!(d_err, m_err),
                        other => panic!("mismatch for bot {id}: {other:?}"),
                    }
                } else if tick == 5 && id == 1 {
                    let exec = active_exec[&id];
                    let out = actor.cancel_operation(epoch, exec).unwrap();
                    record_direct(
                        id,
                        handle,
                        actor,
                        out,
                        &mut expected_actions,
                        &mut expected_events,
                    );
                    let reply = mgr
                        .send_command(BotCommand::Cancel {
                            handle,
                            epoch,
                            execution_id: exec,
                        })
                        .unwrap();
                    assert_eq!(
                        reply,
                        CommandReply::Stopped {
                            control_epoch: actor.control_epoch()
                        }
                    );
                } else if tick == 11 && id == 5 {
                    let out = actor.abort_control_epoch(epoch).unwrap();
                    record_direct(
                        id,
                        handle,
                        actor,
                        out,
                        &mut expected_actions,
                        &mut expected_events,
                    );
                    let reply = mgr
                        .send_command(BotCommand::Abort { handle, epoch })
                        .unwrap();
                    assert_eq!(
                        reply,
                        CommandReply::Stopped {
                            control_epoch: actor.control_epoch()
                        }
                    );
                }
            }
        }

        // Shutdown finalizes any remaining active bots cleanly, matching direct reset().
        for &id in &bot_ids {
            let handle = handles[&id];
            let actor = direct_actors.get_mut(&id).unwrap();
            let out = actor.reset();
            record_direct(
                id,
                handle,
                actor,
                out,
                &mut expected_actions,
                &mut expected_events,
            );
        }
        mgr.shutdown();

        let mut actual_actions: HashMap<u32, Vec<BotActionFrame>> = HashMap::new();
        for action in drain_all(&actions_rx) {
            assert_eq!(action.session_id, 1);
            actual_actions
                .entry(action.frame.bot_id)
                .or_default()
                .push(action.frame);
        }
        let mut actual_events: HashMap<u32, Vec<EngineEvent>> = HashMap::new();
        for ev in drain_all(&events_rx) {
            actual_events.entry(ev.bot_id.0).or_default().push(ev);
        }

        for &id in &bot_ids {
            assert_eq!(
                actual_actions.get(&id).cloned().unwrap_or_default(),
                expected_actions[&id],
                "action mismatch for bot {id} with {workers} workers"
            );
            assert_eq!(
                actual_events.remove(&id).unwrap_or_default(),
                expected_events[&id],
                "event mismatch for bot {id} with {workers} workers"
            );
        }
    }
}

#[test]
fn respawn_requires_current_dead_actor_and_a_fresh_live_tick_to_resume_control() {
    let (mut mgr, actions, events, _) = setup(1);
    let id = BotId(1);
    let handle = mgr.add_bot(id).unwrap();
    let epoch = mgr.query_epoch(id).unwrap();
    let start = |epoch| BotCommand::Start {
        handle,
        epoch,
        request: wait_req(10),
    };
    let observe = |tick, alive| {
        let mut input = state_input(1, tick, Advancement::Realtime);
        input.state.is_alive = alive;
        assert!(mgr.router().route_state(input));
        mgr.sync();
    };
    assert_eq!(
        mgr.request_respawn(handle, epoch),
        Err(RespawnError::NotObservedDead)
    );
    observe(1, true);
    assert_eq!(
        mgr.request_respawn(handle, epoch),
        Err(RespawnError::NotObservedDead)
    );
    mgr.send_command(start(epoch)).unwrap();
    mgr.router().route_events(damage_batch(1, 2));
    observe(2, false);
    observe(3, false);
    let death = events.try_recv().unwrap();
    assert_eq!(
        death.result.unwrap().status,
        OperationStatus::Interrupted(InterruptReason::Death)
    );
    assert!(events.try_recv().is_err());
    let dead = death.control_epoch;
    assert_eq!(
        mgr.request_respawn(handle, epoch),
        Err(RespawnError::StaleEpoch)
    );
    mgr.request_respawn(handle, dead).unwrap();
    let frames = drain_all(&actions);
    assert_eq!(frames.len(), 2);
    assert!(frames[0].frame.has_movement && frames[0].frame.forward == 0.0);
    assert_eq!(
        frames[1].frame,
        crate::control::BotActionBuilder::new(1).respawn().build()
    );
    observe(2, true); // Stale live state cannot reopen admission.
    assert_eq!(
        mgr.send_command(start(dead)),
        Err(CommandError::Start(StartError::Dead))
    );
    observe(4, true);
    let fresh = events.try_recv().unwrap();
    assert_eq!(fresh.reflex_started, Some(InterruptReason::Respawned));
    assert!(fresh.result.is_none());
    assert_eq!(fresh.actor_gen, handle.actor_gen);
    assert_eq!(
        mgr.send_command(start(dead)),
        Err(CommandError::Start(StartError::StaleEpoch))
    );
    mgr.send_command(start(fresh.control_epoch)).unwrap();
    mgr.remove_bot(id).unwrap();
    assert_eq!(
        mgr.request_respawn(handle, dead),
        Err(RespawnError::UnknownBot)
    );
    mgr.add_bot(id).unwrap();
    assert_eq!(
        mgr.request_respawn(handle, dead),
        Err(RespawnError::StaleActor)
    );
}

#[test]
fn stale_handle_and_epoch_rejected_without_mutating_replacement() {
    let (mut mgr, _actions_rx, events_rx, _) = setup(2);
    let router = mgr.router();

    let old = mgr.add_bot(BotId(7)).unwrap();
    router.route_state(state_input(7, 1, Advancement::Realtime));
    mgr.sync();
    let old_epoch = mgr.query_epoch(BotId(7)).unwrap();
    let CommandReply::Started {
        execution_id: old_exec,
        ..
    } = mgr
        .send_command(BotCommand::Start {
            handle: old,
            epoch: old_epoch,
            request: wait_req(5),
        })
        .unwrap()
    else {
        panic!("expected Started")
    };

    mgr.remove_bot(BotId(7)).unwrap();
    let removed_events = drain_all(&events_rx);
    assert_eq!(removed_events.len(), 1);
    assert_eq!(removed_events[0].actor_gen, old.actor_gen);
    assert_eq!(
        removed_events[0].result.unwrap().status,
        OperationStatus::Interrupted(InterruptReason::ControllerStop)
    );

    // Re-add the same BotId; actor-local epoch and execution sequence collide with old.
    let fresh = mgr.add_bot(BotId(7)).unwrap();
    assert_ne!(fresh.actor_gen, old.actor_gen);
    router.route_state(state_input(7, 1, Advancement::Realtime));
    mgr.sync();
    let fresh_epoch = mgr.query_epoch(BotId(7)).unwrap();
    assert_eq!(fresh_epoch, old_epoch);

    let CommandReply::Started {
        execution_id: fresh_exec,
        ..
    } = mgr
        .send_command(BotCommand::Start {
            handle: fresh,
            epoch: fresh_epoch,
            request: wait_req(3),
        })
        .unwrap()
    else {
        panic!("expected Started")
    };
    assert_eq!(fresh_exec, old_exec);

    // Every command carrying the old BotHandle must be rejected with StaleActor.
    assert_eq!(
        mgr.send_command(BotCommand::Start {
            handle: old,
            epoch: fresh_epoch,
            request: wait_req(1),
        }),
        Err(CommandError::StaleActor)
    );
    assert_eq!(
        mgr.send_command(BotCommand::Cancel {
            handle: old,
            epoch: fresh_epoch,
            execution_id: fresh_exec,
        }),
        Err(CommandError::StaleActor)
    );
    assert_eq!(
        mgr.send_command(BotCommand::Abort {
            handle: old,
            epoch: fresh_epoch,
        }),
        Err(CommandError::StaleActor)
    );

    // Replacement actor was not mutated and completes its Wait normally.
    router.route_state(state_input(7, 4, Advancement::Realtime));
    mgr.sync();
    let events = drain_all(&events_rx);
    assert_eq!(events.len(), 1);
    assert_eq!(events[0].actor_gen, fresh.actor_gen);
    assert_eq!(events[0].result.unwrap().status, OperationStatus::Completed);

    // Reset rotates epoch; old epoch is rejected by BotActor.
    mgr.reset_bot(BotId(7)).unwrap();
    mgr.sync();
    assert_eq!(
        mgr.send_command(BotCommand::Abort {
            handle: fresh,
            epoch: fresh_epoch,
        }),
        Err(CommandError::Abort(StopError::StaleEpoch))
    );
    mgr.shutdown();
}

struct GatedWorld {
    inner: SyntheticWorld,
    gate_armed: AtomicBool,
    gate: Mutex<(bool, bool)>, // (entered, released)
    gate_cv: Condvar,
    ticks_seen: AtomicUsize,
    saw_carried_inventory: AtomicBool,
}

impl GatedWorld {
    fn new() -> Self {
        Self {
            inner: SyntheticWorld::corridor(),
            gate_armed: AtomicBool::new(false),
            gate: Mutex::new((false, false)),
            gate_cv: Condvar::new(),
            ticks_seen: AtomicUsize::new(0),
            saw_carried_inventory: AtomicBool::new(false),
        }
    }

    fn arm_gate(&self) {
        let mut g = self.gate.lock().unwrap();
        *g = (false, false);
        self.gate_armed.store(true, Ordering::Release);
    }

    fn wait_until_entered(&self) {
        let mut g = self.gate.lock().unwrap();
        while !g.0 {
            g = self.gate_cv.wait(g).unwrap();
        }
    }

    fn release_gate(&self) {
        let mut g = self.gate.lock().unwrap();
        g.1 = true;
        self.gate_armed.store(false, Ordering::Release);
        self.gate_cv.notify_all();
    }
}

impl WorldProvider for GatedWorld {
    fn tick_actor(
        &self,
        actor: &mut BotActor,
        state: Box<BotTickState>,
        advancement: Advancement,
    ) -> RuntimeOutput {
        if self.gate_armed.load(Ordering::Acquire) {
            let mut g = self.gate.lock().unwrap();
            g.0 = true;
            self.gate_cv.notify_all();
            while !g.1 {
                g = self.gate_cv.wait(g).unwrap();
            }
        }
        self.ticks_seen.fetch_add(1, Ordering::AcqRel);
        if state.server_tick == 1010 && state.inventory.is_some() {
            self.saw_carried_inventory.store(true, Ordering::Release);
        }
        self.inner.tick_actor(actor, state, advancement)
    }
}

#[test]
fn coalescing_preserves_inventory_bounded_events_and_priority_cancel() {
    let (actions_tx, actions_rx) = mpsc::sync_channel(4096);
    let (events_tx, events_rx) = mpsc::sync_channel(4096);
    let world = Arc::new(GatedWorld::new());
    let mut mgr = BotManager::new(
        EngineConfig {
            workers: 1,
            max_pending_events_per_bot: 8,
        },
        Arc::clone(&world),
        actions_tx,
        events_tx,
    )
    .unwrap();
    let router = mgr.router();

    let handle = mgr.add_bot(BotId(1)).unwrap();
    router.route_state(state_input(1, 1, Advancement::Realtime));
    mgr.sync();
    let epoch = mgr.query_epoch(BotId(1)).unwrap();
    let CommandReply::Started { execution_id, .. } = mgr
        .send_command(BotCommand::Start {
            handle,
            epoch,
            request: wait_req(500),
        })
        .unwrap()
    else {
        panic!("expected Started")
    };
    drain_all(&actions_rx);
    drain_all(&events_rx);

    // Pause the single worker inside tick 2 while flooding states, events, and a Cancel.
    world.arm_gate();
    router.route_state(state_input(1, 2, Advancement::Realtime));
    world.wait_until_entered();

    // Flood 1,000 states: tick 11 carries inventory (hash 42), ticks 12..=1010 omit it with hash 42.
    for tick in 11..=1010 {
        let mut s = state_input(1, tick, Advancement::Realtime);
        s.state.inventory_hash = 42;
        if tick == 11 {
            s.state.inventory = Some(InventoryState {
                selected_slot: 3,
                ..Default::default()
            });
        }
        router.route_state(s);
    }

    // Flood 200 event batches (> cap of 8) with DamageTaken on batch #199.
    for i in 0..200u64 {
        let events = if i == 199 {
            vec![BotEvent {
                r#type: BotEventType::BotEventDamageTaken as i32,
                ..Default::default()
            }]
        } else {
            vec![BotEvent {
                r#type: BotEventType::BotEventChatReceived as i32,
                ..Default::default()
            }]
        };
        router.route_events(BotEventBatch {
            bot_id: 1,
            server_tick: 100 + i,
            events,
        });
    }

    // Spawn a thread to issue Cancel while the worker is still gated so Cancel sits in commands
    // alongside the 1,000 coalesced states.
    let cancel_thread = {
        let mgr_ref = &mgr;
        std::thread::scope(|s| {
            let t = s.spawn(move || {
                mgr_ref.send_command(BotCommand::Cancel {
                    handle,
                    epoch,
                    execution_id,
                })
            });
            let start = std::time::Instant::now();
            while mgr.worker_stats()[0].pending_commands == 0
                && start.elapsed() < Duration::from_secs(2)
            {
                std::thread::yield_now();
            }
            let queued = mgr.worker_stats()[0];
            world.release_gate();
            assert_eq!(queued.pending_commands, 1);
            assert_eq!(queued.pending_states, 1);
            assert_eq!(queued.peak_pending_states, 1);
            assert_eq!(queued.coalesced_states, 999);
            assert_eq!(queued.folded_event_batches, 192);
            t.join().unwrap()
        })
    };
    assert!(matches!(cancel_thread, Ok(CommandReply::Stopped { .. })));
    mgr.sync();

    // Only 3 ticks total ran: initial tick 1, gated tick 2, and ONE coalesced tick 1010.
    assert_eq!(world.ticks_seen.load(Ordering::Acquire), 3);
    let stats = mgr.worker_stats()[0];
    assert_eq!(stats.ticks, 3);
    assert_eq!((stats.pending_states, stats.pending_commands), (0, 0));
    assert!(stats.max_latency >= stats.max_service && !stats.max_service.is_zero());
    assert!(world.saw_carried_inventory.load(Ordering::Acquire));

    let events = drain_all(&events_rx);
    // Cancel ran BEFORE tick 1010 (so result is Cancelled, not Interrupted), AND tick 1010
    // still received the folded DamageTaken event!
    assert_eq!(events.len(), 2);
    assert_eq!(events[0].result.unwrap().status, OperationStatus::Cancelled);
    assert_eq!(events[1].reflex_started, Some(InterruptReason::DamageTaken));

    mgr.shutdown();
}

#[test]
fn disconnect_rotates_session_and_shutdown_is_idempotent() {
    let (mut mgr, actions_rx, events_rx, _) = setup(2);
    let router = mgr.router();
    let mut handles = Vec::new();
    for id in 1..=4 {
        let h = mgr.add_bot(BotId(id)).unwrap();
        handles.push(h);
        router.route_state(state_input(id, 1, Advancement::Realtime));
    }
    mgr.sync();
    for &h in &handles {
        let epoch = mgr.query_epoch(h.bot_id).unwrap();
        mgr.send_command(BotCommand::Start {
            handle: h,
            epoch,
            request: OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(0, 64, 2))),
        })
        .unwrap();
        router.route_state(state_input(h.bot_id.0, 2, Advancement::Realtime));
    }
    mgr.sync();

    let pre_disconnect_actions = drain_all(&actions_rx);
    assert_eq!(pre_disconnect_actions.len(), 4);
    assert!(pre_disconnect_actions.iter().all(|a| a.session_id == 1));
    drain_all(&events_rx);

    // Disconnect clears all bots without emitting stops to the dead connection.
    let next_session = mgr.on_disconnect().unwrap();
    assert_eq!(next_session, 2);
    assert_eq!(mgr.current_session(), 2);
    assert_eq!(mgr.worker_loads(), &[0, 0]);
    assert!(drain_all(&actions_rx).is_empty());

    let disconnect_events = drain_all(&events_rx);
    assert_eq!(disconnect_events.len(), 4);
    assert!(disconnect_events.iter().all(|e| {
        e.result.unwrap().status == OperationStatus::Interrupted(InterruptReason::ControllerStop)
    }));

    // Re-add bot 1 on the new session and confirm actions carry session_id == 2.
    let h1 = mgr.add_bot(BotId(1)).unwrap();
    router.route_state(state_input(1, 1, Advancement::Realtime));
    mgr.sync();
    let epoch = mgr.query_epoch(BotId(1)).unwrap();
    mgr.send_command(BotCommand::Start {
        handle: h1,
        epoch,
        request: wait_req(20),
    })
    .unwrap();

    // Shutdown finalizes active ops once and emits stop frames on session 2.
    mgr.shutdown();
    mgr.shutdown(); // idempotent

    let shutdown_actions = drain_all(&actions_rx);
    assert_eq!(shutdown_actions.len(), 1);
    assert_eq!(shutdown_actions[0].session_id, 2);
    let shutdown_events = drain_all(&events_rx);
    assert_eq!(shutdown_events.len(), 1);
    assert_eq!(
        shutdown_events[0].result.unwrap().status,
        OperationStatus::Interrupted(InterruptReason::ControllerStop)
    );

    // All mutating/command APIs reject cleanly after shutdown.
    assert_eq!(mgr.add_bot(BotId(9)), Err(EngineError::Shutdown));
    assert_eq!(mgr.remove_bot(BotId(1)), Err(EngineError::Shutdown));
    assert_eq!(mgr.reset_bot(BotId(1)), Err(EngineError::Shutdown));
    assert_eq!(mgr.on_disconnect(), Err(EngineError::Shutdown));
    assert_eq!(mgr.query_epoch(BotId(1)), Err(CommandError::Shutdown));
    assert_eq!(
        mgr.send_command(BotCommand::Abort { handle: h1, epoch }),
        Err(CommandError::Shutdown)
    );
}

#[test]
fn flood_disconnect_reuse_and_shutdown_with_one_slot_outputs() {
    let (atx, arx) = mpsc::sync_channel(1);
    let (etx, erx) = mpsc::sync_channel(1);
    let mut mgr = BotManager::new(
        EngineConfig::default(),
        Arc::new(SyntheticWorld::corridor()),
        atx,
        etx,
    )
    .unwrap();
    let router = mgr.router();
    let actions = std::thread::spawn(move || arx.into_iter().count());
    let events = std::thread::spawn(move || erx.into_iter().collect::<Vec<_>>());
    let mut expected = HashMap::new();
    for round in 1..=5 {
        let mut handles = Vec::new();
        for id in 1..=32 {
            let handle = mgr.add_bot(BotId(id)).unwrap();
            handles.push(handle);
            expected.insert(handle.actor_gen, handle.bot_id);
            assert!(router.route_state(state_input(id, 1, Advancement::Realtime)));
        }
        mgr.sync();
        for handle in handles {
            mgr.send_command(BotCommand::Start {
                handle,
                epoch: mgr.query_epoch(handle.bot_id).unwrap(),
                request: wait_req(1200),
            })
            .unwrap();
        }
        // No states while events pile up. Then route a burst of skipped ticks
        // concurrently with teardown and reuse the same ids next session.
        for tick in 2..=100 {
            for id in 1..=32 {
                assert!(router.route_events(damage_batch(id, tick)));
            }
        }
        std::thread::scope(|scope| {
            let (tx, rx) = mpsc::sync_channel(0);
            let r = router.clone();
            scope.spawn(move || {
                for tick in 101..=200 {
                    for id in 1..=32 {
                        r.route_state(state_input(id, tick, Advancement::Realtime));
                    }
                    if tick == 101 {
                        tx.send(()).unwrap();
                    }
                }
            });
            rx.recv().unwrap();
            if round == 5 {
                mgr.shutdown();
            } else {
                assert_eq!(mgr.on_disconnect().unwrap(), round + 1);
            }
        });
        assert!(!router.route_state(state_input(1, 201, Advancement::Realtime)));
    }
    assert!(actions.join().unwrap() >= 32);
    for ev in events.join().unwrap() {
        assert_eq!(expected.remove(&ev.actor_gen), Some(ev.bot_id));
        assert!(matches!(
            ev.result.unwrap().status,
            OperationStatus::Interrupted(
                InterruptReason::ControllerStop | InterruptReason::DamageTaken
            )
        ));
    }
    assert!(expected.is_empty());
}

#[test]
fn dropped_output_receivers_do_not_panic_workers() {
    let (mut mgr, actions_rx, events_rx, _) = setup(2);
    let router = mgr.router();
    drop(actions_rx);
    drop(events_rx);

    let h = mgr.add_bot(BotId(1)).unwrap();
    router.route_state(state_input(1, 1, Advancement::Realtime));
    mgr.sync();
    let epoch = mgr.query_epoch(BotId(1)).unwrap();
    mgr.send_command(BotCommand::Start {
        handle: h,
        epoch,
        request: wait_req(10),
    })
    .unwrap();
    router.route_state(state_input(1, 2, Advancement::Realtime));
    mgr.sync();
    mgr.shutdown();
}
