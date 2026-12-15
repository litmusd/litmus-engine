//! Execute a supplied sequence. No world lookup, destination selection or replanning.

use super::{
    InterruptReason, Operation, OperationContext, OperationFailure, OperationRejection,
    OperationStatus,
};
use crate::action::{
    Action, ActionStatus, BasicAction, Climb, DropDown, JumpUp, MoveStraight, Swim, emit_clean_stop,
};
use crate::control::BotActionBuilder;
use crate::nav::{
    BlockPos, GaitPolicy, InvalidReason, MoveProfile, PathStep, UnknownPolicy, rules,
};

/// Internal execution primitive for an already admitted and planned path. Completion
/// means only that the supplied steps ran out (including for a partial or empty path).
#[derive(Debug)]
pub struct PathFollower {
    steps: Vec<PathStep>,
    cursor: usize,
    from: BlockPos,
    profile: MoveProfile,
    lookahead: usize,
    active: Option<BasicAction>,
    status: OperationStatus,
}

impl PathFollower {
    /// Pass this profile to A* and the follower. Opt into swimming explicitly.
    pub fn walking_profile(gait: GaitPolicy) -> MoveProfile {
        MoveProfile {
            unknown_policy: UnknownPolicy::Blocked,
            allow_parkour: false,
            allow_water: false,
            allow_doors: false,
            ..MoveProfile::direct(gait)
        }
    }

    /// Reject unsupported or disabled maneuvers before starting even the first step.
    /// Terrain legality is checked against fresh personal fog on each tick.
    pub fn new(
        start: BlockPos,
        steps: Vec<PathStep>,
        profile: &MoveProfile,
    ) -> Result<Self, OperationRejection> {
        let mut from = start;
        for &step in &steps {
            let allowed = match step {
                PathStep::MoveTo { .. } | PathStep::StepUp { .. } => true,
                PathStep::FallTo { target } => {
                    target.y < from.y && from.y.abs_diff(target.y) <= u32::from(profile.max_drop)
                }
                PathStep::SwimTo { .. } => profile.allow_water,
                PathStep::ClimbTo { .. } => profile.allow_climb,
                _ => return Err(OperationRejection::UnsupportedStep(step)),
            };
            if !allowed {
                return Err(OperationRejection::DisallowedStep(step));
            }
            from = step.end_pos();
        }
        Ok(Self {
            steps,
            cursor: 0,
            from: start,
            profile: *profile,
            lookahead: 3,
            active: None,
            status: OperationStatus::Running,
        })
    }

    pub fn completed_steps(&self) -> usize {
        self.cursor
    }

    pub fn steps(&self) -> &[PathStep] {
        &self.steps
    }

    /// Includes the active step, which is never skipped.
    pub fn with_lookahead(mut self, count: usize) -> Self {
        self.lookahead = count.max(1);
        self
    }

    fn validate(&self, ctx: &OperationContext<'_>) -> Result<(), OperationFailure> {
        let mut from = self.from;
        let actual = ctx.tick.feet_block();
        for (offset, &step) in self.steps[self.cursor..]
            .iter()
            .take(self.lookahead)
            .enumerate()
        {
            let to = step.end_pos();
            let committed = offset == 0
                && self.active.is_some()
                && !ctx.tick.state.on_ground
                && !ctx.tick.state.in_water
                && matches!(step, PathStep::StepUp { .. } | PathStep::FallTo { .. });
            // During a diagonal maneuver either side cell can briefly contain the feet.
            let on_segment = (from.x.min(to.x)..=from.x.max(to.x)).contains(&actual.x)
                && (from.z.min(to.z)..=from.z.max(to.z)).contains(&actual.z);
            // A* can route along the air cells above water. In a shallow crossing
            // both in_water and on_ground are true one block below that route,
            // including the start of the walk onto the far bank.
            let shallow_contact = self.profile.allow_water
                && ctx.tick.state.in_water
                && from.y == to.y
                && actual.y.checked_add(1) == Some(to.y)
                && ctx.tick.fog.get(actual.x, actual.y, actual.z).is_water()
                && (matches!(step, PathStep::SwimTo { .. })
                    || (matches!(step, PathStep::MoveTo { .. })
                        && ctx.tick.fog.get(from.x, actual.y, from.z).is_water()));
            let wrong_floor = ctx.tick.state.on_ground
                && actual.y != from.y
                && actual.y != to.y
                && !shallow_contact;
            let result = if offset == 0 && (!on_segment || wrong_floor) {
                Err(InvalidReason::OffRoute)
            } else {
                rules::validate(ctx.tick.fog, from, step, &self.profile, committed)
            };
            result.map_err(|reason| OperationFailure::PathInvalidated {
                index: self.cursor + offset,
                step,
                reason,
            })?;
            // Don't abandon a valid landing because a later step has changed.
            if committed {
                break;
            }
            from = to;
        }
        Ok(())
    }

    fn stop(&mut self, status: OperationStatus, out: &mut BotActionBuilder) -> OperationStatus {
        if self.status == OperationStatus::Running {
            if let Some(mut action) = self.active.take() {
                action.abort(out);
            } else {
                emit_clean_stop(out);
            }
            self.status = status;
        }
        self.status
    }
}

impl Operation for PathFollower {
    fn tick(&mut self, ctx: &OperationContext<'_>, out: &mut BotActionBuilder) -> OperationStatus {
        if self.status != OperationStatus::Running {
            return self.status;
        }
        let Some(&step) = self.steps.get(self.cursor) else {
            return self.stop(OperationStatus::Completed, out);
        };
        if let Err(failure) = self.validate(ctx) {
            return self.stop(OperationStatus::Failed(failure), out);
        }
        let action = self.active.get_or_insert_with(|| match step {
            PathStep::MoveTo { target } => {
                BasicAction::MoveStraight(MoveStraight::to_block(target, self.profile.gait))
            }
            PathStep::StepUp { target } => {
                BasicAction::JumpUp(JumpUp::new(target, self.profile.gait))
            }
            PathStep::FallTo { target } => BasicAction::DropDown(DropDown::new(target)),
            PathStep::ClimbTo { target } => BasicAction::Climb(Climb::new(target)),
            PathStep::SwimTo { target } => BasicAction::Swim(Swim::new(target)),
            _ => unreachable!("unsupported steps rejected at construction"),
        });
        // A single action owns this tick's output. Don't overwrite its final frame
        // with the next maneuver, or reset its stuck/timeout counters between ticks.
        match action.tick(&ctx.tick, out) {
            ActionStatus::Running => {}
            ActionStatus::Succeeded => {
                self.active = None;
                self.from = step.end_pos();
                self.cursor += 1;
                if self.cursor == self.steps.len() {
                    self.status = OperationStatus::Completed;
                }
            }
            ActionStatus::Failed(reason) => {
                self.active = None;
                self.status = OperationStatus::Failed(OperationFailure::ActionFailed(reason));
            }
        }
        self.status
    }

    fn cancel(&mut self, out: &mut BotActionBuilder) -> OperationStatus {
        self.stop(OperationStatus::Cancelled, out)
    }

    fn interrupt(
        &mut self,
        reason: InterruptReason,
        out: &mut BotActionBuilder,
    ) -> OperationStatus {
        self.stop(OperationStatus::Interrupted(reason), out)
    }
}
