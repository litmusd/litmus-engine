use litmus_engine::action::{ActionFailure, TickContext};
use litmus_engine::control::BotActionBuilder;
use litmus_engine::ipc::proto::v1::{BotActionFrame, BotTickState, HeldActionMode};
use litmus_engine::nav::InvalidReason;
use litmus_engine::nav::{
    BlockPos, GaitPolicy, MoveProfile, NavPlanner, PathStep, PlanResult, UnknownPolicy,
};
use litmus_engine::operation::{
    InterruptReason, Operation, OperationContext, OperationFailure, OperationRejection,
    OperationStatus, PathFollower,
};
use litmus_engine::vision::{FogOfWar, NavCell, VisibilityFrame};

fn terrain(step: PathStep) -> FogOfWar {
    let mut fog = FogOfWar::new();
    for pos in [START, NEXT] {
        for y in 60..=66 {
            fog.set(pos.x, y, pos.z, NavCell::Passable);
        }
    }
    fog.set(START.x, 63, START.z, NavCell::Solid);
    let end = step.end_pos();
    match step {
        PathStep::ClimbTo { .. } => fog.set(0, 64, 0, NavCell::Climbable),
        PathStep::SwimTo { .. } => {
            fog.set(0, 64, 0, NavCell::Water);
            fog.set(end.x, end.y, end.z, NavCell::Water);
        }
        _ => fog.set(end.x, end.y - 1, end.z, NavCell::Solid),
    }
    fog
}

const START: BlockPos = BlockPos::new(0, 64, 0);
const NEXT: BlockPos = START.offset(0, 0, 1);
const WALK: PathStep = PathStep::MoveTo { target: NEXT };

fn walking() -> MoveProfile {
    PathFollower::walking_profile(GaitPolicy::Walk)
}

fn state(pos: BlockPos) -> BotTickState {
    let [x, y, z] = pos.feet_center();
    BotTickState {
        bot_id: 1,
        x,
        y,
        z,
        on_ground: true,
        air: 300,
        ..Default::default()
    }
}

fn tick(
    follower: &mut PathFollower,
    state: &BotTickState,
    fog: &FogOfWar,
) -> (OperationStatus, BotActionFrame) {
    let mut out = BotActionBuilder::new(state.bot_id);
    // The follower must not re-admit the goal when the camera turns away.
    let ctx = OperationContext {
        tick: TickContext::new(state, fog),
        visibility: &VisibilityFrame::default(),
    };
    let status = follower.tick(&ctx, &mut out);
    (status, out.build())
}

fn assert_stopped(frame: BotActionFrame) {
    assert!(frame.has_movement);
    assert_eq!((frame.forward, frame.strafe), (0.0, 0.0));
    assert!(!frame.jump && !frame.sprint && !frame.sneak);
    assert_eq!(frame.attack_mode, HeldActionMode::HeldActionNone as i32);
    assert_eq!(frame.use_mode, HeldActionMode::HeldActionNone as i32);
}

#[test]
fn consumes_real_astar_steps_in_order_without_requiring_continuous_visibility() {
    let mut fog = FogOfWar::new();
    let end = NEXT.offset(0, 0, 1);
    for pos in [START, NEXT, end] {
        fog.record_bot_contact(pos.x, pos.y, pos.z, true, false, false);
    }
    let profile = PathFollower::walking_profile(GaitPolicy::Sneak);
    assert_eq!(profile.unknown_policy, UnknownPolicy::Blocked);
    assert!(
        !profile.allow_parkour
            && !profile.allow_doors
            && !profile.allow_water
            && !profile.allow_place
            && !profile.allow_break
    );
    let PlanResult::Complete { steps, .. } = NavPlanner::new().plan(&fog, START, end, 0, &profile)
    else {
        panic!("flat corridor should be connected")
    };
    let mut follower = PathFollower::new(START, steps, &profile).unwrap();
    for (i, pos) in [START, NEXT].into_iter().enumerate() {
        let (status, frame) = tick(&mut follower, &state(pos), &fog);
        assert_eq!(status, OperationStatus::Running);
        assert!(frame.sneak && frame.forward > 0.0);
        assert_eq!(follower.completed_steps(), i);
        let (status, frame) = tick(&mut follower, &state(pos.offset(0, 0, 1)), &fog);
        assert_stopped(frame);
        assert_eq!(follower.completed_steps(), i + 1);
        assert_eq!(
            status,
            if i == 0 {
                OperationStatus::Running
            } else {
                OperationStatus::Completed
            }
        );
    }
    let mut out = BotActionBuilder::new(1);
    assert_eq!(follower.cancel(&mut out), OperationStatus::Completed);
    assert!(out.is_empty());
}

#[test]
fn rejects_entire_path_if_even_a_later_step_is_unsupported_or_disabled() {
    let mut profile = walking();
    profile.allow_climb = false;
    let target = NEXT.offset(0, 0, 1);
    for step in [
        PathStep::OpenDoor {
            door: target,
            through: target,
        },
        PathStep::ParkourJump {
            takeoff: NEXT,
            landing: target,
        },
        PathStep::BreakBlock { target },
    ] {
        assert_eq!(
            PathFollower::new(START, vec![WALK, step], &profile).unwrap_err(),
            OperationRejection::UnsupportedStep(step)
        );
    }
    for step in [
        PathStep::SwimTo { target },
        PathStep::ClimbTo {
            target: NEXT.offset(0, 1, 0),
        },
        PathStep::FallTo {
            target: target.offset(0, -4, 0),
        },
    ] {
        assert_eq!(
            PathFollower::new(START, vec![WALK, step], &profile).unwrap_err(),
            OperationRejection::DisallowedStep(step)
        );
    }
}

#[test]
fn vertical_and_water_steps_issue_their_own_controls_and_finish() {
    let mut profile = walking();
    profile.allow_water = true;
    for step in [
        PathStep::StepUp {
            target: NEXT.offset(0, 1, 0),
        },
        PathStep::FallTo {
            target: NEXT.offset(0, -2, 0),
        },
        PathStep::ClimbTo {
            target: START.offset(0, 1, 0),
        },
        PathStep::SwimTo { target: NEXT },
        PathStep::SwimTo {
            target: START.offset(0, 1, 0),
        },
    ] {
        let mut follower = PathFollower::new(START, vec![step], &profile).unwrap();
        let fog = terrain(step);
        let mut bot = state(START);
        bot.yaw = 47.0;
        bot.in_water = matches!(step, PathStep::SwimTo { .. });
        bot.on_ground = !bot.in_water;
        let (status, frame) = tick(&mut follower, &bot, &fog);
        assert_eq!(status, OperationStatus::Running);
        assert!(frame.has_movement);
        assert_eq!(frame.jump, !matches!(step, PathStep::FallTo { .. }));
        if matches!(step, PathStep::ClimbTo { .. }) {
            assert!(frame.has_look && frame.pitch < 0.0);
            assert_eq!(frame.yaw, bot.yaw);
        }
        if let PathStep::SwimTo { target } = step {
            assert_eq!(frame.forward > 0.0, target == NEXT);
        }
        [bot.x, bot.y, bot.z] = step.end_pos().feet_center();
        let (status, frame) = tick(&mut follower, &bot, &fog);
        assert_eq!(status, OperationStatus::Completed);
        assert_stopped(frame);
    }
}

#[test]
fn drop_keeps_steering_while_still_on_the_takeoff_ledge() {
    let target = NEXT.offset(0, -1, 0);
    let fog = terrain(PathStep::FallTo { target });
    let mut follower =
        PathFollower::new(START, vec![PathStep::FallTo { target }], &walking()).unwrap();
    let mut bot = state(START);
    bot.z = 1.15; // 0.35 from the target center, but still supported by the previous block.
    let (status, frame) = tick(&mut follower, &bot, &fog);
    assert_eq!(status, OperationStatus::Running);
    assert!(frame.forward > 0.0);
    let (status, frame) = tick(&mut follower, &state(target), &fog);
    assert_eq!(status, OperationStatus::Completed);
    assert_stopped(frame);
}

#[test]
fn does_not_advance_while_airborne_or_on_the_wrong_floor() {
    let fog = terrain(WALK);
    let mut bot = state(NEXT);
    bot.on_ground = false;
    let mut follower = PathFollower::new(START, vec![WALK], &walking()).unwrap();
    assert_eq!(tick(&mut follower, &bot, &fog).0, OperationStatus::Running);
    assert_eq!(follower.completed_steps(), 0);
    for (step, height) in [
        (WALK, 63.0),
        (
            PathStep::StepUp {
                target: NEXT.offset(0, 1, 0),
            },
            66.0,
        ),
        (
            PathStep::FallTo {
                target: NEXT.offset(0, -1, 0),
            },
            62.0,
        ),
    ] {
        let mut follower = PathFollower::new(START, vec![step], &walking()).unwrap();
        let fog = terrain(step);
        bot.on_ground = true;
        bot.y = height;
        let (status, frame) = tick(&mut follower, &bot, &fog);
        assert_eq!(
            status,
            OperationStatus::Failed(OperationFailure::PathInvalidated {
                index: 0,
                step,
                reason: InvalidReason::OffRoute,
            })
        );
        assert_stopped(frame);
        assert_eq!(follower.completed_steps(), 0);
    }
}

#[test]
fn surface_swim_walks_off_dry_bank_before_holding_jump() {
    let mut profile = walking();
    profile.allow_water = true;
    let mut fog = terrain(WALK);
    fog.set(0, 63, 1, NavCell::Water);
    let step = PathStep::SwimTo { target: NEXT };
    let mut follower = PathFollower::new(START, vec![step], &profile).unwrap();
    let mut bot = state(START);
    let (status, frame) = tick(&mut follower, &bot, &fog);
    assert_eq!(status, OperationStatus::Running);
    assert!(frame.forward > 0.0 && !frame.jump);

    bot.on_ground = false;
    bot.z = 1.0;
    bot.y = 63.75;
    assert!(!tick(&mut follower, &bot, &fog).1.jump);
    bot.in_water = true;
    let (status, frame) = tick(&mut follower, &bot, &fog);
    assert_eq!(status, OperationStatus::Running);
    assert!(frame.forward > 0.0 && frame.jump);
    bot.z = 1.5;
    let (status, frame) = tick(&mut follower, &bot, &fog);
    assert_eq!(status, OperationStatus::Completed);
    assert_stopped(frame);
}

#[test]
fn shallow_contact_does_not_mask_blocked_swims_or_unexpected_depth() {
    let mut profile = walking();
    profile.allow_water = true;
    let step = PathStep::SwimTo { target: NEXT };
    for (y, reason) in [
        (63, InvalidReason::SwimBlocked),
        (62, InvalidReason::OffRoute),
    ] {
        let mut fog = terrain(WALK);
        fog.set(0, 63, 0, NavCell::Water);
        fog.set(0, y, 0, NavCell::Water);
        fog.set(0, 63, 1, NavCell::Water);
        if y == 63 {
            fog.set(0, 65, 1, NavCell::Solid);
        }
        let mut bot = state(BlockPos::new(0, y, 0));
        bot.in_water = true;
        let mut follower = PathFollower::new(START, vec![step], &profile).unwrap();
        let (status, frame) = tick(&mut follower, &bot, &fog);
        assert_stopped(frame);
        assert_eq!(
            status,
            OperationStatus::Failed(OperationFailure::PathInvalidated {
                index: 0,
                step,
                reason,
            })
        );
    }
}

#[test]
fn losing_a_ladder_or_water_stops_the_active_maneuver() {
    let mut profile = walking();
    profile.allow_water = true;
    for (step, reason) in [
        (
            PathStep::ClimbTo {
                target: START.offset(0, 1, 0),
            },
            InvalidReason::ClimbBlocked,
        ),
        (
            PathStep::SwimTo { target: NEXT },
            InvalidReason::SwimBlocked,
        ),
    ] {
        let mut fog = terrain(step);
        let mut follower = PathFollower::new(START, vec![step], &profile).unwrap();
        assert_eq!(
            tick(&mut follower, &state(START), &fog).0,
            OperationStatus::Running
        );
        fog.set(0, 64, 0, NavCell::Passable);
        fog.set(0, 64, 1, NavCell::Passable);
        let (status, frame) = tick(&mut follower, &state(START), &fog);
        assert_stopped(frame);
        assert_eq!(
            status,
            OperationStatus::Failed(OperationFailure::PathInvalidated {
                index: 0,
                step,
                reason
            })
        );
    }
}

#[test]
fn landing_on_an_unexpected_ledge_stops_before_the_next_input() {
    let step = PathStep::FallTo {
        target: NEXT.offset(0, -3, 0),
    };
    let fog = terrain(step);
    let mut follower = PathFollower::new(START, vec![step], &walking()).unwrap();
    let mut bot = state(START);
    assert!(tick(&mut follower, &bot, &fog).1.forward > 0.0);
    bot.y -= 1.0;
    bot.on_ground = false;
    assert_eq!(tick(&mut follower, &bot, &fog).0, OperationStatus::Running);
    bot.on_ground = true;
    let (status, frame) = tick(&mut follower, &bot, &fog);
    assert_stopped(frame);
    assert_eq!(
        status,
        OperationStatus::Failed(OperationFailure::PathInvalidated {
            index: 0,
            step,
            reason: InvalidReason::OffRoute
        })
    );
}

#[test]
fn stuck_action_preserves_its_counters_and_never_restarts() {
    let fog = terrain(WALK);
    let mut follower = PathFollower::new(START, vec![WALK], &walking()).unwrap();
    let mut bot = state(START);
    let expected = OperationStatus::Failed(OperationFailure::ActionFailed(ActionFailure::Stuck));
    for n in 1..=21 {
        bot.server_tick = n;
        let (status, frame) = tick(&mut follower, &bot, &fog);
        if n < 21 {
            assert_eq!(status, OperationStatus::Running);
        } else {
            assert_eq!(status, expected);
            assert_stopped(frame);
        }
    }
    let (status, frame) = tick(&mut follower, &state(NEXT), &fog);
    assert_eq!(status, expected);
    assert!(!frame.has_movement);
    assert_eq!(follower.completed_steps(), 0);
}

#[test]
fn invalidation_stops_before_issuing_input_and_reports_the_step() {
    for (y, cell, reason) in [
        (63, NavCell::Passable, InvalidReason::MissingSupport),
        (65, NavCell::Solid, InvalidReason::BodyBlocked),
        (64, NavCell::Hazard, InvalidReason::BodyBlocked),
        (65, NavCell::Unknown, InvalidReason::BodyBlocked),
    ] {
        let mut fog = terrain(WALK);
        let mut follower = PathFollower::new(START, vec![WALK], &walking()).unwrap();
        assert!(tick(&mut follower, &state(START), &fog).1.forward > 0.0);
        fog.set(0, y, 1, cell);
        let (status, frame) = tick(&mut follower, &state(START), &fog);
        assert_stopped(frame);
        assert_eq!(
            status,
            OperationStatus::Failed(OperationFailure::PathInvalidated {
                index: 0,
                step: WALK,
                reason
            })
        );
    }
}

#[test]
fn invalid_diagonal_and_lookahead_are_checked_before_moving() {
    let mut fog = terrain(WALK);
    let diagonal = PathStep::MoveTo {
        target: NEXT.offset(1, 0, 1),
    };
    fog.record_bot_contact(1, 64, 2, true, false, false);
    let mut follower = PathFollower::new(START, vec![WALK, diagonal], &walking()).unwrap();
    let (status, frame) = tick(&mut follower, &state(START), &fog);
    assert_stopped(frame);
    assert_eq!(
        status,
        OperationStatus::Failed(OperationFailure::PathInvalidated {
            index: 1,
            step: diagonal,
            reason: InvalidReason::CornerBlocked
        })
    );
}

#[test]
fn airborne_actions_finish_landing_before_reacting_to_later_changes() {
    for step in [
        PathStep::StepUp {
            target: NEXT.offset(0, 1, 0),
        },
        PathStep::FallTo {
            target: NEXT.offset(0, -2, 0),
        },
    ] {
        let mut fog = terrain(step);
        let target = step.end_pos().offset(0, 0, 1);
        fog.record_bot_contact(target.x, target.y, target.z, true, false, false);
        let mut follower =
            PathFollower::new(START, vec![step, PathStep::MoveTo { target }], &walking()).unwrap();
        let mut bot = state(START);
        assert_eq!(tick(&mut follower, &bot, &fog).0, OperationStatus::Running);
        bot.on_ground = false;
        fog.set(0, 63, 0, NavCell::Passable);
        fog.set(target.x, target.y, target.z, NavCell::Solid);
        assert_eq!(tick(&mut follower, &bot, &fog).0, OperationStatus::Running);
        fog.set(0, step.end_pos().y - 1, 1, NavCell::Hazard);
        assert!(matches!(
            tick(&mut follower, &bot, &fog).0,
            OperationStatus::Failed(OperationFailure::PathInvalidated { index: 0, .. })
        ));
    }
}

#[test]
fn empty_path_and_aborted_actions_stop_once() {
    let fog = terrain(WALK);
    let bot = state(START);
    let mut empty = PathFollower::new(START, vec![], &walking()).unwrap();
    let (status, frame) = tick(&mut empty, &bot, &fog);
    assert_eq!(status, OperationStatus::Completed);
    assert_stopped(frame);
    for cancel in [false, true] {
        let mut follower = PathFollower::new(START, vec![WALK], &walking()).unwrap();
        assert_eq!(tick(&mut follower, &bot, &fog).0, OperationStatus::Running);
        let mut out = BotActionBuilder::new(1);
        let status = if cancel {
            follower.cancel(&mut out)
        } else {
            follower.interrupt(InterruptReason::DamageTaken, &mut out)
        };
        assert_eq!(
            status,
            if cancel {
                OperationStatus::Cancelled
            } else {
                OperationStatus::Interrupted(InterruptReason::DamageTaken)
            }
        );
        assert_stopped(out.build());
        let mut out = BotActionBuilder::new(1);
        assert_eq!(follower.interrupt(InterruptReason::Death, &mut out), status);
        assert_eq!(follower.cancel(&mut out), status);
        assert!(out.is_empty());
        let (again, frame) = tick(&mut follower, &bot, &fog);
        assert_eq!(again, status);
        assert!(!frame.has_movement);
    }
}
