use super::identity::IdentityIssuer;
use super::output::RoutedOutput;
use super::slot::{ActorSlot, CommandReply};
use super::*;
use crate::ipc::proto::v1::{BotEvent, BotEventBatch, BotEventType, BotTickState};
use crate::operation::{OperationStatus, WaitRequest};
use crate::runtime::*;
use crate::vision::HitGrid;
use ActorCommand::*;
use Advancement::*;

mod dispatch;

fn slot() -> ActorSlot {
    let mut ids = IdentityIssuer::default();
    let session = ids.session().unwrap();
    ActorSlot::new(ids.actor(session, BotId(7)).unwrap())
}

pub(super) fn input(key: ActorKey, tick: u64, advancement: Advancement) -> Routed<StateInput> {
    Routed {
        key,
        payload: StateInput {
            advancement,
            state: Box::new(BotTickState {
                bot_id: key.bot().0,
                server_tick: tick,
                x: 0.5,
                y: 64.,
                z: 0.5,
                is_alive: true,
                on_ground: true,
                health: 20.,
                air: 300,
                ..Default::default()
            }),
        },
    }
}

pub(super) fn damage(key: ActorKey, tick: u64) -> Routed<BotEventBatch> {
    Routed {
        key,
        payload: BotEventBatch {
            bot_id: key.bot().0,
            server_tick: tick,
            events: vec![BotEvent {
                r#type: BotEventType::BotEventDamageTaken as i32,
                ..Default::default()
            }],
        },
    }
}

fn advance(slot: &mut ActorSlot, tick: u64) -> RoutedOutput {
    slot.synthetic(input(slot.key(), tick, Realtime), &HitGrid::new(1, 1), &[])
        .unwrap()
}

pub(super) fn wait() -> OperationRequest {
    OperationRequest::Wait(WaitRequest { ticks: 3 })
}

fn start(slot: &mut ActorSlot, request: OperationRequest) -> ExecutionRef {
    let CommandReply::Started(id) = slot.command(Start(slot.decision_token(), request)).unwrap()
    else {
        panic!()
    };
    id
}

#[test]
fn owned_messages_and_worker_local_world() {
    fn owned<T: Send + 'static>() {}
    owned::<ActorSlot>();
    owned::<ActorCommand>();
    owned::<CommandReply>();
    owned::<Routed<BotEventBatch>>();
    owned::<Routed<StateInput>>();
    owned::<RoutedOutput>();
    let _: fn(
        &mut ActorSlot,
        Routed<StateInput>,
        &WorldView<'_>,
    ) -> Result<RoutedOutput, RouteError> = ActorSlot::tick_world;
}

#[test]
fn routed_wait_matches_direct_execution() {
    let mut slot = slot();
    let key = slot.key();
    let mut direct = BotActor::new(key.bot());
    let hits = HitGrid::new(1, 1);
    let mut id = None;
    for tick in 100..=104 {
        let state = input(key, tick, Realtime).payload.state;
        let expected = direct.tick(Observation {
            state,
            hits: &hits,
            cells: &[],
            advancement: Realtime,
        });
        let out = advance(&mut slot, tick);
        assert_eq!(out.actor, key);
        assert_eq!(slot.decision_token().epoch(), direct.control_epoch());
        assert_eq!(out, RoutedOutput::new(slot.decision_token(), expected));
        if tick == 100 {
            let accepted = start(&mut slot, wait());
            assert_eq!(accepted.actor(), key);
            assert_eq!(
                accepted.execution(),
                direct
                    .start_operation(direct.control_epoch(), wait())
                    .unwrap()
            );
            id = Some(accepted.execution());
            assert_eq!(
                slot.command(Start(slot.decision_token(), wait())),
                Err(CommandError::Start(StartError::Busy))
            );
        }
        if tick == 103 {
            let result = out.result.unwrap();
            assert_eq!(Some(result.execution_id), id);
            assert_eq!(result.status, OperationStatus::Completed);
        } else {
            assert!(out.result.is_none());
        }
    }
}

#[test]
fn foreign_inputs_cannot_mutate_replacement_or_queue_damage() {
    let mut ids = IdentityIssuer::default();
    let session = ids.session().unwrap();
    let old = ids.actor(session, BotId(7)).unwrap();
    let current = ids.actor(session, BotId(7)).unwrap();
    let mut slot = ActorSlot::new(current);
    advance(&mut slot, 100);
    let active = start(&mut slot, wait());
    let token = slot.decision_token();
    for (key, error) in [
        (old, RouteError::ObsoleteActorLifetime),
        (
            current.with_session(ids.session().unwrap()),
            RouteError::ObsoleteSession,
        ),
        (ids.actor(session, BotId(8)).unwrap(), RouteError::WrongBot),
    ] {
        let mut other = ActorSlot::new(key);
        advance(&mut other, 100);
        let target = start(&mut other, wait());
        let stale = other.decision_token();
        if key.bot() == current.bot() {
            assert_eq!(target.execution(), active.execution());
            assert_eq!(stale.epoch(), token.epoch());
        }
        for cmd in [
            Start(stale, wait()),
            Abort(stale),
            Cancel(stale, target),
            Cancel(token, target),
            Cancel(stale, active),
        ] {
            assert_eq!(slot.command(cmd), Err(CommandError::Route(error)));
        }
        assert_eq!(slot.reset(key), Err(error));
        assert_eq!(slot.ingest_events(damage(key, 101)), Err(error));
        assert_eq!(
            slot.synthetic(input(key, 500, Realtime), &HitGrid::new(1, 1), &[]),
            Err(error)
        );
    }
    let mut event = damage(current, 101);
    event.payload.bot_id = 8;
    assert_eq!(
        slot.ingest_events(event),
        Err(RouteError::PayloadBotMismatch)
    );
    let mut state = input(current, 500, Realtime);
    state.payload.state.bot_id = 8;
    assert_eq!(
        slot.synthetic(state, &HitGrid::new(1, 1), &[]),
        Err(RouteError::PayloadBotMismatch)
    );
    assert_eq!(token, slot.decision_token());
    let result = advance(&mut slot, 103).result.unwrap();
    assert_eq!(result.execution_id, active.execution());
    assert_eq!(result.status, OperationStatus::Completed);
}

#[test]
fn direct_and_routed_transitions_match_field_for_field() {
    let mut slot = slot();
    let key = slot.key();
    let mut direct = BotActor::new(key.bot());
    let hits = HitGrid::new(1, 1);
    let compare =
        |slot: &ActorSlot, direct: &BotActor, out: RoutedOutput, expected: RuntimeOutput| {
            assert_eq!(slot.decision_token().epoch(), direct.control_epoch());
            assert_eq!(out.actor, key);
            assert_eq!(
                out.control
                    .map(|c| c.validate_for_dispatch(Some(slot)).unwrap()),
                expected.control
            );
            assert_eq!(out.result, expected.result);
            assert_eq!(out.reflex_started, expected.reflex_started);
            assert_eq!(out.reflex_report, expected.reflex_report);
            assert_eq!(out.scan_summary, expected.scan_summary);
        };
    for (tick, mode) in [
        (1, Realtime),
        (30, Frozen),
        (40, Step),
        (42, Realtime),
        (43, Realtime),
    ] {
        if tick == 42 {
            let batch = damage(key, 41);
            direct.ingest_events(&batch.payload);
            slot.ingest_events(batch).unwrap();
        }
        let state = input(key, tick, mode).payload.state;
        let expected = direct.tick(Observation {
            state,
            advancement: mode,
            hits: &hits,
            cells: &[],
        });
        let out = slot.synthetic(input(key, tick, mode), &hits, &[]).unwrap();
        compare(&slot, &direct, out, expected);
        if tick == 1 || tick == 43 {
            let id = start(&mut slot, wait());
            let raw = direct
                .start_operation(direct.control_epoch(), wait())
                .unwrap();
            assert_eq!(id.execution(), raw);
            if tick == 43 {
                let CommandReply::Output(out) =
                    slot.command(Cancel(slot.decision_token(), id)).unwrap()
                else {
                    panic!()
                };
                let expected = direct
                    .cancel_operation(direct.control_epoch(), raw)
                    .unwrap();
                compare(&slot, &direct, out, expected);
            }
        }
    }
    let out = slot.reset(key).unwrap();
    let expected = direct.reset();
    compare(&slot, &direct, out, expected);
}

#[test]
fn delayed_decision_freeze_step_gap_and_reset() {
    let mut slot = slot();
    let key = slot.key();
    advance(&mut slot, 100);
    let token = slot.decision_token();
    advance(&mut slot, 101);
    advance(&mut slot, 102);
    let CommandReply::Started(first) = slot.command(Start(token, wait())).unwrap() else {
        panic!()
    };
    for (tick, mode) in [(400, Frozen), (405, Step), (405, Realtime), (404, Realtime)] {
        assert!(
            slot.synthetic(input(key, tick, mode), &HitGrid::new(1, 1), &[])
                .unwrap()
                .result
                .is_none()
        );
    }
    assert_eq!(
        advance(&mut slot, 407).result.unwrap().status,
        OperationStatus::Completed
    );
    let second = start(&mut slot, wait());
    assert_eq!(
        slot.command(Cancel(token, first)),
        Err(CommandError::Cancel(CancelError::ExecutionMismatch))
    );
    assert_eq!(
        slot.reset(key).unwrap().result.unwrap().execution_id,
        second.execution()
    );
    assert_eq!(
        slot.command(Start(token, wait())),
        Err(CommandError::Start(StartError::StaleEpoch))
    );
    assert_eq!(
        slot.command(Abort(token)),
        Err(CommandError::Abort(StopError::StaleEpoch))
    );
    advance(&mut slot, 1);
    let third = start(&mut slot, wait());
    assert_eq!(third.actor(), key);
    assert_eq!(third.execution().sequence(), 3);
}
