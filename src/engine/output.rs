use super::ActorKey;
use super::DecisionToken;
use crate::ipc::proto::v1::BotActionFrame;
use crate::operation::InterruptReason;
use crate::reflex::InterruptionReport;
use crate::runtime::{OperationResult, RuntimeOutput, ScanSummary};

#[derive(Debug, PartialEq)]
pub(super) struct PendingControl {
    stamp: DecisionToken,
    frame: BotActionFrame,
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
