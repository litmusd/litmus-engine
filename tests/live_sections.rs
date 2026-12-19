//! Destructive opt-in test, dedicated terrain and console only. See docs/stage_3_5_4.md.
use std::io::Write;
use std::os::unix::fs::FileTypeExt;
use std::time::{Duration, Instant};

use litmus_engine::control::BotActionBuilder;
use litmus_engine::engine::{SharedWorld, WorldProvider};
use litmus_engine::ipc::proto::v1::BotSpawnRequest;
use litmus_engine::ipc::{LitmusClient, ServerPush};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{MoveToRequest, OperationRejection, OperationStatus};
use litmus_engine::runtime::{Advancement, BotActor, BotId, OperationRequest, StartError};
use litmus_engine::vision::{FLAG_EMPTY, NavCell, ShmArena, ShmArenaDescriptor};

const FLOOR: BlockPos = BlockPos::new(40, 64, 4);

struct Fixture {
    client: LitmusClient,
    world: SharedWorld,
    dim: u32,
    actors: Vec<BotActor>,
    empty: bool,
    delta_tick: Option<u64>,
    mapped_tick: Option<u64>,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        for actor in &self.actors {
            let id = actor.id().0;
            if !matches!(self.client.despawn_bot(id, "section test complete"), Ok(r) if r.removed) {
                eprintln!("check disposable server for bot {id}");
            }
        }
    }
}

impl Fixture {
    fn connect() -> Self {
        let (mut client, auth) = LitmusClient::connect_and_auth(
            std::env::var("LITMUS_SECTION_TEST_SOCKET").unwrap(),
            &std::env::var("LITMUS_AUTH_TOKEN").unwrap(),
            "section-test",
            true,
        )
        .unwrap();
        client
            .set_read_timeout(Some(Duration::from_secs(6)))
            .unwrap();
        assert!(client.list_bots().unwrap().is_empty());
        let dim = auth
            .dimensions
            .iter()
            .position(|s| s == "minecraft:overworld")
            .unwrap() as u32;
        let arena =
            ShmArena::open_verified(&ShmArenaDescriptor::from(auth.shm_arena.as_ref().unwrap()))
                .unwrap();
        let world = SharedWorld::default();
        world.attach_shm(arena, &auth.dimensions);
        let mut fixture = Self {
            client,
            world,
            dim,
            actors: vec![],
            empty: false,
            delta_tick: None,
            mapped_tick: None,
        };
        for (x, yaw) in [(40, 0.), (43, 180.)] {
            let bot = fixture
                .client
                .spawn_bot(BotSpawnRequest {
                    name: format!("sec{:x}_{x}", std::process::id()),
                    dimension: "minecraft:overworld".into(),
                    x: x as f64 + 0.5,
                    y: 65.,
                    z: -0.5,
                    yaw,
                    pitch: 52.,
                    ..Default::default()
                })
                .unwrap();
            fixture.actors.push(BotActor::new(BotId(bot.bot_id)));
        }
        fixture
    }

    // Drive the same shared terrain and actor path as the workers. Deltas are
    // evidence only: never feed them into the mirror, fog or admission checks.
    fn next_state(&mut self) -> (usize, Option<OperationStatus>) {
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            assert!(Instant::now() < deadline, "no bot states");
            match self.client.next_push().unwrap() {
                ServerPush::PaletteSync(sync) => self.world.apply_palette(&sync),
                ServerPush::BlockDeltaBatch(batch) => {
                    if batch
                        .deltas
                        .iter()
                        .any(|d| (d.x, d.y, d.z) == (FLOOR.x, FLOOR.y, FLOOR.z) && d.state_id != 0)
                    {
                        self.delta_tick.get_or_insert(batch.server_tick);
                    }
                }
                ServerPush::ShmSectionBatch(batch) => {
                    let report = self.world.ingest_shm_batch(&batch).unwrap();
                    assert!(!report.has_failures(), "{report:?}");
                    for e in batch.sections {
                        if (e.dim_id, e.chunk_x, e.section_y, e.chunk_z) != (self.dim, 2, 4, 0) {
                            continue;
                        }
                        eprintln!("tick={} entry={e:?}", batch.server_tick);
                        if e.flags & FLAG_EMPTY != 0 {
                            assert!(self.mapped_tick.is_none());
                            self.empty = true;
                        } else {
                            assert!(
                                self.empty,
                                "restart the fixture with an empty target section"
                            );
                            assert!(self.mapped_tick.replace(batch.server_tick).is_none());
                            assert_eq!(self.delta_tick, self.mapped_tick);
                        }
                    }
                }
                ServerPush::EntitySnapshot(b) => self.world.ingest_entities(&b),
                ServerPush::BotEventBatch(b) => {
                    for actor in &mut self.actors {
                        actor.ingest_events(&b);
                    }
                }
                ServerPush::BotTickState(s) => {
                    if self.delta_tick.is_some_and(|tick| s.server_tick >= tick) {
                        assert_eq!(
                            self.mapped_tick, self.delta_tick,
                            "state before section mapping"
                        );
                    }
                    let i = self
                        .actors
                        .iter()
                        .position(|a| a.id().0 == s.bot_id)
                        .unwrap();
                    let out = self
                        .world
                        .tick_actor(&mut self.actors[i], s, Advancement::Realtime);
                    if let Some(frame) = out.control {
                        self.client.send_action_frame(&frame).unwrap();
                    }
                    return (i, out.result.map(|r| r.status));
                }
                ServerPush::ServerShutdown(_) => panic!("test server stopped"),
                ServerPush::ChunkSectionData(_) => panic!("expected SHM"),
            }
        }
    }

    fn wait_for(&mut self, ready: impl Fn(&Self) -> bool) {
        for _ in 0..120 {
            assert!(self.next_state().1.is_none());
            if ready(self) {
                return;
            }
        }
        panic!(
            "condition not met: empty={} delta={:?} mapping={:?}",
            self.empty, self.delta_tick, self.mapped_tick
        );
    }
}

#[test]
#[ignore = "requires fresh disposable section fixture and private console FIFO"]
fn new_platform_is_visible_only_to_observers_and_walkable() {
    let path = std::env::var("LITMUS_SECTION_TEST_CONSOLE").unwrap();
    assert!(std::fs::metadata(&path).unwrap().file_type().is_fifo());
    let mut console = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(path)
        .unwrap();
    let mut f = Fixture::connect();
    f.wait_for(|f| {
        f.empty
            && f.actors
                .iter()
                .all(|a| a.observation().is_some_and(|o| o.state.on_ground))
    });
    let request = OperationRequest::MoveTo(MoveToRequest::walking(FLOOR.offset(0, 1, 0)));
    let start = |a: &mut BotActor| a.start_operation(a.control_epoch(), request);
    let hidden = Err(StartError::Rejected(OperationRejection::TargetNotVisible));
    assert_eq!(start(&mut f.actors[0]), hidden);
    let fog = |a: &BotActor| {
        a.perception_debug()
            .unwrap()
            .fog
            .get(FLOOR.x, FLOOR.y, FLOOR.z)
    };
    let old = fog(&f.actors[1]);
    writeln!(console, "fill 39 64 0 41 64 6 stone").unwrap();
    f.wait_for(|f| {
        f.mapped_tick.is_some_and(|t| {
            f.actors
                .iter()
                .all(|a| a.observation().unwrap().server_tick >= t + 3)
        })
    });
    f.client
        .send_action(BotActionBuilder::new(f.actors[0].id().0).look_at_angles(0., 18.))
        .unwrap();
    f.wait_for(|f| (f.actors[0].observation().unwrap().state.pitch - 18.).abs() < 0.1);
    assert_eq!(fog(&f.actors[0]), NavCell::Solid);
    assert_eq!(fog(&f.actors[1]), old);
    assert_eq!(start(&mut f.actors[1]), hidden);
    start(&mut f.actors[0]).unwrap();
    for _ in 0..200 {
        if let (0, Some(status)) = f.next_state() {
            assert_eq!(status, OperationStatus::Completed);
            let s = f.actors[0].observation().unwrap().state;
            eprintln!(
                "arrival tick={} at ({},{},{})",
                s.server_tick, s.x, s.y, s.z
            );
            assert!(s.on_ground && BlockPos::from_f64(s.x, s.y, s.z) == FLOOR.offset(0, 1, 0));
            assert_eq!(fog(&f.actors[1]), old);
            return;
        }
    }
    panic!("did not reach the new platform");
}
