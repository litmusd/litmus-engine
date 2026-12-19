//! Synthetic search-only cases. Keep measurement code out of production A*.
use super::*;
use crate::nav::GaitPolicy;
use crate::operation::PathFollower;
use std::time::Instant;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Scene {
    Maze,
    Water,
    Ledge,
    Sealed,
    Budget,
}

fn terrain(scene: Scene) -> FogOfWar {
    let mut fog = FogOfWar::new();
    for x in -8..=8 {
        for z in 0..=24 {
            let wall = match scene {
                Scene::Maze | Scene::Budget => match z {
                    4 | 12 | 20 => x < 6,
                    8 | 16 => x > -6,
                    _ => false,
                },
                Scene::Sealed => z == 20,
                _ => false,
            };
            for y in 63..=67 {
                let cell = if scene == Scene::Water && (10..=12).contains(&z) && y == 63 {
                    NavCell::Water
                } else if wall
                    || y == 63
                    || (scene == Scene::Ledge && (8..16).contains(&z) && y == 64)
                {
                    NavCell::Solid
                } else {
                    NavCell::Passable
                };
                fog.set(x, y, z, cell);
            }
        }
    }
    fog
}

#[test]
#[ignore = "release-only planner timings, run with --ignored --nocapture"]
fn fresh_and_reused_planners() {
    for scene in [
        Scene::Maze,
        Scene::Water,
        Scene::Ledge,
        Scene::Sealed,
        Scene::Budget,
    ] {
        let fog = terrain(scene);
        let mut profile = PathFollower::walking_profile(GaitPolicy::Walk);
        profile.allow_water = scene == Scene::Water;
        if scene == Scene::Budget {
            profile.max_expansions = 32;
        }
        let plan = |planner: &mut NavPlanner| {
            planner.plan(
                &fog,
                BlockPos::new(0, 64, 0),
                BlockPos::new(0, 64, 24),
                0,
                &profile,
            )
        };
        let mut reused = NavPlanner::new();
        let expected = plan(&mut reused);
        match scene {
            Scene::Sealed => assert!(matches!(
                expected,
                PlanResult::Unreachable {
                    reason: UnreachableReason::ExhaustedSearch
                }
            )),
            Scene::Budget => assert!(matches!(expected, PlanResult::Partial { .. })),
            _ => assert!(matches!(expected, PlanResult::Complete { .. })),
        }
        // The goal is closed but not charged against the expansion budget.
        let closed = reused
            .nodes
            .iter()
            .filter(|n| n.generation == reused.cur_gen && n.closed)
            .count();
        let expansions = closed - usize::from(matches!(expected, PlanResult::Complete { .. }));
        if scene == Scene::Budget {
            assert_eq!(expansions, 32);
        }
        for fresh in [true, false] {
            let mut times = Vec::with_capacity(100);
            for _ in 0..100 {
                let start = Instant::now();
                let mut new = fresh.then(NavPlanner::new);
                let result = plan(new.as_mut().unwrap_or(&mut reused));
                times.push(start.elapsed().as_nanos());
                assert_eq!(result, expected);
            }
            times.sort_unstable();
            let us = |p: usize| times[p - 1] as f64 / 1000.;
            eprintln!(
                "{scene:?} expansions={expansions} fresh={fresh} p50/p95/p99_us={:.2}/{:.2}/{:.2}",
                us(50),
                us(95),
                us(99)
            );
        }
    }
}
