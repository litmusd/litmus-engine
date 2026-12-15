//! Replay through the public actor API. No assumed movement or camera feedback.
use litmus_engine::ipc::proto::v1::{
    BotEvent, BotEventBatch, BotEventType, BotTickState, HeldActionMode,
};
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{
    InterruptReason, LookAtRequest, MoveToRequest, OperationStatus, ScanPattern, ScanRequest,
    WaitRequest,
};
use litmus_engine::runtime::*;
use litmus_engine::vision::{BlockFace, HitGrid, NavCell, RayHit};

const GOAL: BlockPos = BlockPos::new(0, 64, 2);

#[derive(Clone, Copy, Debug)]
enum Input {
    Tick(u64, Advancement),
    Wet,
    Lava,
    Dead,
    Foreign,
    Damage,
    Start(OperationRequest),
    Cancel,
    Abort,
    Stale,
    Reset,
}
use Advancement::*;
use Input::*;

#[derive(Debug, PartialEq)]
struct Record {
    output: RuntimeOutput,
    admission: Option<Result<ExecutionId, StartError>>,
    epoch: ControlEpoch,
    active: Option<ExecutionId>,
    progress: String,
    state: Option<(u64, bool, bool, NavCell)>,
}

struct Replay {
    actor: BotActor,
    tick: u64,
    previous: Option<ControlEpoch>,
    accepted: u64,
    finished: u64,
}

impl Replay {
    fn new(id: u32) -> Self {
        fn require_send<T: Send>() {}
        require_send::<BotActor>();
        Self {
            actor: BotActor::new(BotId(id)),
            tick: 0,
            previous: None,
            accepted: 0,
            finished: 0,
        }
    }

    fn apply(&mut self, input: Input) -> Record {
        let actor = &mut self.actor;
        let epoch = actor.control_epoch();
        let active = actor.active_execution();
        let id = actor.id().0;
        let mut output = RuntimeOutput::default();
        let mut admission = None;
        match input {
            Start(req) => {
                let result = actor.start_operation(epoch, req);
                if let Ok(execution) = result {
                    assert!(active.is_none());
                    self.accepted += 1;
                    assert_eq!(execution.sequence(), self.accepted);
                } else {
                    assert_eq!(actor.active_execution(), active);
                }
                admission = Some(result);
            }
            Stale => {
                if let Some(old) = self.previous {
                    assert_eq!(actor.abort_control_epoch(old), Err(StopError::StaleEpoch));
                    assert_eq!(
                        actor.start_operation(old, wait()),
                        Err(StartError::StaleEpoch)
                    );
                    assert_eq!(actor.active_execution(), active);
                    assert_eq!(actor.control_epoch(), epoch);
                }
            }
            Cancel => {
                if let Some(execution) = active {
                    output = actor.cancel_operation(epoch, execution).unwrap();
                }
            }
            Abort => output = actor.abort_control_epoch(epoch).unwrap(),
            Reset => {
                output = actor.reset();
                self.tick = 0;
            }
            Damage => actor.ingest_events(&BotEventBatch {
                bot_id: id,
                server_tick: self.tick + 1,
                events: vec![BotEvent {
                    r#type: BotEventType::BotEventDamageTaken as i32,
                    ..Default::default()
                }],
            }),
            _ => {
                let (delta, advancement) = match input {
                    Tick(d, m) => (d, m),
                    _ => (1, Realtime),
                };
                let foreign = matches!(input, Foreign);
                let duplicate = delta == 0 && actor.observation().is_some();
                if !foreign {
                    self.tick += delta;
                }
                let state = BotTickState {
                    bot_id: if foreign { id + 100 } else { id },
                    server_tick: if foreign { self.tick + 500 } else { self.tick },
                    x: 0.5,
                    y: 64.0,
                    z: 0.5,
                    on_ground: true,
                    is_alive: !matches!(input, Dead),
                    in_lava: matches!(input, Lava),
                    in_water: matches!(input, Wet),
                    air: if matches!(input, Wet) { 40 } else { 300 },
                    health: 20.0,
                    ..Default::default()
                };
                let mut hits = HitGrid::new(1, 1);
                hits.as_mut_slice()[0] = RayHit {
                    hit: true,
                    block_y: 63,
                    block_z: 2,
                    face: BlockFace::PosY,
                    ..RayHit::miss(8.0)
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
                output = actor.tick(Observation {
                    state: Box::new(state),
                    hits: &hits,
                    cells: &cells,
                    advancement,
                });
                if foreign || duplicate {
                    assert_eq!(output, RuntimeOutput::default());
                    assert_eq!(actor.active_execution(), active);
                    assert_eq!(actor.control_epoch(), epoch);
                }
            }
        }
        if epoch != actor.control_epoch() {
            assert_eq!(actor.control_epoch().generation(), epoch.generation() + 1);
            self.previous = Some(epoch);
        }
        if let Some(frame) = &output.control {
            assert_eq!(frame.bot_id, id);
            assert!(
                [frame.forward, frame.strafe, frame.yaw, frame.pitch]
                    .iter()
                    .all(|v| v.is_finite())
            );
            assert!(
                frame.forward.abs() <= 1.0
                    && frame.strafe.abs() <= 1.0
                    && frame.pitch.abs() <= 90.0
            );
        }
        if let Some(result) = output.result {
            assert_eq!(Some(result.execution_id), active);
            assert_eq!(result.bot_id, actor.id());
            assert_ne!(result.status, OperationStatus::Running);
            self.finished += 1;
            assert_eq!(result.execution_id.sequence(), self.finished);
            let frame = output.control.as_ref().unwrap();
            assert_eq!(frame.attack_mode, HeldActionMode::HeldActionNone as i32);
            assert_eq!(frame.use_mode, HeldActionMode::HeldActionNone as i32);
            if actor.active_reflex().is_none() {
                assert!(frame.has_movement && !frame.jump && !frame.sprint && !frame.sneak);
                assert_eq!((frame.forward, frame.strafe), (0.0, 0.0));
            }
        }
        assert_eq!(
            self.accepted - self.finished,
            u64::from(actor.active_execution().is_some())
        );
        if actor.navigation_blocked() {
            assert!(actor.is_idle());
        }
        Record {
            output,
            admission,
            epoch: actor.control_epoch(),
            active: actor.active_execution(),
            progress: format!("{:?}", actor.operation_progress()),
            state: actor.observation().map(|obs| {
                let debug = actor.perception_debug().unwrap();
                (
                    obs.server_tick,
                    obs.state.is_alive,
                    debug.visibility.is_top_visible(GOAL.offset(0, -1, 0)),
                    debug.fog.get(0, 63, 2),
                )
            }),
        }
    }
}

fn wait() -> OperationRequest {
    OperationRequest::Wait(WaitRequest { ticks: 40 })
}
fn walk() -> OperationRequest {
    OperationRequest::MoveTo(MoveToRequest::walking(GOAL))
}
fn scan() -> OperationRequest {
    OperationRequest::Scan(ScanRequest::new(ScanPattern::Surroundings))
}

#[test]
fn compound_replay_survives_freeze_escalation_reset_and_delayed_commands() {
    let stream = [
        Tick(1, Realtime),
        Start(walk()),
        Tick(1, Realtime),
        Damage,
        Tick(5, Realtime),
        Stale,
        Start(scan()),
        Tick(1, Realtime),
        Wet,
        Abort,
        Lava,
        Dead,
        Tick(1, Realtime),
        Start(wait()),
        Tick(800, Frozen),
        Tick(30, Step),
        Tick(39, Realtime),
        Reset,
        Tick(1, Realtime),
        Stale,
        Start(walk()),
        Cancel,
    ];
    let mut baseline = Replay::new(1);
    let trace: Vec<_> = stream.iter().map(|i| baseline.apply(*i)).collect();
    assert_eq!(
        trace[4].output.reflex_started,
        Some(InterruptReason::DamageTaken)
    );
    assert_eq!(
        trace[10].output.reflex_started,
        Some(InterruptReason::InLava)
    );
    assert_eq!(
        trace[16].output.result.unwrap().status,
        OperationStatus::Completed
    );
    assert_eq!((baseline.accepted, baseline.finished), (4, 4));
    for _ in 0..3 {
        let mut replay = Replay::new(1);
        for (n, input) in stream.iter().enumerate() {
            assert_eq!(replay.apply(*input), trace[n], "step {n}: {input:?}");
        }
    }
}

fn generated(mut seed: u64) -> Vec<Input> {
    let mut stream = vec![Tick(1, Realtime)];
    for _ in 0..4096 {
        seed = seed.wrapping_mul(6364136223846793005).wrapping_add(1);
        stream.push(match seed >> 59 {
            0 => Reset,
            1 => Abort,
            2 => Cancel,
            3 => Stale,
            4 => Damage,
            5 => Foreign,
            6 => Dead,
            7 => Wet,
            8 => Lava,
            9 => Tick(0, Realtime),
            10 => Tick(30, Frozen),
            11 => Tick(50, Step),
            12 => Tick(80, Realtime),
            13 | 14 => Start(walk()),
            15 => Start(wait()),
            16 => Start(scan()),
            17 => Start(OperationRequest::LookAt(LookAtRequest::angles(90.0, 20.0))),
            _ => Tick(1, Realtime),
        });
    }
    stream.push(Reset);
    stream
}

#[test]
fn interleaved_generated_streams_match_isolated_execution() {
    let streams = [generated(17), generated(88), generated(501)];
    let traces: Vec<Vec<_>> = streams
        .iter()
        .enumerate()
        .map(|(i, stream)| {
            let mut isolated = Replay::new(i as u32 + 1);
            let trace = stream.iter().map(|input| isolated.apply(*input)).collect();
            assert!(isolated.accepted > 100);
            assert_eq!(isolated.accepted, isolated.finished);
            trace
        })
        .collect();
    let mut actors = [Replay::new(1), Replay::new(2), Replay::new(3)];
    for n in 0..streams[0].len() {
        for k in 0..3 {
            let i = (n + k) % 3;
            let input = streams[i][n];
            assert_eq!(
                actors[i].apply(input),
                traces[i][n],
                "actor {i}, step {n}: {input:?}"
            );
        }
    }
}
