//! Opt-in live tests on the disposable, prebuilt pools in docs/stage_3_5_2.md.
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use litmus_engine::control::{BotActionBuilder, MovementInput};
use litmus_engine::engine::{SharedWorld, WorldProvider};
use litmus_engine::ipc::proto::v1::{BotSpawnRequest, BotTickState, ObservationProfile};
use litmus_engine::ipc::{ClientError, LitmusClient, ServerPush};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{
    InterruptReason, LookAtRequest, MoveToRequest, OperationFailure, OperationStatus, WaitRequest,
};
use litmus_engine::reflex::RecoveryOutcome;
use litmus_engine::runtime::{Advancement, BotActor, BotId, OperationRequest, RuntimeOutput};
use litmus_engine::vision::{ShmArena, ShmArenaDescriptor};

static SERVER: Mutex<()> = Mutex::new(());

struct Pool {
    client: Option<LitmusClient>,
    world: SharedWorld,
    actor: BotActor,
    _guard: MutexGuard<'static, ()>,
}

fn connect() -> (LitmusClient, SharedWorld) {
    let socket = std::env::var("LITMUS_SWIM_TEST_SOCKET").unwrap();
    let token = std::env::var("LITMUS_AUTH_TOKEN").unwrap();
    let start = Instant::now();
    let (client, auth) = loop {
        match LitmusClient::connect_and_auth(&socket, &token, "swim-test", true) {
            Ok(pair) => break pair,
            Err(ClientError::ServerError { code: 409, .. })
                if start.elapsed() < Duration::from_secs(2) =>
            {
                std::thread::sleep(Duration::from_millis(30))
            }
            Err(e) => panic!("{e}"),
        }
    };
    client
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let arena =
        ShmArena::open_verified(&ShmArenaDescriptor::from(auth.shm_arena.as_ref().unwrap()))
            .unwrap();
    let world = SharedWorld::default();
    world.attach_shm(arena, &auth.dimensions);
    (client, world)
}

impl Drop for Pool {
    fn drop(&mut self) {
        let removed = self.client.as_mut().is_some_and(|client| {
            matches!(client.despawn_bot(self.actor.id().0, "swim test complete"), Ok(reply) if reply.removed)
        });
        if !removed {
            eprintln!("check disposable server for bot {:?}", self.actor.id());
        }
    }
}

impl Pool {
    fn spawn(x: i32, y: f64, z: i32) -> Self {
        let guard = SERVER.lock().unwrap_or_else(|e| e.into_inner());
        let (mut client, world) = connect();
        assert!(
            client.list_bots().unwrap().is_empty(),
            "requires an empty test server"
        );
        // Reusing a Carpet profile also restores its previous velocity and air.
        static NEXT: AtomicU32 = AtomicU32::new(1);
        let bot = client
            .spawn_bot(BotSpawnRequest {
                name: format!(
                    "lmSw{:x}_{:x}",
                    std::process::id(),
                    NEXT.fetch_add(1, Ordering::Relaxed)
                ),
                dimension: "minecraft:overworld".into(),
                x: f64::from(x) + 0.5,
                y,
                z: f64::from(z) + 0.5,
                pitch: 52.,
                ..Default::default()
            })
            .unwrap();
        Self {
            client: Some(client),
            world,
            actor: BotActor::new(BotId(bot.bot_id)),
            _guard: guard,
        }
    }

    fn client(&mut self) -> &mut LitmusClient {
        self.client.as_mut().unwrap()
    }

    fn state(&self) -> &BotTickState {
        self.actor.observation().unwrap().state
    }

    fn tick(&mut self) -> RuntimeOutput {
        let state = loop {
            match self.client().next_push().unwrap() {
                ServerPush::BotTickState(state) => break state,
                ServerPush::BotEventBatch(batch) => self.actor.ingest_events(&batch),
                ServerPush::PaletteSync(p) => self.world.apply_palette(&p),
                ServerPush::ShmSectionBatch(b) => {
                    self.world.ingest_shm_batch(&b).unwrap();
                }
                ServerPush::EntitySnapshot(b) => self.world.ingest_entities(&b),
                ServerPush::ServerShutdown(_) => panic!("test server shut down"),
                _ => {}
            }
        };
        assert_eq!(state.bot_id, self.actor.id().0);
        let out = self
            .world
            .tick_actor(&mut self.actor, state, Advancement::Realtime);
        if let Some(frame) = &out.control {
            self.client().send_action_frame(frame).unwrap();
        }
        let s = self.state();
        eprintln!(
            "tick={} pos={:.2},{:.2},{:.2} v={:.2},{:.2},{:.2} ground={} water={} air={} step={:?} input={:?} progress={:?} result={:?} reflex={:?}",
            s.server_tick,
            s.x,
            s.y,
            s.z,
            s.vx,
            s.vy,
            s.vz,
            s.on_ground,
            s.in_water,
            s.air,
            self.actor
                .follower()
                .and_then(|f| f.steps().get(f.completed_steps())),
            out.control.as_ref().map(|f| (f.forward, f.jump)),
            self.actor
                .movement_progress()
                .map(|p| (p.phase, p.replans, p.last_failure)),
            out.result.map(|r| r.status),
            out.reflex_report
        );
        out
    }

    fn movement(&mut self, forward: f32, jump: bool) {
        eprintln!("manual forward={forward} jump={jump}");
        let id = self.actor.id().0;
        self.client()
            .send_action(
                BotActionBuilder::new(id)
                    .look_at_angles(0., 0.)
                    .movement(MovementInput {
                        forward,
                        jump,
                        ..Default::default()
                    }),
            )
            .unwrap();
    }

    fn start(&mut self, request: OperationRequest) {
        self.actor
            .start_operation(self.actor.control_epoch(), request)
            .unwrap();
    }

    fn finish(&mut self, max: usize) -> OperationStatus {
        for _ in 0..max {
            if let Some(r) = self.tick().result {
                return r.status;
            }
        }
        panic!("operation not finished after {max} observations");
    }

    fn walk(&mut self, target: BlockPos, water: bool) {
        for _ in 0..6 {
            self.tick();
        }
        // At 18 degrees a gap between rays misses the wide pool's first dry
        // support. Inspect it at 12 degrees too; never inject terrain into fog.
        if target.z == 11 {
            self.start(OperationRequest::LookAt(LookAtRequest::angles(0., 12.)));
            assert_eq!(self.finish(25), OperationStatus::Completed);
        }
        self.start(OperationRequest::LookAt(LookAtRequest::angles(0., 18.)));
        assert_eq!(self.finish(25), OperationStatus::Completed);
        let mut req = MoveToRequest::walking(target);
        req.profile.allow_water = water;
        self.start(OperationRequest::MoveTo(req));
    }
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn rise_without_ground_contact() {
    let mut pool = Pool::spawn(47, 57.5, 4);
    for _ in 0..3 {
        pool.tick();
    }
    let mut air = pool.state().air;
    for _ in 0..50 {
        assert!(pool.state().in_water && !pool.state().on_ground);
        pool.movement(0., true);
        pool.tick();
        if pool.state().air > air {
            break;
        }
        air = pool.state().air;
    }
    assert!(
        pool.state().air > air && pool.state().y > 59.3,
        "did not reach breathable surface"
    );
    pool.movement(0., false);
    for _ in 0..20 {
        pool.tick();
    }
    assert!(pool.state().vy < 0., "jump was not released");
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn original_deep_crossing() {
    for trial in 1..=10 {
        eprintln!("original crossing trial {trial}");
        crossing(0, 0, 5);
    }
}

fn crossing(x: i32, goal_x: i32, goal_z: i32) {
    let mut pool = Pool::spawn(x, 61., 0);
    pool.walk(BlockPos::new(goal_x, 61, goal_z), true);
    let mut entered = false;
    for _ in 0..250 {
        let out = pool.tick();
        entered |= pool.state().in_water;
        if let Some(r) = out.result {
            assert_eq!(r.status, OperationStatus::Completed);
            break;
        }
    }
    assert!(
        entered && pool.actor.is_idle(),
        "did not complete a water crossing"
    );
    let s = pool.state();
    assert!(
        s.on_ground && !s.in_water && (s.x.floor() as i32, s.z.floor() as i32) == (goal_x, goal_z)
    );
    for _ in 0..10 {
        pool.tick();
        assert!(pool.state().on_ground && !pool.state().in_water);
    }
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn shallow() {
    crossing(-16, -16, 5);
}
#[test]
#[ignore = "requires disposable swim fixture"]
fn medium() {
    crossing(13, 13, 8);
}
#[test]
#[ignore = "requires disposable swim fixture"]
fn wide() {
    crossing(32, 32, 11);
}
#[test]
#[ignore = "requires disposable swim fixture"]
fn diagonal() {
    crossing(13, 15, 7);
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn water_disabled() {
    let mut pool = Pool::spawn(0, 61., 0);
    pool.walk(BlockPos::new(0, 61, 5), false);
    assert!(matches!(
        pool.finish(10),
        OperationStatus::Failed(OperationFailure::NoReachablePath(_))
    ));
    assert!(!pool.state().in_water && pool.state().z < 1.0);
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn held_jump_expires_on_land() {
    let mut pool = Pool::spawn(0, 59., 3);
    for _ in 0..4 {
        pool.tick();
    }
    assert!(pool.state().in_water);
    pool.movement(1., true);
    for _ in 0..60 {
        pool.tick();
        let s = pool.state();
        if s.on_ground && !s.in_water && s.z > 4.0 {
            break;
        }
    }
    assert!(pool.state().on_ground && !pool.state().in_water);
    for _ in 0..16 {
        pool.tick();
        assert!(pool.state().on_ground, "extra jump on dry ground");
    }
    pool.movement(0., false);
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn land_jump_is_one_shot() {
    let mut pool = Pool::spawn(4, 61., 10);
    for _ in 0..4 {
        pool.tick();
    }
    assert!(pool.state().on_ground && !pool.state().in_water);
    pool.movement(0., true);
    let mut max_y = 61.0_f64;
    for i in 0..32 {
        pool.tick();
        max_y = max_y.max(pool.state().y);
        if i > 16 {
            assert!(pool.state().on_ground);
        }
    }
    assert!(max_y > 62.);
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn cancel_in_water() {
    let mut pool = Pool::spawn(13, 61., 0);
    pool.walk(BlockPos::new(13, 61, 8), true);
    for _ in 0..60 {
        let out = pool.tick();
        if pool.state().in_water && out.control.is_some_and(|frame| frame.jump) {
            let id = pool.actor.active_execution().unwrap();
            let stop = pool
                .actor
                .cancel_operation(pool.actor.control_epoch(), id)
                .unwrap();
            assert_eq!(stop.result.unwrap().status, OperationStatus::Cancelled);
            let frame = stop.control.unwrap();
            assert!(frame.has_movement && frame.forward == 0. && !frame.jump);
            pool.client().send_action_frame(&frame).unwrap();
            for _ in 0..24 {
                let idle = pool.tick();
                assert!(idle.control.is_none() && idle.result.is_none());
            }
            assert!(pool.state().in_water && pool.state().z < 5. && pool.state().vy <= 0.);
            return;
        }
    }
    panic!("never started swimming");
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn disconnect_in_water() {
    let mut pool = Pool::spawn(47, 57.5, 4);
    for _ in 0..3 {
        pool.tick();
    }
    pool.movement(0., true);
    for _ in 0..6 {
        pool.tick();
    }
    assert!(pool.state().in_water && pool.state().vy > 0.);
    let bot_id = pool.actor.id().0;
    drop(pool.client.take());
    std::thread::sleep(Duration::from_millis(850));
    let (client, world) = connect();
    pool.client = Some(client);
    pool.world = world;
    assert!(
        pool.client()
            .set_observation_profile(ObservationProfile {
                bot_id,
                tick_stride: 1,
                chunk_radius: 2,
                ..Default::default()
            })
            .unwrap()
            .applied
    );
    for _ in 0..8 {
        pool.tick();
    }
    assert!(pool.state().in_water && pool.state().vy < 0. && pool.state().y < 59.);
}

fn check_low_air(x: i32, expected: RecoveryOutcome) {
    let mut pool = Pool::spawn(x, 58., 12);
    pool.tick();
    pool.start(OperationRequest::Wait(WaitRequest { ticks: 500 }));
    let mut interrupted = false;
    for _ in 0..360 {
        let out = pool.tick();
        if let Some(result) = out.result {
            assert!(!interrupted);
            assert_eq!(
                result.status,
                OperationStatus::Interrupted(InterruptReason::LowAir)
            );
            assert!(pool.state().air <= 80 && out.control.as_ref().unwrap().jump);
            interrupted = true;
        }
        if let Some(report) = out.reflex_report {
            assert!(interrupted && pool.actor.is_idle());
            assert_eq!(report.reason, InterruptReason::LowAir);
            assert_eq!(report.outcome, expected);
            assert!(!out.control.unwrap().jump);
            if expected == RecoveryOutcome::TimedOut {
                assert!(report.finished_tick - report.started_tick >= 60);
                assert!(pool.actor.navigation_blocked());
            } else {
                assert!(!pool.state().in_water || pool.state().air >= 120);
            }
            for _ in 0..5 {
                assert!(pool.tick().control.is_none());
            }
            return;
        }
    }
    panic!("missing recovery report");
}

#[test]
#[ignore = "requires the deep lava pool on the disposable swim fixture"]
fn lava_reflex_lifts_unsupported_player_without_a_known_bank() {
    let mut pool = Pool::spawn(-26, 57.5, 12);
    let mut started = false;
    for _ in 0..35 {
        let out = pool.tick();
        let state = pool.state();
        assert!(state.is_alive && !state.on_ground);
        if out.reflex_started == Some(InterruptReason::InLava) {
            started = true;
            let frame = out.control.unwrap();
            assert!(state.in_lava && frame.jump && frame.forward == 0.);
        }
        // The sampled post-drag vy can be near zero while y increases each tick.
        if started && state.in_lava && state.y > 58.5 {
            return;
        }
    }
    panic!("lava escape did not lift the player above the spawn position");
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn low_air_open() {
    check_low_air(-18, RecoveryOutcome::Recovered);
}

#[test]
#[ignore = "requires disposable swim fixture"]
fn low_air_covered() {
    check_low_air(-9, RecoveryOutcome::TimedOut);
}
