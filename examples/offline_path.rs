//! Supply known terrain directly, without a server, actor or socket.
use litmus_engine::nav::{BlockPos, GaitPolicy, MoveProfile, NavPlanner, PlanResult};
use litmus_engine::vision::{FogOfWar, NavCell};

fn main() {
    let mut fog = FogOfWar::new();
    for x in 0..=6 {
        for z in -2..=2 {
            fog.set(x, 63, z, NavCell::Solid);
            for y in 64..=67 {
                fog.set(x, y, z, NavCell::Passable);
            }
        }
    }
    fog.set(3, 64, 0, NavCell::Hazard);
    let goal = BlockPos::new(6, 64, 0);
    let result = NavPlanner::new().plan(
        &fog,
        BlockPos::new(0, 64, 0),
        goal,
        0,
        &MoveProfile::direct(GaitPolicy::Walk),
    );
    let PlanResult::Complete { steps, .. } = result else {
        panic!("expected a route around the hazard, got {result:?}");
    };
    assert_eq!(steps.last().unwrap().end_pos(), goal);
    for step in steps {
        assert_ne!(step.end_pos(), BlockPos::new(3, 64, 0));
        println!("{step:?}");
    }
}
