//! Explicit opt-in only: spawns, moves and removes two bots on a disposable server.
//! Fixture and invocation: docs/stage_3_4.md.
use std::collections::HashMap;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use litmus_engine::engine::{
    BotCommand, BotHandle, BotManager, CommandError, CommandReply, EngineConfig, EngineEvent,
    Gateway, GatewayConfig, SharedWorld,
};
use litmus_engine::ipc::proto::v1::{BotSpawnRequest, ObservationProfile};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{
    LookAtRequest, MoveToRequest, OperationRejection, OperationStatus, WaitRequest,
};
use litmus_engine::runtime::{BotId, OperationRequest, StartError};

struct Fixture {
    gateway: Gateway,
    ids: Vec<u32>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for &id in &self.ids {
            if !matches!(self.gateway.despawn_bot(id, "live check cleanup"), Ok(reply) if reply.removed)
            {
                eprintln!("could not remove bot {id}; check the disposable server");
            }
        }
    }
}

fn attach(manager: &mut BotManager, fixture: &Fixture) -> Vec<BotHandle> {
    fixture
        .ids
        .iter()
        .map(|&bot_id| {
            let handle = manager.add_bot(BotId(bot_id)).unwrap();
            let reply = fixture
                .gateway
                .set_observation_profile(ObservationProfile {
                    bot_id,
                    tick_stride: 1,
                    chunk_radius: 2,
                    entity_radius: 16.,
                    ..Default::default()
                })
                .unwrap();
            assert!(reply.applied && reply.bot_id == bot_id);
            handle
        })
        .collect()
}

fn run_pair(
    manager: &BotManager,
    events: &mpsc::Receiver<EngineEvent>,
    handles: &[BotHandle],
    requests: [OperationRequest; 2],
) {
    let deadline = Instant::now() + Duration::from_secs(8);
    let mut pending = HashMap::new();
    for (&handle, request) in handles.iter().zip(requests) {
        let epoch = manager.query_epoch(handle.bot_id).unwrap();
        loop {
            match manager.send_command(BotCommand::Start {
                handle,
                epoch,
                request,
            }) {
                Ok(CommandReply::Started { execution_id, .. }) => {
                    pending.insert(handle.bot_id, (handle.actor_gen, execution_id));
                    break;
                }
                Err(CommandError::Start(StartError::Rejected(
                    OperationRejection::MissingObservation,
                ))) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
                other => panic!("could not start {request:?} for {handle:?}: {other:?}"),
            }
        }
    }
    while !pending.is_empty() {
        let event = events
            .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            .expect("operation timeout");
        let result = event.result.expect("unexpected reflex");
        eprintln!(
            "generation={} epoch={} {result:?}",
            event.actor_gen,
            event.control_epoch.generation()
        );
        assert_eq!(
            pending.remove(&event.bot_id),
            Some((event.actor_gen, result.execution_id))
        );
        assert_eq!(result.status, OperationStatus::Completed);
    }
}

#[test]
#[ignore = "requires an empty disposable SHM-enabled Fabric world with a flat test platform"]
fn two_live_bots_walk_then_reconnect() {
    let cfg = GatewayConfig::new(
        std::env::var("LITMUS_DISPOSABLE_SOCKET").unwrap(),
        std::env::var("LITMUS_AUTH_TOKEN").unwrap(),
    );
    let world = Arc::new(SharedWorld::default());
    let (atx, arx) = mpsc::sync_channel(128);
    let (etx, events) = mpsc::sync_channel(128);
    let mut manager =
        BotManager::new(EngineConfig::default(), Arc::clone(&world), atx, etx).unwrap();
    let mut fixture = Fixture {
        gateway: Gateway::new(arx, manager.session_id(), world, manager.router()),
        ids: vec![],
    };
    fixture
        .gateway
        .connect(&cfg, manager.current_session())
        .unwrap();
    assert!(
        fixture.gateway.list_bots().unwrap().is_empty(),
        "test requires an empty bot registry"
    );
    let lanes = [0, 6];
    for x in lanes {
        let bot = fixture
            .gateway
            .spawn_bot(BotSpawnRequest {
                name: format!("lm34_{}_{x}", std::process::id()),
                dimension: "minecraft:overworld".into(),
                x: f64::from(x) + 0.5,
                y: 61.,
                z: 0.5,
                pitch: 52.,
                ..Default::default()
            })
            .unwrap();
        fixture.ids.push(bot.bot_id);
    }
    let handles = attach(&mut manager, &fixture);
    let wait = OperationRequest::Wait(WaitRequest { ticks: 5 });
    run_pair(&manager, &events, &handles, [wait; 2]);
    run_pair(
        &manager,
        &events,
        &handles,
        [OperationRequest::LookAt(LookAtRequest::angles(0., 18.)); 2],
    );
    run_pair(
        &manager,
        &events,
        &handles,
        lanes.map(|x| OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(x, 61, 4)))),
    );
    run_pair(&manager, &events, &handles, [wait; 2]);
    let bots = fixture.gateway.list_bots().unwrap();
    for (handle, x) in handles.iter().zip(lanes) {
        let bot = bots
            .iter()
            .find(|bot| bot.bot_id == handle.bot_id.0)
            .unwrap();
        assert!(
            bot.alive
                && (bot.x - (f64::from(x) + 0.5)).abs() < 0.5
                && (bot.y - 61.).abs() < 0.1
                && (bot.z - 4.5).abs() < 0.5
        );
    }
    let start = Instant::now();
    let session = fixture.gateway.disconnect_and_reset(&mut manager).unwrap();
    fixture.gateway.connect(&cfg, session).unwrap();
    let fresh = attach(&mut manager, &fixture);
    for (&old, new) in handles.iter().zip(&fresh) {
        assert_ne!(old.actor_gen, new.actor_gen);
        assert_eq!(
            manager.send_command(BotCommand::Start {
                handle: old,
                epoch: manager.query_epoch(new.bot_id).unwrap(),
                request: wait
            }),
            Err(CommandError::StaleActor)
        );
    }
    run_pair(&manager, &events, &fresh, [wait; 2]);
    eprintln!(
        "reset through both fresh five-tick waits: {:?}",
        start.elapsed()
    );
    for id in fixture.ids.clone() {
        assert!(
            fixture
                .gateway
                .despawn_bot(id, "live check complete")
                .unwrap()
                .removed
        );
        fixture.ids.retain(|&other| other != id);
    }
    assert!(fixture.gateway.list_bots().unwrap().is_empty());
}
