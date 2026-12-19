use litmus_engine::action::{ActionFailure, TickContext};
use litmus_engine::control::BotActionBuilder;
use litmus_engine::ipc::proto::v1::{BotActionFrame, BotTickState};
use litmus_engine::nav::{BlockPos, InvalidReason};
use litmus_engine::operation::{
    InterruptReason, MoveTo, MoveToPhase, MoveToRequest, Operation, OperationContext,
    OperationFailure, OperationRejection, OperationStatus,
};
use litmus_engine::vision::{BlockFace, FogOfWar, HitGrid, NavCell, RayHit, VisibilityFrame};

struct Scene {
    state: BotTickState,
    fog: FogOfWar,
    visible: VisibilityFrame,
    request: MoveToRequest,
}

impl Scene {
    fn new(length: i32, width: i32) -> Self {
        let state = BotTickState {
            bot_id: 1,
            is_alive: true,
            on_ground: true,
            x: 0.5,
            y: 64.0,
            z: 0.5,
            ..Default::default()
        };
        let mut fog = FogOfWar::new();
        for x in 0..=width {
            for z in 0..=length {
                fog.record_bot_contact(x, 64, z, true, false, false);
            }
        }
        let mut visible = VisibilityFrame::default();
        let mut grid = HitGrid::new(1, 1);
        grid.as_mut_slice()[0] = RayHit {
            hit: true,
            face: BlockFace::PosY,
            block_y: 63,
            block_z: length,
            ..RayHit::miss(10.0)
        };
        visible.update(&state, &grid);
        Self {
            state,
            fog,
            visible,
            request: MoveToRequest::walking(BlockPos::new(0, 64, length)),
        }
    }
    fn ctx(&self) -> OperationContext<'_> {
        OperationContext {
            tick: TickContext::new(&self.state, &self.fog),
            visibility: &self.visible,
        }
    }
    fn start(&self) -> MoveTo {
        MoveTo::start(self.request, &self.ctx()).unwrap()
    }
    fn tick(&mut self, operation: &mut MoveTo) -> (OperationStatus, BotActionFrame) {
        let mut out = BotActionBuilder::new(1);
        let result = operation.tick(&self.ctx(), &mut out);
        self.state.server_tick += 1;
        (result, out.build())
    }
    // Simulate a successful maneuver by feeding its observed endpoint back next tick.
    fn follow(&mut self, operation: &mut MoveTo) -> OperationStatus {
        for _ in 0..100 {
            let (status, frame) = self.tick(operation);
            if status != OperationStatus::Running {
                assert!(frame.has_movement && frame.forward == 0.0);
                return status;
            }
            if frame.forward > 0.0 {
                let f = operation.follower().unwrap();
                let pos = f.steps()[f.completed_steps()].end_pos();
                [self.state.x, self.state.y, self.state.z] = pos.feet_center();
            }
        }
        panic!("route did not terminate");
    }
}

#[test]
fn admission_is_strict_but_losing_sight_afterwards_is_fine() {
    let mut s = Scene::new(5, 0);
    let mut bad = s.request;
    bad.profile.allow_break = true;
    assert!(matches!(
        MoveTo::start(bad, &s.ctx()),
        Err(OperationRejection::InvalidPolicy)
    ));
    s.request.arrival_radius = 1;
    let mut m = s.start();
    s.visible.update(&s.state, &HitGrid::default());
    assert!(matches!(
        MoveTo::start(s.request, &s.ctx()),
        Err(OperationRejection::TargetNotVisible)
    ));
    assert_eq!(s.follow(&mut m), OperationStatus::Completed);
    assert_eq!(s.state.z, 4.5);
    assert_eq!(m.progress().replans, 0);
    assert!(!s.tick(&mut m).1.has_movement);
}

#[test]
fn obstructed_path_stops_then_detours_without_touching_fog() {
    let mut s = Scene::new(5, 1);
    let mut m = s.start();
    assert!(s.tick(&mut m).1.forward > 0.0);
    s.fog.set(0, 65, 2, NavCell::Solid);
    let (status, frame) = s.tick(&mut m);
    assert_eq!(status, OperationStatus::Running);
    assert!(frame.has_movement && frame.forward == 0.0);
    assert_eq!(m.progress().phase, MoveToPhase::Replanning);
    assert!(matches!(
        m.progress().last_failure,
        Some(OperationFailure::PathInvalidated {
            index: 1,
            reason: InvalidReason::BodyBlocked,
            ..
        })
    ));
    assert_eq!(s.follow(&mut m), OperationStatus::Completed);
    assert_eq!(m.progress().replans, 1);
    assert_eq!(s.fog.get(0, 65, 2), NavCell::Solid);
}

#[test]
fn blocked_corridor_and_lost_destination_are_distinct() {
    for z in [1, 4] {
        let mut s = Scene::new(4, 0);
        let mut m = s.start();
        s.tick(&mut m);
        s.fog.set(0, 63, z, NavCell::Passable);
        if z == 4 {
            s.state.z = 1.5;
        }
        let status = s.follow(&mut m);
        if z == 4 {
            assert_eq!(
                status,
                OperationStatus::Failed(OperationFailure::DestinationBlocked)
            );
        } else {
            assert!(matches!(
                status,
                OperationStatus::Failed(OperationFailure::NoReachablePath(_))
            ));
        }
    }
}

#[test]
fn productive_partial_segments_do_not_consume_recovery_budget() {
    let mut s = Scene::new(10, 0);
    s.request.max_replans = 0;
    s.request.profile.max_expansions = 3;
    let mut m = s.start();
    assert_eq!(s.follow(&mut m), OperationStatus::Completed);
    assert_eq!(s.state.z, 10.5);
    assert!(m.progress().continuations >= 3);
    assert_eq!(m.progress().replans, 0);
}

#[test]
fn stuck_recovery_avoids_the_failed_first_step() {
    let mut s = Scene::new(4, 1);
    let mut m = s.start();
    for _ in 0..21 {
        s.tick(&mut m);
    }
    assert_eq!(
        m.progress().last_failure,
        Some(OperationFailure::ActionFailed(ActionFailure::Stuck))
    );
    s.tick(&mut m);
    assert_eq!(m.follower().unwrap().steps()[0].end_pos().x, 1);
    assert_eq!(s.follow(&mut m), OperationStatus::Completed);
}

#[test]
fn displacement_replans_from_actual_feet_and_exhausts_finite_budget() {
    let mut s = Scene::new(5, 2);
    s.request.max_replans = 1;
    let mut m = s.start();
    s.tick(&mut m);
    s.state.x = 2.5;
    s.tick(&mut m);
    assert!(matches!(
        m.progress().last_failure,
        Some(OperationFailure::PathInvalidated {
            reason: InvalidReason::OffRoute,
            ..
        })
    ));
    assert!(s.tick(&mut m).1.forward > 0.0);
    s.state.x = 0.5;
    let (status, frame) = s.tick(&mut m);
    assert_eq!(
        status,
        OperationStatus::Failed(OperationFailure::ReplanLimitExceeded)
    );
    assert_eq!(frame.forward, 0.0);
}

#[test]
fn skipped_ticks_count_toward_budgets_and_duplicates_do_not_advance() {
    for (n, reason) in [
        (100, OperationFailure::NoProgress),
        (400, OperationFailure::Timeout),
    ] {
        let mut s = Scene::new(3, 0);
        let mut m = s.start();
        s.tick(&mut m);
        s.state.server_tick = 0;
        assert!(!s.tick(&mut m).1.has_movement);
        s.state.server_tick = n;
        let (status, frame) = s.tick(&mut m);
        assert_eq!(status, OperationStatus::Failed(reason));
        assert!(frame.has_movement && frame.forward == 0.0);
    }
}

#[test]
fn default_deadline_stops_once_at_400_elapsed_ticks() {
    let mut s = Scene::new(3, 0);
    s.request.no_progress_ticks = 500; // Isolate the overall deadline.
    let mut m = s.start();
    s.state.server_tick = 399;
    assert_eq!(s.tick(&mut m).0, OperationStatus::Running);
    assert_eq!(m.progress().remaining_ticks, 1);
    let (status, stop) = s.tick(&mut m);
    assert_eq!(status, OperationStatus::Failed(OperationFailure::Timeout));
    assert!(stop.has_movement && stop.forward == 0.0);
    assert!(!s.tick(&mut m).1.has_movement);
}

#[test]
fn cancellation_and_interruption_are_terminal() {
    for cancel in [true, false] {
        let mut s = Scene::new(3, 0);
        let mut m = s.start();
        s.tick(&mut m);
        let mut out = BotActionBuilder::new(1);
        let status = if cancel {
            m.cancel(&mut out)
        } else {
            m.interrupt(InterruptReason::ControllerStop, &mut out)
        };
        assert_eq!(
            status,
            if cancel {
                OperationStatus::Cancelled
            } else {
                OperationStatus::Interrupted(InterruptReason::ControllerStop)
            }
        );
        assert_eq!(out.build().forward, 0.0);
        let (again, frame) = s.tick(&mut m);
        assert_eq!(again, status);
        assert!(!frame.has_movement);
    }
}
