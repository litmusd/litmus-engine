use super::slot::ActorSlot;
use super::{ActorKey, DecisionToken, RouteError};
use crate::ipc::proto::v1::BotActionFrame;
use crate::operation::InterruptReason;
use crate::reflex::InterruptionReport;
use crate::runtime::{OperationResult, RuntimeOutput, ScanSummary};

#[derive(Debug, PartialEq)]
pub(super) struct PendingControl {
    stamp: DecisionToken,
    frame: BotActionFrame,
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum DispatchError {
    MissingAuthority,
    Route(RouteError),
    RevokedEpoch,
}

impl PendingControl {
    pub(super) fn key(&self) -> ActorKey {
        self.stamp.actor()
    }

    /// Borrow the current owner at dispatch, never a cached decision token.
    /// Same-epoch controls still require ordered delivery by the future scheduler.
    pub fn validate_for_dispatch(
        self,
        current: Option<&ActorSlot>,
    ) -> Result<BotActionFrame, DispatchError> {
        let now = current
            .ok_or(DispatchError::MissingAuthority)?
            .decision_token();
        now.actor()
            .check(self.stamp.actor())
            .map_err(DispatchError::Route)?;
        if now.epoch() != self.stamp.epoch() {
            return Err(DispatchError::RevokedEpoch);
        }
        if self.frame.bot_id != now.actor().bot().0 {
            return Err(DispatchError::Route(RouteError::PayloadBotMismatch));
        }
        Ok(self.frame)
    }
}

/// Only the control is revocable. Results and reports retain their original route.
#[derive(Debug, PartialEq)]
pub(super) struct RoutedOutput {
    pub actor: ActorKey,
    pub control: Option<PendingControl>,
    pub result: Option<OperationResult>,
    pub scan_summary: Option<ScanSummary>,
    pub reflex_started: Option<InterruptReason>,
    pub reflex_report: Option<InterruptionReport>,
}

impl RoutedOutput {
    pub fn new(stamp: DecisionToken, output: RuntimeOutput) -> Self {
        let RuntimeOutput {
            control,
            result,
            scan_summary,
            reflex_started,
            reflex_report,
        } = output;
        Self {
            actor: stamp.actor(),
            control: control.map(|frame| PendingControl { stamp, frame }),
            result,
            scan_summary,
            reflex_started,
            reflex_report,
        }
    }
}
