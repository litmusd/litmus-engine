//! A single admitted walking goal, with bounded local recovery. The planner is
//! reused for every segment; the follower never chooses a new route itself.
use super::{
    InterruptReason, Operation, OperationContext, OperationFailure, OperationRejection,
    OperationStatus, PathFollower,
};
use crate::action::{ActionFailure, emit_clean_stop};
use crate::control::BotActionBuilder;
use crate::nav::{
    BlockPos, GaitPolicy, MoveProfile, NavPlanner, PlanResult, UnknownPolicy, astar::within_arrival,
};

#[derive(Debug, Clone, Copy)]
pub struct MoveToRequest {
    pub target: BlockPos,
    pub arrival_radius: u32,
    pub profile: MoveProfile,
    pub max_replans: u32,
    pub timeout_ticks: u64,
    pub no_progress_ticks: u64,
    pub lookahead: usize,
}

impl MoveToRequest {
    pub fn walking(target: BlockPos) -> Self {
        Self {
            target,
            arrival_radius: 0,
            profile: PathFollower::walking_profile(GaitPolicy::Walk),
            max_replans: 3,
            timeout_ticks: 400,
            no_progress_ticks: 100,
            lookahead: 3,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MoveToPhase {
    Planning,
    Following,
    Replanning,
    Continuing,
    Finished,
}

#[derive(Debug, Clone, Copy)]
pub struct MoveToProgress {
    pub phase: MoveToPhase,
    pub replans: u32,
    pub continuations: u32,
    pub completed_steps: usize,
    pub remaining_ticks: u64,
    pub last_failure: Option<OperationFailure>,
    pub partial: bool,
}

pub struct MoveTo {
    request: MoveToRequest,
    planner: NavPlanner,
    follower: Option<PathFollower>,
    status: OperationStatus,
    progress: MoveToProgress,
    started: u64,
    last_progress: u64,
    last_tick: Option<u64>,
    avoid_first: Option<BlockPos>,
}

impl MoveTo {
    pub fn start(
        request: MoveToRequest,
        ctx: &OperationContext<'_>,
    ) -> Result<Self, OperationRejection> {
        let p = request.profile;
        if p.unknown_policy != UnknownPolicy::Blocked
            || p.allow_break
            || p.allow_place
            || p.allow_parkour
            || p.allow_doors
            || p.max_expansions == 0
            || request.lookahead == 0
            || request.timeout_ticks == 0
            || request.no_progress_ticks == 0
            || request.arrival_radius > i32::MAX as u32
        {
            return Err(OperationRejection::InvalidPolicy);
        }
        ctx.admit_walk_target(request.target)?;
        let started = ctx.tick.state.server_tick;
        Ok(Self {
            request,
            planner: NavPlanner::new(),
            follower: None,
            status: OperationStatus::Running,
            progress: MoveToProgress {
                phase: MoveToPhase::Planning,
                replans: 0,
                continuations: 0,
                completed_steps: 0,
                remaining_ticks: request.timeout_ticks,
                last_failure: None,
                partial: false,
            },
            started,
            last_progress: started,
            last_tick: None,
            avoid_first: None,
        })
    }

    pub fn progress(&self) -> MoveToProgress {
        self.progress
    }

    pub fn follower(&self) -> Option<&PathFollower> {
        self.follower.as_ref()
    }

    fn finish(&mut self, status: OperationStatus, out: &mut BotActionBuilder) -> OperationStatus {
        if self.status == OperationStatus::Running {
            if let Some(mut follower) = self.follower.take() {
                follower.cancel(out);
            }
            emit_clean_stop(out);
            self.status = status;
            self.progress.phase = MoveToPhase::Finished;
        }
        self.status
    }

    fn recover(&mut self, reason: OperationFailure, out: &mut BotActionBuilder) -> OperationStatus {
        self.progress.last_failure = Some(reason);
        if self.progress.replans >= self.request.max_replans {
            return self.finish(
                OperationStatus::Failed(OperationFailure::ReplanLimitExceeded),
                out,
            );
        }
        self.progress.replans += 1;
        self.progress.phase = MoveToPhase::Replanning;
        self.follower = None;
        emit_clean_stop(out);
        OperationStatus::Running
    }

    fn plan(&mut self, ctx: &OperationContext<'_>, pos: BlockPos) -> Result<(), OperationFailure> {
        let req = &self.request;
        let plan = self.planner.plan_avoiding(
            ctx.tick.fog,
            pos,
            req.target,
            req.arrival_radius,
            &req.profile,
            self.avoid_first.take(),
        );
        let (steps, partial) = match plan {
            PlanResult::Complete { steps, .. } => (steps, false),
            PlanResult::Partial { steps, .. } => (steps, true),
            PlanResult::Unreachable { reason } => {
                return Err(OperationFailure::NoReachablePath(reason));
            }
        };
        if steps.is_empty() {
            return Err(OperationFailure::NoProgress);
        }
        let follower =
            PathFollower::new(pos, steps, &req.profile).map_err(OperationFailure::InvalidPlan)?;
        self.follower = Some(follower.with_lookahead(req.lookahead));
        self.progress.phase = MoveToPhase::Following;
        self.progress.partial = partial;
        Ok(())
    }

    /// By default use the server clock. A simulator may supply a clock excluding
    /// paused observations, anchored at the admission tick. Never replay missed ticks.
    pub fn tick_at(
        &mut self,
        now: u64,
        ctx: &OperationContext<'_>,
        out: &mut BotActionBuilder,
    ) -> OperationStatus {
        if self.status != OperationStatus::Running
            || now < self.started
            || self.last_tick.is_some_and(|last| now <= last)
        {
            return self.status;
        }
        self.last_tick = Some(now);
        let req = self.request;
        self.progress.remaining_ticks = req.timeout_ticks.saturating_sub(now - self.started);
        if self.progress.remaining_ticks == 0 {
            return self.finish(OperationStatus::Failed(OperationFailure::Timeout), out);
        }
        if now - self.last_progress >= req.no_progress_ticks {
            return self.finish(OperationStatus::Failed(OperationFailure::NoProgress), out);
        }
        let pos = ctx.tick.feet_block();
        let fog = ctx.tick.fog;
        let arrived = within_arrival(pos, req.target, req.arrival_radius)
            && ctx.tick.state.on_ground
            && fog.is_standable(pos.x, pos.y, pos.z);
        // Let the last maneuver settle at the waypoint, rather than stopping on
        // the leading edge of the target block (especially on narrow ledges).
        if arrived && self.follower.is_none() {
            return self.finish(OperationStatus::Completed, out);
        }
        if self.follower.is_none() {
            // Do not plan from a transient midair position after displacement.
            if !ctx.tick.state.on_ground
                && !ctx.tick.state.in_water
                && !fog.get(pos.x, pos.y, pos.z).is_climbable()
            {
                emit_clean_stop(out);
                return OperationStatus::Running;
            }
            let t = req.target;
            if req.arrival_radius == 0 && !fog.is_standable(t.x, t.y, t.z) {
                return self.finish(
                    OperationStatus::Failed(OperationFailure::DestinationBlocked),
                    out,
                );
            }
            let avoiding = self.avoid_first.is_some();
            if let Err(reason) = self.plan(ctx, pos) {
                // A single blocked corridor may only be temporarily stuck. Retry the
                // ordinary graph next tick, charging the same finite recovery budget.
                if avoiding && matches!(reason, OperationFailure::NoReachablePath(_)) {
                    return self.recover(reason, out);
                }
                return self.finish(OperationStatus::Failed(reason), out);
            }
        }
        let follower = self.follower.as_mut().expect("planned segment");
        let before = follower.completed_steps();
        let result = follower.tick(ctx, out);
        if follower.completed_steps() > before {
            self.progress.completed_steps += 1;
            self.last_progress = now;
        }
        match result {
            OperationStatus::Running => OperationStatus::Running,
            OperationStatus::Completed if arrived => self.finish(OperationStatus::Completed, out),
            OperationStatus::Completed if self.progress.partial => {
                self.progress.continuations += 1;
                self.progress.phase = MoveToPhase::Continuing;
                self.follower = None;
                OperationStatus::Running
            }
            // A step can finish at an approximate position (e.g. swimming).
            // A completed path is never, by itself, proof of goal arrival.
            OperationStatus::Completed => self.recover(OperationFailure::NoProgress, out),
            OperationStatus::Failed(reason) => {
                if matches!(
                    reason,
                    OperationFailure::ActionFailed(ActionFailure::Stuck | ActionFailure::Timeout)
                ) {
                    self.avoid_first = follower.steps().get(before).map(|s| s.end_pos());
                }
                self.recover(reason, out)
            }
            other => self.finish(other, out),
        }
    }
}

impl Operation for MoveTo {
    fn tick(&mut self, ctx: &OperationContext<'_>, out: &mut BotActionBuilder) -> OperationStatus {
        self.tick_at(ctx.tick.state.server_tick, ctx, out)
    }

    fn cancel(&mut self, out: &mut BotActionBuilder) -> OperationStatus {
        self.finish(OperationStatus::Cancelled, out)
    }

    fn interrupt(
        &mut self,
        reason: InterruptReason,
        out: &mut BotActionBuilder,
    ) -> OperationStatus {
        self.finish(OperationStatus::Interrupted(reason), out)
    }
}
