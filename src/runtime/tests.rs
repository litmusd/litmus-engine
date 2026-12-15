use super::*;
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;
use crate::operation::{MoveToRequest, OperationFailure, OperationRejection, OperationStatus};
use crate::vision::{BlockFace, HitGrid, NavCell, RayHit};

mod perception;
mod reflex;
mod stationary;

const GOAL: BlockPos = BlockPos::new(0, 64, 2);

fn request() -> OperationRequest {
    OperationRequest::MoveTo(MoveToRequest::walking(GOAL))
}

fn floor() -> HitGrid {
    let mut hits = HitGrid::new(1, 1);
    hits.as_mut_slice()[0] = RayHit {
        hit: true,
        face: BlockFace::PosY,
        block_y: 63,
        block_z: 2,
        ..RayHit::miss(10.0)
    };
    hits
}

fn corridor() -> Vec<(BlockPos, NavCell)> {
    (1..=2)
        .flat_map(|z| {
            [
                (BlockPos::new(0, 63, z), NavCell::Solid),
                (BlockPos::new(0, 64, z), NavCell::Passable),
                (BlockPos::new(0, 65, z), NavCell::Passable),
            ]
        })
        .collect()
}

fn view(tick: u64, z: i32, hits: &HitGrid) -> Observation<'_> {
    Observation {
        state: Box::new(BotTickState {
            bot_id: 1,
            server_tick: tick,
            x: 0.5,
            y: 64.0,
            z: f64::from(z) + 0.5,
            is_alive: true,
            on_ground: true,
            ..Default::default()
        }),
        hits,
        cells: &[],
        advancement: Advancement::Realtime,
    }
}

fn ready() -> BotActor {
    let mut actor = BotActor::new(BotId(1));
    assert_eq!(
        actor.tick(Observation {
            cells: &corridor(),
            ..view(10, 0, &floor())
        }),
        RuntimeOutput::default()
    );
    actor
}

#[test]
fn armed_preview_rechecks_fresh_hits_after_freeze_and_yields_to_reflexes() {
    let mut actor = ready();
    let run = || PreviewRun::Dynamic(MoveToRequest::walking(GOAL));
    actor.arm_preview(actor.control_epoch(), run()).unwrap();
    actor.tick(Observation {
        advancement: Advancement::Frozen,
        ..view(11, 0, &floor())
    });
    assert!(actor.preview_armed() && actor.active_execution().is_none());
    let rejected = actor.tick(view(12, 0, &HitGrid::new(1, 1)));
    assert_eq!(rejected, RuntimeOutput::default());
    assert_eq!(
        actor.take_preview_error(),
        Some(PreviewError::Rejected(StartError::Rejected(
            OperationRejection::TargetNotVisible
        )))
    );
    actor.arm_preview(actor.control_epoch(), run()).unwrap();
    let hits = floor();
    let mut wet = view(13, 0, &hits);
    wet.state.in_water = true;
    let emergency = actor.tick(wet);
    assert!(emergency.result.is_none() && emergency.control.unwrap().jump);
    assert!(actor.is_idle());
    actor.tick(view(14, 0, &floor()));
    assert_eq!(actor.tick(view(15, 0, &floor())), RuntimeOutput::default());
}

#[test]
fn fixed_preview_requires_original_start_and_uses_actor_cancellation() {
    use crate::nav::PathStep;
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let fixed = || PreviewRun::Fixed {
        start: BlockPos::new(0, 64, 0),
        target: GOAL,
        steps: vec![
            PathStep::MoveTo {
                target: BlockPos::new(0, 64, 1),
            },
            PathStep::MoveTo { target: GOAL },
        ],
        allow_water: false,
    };
    actor.arm_preview(epoch, fixed()).unwrap();
    assert_eq!(actor.tick(view(11, 1, &floor())), RuntimeOutput::default());
    assert_eq!(actor.take_preview_error(), Some(PreviewError::StartChanged));
    actor.arm_preview(epoch, fixed()).unwrap();
    assert!(actor.tick(view(12, 0, &floor())).control.unwrap().forward > 0.0);
    let id = actor.active_execution().unwrap();
    assert_eq!(id.sequence(), 1);
    assert_eq!(actor.follower().unwrap().steps().len(), 2);
    assert_stop(&actor.cancel_operation(epoch, id).unwrap());
    assert!(actor.follower().is_none());
}

#[test]
fn admission_uses_latest_hits_and_preserves_active_operation() {
    let mut actor = BotActor::new(BotId(1));
    let epoch = actor.control_epoch();
    assert!(actor.is_idle());
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::Rejected(OperationRejection::MissingObservation))
    );
    actor.tick(Observation {
        cells: &corridor(),
        ..view(1, 0, &floor())
    });
    actor.tick(Observation {
        advancement: Advancement::Frozen,
        ..view(2, 0, &HitGrid::new(1, 1))
    });
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::Rejected(OperationRejection::TargetNotVisible))
    );
    actor.tick(view(3, 0, &floor()));
    actor.start_operation(epoch, request()).unwrap();
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::Busy)
    );
    assert!(actor.tick(view(4, 0, &floor())).control.unwrap().forward > 0.0);
}

#[test]
fn replay_completes_once_even_after_losing_sight() {
    let replay = || {
        let mut actor = ready();
        let id = actor
            .start_operation(actor.control_epoch(), request())
            .unwrap();
        let blank = HitGrid::new(1, 1);
        let outputs = [0, 1, 1, 2, 2, 2]
            .into_iter()
            .enumerate()
            .map(|(i, z)| actor.tick(view(11 + i as u64, z, &blank)))
            .collect::<Vec<_>>();
        assert!(outputs[0].control.as_ref().unwrap().forward > 0.0);
        assert_eq!(
            outputs
                .iter()
                .filter_map(|o| o.result.map(|r| (r.execution_id, r.status)))
                .collect::<Vec<_>>(),
            [(id, OperationStatus::Completed)]
        );
        let stop = outputs
            .iter()
            .find(|o| o.result.is_some())
            .unwrap()
            .control
            .as_ref()
            .unwrap();
        assert!(stop.has_movement && stop.forward == 0.0);
        assert!(actor.is_idle());
        assert_eq!(outputs.last().unwrap(), &RuntimeOutput::default());
        outputs
    };
    assert_eq!(replay(), replay());
}

#[test]
fn unreachable_after_admission_fails_once() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let id = actor.start_operation(epoch, request()).unwrap();
    let out = actor.tick(Observation {
        cells: &[(BlockPos::new(0, 63, 1), NavCell::Passable)],
        ..view(11, 0, &floor())
    });
    assert!(matches!(
        out.result.map(|r| r.status),
        Some(OperationStatus::Failed(OperationFailure::NoReachablePath(
            _
        )))
    ));
    assert_eq!(out.control.unwrap().forward, 0.0);
    assert_eq!(actor.tick(view(12, 0, &floor())), RuntimeOutput::default());
    assert_eq!(
        actor.cancel_operation(epoch, id),
        Err(CancelError::ExecutionMismatch)
    );
    assert!(actor.is_idle());
}

#[test]
fn stale_and_foreign_inputs_cannot_replace_knowledge_or_advance_time() {
    let mut actor = ready();
    for (id, tick) in [(1, 10), (1, 9), (2, 999)] {
        let blank = HitGrid::new(1, 1);
        let mut input = view(tick, 0, &blank);
        input.state.bot_id = id;
        input.cells = &[(GOAL, NavCell::Solid)];
        assert_eq!(actor.tick(input), RuntimeOutput::default());
    }
    actor
        .start_operation(actor.control_epoch(), request())
        .unwrap();
    assert!(actor.tick(view(11, 0, &floor())).control.unwrap().forward > 0.0);
    assert_eq!(actor.tick(view(11, 0, &floor())), RuntimeOutput::default());
}

#[test]
fn clock_anchors_at_admission_and_charges_skips_not_pauses() {
    let mut actor = ready();
    let hits = floor();
    actor.tick(Observation {
        advancement: Advancement::Frozen,
        ..view(800, 0, &hits)
    });
    let mut req = MoveToRequest::walking(GOAL);
    req.timeout_ticks = 4;
    actor
        .start_operation(actor.control_epoch(), OperationRequest::MoveTo(req))
        .unwrap();
    assert_eq!(
        actor.tick(Observation {
            advancement: Advancement::Frozen,
            ..view(900, 0, &hits)
        }),
        RuntimeOutput::default()
    );
    let step = actor.tick(Observation {
        advancement: Advancement::Step,
        ..view(950, 0, &hits)
    });
    assert!(step.control.unwrap().forward > 0.0);
    assert!(actor.tick(view(952, 0, &hits)).control.unwrap().forward > 0.0);
    assert_eq!(
        actor.tick(view(953, 0, &hits)).result.map(|r| r.status),
        Some(OperationStatus::Failed(OperationFailure::Timeout))
    );
}

#[test]
fn actors_do_not_share_fog_or_execution() {
    let mut a = ready();
    let mut b = BotActor::new(BotId(2));
    let hits = floor();
    let mut input = view(10, 0, &hits);
    input.state.bot_id = 2;
    b.tick(input);
    a.start_operation(a.control_epoch(), request()).unwrap();
    assert_eq!(
        b.start_operation(b.control_epoch(), request()),
        Err(StartError::Rejected(OperationRejection::TargetNotStandable))
    );
    assert!(b.is_idle());
    assert_eq!(a.tick(view(11, 0, &hits)).control.unwrap().bot_id, 1);
}

fn assert_stop(output: &RuntimeOutput) {
    use crate::ipc::proto::v1::HeldActionMode;
    let frame = output.control.as_ref().unwrap();
    assert_eq!(frame.bot_id, 1);
    assert!(frame.has_movement && !frame.jump && !frame.sprint && !frame.sneak);
    assert_eq!((frame.forward, frame.strafe), (0.0, 0.0));
    assert_eq!(frame.attack_mode, HeldActionMode::HeldActionNone as i32);
    assert_eq!(frame.use_mode, HeldActionMode::HeldActionNone as i32);
}

#[test]
fn delayed_cancel_cannot_stop_a_successor_in_the_same_epoch() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let first = actor.start_operation(epoch, request()).unwrap();
    for (n, z) in [0, 1, 1, 2, 2].into_iter().enumerate() {
        actor.tick(view(11 + n as u64, z, &floor()));
    }
    let next = actor.start_operation(epoch, request()).unwrap();
    assert!(next.1 > first.1);
    assert_eq!(
        actor.cancel_operation(epoch, first),
        Err(CancelError::ExecutionMismatch)
    );
    assert_eq!(actor.active_execution(), Some(next));
    assert_eq!(
        actor
            .tick(view(16, 2, &floor()))
            .result
            .unwrap()
            .execution_id,
        next
    );
    assert_eq!(actor.control_epoch(), epoch);
}

#[test]
fn cancel_is_immediate_while_frozen_and_invalidates_old_commands() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let id = actor.start_operation(epoch, request()).unwrap();
    assert!(actor.tick(view(11, 0, &floor())).control.unwrap().forward > 0.0);
    actor.tick(Observation {
        advancement: Advancement::Frozen,
        ..view(900, 0, &floor())
    });
    let stopped = actor.cancel_operation(epoch, id).unwrap();
    assert_stop(&stopped);
    assert_eq!(
        stopped.result,
        Some(OperationResult {
            bot_id: actor.id(),
            execution_id: id,
            status: OperationStatus::Cancelled,
            server_tick: 900
        })
    );
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::StaleEpoch)
    );
    let current = actor.control_epoch();
    let next = actor.start_operation(current, request()).unwrap();
    assert_eq!(
        actor.cancel_operation(epoch, next),
        Err(CancelError::StaleEpoch)
    );
    assert_eq!(actor.abort_control_epoch(epoch), Err(StopError::StaleEpoch));
    assert_eq!(actor.active_execution(), Some(next));
    assert_eq!(actor.tick(view(900, 0, &floor())), RuntimeOutput::default());
    assert!(actor.tick(view(901, 0, &floor())).control.unwrap().forward > 0.0);
}

#[test]
fn cancel_during_replanning_never_resumes() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let id = actor.start_operation(epoch, request()).unwrap();
    assert!(actor.tick(view(11, 0, &floor())).control.unwrap().forward > 0.0);
    let obstacle = BlockPos::new(0, 65, 1);
    let out = actor.tick(Observation {
        cells: &[(obstacle, NavCell::Solid)],
        ..view(12, 0, &floor())
    });
    assert_stop(&out);
    assert!(out.result.is_none());
    let cancel = actor.cancel_operation(epoch, id).unwrap();
    assert_stop(&cancel);
    assert_eq!(cancel.result.unwrap().status, OperationStatus::Cancelled);
    assert_eq!(
        actor.tick(Observation {
            cells: &corridor(),
            ..view(13, 0, &floor())
        }),
        RuntimeOutput::default()
    );
}

#[test]
fn epoch_abort_handles_idle_and_active_without_forgetting_terrain() {
    let mut actor = ready();
    let before = actor.control_epoch();
    let idle = actor.abort_control_epoch(before).unwrap();
    assert_stop(&idle);
    assert_eq!(idle.result, None);
    let epoch = actor.control_epoch();
    assert_ne!(epoch, before);
    let id = actor.start_operation(epoch, request()).unwrap();
    let active = actor.abort_control_epoch(epoch).unwrap();
    assert_stop(&active);
    let result = active.result.unwrap();
    assert_eq!(
        (result.execution_id, result.status),
        (id, OperationStatus::Cancelled)
    );
    assert_ne!(actor.control_epoch(), epoch);
    assert_eq!(actor.tick(view(11, 0, &floor())), RuntimeOutput::default());
}

#[test]
fn reset_forgets_observations_but_not_identity() {
    use crate::operation::InterruptReason;
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let first = actor.start_operation(epoch, request()).unwrap();
    actor.tick(view(11, 0, &floor()));
    let out = actor.reset();
    assert_stop(&out);
    assert_eq!(
        out.result,
        Some(OperationResult {
            bot_id: BotId(1),
            execution_id: first,
            status: OperationStatus::Interrupted(InterruptReason::ControllerStop),
            server_tick: 11
        })
    );
    assert_ne!(actor.control_epoch(), epoch);
    let again = actor.reset();
    assert_stop(&again);
    assert!(again.result.is_none());
    let current = actor.control_epoch();
    assert_eq!(
        actor.start_operation(current, request()),
        Err(StartError::Rejected(OperationRejection::MissingObservation))
    );
    actor.tick(view(1, 0, &floor()));
    assert_eq!(
        actor.start_operation(current, request()),
        Err(StartError::Rejected(OperationRejection::TargetNotStandable))
    );
    actor.tick(Observation {
        cells: &corridor(),
        ..view(2, 0, &floor())
    });
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::StaleEpoch)
    );
    let second = actor.start_operation(current, request()).unwrap();
    assert!(second.1 > first.1);
    assert!(actor.tick(view(3, 0, &floor())).control.unwrap().forward > 0.0);
}

#[test]
fn commands_are_scoped_to_their_bot() {
    let mut a = ready();
    let mut b = BotActor::new(BotId(2));
    let hits = floor();
    let mut state = view(10, 0, &hits);
    state.state.bot_id = 2;
    b.tick(Observation {
        cells: &corridor(),
        ..state
    });
    assert_eq!(
        a.start_operation(b.control_epoch(), request()),
        Err(StartError::StaleEpoch)
    );
    let id = a.start_operation(a.control_epoch(), request()).unwrap();
    let foreign = b.start_operation(b.control_epoch(), request()).unwrap();
    assert_eq!(
        a.cancel_operation(a.control_epoch(), foreign),
        Err(CancelError::ExecutionMismatch)
    );
    assert_eq!(a.active_execution(), Some(id));
}
