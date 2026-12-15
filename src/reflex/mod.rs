//! Per-bot emergency arbitration. Call before ordinary execution; a returned frame
//! exclusively owns this tick. An interrupted operation is terminal, never suspended.
mod detection;
mod escape;

use crate::action::{TickContext, emit_clean_stop};
use crate::control::BotActionBuilder;
use crate::ipc::proto::v1::{BotActionFrame, BotEventBatch};
use crate::nav::BlockPos;
use crate::operation::{InterruptReason, Operation};
use detection::Detector;

pub const LOW_AIR: i32 = 80;
const AIR_RECOVERED: i32 = 120;
pub const RECOVERY_TICKS: u64 = 60;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OperationKind {
    FixedPath,
    MoveTo,
    Wait,
    LookAt,
    Scan,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RecoveryOutcome {
    Stopped,
    Recovered,
    TimedOut,
    Preempted(InterruptReason),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct InterruptionReport {
    pub bot_id: u32,
    pub started_tick: u64,
    pub finished_tick: u64,
    pub position: BlockPos,
    pub reason: InterruptReason,
    pub operation: Option<OperationKind>,
    pub outcome: RecoveryOutcome,
}

pub struct ReflexFrame {
    pub controls: BotActionFrame,
    /// Set only on the tick that interrupts the operation or disarms a pending command.
    pub interrupt: Option<InterruptReason>,
    /// Emitted once at the end of an incident, never once per recovery tick.
    pub report: Option<InterruptionReport>,
}

struct Incident {
    reason: InterruptReason,
    operation: Option<OperationKind>,
    started_tick: u64,
    started_at: u64,
    position: BlockPos,
}

#[derive(Default)]
pub struct ReflexController {
    detector: Detector,
    incident: Option<Incident>,
    // Do not repeatedly restart a timed-out reflex until the hazard clears.
    exhausted: Option<InterruptReason>,
}

impl ReflexController {
    /// The caller routes only this bot's batches, ahead of the corresponding state.
    pub fn events(&mut self, batch: &BotEventBatch) {
        self.detector.push(batch);
    }

    pub fn active(&self) -> Option<InterruptReason> {
        self.incident.as_ref().map(|i| i.reason)
    }

    pub fn blocks_navigation(&self) -> bool {
        self.incident.is_some() || self.exhausted.is_some()
    }

    /// `now` counts simulated ticks, excluding pauses. Deduplication and report
    /// timestamps use the original server tick, including when state is coalesced.
    pub fn tick(
        &mut self,
        ctx: &TickContext<'_>,
        now: u64,
        operation: Option<(OperationKind, &mut dyn Operation)>,
    ) -> Option<ReflexFrame> {
        use InterruptReason::*;
        let s = ctx.state;
        if self.detector.stale(s.server_tick) {
            return None;
        }
        let detected = self.detector.detect(s);
        let cleared = |reason| match reason {
            LowAir => !s.in_water || s.air >= AIR_RECOVERED,
            InLava => !s.in_lava,
            _ => true,
        };
        let reset = matches!(detected, Some(Death | DimensionChanged | Respawned));
        if let Some(reason) = self.exhausted {
            if reset || cleared(reason) || (reason == LowAir && s.in_lava) {
                self.exhausted = None;
            } else {
                return None;
            }
        }
        let mut out = BotActionBuilder::new(s.bot_id);
        let mut interrupt = None;
        if self.incident.is_none() {
            let reason = detected?;
            let kind = operation.map(|(kind, operation)| {
                operation.interrupt(reason, &mut out);
                kind
            });
            interrupt = Some(reason);
            self.incident = Some(Incident {
                reason,
                operation: kind,
                started_tick: s.server_tick,
                started_at: now,
                position: ctx.feet_block(),
            });
        }
        emit_clean_stop(&mut out);
        let incident = self.incident.as_ref().unwrap();
        let reason = incident.reason;
        let outcome = if !matches!(reason, LowAir | InLava) {
            Some(RecoveryOutcome::Stopped)
        } else if let Some(higher) =
            detected.filter(|r| reset || (*r == InLava && reason == LowAir))
        {
            Some(RecoveryOutcome::Preempted(higher))
        } else if cleared(reason) {
            Some(RecoveryOutcome::Recovered)
        } else if now.saturating_sub(incident.started_at) >= RECOVERY_TICKS {
            self.exhausted = Some(reason);
            Some(RecoveryOutcome::TimedOut)
        } else {
            None
        };
        let report = outcome.map(|outcome| InterruptionReport {
            bot_id: s.bot_id,
            started_tick: incident.started_tick,
            finished_tick: s.server_tick,
            position: incident.position,
            reason,
            operation: incident.operation,
            outcome,
        });
        if report.is_some() {
            self.incident = None;
            // Escalate immediately without interrupting the old operation twice.
            if !reset
                && let Some(next @ (LowAir | InLava)) = detected
                && next != reason
            {
                self.incident = Some(Incident {
                    reason: next,
                    operation: None,
                    started_tick: s.server_tick,
                    started_at: now,
                    position: ctx.feet_block(),
                });
            }
        }
        out = match self.active() {
            Some(LowAir) => escape::rise(out),
            Some(InLava) => escape::leave_lava(ctx, out),
            _ => out,
        };
        Some(ReflexFrame {
            controls: out.build(),
            interrupt,
            report,
        })
    }
}
