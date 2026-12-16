use super::*;
use crate::engine::output::{DispatchError, PendingControl};
use crate::nav::BlockPos;
use crate::operation::{InterruptReason, MoveToRequest};
use crate::vision::{BlockFace, NavCell, RayHit};

fn moving(slot: &mut ActorSlot) -> (ExecutionRef, PendingControl) {
    let mut hits = HitGrid::new(1, 1);
    hits.as_mut_slice()[0] = RayHit {
        hit: true,
        face: BlockFace::PosY,
        block_y: 63,
        block_z: 2,
        ..RayHit::miss(8.)
    };
    let cells: Vec<_> = (1..=2)
        .flat_map(|z| {
            [
                (BlockPos::new(0, 63, z), NavCell::Solid),
                (BlockPos::new(0, 64, z), NavCell::Passable),
                (BlockPos::new(0, 65, z), NavCell::Passable),
            ]
        })
        .collect();
    slot.synthetic(input(slot.key(), 100, Realtime), &hits, &cells)
        .unwrap();
    let id = start(
        slot,
        OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(0, 64, 2))),
    );
    (id, advance(slot, 101).control.unwrap())
}

#[test]
fn movement_survives_observation_but_not_frozen_cancellation() {
    let mut slot = slot();
    let (id, first) = moving(&mut slot);
    let pending = advance(&mut slot, 102).control.unwrap();
    let frame = first.validate_for_dispatch(Some(&slot)).unwrap();
    assert!(frame.has_movement && frame.forward > 0.);
    slot.synthetic(input(slot.key(), 103, Frozen), &HitGrid::new(1, 1), &[])
        .unwrap();
    let token = slot.decision_token();
    let CommandReply::Output(out) = slot.command(Cancel(token, id)).unwrap() else {
        panic!()
    };
    assert_eq!(
        pending.validate_for_dispatch(Some(&slot)),
        Err(DispatchError::RevokedEpoch)
    );
    let stop = out
        .control
        .unwrap()
        .validate_for_dispatch(Some(&slot))
        .unwrap();
    assert!(stop.has_movement && !stop.jump && !stop.sprint && !stop.sneak);
    assert_eq!((stop.forward, stop.strafe), (0., 0.));
    assert_eq!(out.actor, id.actor());
    let result = out.result.unwrap();
    assert_eq!(result.execution_id, id.execution());
    assert_eq!(result.status, OperationStatus::Cancelled);
    assert_eq!(
        slot.command(Cancel(token, id)),
        Err(CommandError::Cancel(CancelError::StaleEpoch))
    );
    assert_eq!(
        advance(&mut slot, 104),
        RoutedOutput::new(slot.decision_token(), RuntimeOutput::default())
    );
}

#[test]
fn replacement_rejects_movement_and_stop_but_keeps_original_result() {
    let mut ids = IdentityIssuer::default();
    let session = ids.session().unwrap();
    let key = ids.actor(session, BotId(7)).unwrap();
    for (next, reason) in [
        (
            ids.actor(session, key.bot()).unwrap(),
            RouteError::ObsoleteActorLifetime,
        ),
        (
            key.with_session(ids.session().unwrap()),
            RouteError::ObsoleteSession,
        ),
        (ids.actor(session, BotId(8)).unwrap(), RouteError::WrongBot),
    ] {
        let mut old = ActorSlot::new(key);
        let (id, movement) = moving(&mut old);
        let CommandReply::Output(out) = old.command(Cancel(old.decision_token(), id)).unwrap()
        else {
            panic!()
        };
        drop(old);
        let replacement = ActorSlot::new(next);
        for control in [movement, out.control.unwrap()] {
            assert_eq!(
                control.validate_for_dispatch(Some(&replacement)),
                Err(DispatchError::Route(reason))
            );
        }
        assert_eq!(out.actor, key);
        let result = out.result.unwrap();
        assert_eq!(result.execution_id, id.execution());
        assert_eq!(result.status, OperationStatus::Cancelled);
    }
}

#[test]
fn missing_owner_or_foreign_frame_fails_closed() {
    let mut slot = slot();
    let (_, frame) = moving(&mut slot);
    assert_eq!(
        frame.validate_for_dispatch(None),
        Err(DispatchError::MissingAuthority)
    );
    let out = RoutedOutput::new(
        slot.decision_token(),
        RuntimeOutput {
            control: Some(crate::ipc::proto::v1::BotActionFrame {
                bot_id: 8,
                ..Default::default()
            }),
            ..Default::default()
        },
    );
    assert_eq!(
        out.control.unwrap().validate_for_dispatch(Some(&slot)),
        Err(DispatchError::Route(RouteError::PayloadBotMismatch))
    );
}

#[test]
fn ordered_damage_preempts_movement_and_preserves_report() {
    let mut slot = slot();
    let (id, frame) = moving(&mut slot);
    let token = slot.decision_token();
    slot.ingest_events(damage(slot.key(), 102)).unwrap();
    let out = advance(&mut slot, 105);
    assert_eq!(
        frame.validate_for_dispatch(Some(&slot)),
        Err(DispatchError::RevokedEpoch)
    );
    assert_eq!(out.reflex_started, Some(InterruptReason::DamageTaken));
    assert!(out.reflex_report.is_some());
    assert_eq!(out.result.unwrap().execution_id, id.execution());
    assert_eq!(
        out.result.unwrap().status,
        OperationStatus::Interrupted(InterruptReason::DamageTaken)
    );
    out.control
        .unwrap()
        .validate_for_dispatch(Some(&slot))
        .unwrap();
    assert_eq!(
        slot.command(Start(token, wait())),
        Err(CommandError::Start(StartError::StaleEpoch))
    );
}

#[test]
fn abort_does_not_override_recovery() {
    let mut slot = slot();
    let wet = |key, tick| {
        let mut state = input(key, tick, Realtime);
        state.payload.state.in_water = true;
        state.payload.state.air = 40;
        state
    };
    let hits = HitGrid::new(1, 1);
    for tick in [100, 101] {
        let out = slot.synthetic(wet(slot.key(), tick), &hits, &[]).unwrap();
        assert!(
            out.control
                .unwrap()
                .validate_for_dispatch(Some(&slot))
                .unwrap()
                .jump
        );
        if tick == 100 {
            let CommandReply::Output(abort) = slot.command(Abort(slot.decision_token())).unwrap()
            else {
                panic!()
            };
            assert!(abort.control.is_none() && abort.result.is_none());
        }
    }
}
