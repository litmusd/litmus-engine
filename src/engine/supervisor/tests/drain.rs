use super::*;
use crate::engine::ExecutionRef;
use crate::nav::BlockPos;
use crate::operation::MoveToRequest;
use crate::vision::{BlockFace, NavCell, RayHit};

#[test]
fn invalidation_disables_dispatch_before_reactivation() {
    let (mut s, mut owners) = setup(2);
    let (route, id) = running(&mut s, &mut owners, 7);
    let pending = tick(&mut s, &mut owners, route, 2)
        .unwrap()
        .control
        .unwrap();
    let session = s.session;
    owners.refuse_retire = Some(BotId(7));
    let drain = s.invalidate_session(&mut owners, session).unwrap();
    assert!(!drain.complete);
    assert!(owners.stops.is_empty());
    let out = drain
        .outcomes
        .into_iter()
        .next()
        .unwrap()
        .1
        .unwrap()
        .final_output
        .unwrap();
    assert_eq!(out.stop, Stop::SessionInvalid);
    assert_eq!(out.output.result.unwrap().execution_id, id.execution());
    assert_eq!(s.dispatch(&owners, pending), Err(Error::NoActiveSession));
    assert_eq!(s.activate_session(), Err(Error::TransitionInProgress));
    owners.refuse_retire = None;
    assert!(s.invalidate_session(&mut owners, session).unwrap().complete);
    assert_ne!(s.activate_session().unwrap(), session);
    let (_, fresh) = running(&mut s, &mut owners, 7);
    assert_ne!(fresh.actor().lifetime(), id.actor().lifetime());
    assert_eq!(
        s.invalidate_session(&mut owners, session).unwrap_err(),
        Error::Route(RouteError::ObsoleteSession)
    );
    assert_eq!(
        tick(&mut s, &mut owners, route, 500),
        Err(Error::Route(RouteError::ObsoleteSession))
    );
}

#[test]
fn mixed_shutdown_retries_only_unacknowledged_slots() {
    let (mut s, mut owners) = setup(3);
    let (_, waiting) = running(&mut s, &mut owners, 1);
    let (_, paused) = running(&mut s, &mut owners, 2);
    assert!(s.suspend(&mut owners, paused.actor()).unwrap().is_some());
    let mut retained = None;
    for bot in 3..=5 {
        let reg = s.register(&mut owners, BotId(bot)).unwrap();
        let route = s.route(reg.key, true).unwrap();
        let mut state = input(reg.key, 1, Realtime).payload;
        if bot == 4 {
            state.state.in_water = true;
            state.state.air = 40;
        }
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
        let out = s
            .advance(&mut owners, route, state, |slot, state| {
                slot.synthetic(state, &hits, &cells)
            })
            .unwrap();
        if bot == 4 {
            assert!(out.reflex_started.is_some());
        }
        if bot == 5 {
            let token = s.decision(&owners, reg.key).unwrap();
            let walk = crate::runtime::OperationRequest::MoveTo(MoveToRequest::walking(
                BlockPos::new(0, 64, 2),
            ));
            s.command(&mut owners, ActorCommand::Start(token, walk))
                .unwrap();
            let movement = tick(&mut s, &mut owners, route, 2)
                .unwrap()
                .control
                .unwrap();
            assert!(s.dispatch(&owners, movement).unwrap().forward > 0.);
            retained = tick(&mut s, &mut owners, route, 3).unwrap().control;
        }
    }
    owners.refuse_retire = Some(waiting.actor().bot());
    let drain = s.shutdown(&mut owners);
    assert!(!drain.complete);
    assert_eq!(
        s.dispatch(&owners, retained.unwrap()),
        Err(Error::NotRunning)
    );
    assert_eq!(
        owners
            .stops
            .iter()
            .map(|frame| frame.bot_id)
            .collect::<Vec<_>>(),
        [2, 1, 2, 3, 4, 5]
    );
    assert_eq!(drain.outcomes.len(), 5);
    for (key, removal) in drain.outcomes {
        let removal = removal.unwrap();
        assert_eq!(removal.retired.is_err(), key == waiting.actor());
        let out = removal.final_output.unwrap();
        assert_eq!(out.stop, Stop::HandedOff);
        assert_eq!(out.output.result.is_some(), matches!(key.bot().0, 1 | 5));
    }
    assert_eq!(s.register(&mut owners, BotId(9)), Err(Error::NotRunning));
    owners.refuse_retire = None;
    let retry = s.shutdown(&mut owners);
    assert!(retry.complete && retry.outcomes.len() == 1);
    assert!(retry.outcomes[0].1.as_ref().unwrap().final_output.is_none());
    assert!(s.shutdown(&mut owners).outcomes.is_empty());
    assert_eq!(owners.stops.len(), 6);
    assert_eq!(s.state, session::State::Stopped);
    assert_eq!(owners.loads(), [0, 0, 0]);
}

#[test]
fn seeded_lifecycle_accounting() {
    let (mut s, mut owners) = setup(4);
    let mut seed = 501u64;
    let mut active = [None::<ExecutionRef>; 32];
    let mut delayed = [None; 32];
    let (mut accepted, mut finished) = (0, 0);
    let account =
        |out: RoutedOutput, active: &mut [Option<ExecutionRef>; 32], finished: &mut usize| {
            if let Some(result) = out.result {
                let id = active[out.actor.bot().0 as usize]
                    .take()
                    .expect("duplicate terminal result");
                assert_eq!(
                    (id.actor(), id.execution()),
                    (out.actor, result.execution_id)
                );
                *finished += 1;
            }
        };
    for n in 1..=10_000 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        let i = (seed >> 59) as usize;
        let bot = BotId(i as u32);
        let op = (seed >> 32) % 12;
        if n % 503 == 0 {
            let drain = s.invalidate_session(&mut owners, s.session).unwrap();
            assert!(drain.complete);
            for (_, r) in drain.outcomes {
                account(
                    r.unwrap().final_output.unwrap().output,
                    &mut active,
                    &mut finished,
                );
            }
            s.activate_session().unwrap();
        } else if let Some(record) = s.registry.lookup(bot) {
            let key = record.registration.key;
            let state = record.state;
            let route = record.input_route();
            let output = match op {
                0 => {
                    assert_eq!(s.register(&mut owners, bot), Err(Error::AlreadyRegistered));
                    None
                }
                1 => Some(
                    s.remove(&mut owners, key)
                        .unwrap()
                        .final_output
                        .unwrap()
                        .output,
                ),
                2 => s.suspend(&mut owners, key).unwrap().map(|o| o.output),
                3 => Some(s.reset(&mut owners, key).unwrap().output),
                4 if state == Lifecycle::Active && active[i].is_some() => {
                    let token = s.decision(&owners, key).unwrap();
                    let CommandReply::Output(out) = s
                        .command(&mut owners, ActorCommand::Cancel(token, active[i].unwrap()))
                        .unwrap()
                    else {
                        panic!()
                    };
                    Some(out)
                }
                5 if delayed[i].is_some_and(|r| r != route) => {
                    assert!(tick(&mut s, &mut owners, delayed[i].unwrap(), n + 50_000).is_err());
                    None
                }
                _ if state == Lifecycle::Suspended => {
                    s.resume(key).unwrap();
                    None
                }
                6..=9 if state == Lifecycle::Active && active[i].is_none() => {
                    let token = s.decision(&owners, key).unwrap();
                    let CommandReply::Started(id) = s
                        .command(&mut owners, ActorCommand::Start(token, wait()))
                        .unwrap()
                    else {
                        panic!()
                    };
                    active[i] = Some(id);
                    accepted += 1;
                    None
                }
                _ => {
                    delayed[i] = Some(route);
                    Some(tick(&mut s, &mut owners, route, n).unwrap())
                }
            };
            if let Some(out) = output {
                account(out, &mut active, &mut finished);
            }
        } else {
            s.register(&mut owners, bot).unwrap();
        }
        assert_eq!(owners.loads(), s.registry.loads());
        let keys = s.registry.keys();
        assert_eq!(keys.len(), owners.loads().iter().sum::<usize>());
        for key in keys {
            owners
                .input(s.registry.checked(key).unwrap().input_route())
                .unwrap();
        }
        assert_eq!(accepted, finished + active.iter().flatten().count());
    }
    let drain = s.shutdown(&mut owners);
    assert!(drain.complete);
    for (_, r) in drain.outcomes {
        account(
            r.unwrap().final_output.unwrap().output,
            &mut active,
            &mut finished,
        );
    }
    assert!(accepted > 100);
    assert_eq!(accepted, finished);
    assert_eq!(owners.loads(), [0; 4]);
}
