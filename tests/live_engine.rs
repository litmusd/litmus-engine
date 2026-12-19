//! Explicit opt-in only: spawns, moves and removes two bots on a disposable server.
//! Fixture and invocation: docs/stage_3_4.md and docs/stage_3_plan.md.
use std::collections::HashMap;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use litmus_engine::control::{BotActionBuilder, MovementInput};
use litmus_engine::engine::{
    ActionOutput, BotCommand, BotHandle, BotManager, CommandError, CommandReply, EngineConfig,
    EngineEvent, Gateway, GatewayConfig, GatewayError, RespawnError, SharedWorld,
};
use litmus_engine::ipc::proto::v1::{
    BotEventType, BotSpawnRequest, BotTickState, ObservationProfile,
};
use litmus_engine::ipc::{ClientError, LitmusClient, ServerPush};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{
    InterruptReason, LookAtRequest, MoveToRequest, OperationRejection, OperationStatus, WaitRequest,
};
use litmus_engine::runtime::{BotId, OperationRequest, StartError};

const LANES: [i32; 2] = [0, 6];
// All ignored tests use the same exclusive server and empty bot registry.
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

fn lethal_damage(name: &str) {
    use std::io::Write;
    use std::os::unix::fs::FileTypeExt;
    assert!(name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'));
    let path = std::env::var("LITMUS_DISPOSABLE_CONSOLE").unwrap();
    assert!(std::fs::metadata(&path).unwrap().file_type().is_fifo());
    // Opening both ends on Linux avoids blocking forever on a stale console FIFO.
    let mut console = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    writeln!(console, "damage {name} 100 minecraft:generic").unwrap();
}

#[test]
#[ignore = "requires disposable flat platform, world spawn at 0 61 0 and writable server console FIFO"]
fn lethal_damage_retains_identity_until_explicit_despawn() {
    with_live_pair(|fixture, manager, _, actions, events| {
        let handles = attach(manager, fixture);
        let [a, b] = [handles[0], handles[1]];
        let wait = |ticks| OperationRequest::Wait(WaitRequest { ticks });
        run_pair(manager, &events, &handles, [wait(70); 2]); // Spawn immunity.
        let bots = fixture.gateway.list_bots().unwrap();
        let before = bots.iter().find(|bot| bot.bot_id == a.bot_id.0).unwrap();
        let epoch = manager.query_epoch(a.bot_id).unwrap();
        let start = |handle, epoch, request| BotCommand::Start {
            handle,
            epoch,
            request,
        };
        let begin = |manager: &BotManager, handle: BotHandle, request| {
            let epoch = manager.query_epoch(handle.bot_id).unwrap();
            let CommandReply::Started { execution_id, .. } =
                manager.send_command(start(handle, epoch, request)).unwrap()
            else {
                panic!()
            };
            execution_id
        };
        let second = begin(manager, b, wait(60));
        let first = begin(manager, a, wait(200));
        lethal_damage(&before.name);
        let next = || {
            let event = events.recv_timeout(Duration::from_secs(6)).unwrap();
            eprintln!("{event:?}");
            event
        };
        let death = next();
        assert_eq!(death.bot_id, a.bot_id);
        assert_eq!(death.actor_gen, a.actor_gen);
        assert_eq!(death.reflex_started, Some(InterruptReason::Death));
        let result = death.result.unwrap();
        assert_eq!(result.execution_id, first);
        assert_eq!(
            result.status,
            OperationStatus::Interrupted(InterruptReason::Death)
        );
        let dead = death.control_epoch;
        assert_ne!(dead, epoch);
        assert_eq!(
            manager.send_command(start(a, epoch, wait(5))),
            Err(CommandError::Start(StartError::StaleEpoch))
        );
        assert_eq!(
            manager.send_command(start(a, dead, wait(5))),
            Err(CommandError::Start(StartError::Dead))
        );
        assert_eq!(
            manager.request_respawn(a, epoch),
            Err(RespawnError::StaleEpoch)
        );
        // Wait well past the death animation without requesting respawn. No new
        // controller session, actor, or subscription should be needed.
        let other = next();
        assert_eq!(other.bot_id, b.bot_id);
        let result = other.result.unwrap();
        assert_eq!(result.execution_id, second);
        assert_eq!(result.status, OperationStatus::Completed);
        assert!(
            fixture
                .gateway
                .list_bots()
                .unwrap()
                .iter()
                .any(|bot| bot.bot_id == before.bot_id && !bot.alive)
        );
        manager.request_respawn(a, dead).unwrap();
        let respawn = next();
        assert_eq!(respawn.bot_id, a.bot_id);
        assert_eq!(respawn.actor_gen, a.actor_gen);
        assert_eq!(respawn.reflex_started, Some(InterruptReason::Respawned));
        assert!(respawn.result.is_none());
        assert_ne!(respawn.control_epoch, dead);
        assert_eq!(
            manager.send_command(start(a, dead, wait(5))),
            Err(CommandError::Start(StartError::StaleEpoch))
        );
        let after = fixture.gateway.list_bots().unwrap();
        assert!(
            after
                .iter()
                .any(|bot| bot.bot_id == before.bot_id && bot.uuid == before.uuid && bot.alive)
        );
        run_pair(manager, &events, &handles, [wait(5); 2]);
        // Retire the route as well as the physical fake, then inject a delayed frame.
        let last = begin(manager, a, wait(100));
        assert!(
            fixture
                .gateway
                .despawn_bot(a.bot_id.0, "retire")
                .unwrap()
                .removed
        );
        fixture.ids.remove(0);
        manager.remove_bot(a.bot_id).unwrap();
        let retired = next().result.unwrap();
        assert_eq!(retired.execution_id, last);
        assert_eq!(
            retired.status,
            OperationStatus::Interrupted(InterruptReason::ControllerStop)
        );
        assert_eq!(
            manager.request_respawn(a, dead),
            Err(RespawnError::UnknownBot)
        );
        actions
            .send(ActionOutput {
                session_id: manager.current_session(),
                frame: BotActionBuilder::new(a.bot_id.0).respawn().build(),
            })
            .unwrap();
        let survivor = begin(manager, b, wait(5));
        assert_eq!(next().result.unwrap().execution_id, survivor);
        let remaining = fixture.gateway.list_bots().unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].bot_id, b.bot_id.0);
        assert!(events.try_recv().is_err());
    });
}

// No worker sends stops here. Check the server-side transitions and unchanged inventory hash.
#[test]
#[ignore = "requires disposable flat platform, world spawn at 0 61 0 and writable server console FIFO"]
fn lethal_damage_clears_held_input_and_refreshes_inventory() {
    let _exclusive = SERVER.lock().unwrap_or_else(|err| err.into_inner());
    let (mut client, _) = LitmusClient::connect_and_auth(
        std::env::var("LITMUS_DISPOSABLE_SOCKET").unwrap(),
        &std::env::var("LITMUS_AUTH_TOKEN").unwrap(),
        "life-check",
        true,
    )
    .unwrap();
    client
        .set_read_timeout(Some(Duration::from_secs(6)))
        .unwrap();
    assert!(client.list_bots().unwrap().is_empty());
    let bot = client
        .spawn_bot(BotSpawnRequest {
            name: format!("life_{}", std::process::id()),
            dimension: "minecraft:overworld".into(),
            x: 0.5,
            y: 61.,
            z: 0.5,
            ..Default::default()
        })
        .unwrap();
    let id = bot.bot_id;
    struct Cleanup<'a>(&'a mut LitmusClient, u32);
    impl Drop for Cleanup<'_> {
        fn drop(&mut self) {
            if !matches!(self.0.despawn_bot(self.1, "life check complete"), Ok(reply) if reply.removed)
            {
                eprintln!("check disposable server for bot {}", self.1);
            }
        }
    }
    let cleanup = Cleanup(&mut client, id);
    check_held_input(cleanup.0, id, &bot.name);
    drop(cleanup);
    assert!(client.list_bots().unwrap().is_empty());
}

fn next_state(
    client: &mut LitmusClient,
    id: u32,
    signals: &mut Vec<(u64, BotEventType)>,
) -> Box<BotTickState> {
    let deadline = Instant::now() + Duration::from_secs(6);
    loop {
        assert!(Instant::now() < deadline, "missing state for bot {id}");
        match client.next_push().unwrap() {
            ServerPush::BotEventBatch(batch) if batch.bot_id == id => {
                for event in batch.events {
                    signals.push((batch.server_tick, event.r#type()));
                }
            }
            ServerPush::BotTickState(s) if s.bot_id == id => {
                if signals
                    .last()
                    .is_some_and(|(tick, _)| *tick == s.server_tick)
                {
                    eprintln!(
                        "bot={id} tick={} entity={} alive={} events={signals:?}",
                        s.server_tick, s.entity_id, s.is_alive
                    );
                }
                return s;
            }
            _ => {}
        }
    }
}

fn check_held_input(client: &mut LitmusClient, id: u32, name: &str) {
    let mut signals = Vec::new();
    let mut next = |client: &mut LitmusClient| next_state(client, id, &mut signals);
    let initial = next(client);
    assert!(initial.inventory.is_some());
    for _ in 0..70 {
        next(client);
    }
    let forward = || {
        BotActionBuilder::new(id).movement(MovementInput {
            forward: 1.,
            ..Default::default()
        })
    };
    client.send_action(forward()).unwrap();
    for _ in 0..6 {
        next(client);
    }
    let moving = next(client);
    assert!(moving.z > initial.z + 0.5);
    lethal_damage(name);
    let dead = loop {
        let s = next(client);
        assert!(s.server_tick < moving.server_tick + 30);
        if !s.is_alive {
            break s;
        }
    };
    assert!(dead.inventory.is_none() && dead.raycast.is_none());
    client.send_action(forward()).unwrap();
    for _ in 0..25 {
        assert!(!next(client).is_alive);
    }
    client.send_action(forward().respawn()).unwrap();
    let fresh = loop {
        let s = next(client);
        assert!(s.server_tick < dead.server_tick + 60);
        if s.is_alive {
            break s;
        }
    };
    assert_eq!(fresh.inventory_hash, initial.inventory_hash);
    assert!(fresh.inventory.is_some());
    client.send_action(forward().respawn()).unwrap(); // Duplicate while alive.
    for _ in 0..10 {
        let s = next(client);
        assert!((s.z - fresh.z).abs() < 0.05 && (s.x - fresh.x).abs() < 0.05);
    }
    signals.retain(|(_, kind)| {
        matches!(
            kind,
            BotEventType::BotEventDeath | BotEventType::BotEventRespawn
        )
    });
    assert_eq!(
        signals,
        [
            (dead.server_tick, BotEventType::BotEventDeath),
            (fresh.server_tick, BotEventType::BotEventRespawn)
        ]
    );
}

#[test]
#[ignore = "pauses the entire disposable Fabric server; requires the flat test platform"]
fn frozen_players_hold_position_between_simulation_steps() {
    use litmus_engine::ipc::proto::v1::TickMode;

    struct Resume<'a>(&'a Gateway);
    impl Drop for Resume<'_> {
        fn drop(&mut self) {
            let _ = self.0.control_tick(TickMode::Realtime, 0);
        }
    }

    with_live_pair(|fixture, manager, _, actions, _| {
        let resume = Resume(&fixture.gateway);
        let initial = positions(fixture);
        for &id in &fixture.ids {
            actions
                .send(ActionOutput {
                    session_id: manager.current_session(),
                    frame: BotActionBuilder::new(id)
                        .look_at_angles(0., 0.)
                        .movement(MovementInput {
                            forward: 1.,
                            ..Default::default()
                        })
                        .build(),
                })
                .unwrap();
        }
        let deadline = Instant::now() + Duration::from_secs(4);
        while positions(fixture)
            .iter()
            .zip(initial)
            .any(|(z, start)| *z < start + 1.)
        {
            assert!(Instant::now() < deadline, "players never started walking");
        }
        let control = |mode| {
            fixture
                .gateway
                .control_tick(mode, u32::from(mode == TickMode::Step))
                .unwrap()
        };
        assert!(control(TickMode::Frozen).frozen);
        // A list request is served on the server thread. Sample past the tick
        // boundary, with forward still held and no actor issuing a stop.
        let stable = || {
            positions(fixture);
            let held = positions(fixture);
            for _ in 0..5 {
                assert_eq!(positions(fixture), held);
            }
            held
        };
        let before = stable();
        assert!(control(TickMode::Step).frozen);
        let after = stable();
        for i in 0..2 {
            let delta = after[i] - before[i];
            assert!(
                (0.1..0.3).contains(&delta),
                "expected one walking tick, got {delta}"
            );
        }
        assert!(!control(TickMode::Realtime).frozen);
        drop(resume);
        for _ in 0..5 {
            positions(fixture);
        }
        let resumed = positions(fixture);
        assert!((0..2).all(|i| resumed[i] > after[i] + 0.5));
        eprintln!("frozen={before:?} stepped={after:?} resumed={resumed:?}");
    });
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
