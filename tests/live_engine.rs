//! Explicit opt-in only: spawns, moves and removes two bots on a disposable server.
//! Fixture and invocation: docs/stage_3_4.md and docs/stage_3_plan.md.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use litmus_engine::control::{BotActionBuilder, MovementInput};
use litmus_engine::engine::{
    ActionOutput, BotCommand, BotHandle, BotManager, CommandError, CommandReply, EngineConfig,
    EngineEvent, Gateway, GatewayConfig, GatewayError, SharedWorld,
};
use litmus_engine::ipc::proto::v1::{BotSpawnRequest, ObservationProfile};
use litmus_engine::ipc::{ClientError, LitmusClient};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{
    LookAtRequest, MoveToRequest, OperationRejection, OperationStatus, WaitRequest,
};
use litmus_engine::runtime::{BotId, OperationRequest, StartError};

const LANES: [i32; 2] = [0, 6];
// Both ignored tests use the same exclusive server and empty bot registry.
static SERVER: Mutex<()> = Mutex::new(());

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

fn positions(fixture: &Fixture) -> [f64; 2] {
    let bots = fixture.gateway.list_bots().unwrap();
    std::array::from_fn(|i| {
        let bot = bots
            .iter()
            .find(|bot| bot.bot_id == fixture.ids[i])
            .unwrap();
        assert!(bot.alive && (bot.y - 61.).abs() < 0.1);
        bot.z
    })
}

fn check_active_disconnect(
    fixture: &mut Fixture,
    manager: &mut BotManager,
    cfg: &GatewayConfig,
    actions: &mpsc::SyncSender<ActionOutput>,
) {
    // A single movement frame is sticky. Use no actor operations here: a Wait
    // would itself emit stops, masking a server that failed to release inputs.
    let drive = |session_id, forward| {
        for &id in &fixture.ids {
            actions
                .send(ActionOutput {
                    session_id,
                    frame: BotActionBuilder::new(id)
                        .look_at_angles(0., 0.)
                        .movement(MovementInput {
                            forward,
                            ..Default::default()
                        })
                        .build(),
                })
                .unwrap();
        }
    };
    let initial = positions(fixture);
    drive(manager.current_session(), 1.);
    let deadline = Instant::now() + Duration::from_secs(4);
    let moving = loop {
        let z = positions(fixture);
        if (0..2).all(|i| z[i] > initial[i] + 0.6) {
            break z;
        }
        assert!(
            Instant::now() < deadline,
            "bots did not start moving: {z:?}"
        );
    };
    assert!(matches!(
        LitmusClient::connect_and_auth(&cfg.socket_path, &cfg.token, "second-client", true),
        Err(ClientError::ServerError { code: 409, .. })
    ));
    for _ in 0..4 {
        positions(fixture);
    }
    let before = positions(fixture);
    assert!(
        (0..2).all(|i| before[i] > moving[i] + 0.4),
        "rejected client stopped owner"
    );

    let session = fixture.gateway.disconnect_and_reset(manager).unwrap();
    // Leave the server without any controller before checking the same bot IDs.
    std::thread::sleep(Duration::from_millis(800));
    reconnect(&mut fixture.gateway, cfg, session);
    let settled = positions(fixture);
    for _ in 0..8 {
        positions(fixture);
    }
    let after = positions(fixture);
    eprintln!("active disconnect: before={before:?} reconnected={settled:?} later={after:?}");
    for i in 0..2 {
        // Allow a final server tick and ordinary ground momentum, not continued input.
        assert!((settled[i] - before[i]).abs() < 1.0);
        assert!((after[i] - settled[i]).abs() < 0.05);
    }
    drive(session, -1.);
    for _ in 0..8 {
        positions(fixture);
    }
    let reverse = positions(fixture);
    drive(session, 0.);
    assert!(
        (0..2).all(|i| reverse[i] < after[i] - 0.5),
        "replacement could not move both bots: {reverse:?}"
    );
}

fn reconnect(gateway: &mut Gateway, cfg: &GatewayConfig, session: u64) {
    // The previous socket's close notification can race a new handshake.
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        match gateway.connect(cfg, session) {
            Ok(_) => return,
            Err(GatewayError::Client(ClientError::ServerError { code: 409, .. }))
                if Instant::now() < deadline =>
            {
                std::thread::sleep(Duration::from_millis(20))
            }
            Err(err) => panic!("reconnect failed: {err}"),
        }
    }
}

fn with_live_pair(
    check: impl FnOnce(
        &mut Fixture,
        &mut BotManager,
        &GatewayConfig,
        mpsc::SyncSender<ActionOutput>,
        mpsc::Receiver<EngineEvent>,
    ),
) {
    let _exclusive = SERVER.lock().unwrap_or_else(|err| err.into_inner());
    let cfg = GatewayConfig::new(
        std::env::var("LITMUS_DISPOSABLE_SOCKET").unwrap(),
        std::env::var("LITMUS_AUTH_TOKEN").unwrap(),
    );
    let world = Arc::new(SharedWorld::default());
    let (atx, arx) = mpsc::sync_channel(128);
    let (etx, events) = mpsc::sync_channel(128);
    let mut manager = BotManager::new(
        EngineConfig::default(),
        Arc::clone(&world),
        atx.clone(),
        etx,
    )
    .unwrap();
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
    for x in LANES {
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
    check(&mut fixture, &mut manager, &cfg, atx, events);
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

#[test]
#[ignore = "requires an empty disposable SHM-enabled Fabric world with a flat test platform"]
fn exclusive_controller_disconnect_stops_both_bots() {
    with_live_pair(|fixture, manager, cfg, actions, _events| {
        check_active_disconnect(fixture, manager, cfg, &actions);
    });
}

#[test]
#[ignore = "requires an empty disposable SHM-enabled Fabric world with a flat test platform"]
fn two_live_bots_walk_then_reconnect() {
    with_live_pair(|fixture, manager, cfg, _actions, events| {
        let handles = attach(manager, fixture);
        let wait = OperationRequest::Wait(WaitRequest { ticks: 5 });
        run_pair(manager, &events, &handles, [wait; 2]);
        run_pair(
            manager,
            &events,
            &handles,
            [OperationRequest::LookAt(LookAtRequest::angles(0., 18.)); 2],
        );
        run_pair(
            manager,
            &events,
            &handles,
            LANES
                .map(|x| OperationRequest::MoveTo(MoveToRequest::walking(BlockPos::new(x, 61, 4)))),
        );
        run_pair(manager, &events, &handles, [wait; 2]);
        let bots = fixture.gateway.list_bots().unwrap();
        for (handle, x) in handles.iter().zip(LANES) {
            let bot = bots
                .iter()
                .find(|bot| bot.bot_id == handle.bot_id.0)
                .unwrap();
            assert!(
                bot.alive
                    && (bot.x - (f64::from(x) + 0.5)).abs() < 0.5
                    && (bot.y - 61.).abs() < 0.1
                    && (bot.z - 4.5).abs() < 0.5,
                "bot {} expected in lane {x} at z=4.5, observed ({}, {}, {}), alive={}",
                bot.bot_id,
                bot.x,
                bot.y,
                bot.z,
                bot.alive
            );
        }
        let start = Instant::now();
        let session = fixture.gateway.disconnect_and_reset(manager).unwrap();
        reconnect(&mut fixture.gateway, cfg, session);
        let fresh = attach(manager, fixture);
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
        run_pair(manager, &events, &fresh, [wait; 2]);
        eprintln!(
            "reset through both fresh five-tick waits: {:?}",
            start.elapsed()
        );
    });
}
