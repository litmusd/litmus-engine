use super::*;
use crate::ipc::proto::v1::BotTickState;
use crate::nav::BlockPos;
use crate::operation::{MoveToRequest, OperationFailure, OperationRejection, OperationStatus};
use crate::vision::{BlockFace, HitGrid, NavCell, RayHit};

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
        TickOutput::default()
    );
    actor
}

#[test]
fn admission_uses_latest_hits_and_preserves_active_operation() {
    let mut actor = BotActor::new(BotId(1));
    assert!(actor.is_idle());
    assert_eq!(
        actor.start_operation(request()),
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
        actor.start_operation(request()),
        Err(StartError::Rejected(OperationRejection::TargetNotVisible))
    );
    actor.tick(view(3, 0, &floor()));
    actor.start_operation(request()).unwrap();
    assert_eq!(actor.start_operation(request()), Err(StartError::Busy));
    assert!(actor.tick(view(4, 0, &floor())).control.unwrap().forward > 0.0);
}

#[test]
fn replay_completes_once_even_after_losing_sight() {
    let replay = || {
        let mut actor = ready();
        actor.start_operation(request()).unwrap();
        let blank = HitGrid::new(1, 1);
        let outputs = [0, 1, 1, 2, 2, 2]
            .into_iter()
            .enumerate()
            .map(|(i, z)| actor.tick(view(11 + i as u64, z, &blank)))
            .collect::<Vec<_>>();
        assert!(outputs[0].control.as_ref().unwrap().forward > 0.0);
        assert_eq!(
            outputs.iter().filter_map(|o| o.result).collect::<Vec<_>>(),
            [OperationStatus::Completed]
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
        assert_eq!(outputs.last().unwrap(), &TickOutput::default());
        outputs
    };
    assert_eq!(replay(), replay());
}

#[test]
fn unreachable_after_admission_fails_once() {
    let mut actor = ready();
    actor.start_operation(request()).unwrap();
    let out = actor.tick(Observation {
        cells: &[(BlockPos::new(0, 63, 1), NavCell::Passable)],
        ..view(11, 0, &floor())
    });
    assert!(matches!(
        out.result,
        Some(OperationStatus::Failed(OperationFailure::NoReachablePath(
            _
        )))
    ));
    assert_eq!(out.control.unwrap().forward, 0.0);
    assert_eq!(actor.tick(view(12, 0, &floor())), TickOutput::default());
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
        assert_eq!(actor.tick(input), TickOutput::default());
    }
    actor.start_operation(request()).unwrap();
    assert!(actor.tick(view(11, 0, &floor())).control.unwrap().forward > 0.0);
    assert_eq!(actor.tick(view(11, 0, &floor())), TickOutput::default());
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
        .start_operation(OperationRequest::MoveTo(req))
        .unwrap();
    assert_eq!(
        actor.tick(Observation {
            advancement: Advancement::Frozen,
            ..view(900, 0, &hits)
        }),
        TickOutput::default()
    );
    let step = actor.tick(Observation {
        advancement: Advancement::Step,
        ..view(950, 0, &hits)
    });
    assert!(step.control.unwrap().forward > 0.0);
    assert!(actor.tick(view(952, 0, &hits)).control.unwrap().forward > 0.0);
    assert_eq!(
        actor.tick(view(953, 0, &hits)).result,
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
    a.start_operation(request()).unwrap();
    assert_eq!(
        b.start_operation(request()),
        Err(StartError::Rejected(OperationRejection::TargetNotStandable))
    );
    assert!(b.is_idle());
    assert_eq!(a.tick(view(11, 0, &hits)).control.unwrap().bot_id, 1);
}
