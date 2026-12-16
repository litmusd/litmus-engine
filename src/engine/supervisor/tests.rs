use super::*;
mod drain;
use crate::engine::tests::{damage, input, wait};
use crate::operation::{InterruptReason, OperationStatus};
use crate::runtime::Advancement::Realtime;
use crate::vision::HitGrid;
use lifecycle::Stop;

fn running(
    s: &mut Supervisor,
    owners: &mut Owners,
    bot: u32,
) -> (InputRoute, crate::engine::ExecutionRef) {
    let reg = s.register(owners, BotId(bot)).unwrap();
    let route = s.route(reg.key, true).unwrap();
    tick(s, owners, route, 1).unwrap();
    let token = s.decision(owners, reg.key).unwrap();
    let CommandReply::Started(id) = s
        .command(owners, ActorCommand::Start(token, wait()))
        .unwrap()
    else {
        panic!()
    };
    (route, id)
}

#[test]
fn suspension_and_reset_reject_old_inputs_and_replies() {
    let (mut s, mut owners) = setup(1);
    let (old, id) = running(&mut s, &mut owners, 7);
    let key = id.actor();
    let first = s.suspend(&mut owners, key).unwrap().unwrap();
    assert_eq!(first.stop, Stop::HandedOff);
    assert_eq!(first.output.result.unwrap().execution_id, id.execution());
    assert!(s.suspend(&mut owners, key).unwrap().is_none());
    assert_eq!(tick(&mut s, &mut owners, old, 2), Err(Error::Suspended));
    assert!(s.reset(&mut owners, key).unwrap().output.result.is_none());
    assert_eq!(s.decision(&owners, key), Err(Error::Suspended));
    s.resume(key).unwrap();
    assert_eq!(s.resume(key), Err(Error::InvalidTransition));
    assert_eq!(
        s.registry.acknowledge_reset(old, Lifecycle::Suspended),
        Err(Error::StaleReply)
    );
    assert_eq!(tick(&mut s, &mut owners, old, 500), Err(Error::StaleInput));
    assert_eq!(
        s.events(&mut owners, old, damage(key, 1).payload),
        Err(Error::StaleInput)
    );
    assert!(matches!(owners.input(old), Err(Error::StaleInput)));
    assert_eq!(s.decision(&owners, key), Err(Error::AwaitingObservation));
    let route = s.route(key, true).unwrap();
    assert_eq!(route.registration, old.registration);
    assert!(
        tick(&mut s, &mut owners, route, 1)
            .unwrap()
            .reflex_started
            .is_none()
    );
    let token = s.decision(&owners, key).unwrap();
    let CommandReply::Started(next) = s
        .command(&mut owners, ActorCommand::Start(token, wait()))
        .unwrap()
    else {
        panic!()
    };
    assert_eq!(next.execution().sequence(), 2);
    assert_eq!(
        s.reset(&mut owners, key)
            .unwrap()
            .output
            .result
            .unwrap()
            .execution_id,
        next.execution()
    );
    assert_eq!(tick(&mut s, &mut owners, route, 2), Err(Error::StaleInput));
}

#[test]
fn failed_retirement_keeps_reservation_and_never_repeats_finalization() {
    let (mut s, mut owners) = setup(2);
    let (route, id) = running(&mut s, &mut owners, 7);
    let key = id.actor();
    let old = tick(&mut s, &mut owners, route, 2)
        .unwrap()
        .control
        .unwrap();
    owners.refuse_retire = Some(key.bot());
    let removal = s.remove(&mut owners, key).unwrap();
    assert_eq!(removal.retired, Err(Error::OwnerFailure));
    let out = removal.final_output.unwrap();
    assert_eq!(out.stop, Stop::HandedOff);
    assert_eq!(
        out.output.result.unwrap().status,
        OperationStatus::Interrupted(InterruptReason::ControllerStop)
    );
    assert_eq!(
        s.register(&mut owners, key.bot()),
        Err(Error::AlreadyRegistered)
    );
    assert_eq!(s.decision(&owners, key), Err(Error::TransitionInProgress));
    owners.refuse_retire = None;
    let retry = s.remove(&mut owners, key).unwrap();
    assert!(retry.retired.is_ok() && retry.final_output.is_none());
    assert!(matches!(s.remove(&mut owners, key), Err(Error::UnknownBot)));
    let (_, fresh) = running(&mut s, &mut owners, 7);
    assert_ne!(fresh.actor(), key);
    assert_eq!(fresh.execution(), id.execution());
    let stale = Error::Route(RouteError::ObsoleteActorLifetime);
    assert_eq!(s.dispatch(&owners, old).unwrap_err(), stale);
    assert_eq!(tick(&mut s, &mut owners, route, 500).unwrap_err(), stale);
    assert_eq!(s.remove(&mut owners, key).unwrap_err(), stale);
    let current = s.route(fresh.actor(), true).unwrap();
    assert_eq!(
        tick(&mut s, &mut owners, current, 4)
            .unwrap()
            .result
            .unwrap()
            .status,
        OperationStatus::Completed
    );
}

fn setup(n: usize) -> (Supervisor, Owners) {
    let config = EngineConfig::new(n, 8, 8).unwrap();
    (Supervisor::new(&config).unwrap(), Owners::new(&config))
}

fn tick(
    s: &mut Supervisor,
    owners: &mut Owners,
    route: InputRoute,
    tick: u64,
) -> Result<RoutedOutput, Error> {
    s.advance(
        owners,
        route,
        input(route.registration.key, tick, Realtime).payload,
        |slot, state| slot.synthetic(state, &HitGrid::new(1, 1), &[]),
    )
}

#[test]
fn uncertain_creation_blocks_reassignment_until_acknowledged() {
    let (mut s, mut owners) = setup(2);
    let key = s.ids.actor(s.session, BotId(7)).unwrap();
    let registration = s.registry.reserve(key).unwrap();
    let reply = owners.create(registration).unwrap();
    assert_eq!(
        s.register(&mut owners, key.bot()),
        Err(Error::AlreadyRegistered)
    );
    assert_eq!(s.route(key, true), Err(Error::TransitionInProgress));
    assert!(!s.shutdown(&mut owners).complete);
    s.created(reply).unwrap();
    assert_eq!(s.route(key, true), Err(Error::NotRunning));
    assert!(s.shutdown(&mut owners).complete);
    assert_eq!(owners.loads(), [0, 0]);
}

#[test]
fn supervised_execution_matches_an_independent_slot() {
    let (mut s, mut owners) = setup(2);
    let reg = s.register(&mut owners, BotId(7)).unwrap();
    let route = s.route(reg.key, true).unwrap();
    let mut reference = ActorSlot::new(reg.key);
    let hits = HitGrid::new(1, 1);
    for n in [1, 2, 4, 5, 10] {
        if n == 10 {
            s.events(&mut owners, route, damage(reg.key, 6).payload)
                .unwrap();
            reference.ingest_events(damage(reg.key, 6)).unwrap();
        }
        assert_eq!(
            tick(&mut s, &mut owners, route, n).unwrap(),
            reference
                .synthetic(input(reg.key, n, Realtime), &hits, &[])
                .unwrap()
        );
        assert_eq!(
            s.decision(&owners, reg.key).unwrap(),
            reference.decision_token()
        );
        if n == 1 || n == 5 {
            let start = || ActorCommand::Start(s.decision(&owners, reg.key).unwrap(), wait());
            let cmd = start();
            let expected = reference.command(start());
            assert_eq!(
                s.command(&mut owners, cmd),
                expected.map_err(Error::Command)
            );
        }
    }
}

#[test]
fn registration_and_readiness_are_authoritative() {
    let (mut s, mut owners) = setup(2);
    let bot = BotId(7);
    owners.refuse_creation = true;
    assert_eq!(s.register(&mut owners, bot), Err(Error::OwnerFailure));
    owners.refuse_creation = false;
    let reg = s.register(&mut owners, bot).unwrap();
    assert_eq!(reg.worker, WorkerId(0));
    assert_eq!(s.register(&mut owners, bot), Err(Error::AlreadyRegistered));
    assert_eq!(
        s.created(worker::Creation {
            registration: reg,
            accepted: true
        }),
        Err(Error::StaleReply)
    );
    let other = s.register(&mut owners, BotId(8)).unwrap();
    assert_eq!(other.worker, WorkerId(1));
    let token = owners.slot(reg).unwrap().decision_token();
    assert_eq!(
        s.command(&mut owners, ActorCommand::Start(token, wait())),
        Err(Error::AwaitingObservation)
    );
    let route = s.route(reg.key, true).unwrap();
    let foreign = input(other.key, 500, Realtime).payload;
    assert_eq!(
        s.advance(&mut owners, route, foreign, |slot, state| slot.synthetic(
            state,
            &HitGrid::new(1, 1),
            &[]
        )),
        Err(Error::Route(RouteError::PayloadBotMismatch))
    );
    assert_eq!(
        s.decision(&owners, reg.key),
        Err(Error::AwaitingObservation)
    );
    tick(&mut s, &mut owners, route, 10).unwrap();
    let token = s.decision(&owners, reg.key).unwrap();
    let CommandReply::Started(id) = s
        .command(&mut owners, ActorCommand::Start(token, wait()))
        .unwrap()
    else {
        panic!()
    };
    let out = tick(&mut s, &mut owners, route, 13).unwrap();
    assert_eq!(out.actor, id.actor());
    assert_eq!(out.result.unwrap().execution_id, id.execution());
    assert_eq!(s.dispatch(&owners, out.control.unwrap()).unwrap().bot_id, 7);
    let second = s.route(other.key, true).unwrap();
    s.events(&mut owners, second, damage(other.key, 1).payload)
        .unwrap();
    assert!(
        tick(&mut s, &mut owners, second, 1)
            .unwrap()
            .reflex_started
            .is_some()
    );
    assert_eq!(s.decision(&owners, reg.key).unwrap(), token);
    let _ = Supervisor::observe;
}
