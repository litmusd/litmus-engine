use super::*;
use crate::engine::tests::{damage, input, wait};
use crate::runtime::Advancement::Realtime;
use crate::vision::HitGrid;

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
