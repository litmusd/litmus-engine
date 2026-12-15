use litmus_engine::action::TickContext;
use litmus_engine::ipc::proto::v1::BotTickState;
use litmus_engine::nav::BlockPos;
use litmus_engine::operation::{OperationContext, OperationRejection};
use litmus_engine::vision::{BlockFace, FogOfWar, HitGrid, NavCell, RayHit, VisibilityFrame};

const FEET: BlockPos = BlockPos::new(-3, 64, 17);
const FLOOR: BlockPos = FEET.offset(0, -1, 0);

fn hit(face: BlockFace) -> RayHit {
    RayHit {
        hit: true,
        block_x: FLOOR.x,
        block_y: FLOOR.y,
        block_z: FLOOR.z,
        face,
        ..RayHit::miss(10.0)
    }
}

fn admit(
    state: &BotTickState,
    fog: &FogOfWar,
    frame: &VisibilityFrame,
) -> Result<(), OperationRejection> {
    OperationContext {
        tick: TickContext::new(state, fog),
        visibility: frame,
    }
    .admit_walk_target(FEET)
}

#[test]
fn visibility_is_scoped_to_a_bot_dimension_and_tick_even_at_tick_zero() {
    let mut frame = VisibilityFrame::default();
    let mut state = BotTickState::default();
    assert!(!frame.is_current(&state));
    frame.update(&state, &HitGrid::default());
    assert!(frame.is_current(&state));
    state.bot_id = 1;
    assert!(!frame.is_current(&state));
    state.bot_id = 0;
    state.dimension = "other".into();
    assert!(!frame.is_current(&state));
    state.dimension.clear();
    state.server_tick = 1;
    assert!(!frame.is_current(&state));
}

#[test]
fn only_a_current_top_hit_admits_a_known_floor() {
    let mut state = BotTickState::default();
    let mut fog = FogOfWar::new();
    fog.record_bot_contact(FEET.x, FEET.y, FEET.z, true, false, false);
    let mut frame = VisibilityFrame::default();
    let mut grid = HitGrid::new(3, 1);
    grid.as_mut_slice()[1] = hit(BlockFace::NegX);
    frame.update(&state, &grid);
    assert!(frame.is_visible(FLOOR));
    assert!(!frame.is_visible(BlockPos::default())); // miss
    assert_eq!(
        admit(&state, &fog, &frame),
        Err(OperationRejection::TargetNotVisible)
    );

    grid.as_mut_slice()[0] = hit(BlockFace::PosY);
    frame.update(&state, &grid);
    assert!(frame.is_top_visible(FLOOR)); // later side hit must not erase the top
    assert!(!frame.is_visible(FEET));
    assert_eq!(admit(&state, &fog, &frame), Ok(()));

    state.server_tick += 1;
    assert_eq!(
        admit(&state, &fog, &frame),
        Err(OperationRejection::MissingObservation)
    );
    frame.update(&state, &HitGrid::default());
    assert!(!frame.is_visible(FLOOR));
    assert!(fog.is_standable(FEET.x, FEET.y, FEET.z));
    assert_eq!(
        admit(&state, &fog, &frame),
        Err(OperationRejection::TargetNotVisible)
    );
}

#[test]
fn visible_surface_does_not_imply_safe_occupancy() {
    let state = BotTickState::default();
    let mut frame = VisibilityFrame::default();
    let mut grid = HitGrid::new(1, 1);
    grid.as_mut_slice()[0] = hit(BlockFace::PosY);
    frame.update(&state, &grid);
    let mut fog = FogOfWar::new();
    fog.set(FLOOR.x, FLOOR.y, FLOOR.z, NavCell::Solid);
    fog.set(FEET.x, FEET.y, FEET.z, NavCell::Passable);
    for head in [NavCell::Unknown, NavCell::Solid, NavCell::Hazard] {
        fog.set(FEET.x, FEET.y + 1, FEET.z, head);
        assert_eq!(
            admit(&state, &fog, &frame),
            Err(OperationRejection::TargetNotStandable)
        );
    }
    fog.set(FEET.x, FEET.y + 1, FEET.z, NavCell::Passable);
    fog.set(FLOOR.x, FLOOR.y, FLOOR.z, NavCell::Water);
    assert_eq!(
        admit(&state, &fog, &frame),
        Err(OperationRejection::TargetNotStandable)
    );
}
