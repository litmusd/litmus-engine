//! Execute a supplied sequence. No world lookup, destination selection or replanning.

use super::{InterruptReason, Skill, SkillContext, SkillFailure, SkillRejection, SkillStatus};
use crate::action::{
    Action, ActionStatus, BasicAction, Climb, DropDown, JumpUp, MoveStraight, Swim, emit_clean_stop,
};
use crate::control::BotActionBuilder;
use crate::nav::{BlockPos, GaitPolicy, MoveProfile, PathStep, UnknownPolicy};

/// Internal execution primitive for an already admitted and planned path. Completion
/// means only that the supplied steps ran out (including for a partial or empty path).
#[derive(Debug)]
pub struct PathFollower {
    steps: Vec<PathStep>,
    cursor: usize,
    gait: GaitPolicy,
    active: Option<BasicAction>,
    status: SkillStatus,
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
    /// Terrain legality belongs to the planner, not this static capability check.
    pub fn new(
        start: BlockPos,
        steps: Vec<PathStep>,
        profile: &MoveProfile,
    ) -> Result<Self, SkillRejection> {
        let mut from = start;
        for &step in &steps {
            let allowed = match step {
                PathStep::MoveTo { .. } | PathStep::StepUp { .. } => true,
                PathStep::FallTo { target } => {
                    target.y < from.y && from.y.abs_diff(target.y) <= u32::from(profile.max_drop)
                }
                PathStep::SwimTo { .. } => profile.allow_water,
                PathStep::ClimbTo { .. } => profile.allow_climb,
                _ => return Err(SkillRejection::UnsupportedStep(step)),
            };
            if !allowed {
                return Err(SkillRejection::DisallowedStep(step));
            }
            from = step.end_pos();
        }
        Ok(Self {
            steps,
            cursor: 0,
            gait: profile.gait,
            active: None,
            status: SkillStatus::Running,
        })
    }

    pub fn completed_steps(&self) -> usize {
        self.cursor
    }

    fn stop(&mut self, status: SkillStatus, out: &mut BotActionBuilder) -> SkillStatus {
        if self.status == SkillStatus::Running {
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

impl Skill for PathFollower {
    fn tick(&mut self, ctx: &SkillContext<'_>, out: &mut BotActionBuilder) -> SkillStatus {
        if self.status != SkillStatus::Running {
            return self.status;
        }
        let Some(&step) = self.steps.get(self.cursor) else {
            return self.stop(SkillStatus::Completed, out);
        };
        let action = self.active.get_or_insert_with(|| match step {
            PathStep::MoveTo { target } => {
                BasicAction::MoveStraight(MoveStraight::to_block(target, self.gait))
            }
            PathStep::StepUp { target } => BasicAction::JumpUp(JumpUp::new(target, self.gait)),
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
                self.cursor += 1;
                if self.cursor == self.steps.len() {
                    self.status = SkillStatus::Completed;
                }
            }
            ActionStatus::Failed(reason) => {
                self.active = None;
                self.status = SkillStatus::Failed(SkillFailure::ActionFailed(reason));
            }
        }
        self.status
    }

    fn cancel(&mut self, out: &mut BotActionBuilder) -> SkillStatus {
        self.stop(SkillStatus::Cancelled, out)
    }

    fn interrupt(&mut self, reason: InterruptReason, out: &mut BotActionBuilder) -> SkillStatus {
        self.stop(SkillStatus::Interrupted(reason), out)
    }
}
