//! Exclusive, stationary operations. Time budgets use simulation time; camera
//! confirmation requires actual observations, never extrapolated dwell ticks.
use super::{
    InterruptReason, Operation, OperationContext, OperationFailure, OperationRejection,
    OperationStatus,
};
use crate::action::{
    Action, ActionFailure, ActionStatus, LookAt, LookTarget, angle_diff_deg, emit_clean_stop,
    wrap_angle_deg,
};
use crate::control::{BotActionBuilder, look_angles_to};

#[derive(Clone, Copy, Debug)]
pub struct WaitRequest {
    pub ticks: u32,
}

#[derive(Clone, Copy, Debug)]
pub struct LookAtRequest(LookTarget);

impl LookAtRequest {
    pub fn point(point: [f64; 3]) -> Self {
        Self(LookTarget::Point(point))
    }
    pub fn angles(yaw: f32, pitch: f32) -> Self {
        Self(LookTarget::Angles { yaw, pitch })
    }

    fn angles_from(self, ctx: &OperationContext<'_>) -> Option<(f32, f32)> {
        match self.0 {
            LookTarget::Angles { yaw, pitch }
                if yaw.is_finite() && (-90.0..=90.0).contains(&pitch) =>
            {
                Some((wrap_angle_deg(yaw), pitch))
            }
            LookTarget::Point(p) => look_angles_to(ctx.tick.eye_pos(), p),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScanPattern {
    Horizon,
    Ground,
    Surroundings,
}

#[derive(Clone, Copy, Debug)]
pub struct ScanRequest {
    pub pattern: ScanPattern,
    pub dwell_ticks: u8,
    pub restore_orientation: bool,
}

impl ScanRequest {
    pub fn new(pattern: ScanPattern) -> Self {
        Self {
            pattern,
            dwell_ticks: 2,
            restore_orientation: true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum StationaryProgress {
    Wait {
        remaining: u32,
        total: u32,
    },
    LookAt {
        target: LookTarget,
        error_deg: f32,
    },
    Scan {
        pattern: ScanPattern,
        completed: u8,
        total: u8,
        dwell: u8,
        required: u8,
        restoring: bool,
    },
}

enum Mode {
    Wait(u32),
    Look(LookAtRequest),
    Scan {
        request: ScanRequest,
        origin: (f32, f32),
    },
}

pub struct Stationary {
    mode: Mode,
    started: u64,
    last: u64,
    status: OperationStatus,
    progress: StationaryProgress,
}

const OFFSETS: [f32; 5] = [0.0, 72.0, -72.0, 144.0, -144.0];

fn error(ctx: &OperationContext<'_>, (yaw, pitch): (f32, f32)) -> f32 {
    angle_diff_deg(ctx.tick.state.yaw, yaw)
        .abs()
        .max((ctx.tick.state.pitch - pitch).abs())
}

impl Stationary {
    fn new(mode: Mode, progress: StationaryProgress, ctx: &OperationContext<'_>) -> Self {
        let started = ctx.tick.state.server_tick;
        Self {
            mode,
            started,
            last: started,
            status: OperationStatus::Running,
            progress,
        }
    }

    pub fn wait(req: WaitRequest, ctx: &OperationContext<'_>) -> Result<Self, OperationRejection> {
        if !(1..=1200).contains(&req.ticks) {
            return Err(OperationRejection::InvalidPolicy);
        }
        Ok(Self::new(
            Mode::Wait(req.ticks),
            StationaryProgress::Wait {
                remaining: req.ticks,
                total: req.ticks,
            },
            ctx,
        ))
    }

    pub fn look(
        req: LookAtRequest,
        ctx: &OperationContext<'_>,
    ) -> Result<Self, OperationRejection> {
        let angles = req
            .angles_from(ctx)
            .ok_or(OperationRejection::InvalidTarget)?;
        Ok(Self::new(
            Mode::Look(req),
            StationaryProgress::LookAt {
                target: req.0,
                error_deg: error(ctx, angles),
            },
            ctx,
        ))
    }

    pub fn scan(
        request: ScanRequest,
        ctx: &OperationContext<'_>,
    ) -> Result<Self, OperationRejection> {
        if request.dwell_ticks == 0 {
            return Err(OperationRejection::InvalidPolicy);
        }
        let state = ctx.tick.state;
        let origin = LookAtRequest::angles(state.yaw, state.pitch)
            .angles_from(ctx)
            .ok_or(OperationRejection::InvalidTarget)?;
        let total = if request.pattern == ScanPattern::Surroundings {
            10
        } else {
            5
        };
        Ok(Self::new(
            Mode::Scan { request, origin },
            StationaryProgress::Scan {
                pattern: request.pattern,
                completed: 0,
                total,
                dwell: 0,
                required: request.dwell_ticks,
                restoring: false,
            },
            ctx,
        ))
    }

    pub fn progress(&self) -> StationaryProgress {
        self.progress
    }

    fn finish(&mut self, status: OperationStatus, out: &mut BotActionBuilder) -> OperationStatus {
        if self.status == OperationStatus::Running {
            emit_clean_stop(out);
            self.status = status;
        }
        self.status
    }

    /// `now` is anchored at the admission tick and excludes pauses.
    pub fn tick_at(
        &mut self,
        now: u64,
        ctx: &OperationContext<'_>,
        out: &mut BotActionBuilder,
    ) -> OperationStatus {
        use OperationStatus::*;
        if self.status != Running || now <= self.last {
            return self.status;
        }
        self.last = now;
        let elapsed = now - self.started;
        emit_clean_stop(out);
        match &mut self.mode {
            Mode::Wait(total) => {
                let remaining = u64::from(*total).saturating_sub(elapsed) as u32;
                self.progress = StationaryProgress::Wait {
                    total: *total,
                    remaining,
                };
                if remaining == 0 {
                    self.status = Completed;
                }
            }
            Mode::Look(req) => {
                let Some(angles) = req.angles_from(ctx) else {
                    return self.finish(
                        Failed(OperationFailure::ActionFailed(ActionFailure::InvalidState)),
                        out,
                    );
                };
                let delta = error(ctx, angles);
                self.progress = StationaryProgress::LookAt {
                    target: req.0,
                    error_deg: delta,
                };
                let mut aim = LookAt::angles(angles.0, angles.1);
                let limit = u64::from(aim.max_ticks);
                if elapsed > limit || (elapsed == limit && delta > aim.tolerance_deg) {
                    return self.finish(Failed(OperationFailure::Timeout), out);
                }
                if aim.tick(&ctx.tick, out) == ActionStatus::Succeeded {
                    self.status = Completed;
                }
            }
            Mode::Scan { request, origin } => {
                let StationaryProgress::Scan {
                    total,
                    completed,
                    dwell,
                    restoring,
                    ..
                } = &mut self.progress
                else {
                    unreachable!()
                };
                let total = *total;
                // ScanAround's budget plus one LookAt window for restoration.
                let budget = u64::from(total) * (u64::from(request.dwell_ticks) + 6)
                    + 10
                    + 15 * u64::from(request.restore_orientation);
                if elapsed > budget {
                    return self.finish(Failed(OperationFailure::Timeout), out);
                }
                let (yaw, pitch) = if *restoring {
                    *origin
                } else {
                    let ground = request.pattern == ScanPattern::Ground
                        || (request.pattern == ScanPattern::Surroundings && *completed < 5);
                    (
                        wrap_angle_deg(origin.0 + OFFSETS[usize::from(*completed) % 5]),
                        if ground { 55.0 } else { 12.0 },
                    )
                };
                let mut aim = LookAt::angles(yaw, pitch);
                if !*restoring {
                    aim.tolerance_deg = 4.0;
                }
                if aim.tick(&ctx.tick, out) == ActionStatus::Succeeded {
                    if *restoring {
                        self.status = Completed;
                    } else {
                        *dwell += 1;
                        if *dwell == request.dwell_ticks {
                            *completed += 1;
                            *dwell = 0;
                            if *completed == total {
                                if request.restore_orientation {
                                    *restoring = true;
                                } else {
                                    self.status = Completed;
                                }
                            }
                        }
                    }
                } else {
                    *dwell = 0;
                }
            }
        }
        self.status
    }
}

impl Operation for Stationary {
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
