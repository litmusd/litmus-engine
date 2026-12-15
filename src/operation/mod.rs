//! Deterministic execution above atomic actions. Operations see personal observations only.

mod move_to;
mod path_follower;
mod stationary;

pub use move_to::{MoveTo, MoveToPhase, MoveToProgress, MoveToRequest};

pub use path_follower::PathFollower;
pub use stationary::{
    LookAtRequest, ScanPattern, ScanRequest, Stationary, StationaryProgress, WaitRequest,
};

use crate::action::{ActionFailure, TickContext};
use crate::control::BotActionBuilder;
use crate::nav::{BlockPos, InvalidReason, PathStep};
use crate::vision::VisibilityFrame;

pub struct OperationContext<'a> {
    pub tick: TickContext<'a>,
    pub visibility: &'a VisibilityFrame,
}

impl OperationContext<'_> {
    /// Admission check for a walking goal, not a per-step visibility requirement.
    /// `feet` is the air cell above the supporting surface, not the hit voxel.
    pub fn admit_walk_target(&self, feet: BlockPos) -> Result<(), OperationRejection> {
        if !self.visibility.is_current(self.tick.state) {
            return Err(OperationRejection::MissingObservation);
        }
        if feet.y == i32::MIN || feet.y == i32::MAX {
            return Err(OperationRejection::InvalidTarget);
        }
        if !self.visibility.is_top_visible(feet.offset(0, -1, 0)) {
            return Err(OperationRejection::TargetNotVisible);
        }
        if !self.tick.fog.is_standable(feet.x, feet.y, feet.z) {
            return Err(OperationRejection::TargetNotStandable);
        }
        Ok(())
    }
}

/// Rejection happens before any inputs are emitted or actions started.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationRejection {
    MissingObservation,
    InvalidTarget,
    InvalidPolicy,
    TargetNotVisible,
    TargetNotStandable,
    UnsupportedStep(PathStep),
    DisallowedStep(PathStep),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationFailure {
    PathInvalidated {
        index: usize,
        step: PathStep,
        reason: InvalidReason,
    },
    ActionFailed(ActionFailure),
    NoReachablePath(crate::nav::UnreachableReason),
    DestinationBlocked,
    ReplanLimitExceeded,
    NoProgress,
    Timeout,
    InvalidPlan(OperationRejection),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InterruptReason {
    DamageTaken,
    LowAir,
    InLava,
    Death,
    DimensionChanged,
    ControllerStop,
    Respawned,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OperationStatus {
    Running,
    Completed,
    Failed(OperationFailure),
    Cancelled,
    Interrupted(InterruptReason),
}

/// Advance once per server tick. Terminal calls are idempotent: return the original
/// outcome without writing any more controls, even if a different stop arrives.
pub trait Operation {
    fn tick(&mut self, ctx: &OperationContext<'_>, out: &mut BotActionBuilder) -> OperationStatus;
    fn cancel(&mut self, out: &mut BotActionBuilder) -> OperationStatus;
    fn interrupt(&mut self, reason: InterruptReason, out: &mut BotActionBuilder)
    -> OperationStatus;
}
