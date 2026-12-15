//! Live preview: compare a validated fixed path with a goal-driven MoveTo.

use litmus_engine::action::TickContext;
use litmus_engine::ipc::proto::v1::{BotActionFrame, BotTickState, PaletteSync};
use litmus_engine::nav::{BlockPos, GaitPolicy, MoveProfile, NavPlanner, PathStep, PlanResult};
use litmus_engine::operation::{
    InterruptReason, LookAtRequest, MoveToRequest, OperationContext, OperationFailure,
    OperationStatus, PathFollower, ScanPattern, ScanRequest, StationaryProgress, WaitRequest,
};
use litmus_engine::reflex::InterruptionReport;
use litmus_engine::runtime::{
    Advancement, BotActor, BotId, OperationProgress, OperationRequest, PreviewError, PreviewRun,
    RuntimeOutput, WorldView,
};
use litmus_engine::vision::{FogOfWar, LocalChunkGrid, NavPalette, RetinaTable, TrackedEntity};

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Select,
    Plan,
    Execute,
    Dynamic,
    Look,
    Scan(ScanPattern),
    Wait,
    Cancel,
    ToggleMap,
    ToggleWater,
}

/// Carpet can keep sending server observations while the simulation is paused.
#[derive(Default)]
pub struct TickGate {
    pub frozen: bool,
    steps: std::collections::VecDeque<u64>,
}

impl TickGate {
    pub fn update(&mut self, frozen: bool, step: Option<u64>) {
        self.frozen = frozen;
        if let Some(tick) = step.filter(|_| frozen) {
            self.steps.push_back(tick);
        } else {
            self.steps.clear();
        }
    }

    pub fn advance(&mut self, tick: u64) -> Advancement {
        if !self.frozen {
            Advancement::Realtime
        } else if self
            .steps
            .pop_front_if(|requested| *requested <= tick)
            .is_some()
        {
            Advancement::Step
        } else {
            Advancement::Frozen
        }
    }
}

pub struct Preview {
    start: BlockPos,
    pub steps: Vec<PathStep>,
    pub partial: bool,
    pub description: String,
}

fn failure_label(reason: OperationFailure) -> String {
    match reason {
        OperationFailure::PathInvalidated { index, reason, .. } => {
            format!("step {}: {reason:?}", index + 1)
        }
        other => format!("{other:?}"),
    }
}

pub struct Navigation {
    pub actor: BotActor,
    palette: NavPalette,
    names: std::collections::HashMap<u32, String>,
    planner: NavPlanner,
    pub target: Option<BlockPos>,
    pub preview: Option<Preview>,
    pub history: std::collections::VecDeque<InterruptionReport>,
    pub message: String,
    pub show_map: bool,
    land_only: bool,
    pub output: Option<BotActionFrame>,
    pub last_result: Option<litmus_engine::runtime::OperationResult>,
}

pub fn feet(state: &BotTickState) -> BlockPos {
    BlockPos::from_f64(state.x, state.y, state.z)
}

impl Navigation {
    pub fn new(id: u32, max_dist: f32) -> Self {
        Self {
            actor: BotActor::with_scan_distance(BotId(id), max_dist),
            palette: NavPalette::default(),
            names: Default::default(),
            planner: NavPlanner::new(),
            target: None,
            preview: None,
            history: Default::default(),
            message: String::new(),
            show_map: false,
            land_only: false,
            output: None,
            last_result: None,
        }
    }

    pub fn state(&self) -> Option<&BotTickState> {
        self.actor.observation().map(|o| o.state)
    }
    pub fn fog(&self) -> &FogOfWar {
        self.actor
            .perception_debug()
            .expect("displayed observation")
            .fog
    }

    pub fn sync_palette(&mut self, sync: PaletteSync) {
        self.palette = NavPalette::from_proto(&sync);
        self.names = sync
            .entries
            .into_iter()
            .map(|e| (e.state_id, e.block_name))
            .collect();
    }

    pub fn block_name(&self, id: u16) -> Option<&str> {
        self.names.get(&u32::from(id)).map(String::as_str)
    }

    pub fn profile(&self) -> MoveProfile {
        MoveProfile {
            allow_water: !self.land_only,
            ..PathFollower::walking_profile(GaitPolicy::Walk)
        }
    }

    pub fn active(&self) -> bool {
        !self.actor.is_idle()
    }

    pub fn cursor(&self) -> usize {
        self.actor
            .follower()
            .map_or(0, PathFollower::completed_steps)
    }

    pub fn route(&self) -> &[PathStep] {
        if let Some(f) = self.actor.follower() {
            f.steps()
        } else {
            self.preview.as_ref().map_or(&[], |p| &p.steps)
        }
    }

    pub fn admission(&self, target: BlockPos) -> Result<(), String> {
        let state = self.state().ok_or("Waiting for observation")?;
        if !state.is_alive {
            return Err("Bot is dead".into());
        }
        OperationContext {
            tick: TickContext::new(state, self.fog()),
            visibility: self.actor.perception_debug().unwrap().visibility,
        }
        .admit_walk_target(target)
        .map_err(|e| format!("Rejected: {e:?}"))
    }

    /// Manual controls win over both modes, even in the same input batch.
    pub fn input(
        &mut self,
        manual: bool,
        commands: impl Iterator<Item = Command>,
    ) -> Option<BotActionFrame> {
        let mut stop = if manual && self.active() {
            self.cancel("Manual override")
        } else {
            None
        };
        for cmd in commands {
            if manual
                && matches!(
                    cmd,
                    Command::Execute
                        | Command::Dynamic
                        | Command::Look
                        | Command::Scan(_)
                        | Command::Wait
                )
            {
                self.message = "Release manual controls and turn off toggles before running".into();
            } else if let Some(frame) = self.command(cmd) {
                stop = Some(frame);
            }
        }
        stop
    }

    /// Operate on exactly the image shown, including while the server is paused.
    fn command(&mut self, cmd: Command) -> Option<BotActionFrame> {
        match cmd {
            Command::ToggleMap => self.show_map = !self.show_map,
            _ if self.actor.navigation_blocked() => {
                self.message = "Navigation suspended until the hazard clears".into();
            }
            Command::Cancel => return self.cancel("Cancelled"),
            _ if self.active() => self.message = "Busy: Backspace to cancel first".into(),
            Command::Look | Command::Scan(_) | Command::Wait => {
                let request = match cmd {
                    Command::Look => {
                        let Some(target) = self.target else {
                            self.message = "Press T to select a target".into();
                            return None;
                        };
                        OperationRequest::LookAt(LookAtRequest::point(target.feet_center()))
                    }
                    Command::Scan(pattern) => OperationRequest::Scan(ScanRequest::new(pattern)),
                    Command::Wait => OperationRequest::Wait(WaitRequest { ticks: 40 }),
                    _ => unreachable!(),
                };
                match self
                    .actor
                    .start_operation(self.actor.control_epoch(), request)
                {
                    Err(reason) => self.message = format!("Rejected: {reason:?}"),
                    Ok(_) => {
                        self.preview = None;
                        self.message = self
                            .progress_label(feet(self.state().unwrap()), OperationStatus::Running);
                    }
                }
            }
            Command::ToggleWater => {
                self.land_only = !self.land_only;
                self.preview = None;
                self.message = "Water policy changed | Y: preview | B: dynamic".into();
            }
            Command::Select => {
                self.preview = None;
                self.target = None;
                self.output = None;
                let Some(view) = self.actor.perception_debug() else {
                    self.message = "Waiting for observation".into();
                    return None;
                };
                let grid = view.hits;
                let hit = grid.get(grid.width() / 2, grid.height() / 2);
                self.message = if hit.hit {
                    // Select the block, not its hit face. Check walkability on plan/run.
                    self.target = Some(BlockPos::new(hit.block_x, hit.block_y + 1, hit.block_z));
                    "Selected | Y: preview | B: dynamic".into()
                } else {
                    "No block under crosshair".into()
                };
            }
            Command::Plan | Command::Execute | Command::Dynamic => {
                if matches!(cmd, Command::Plan | Command::Dynamic) {
                    self.preview = None;
                }
                self.message = self.prepare(cmd).unwrap_or_else(|err| err);
            }
        }
        None
    }

    fn prepare(&mut self, cmd: Command) -> Result<String, String> {
        let target = self.target.ok_or("Press T to select a floor")?;
        self.admission(target)?;
        let start = feet(self.state().unwrap());
        if matches!(cmd, Command::Execute | Command::Dynamic) {
            let run = if matches!(cmd, Command::Execute) {
                let plan = self.preview.as_ref().ok_or("Press Y to preview first")?;
                PreviewRun::Fixed {
                    start: plan.start,
                    target,
                    steps: plan.steps.clone(),
                    allow_water: self.profile().allow_water,
                }
            } else {
                PreviewRun::Dynamic(MoveToRequest {
                    profile: self.profile(),
                    ..MoveToRequest::walking(target)
                })
            };
            self.actor
                .arm_preview(self.actor.control_epoch(), run)
                .map_err(|e| format!("Rejected: {e:?}"))?;
            return Ok("Armed: waiting for next server tick".into());
        }
        let profile = self.profile();
        let (steps, partial, description) = match self.planner.plan(
            self.actor.perception_debug().unwrap().fog,
            start,
            target,
            0,
            &profile,
        ) {
            PlanResult::Complete {
                steps, total_cost, ..
            } => (steps, false, format!("Complete cost={total_cost}")),
            PlanResult::Partial {
                steps, frontier, ..
            } => (
                steps,
                true,
                format!("PARTIAL to ({},{},{})", frontier.x, frontier.y, frontier.z),
            ),
            PlanResult::Unreachable { reason } => return Err(format!("Unreachable: {reason:?}")),
        };
        self.preview = Some(Preview {
            start,
            steps,
            partial,
            description,
        });
        Ok("Preview | Enter: fixed | B: dynamic".into())
    }

    fn cancel(&mut self, reason: &str) -> Option<BotActionFrame> {
        self.preview = None;
        self.message = reason.into();
        let epoch = self.actor.control_epoch();
        let output = if let Some(id) = self.actor.active_execution() {
            self.actor
                .cancel_operation(epoch, id)
                .expect("current execution")
        } else if self.actor.preview_armed() {
            self.actor
                .abort_control_epoch(epoch)
                .expect("current epoch")
        } else {
            return None;
        };
        self.last_result = output.result;
        self.output.clone_from(&output.control);
        output.control
    }

    pub fn observe_world(
        &mut self,
        state: Box<BotTickState>,
        terrain: &LocalChunkGrid<'_>,
        entities: &[TrackedEntity],
        retina: &RetinaTable,
        advancement: Advancement,
    ) -> Option<BotActionFrame> {
        let world = WorldView {
            terrain,
            entities,
            retina,
            palette: &self.palette,
        };
        let out = self.actor.tick_world(state, &world, advancement);
        self.display_output(out)
    }

    /// Translate actor events into HUD state, never advance an operation here.
    pub fn display_output(&mut self, out: RuntimeOutput) -> Option<BotActionFrame> {
        let pos = feet(self.state()?);
        if let Some(result) = out.result {
            self.last_result = Some(result);
        }
        if let Some(err) = self.actor.take_preview_error() {
            self.preview = None;
            self.message = match err {
                PreviewError::StartChanged => "Start changed: press Y to plan again".into(),
                PreviewError::Rejected(reason) => format!("Rejected: {reason:?}"),
            };
        }
        if let Some(reason) = out.reflex_started {
            self.preview = None;
            if matches!(
                reason,
                InterruptReason::Death
                    | InterruptReason::Respawned
                    | InterruptReason::DimensionChanged
            ) {
                self.target = None;
            }
            self.message = format!("Interrupted: {reason:?}");
        }
        if let Some(report) = out.reflex_report {
            self.message = format!(
                "{:?}: {:?} at ({},{},{})",
                report.reason,
                report.outcome,
                report.position.x,
                report.position.y,
                report.position.z
            );
            if self.history.len() == 8 {
                self.history.pop_front();
            }
            self.history.push_back(report);
        }
        if out.reflex_started.is_none()
            && out.reflex_report.is_none()
            && self.actor.active_reflex().is_none()
        {
            if out.result.is_some() || self.actor.active_execution().is_some() {
                let status = out.result.map_or(OperationStatus::Running, |r| r.status);
                self.message = self.progress_label(pos, status);
                if let Some(summary) = out.scan_summary {
                    self.message += &format!(
                        " | entities={}{}",
                        summary.entities_seen.len(),
                        if summary.truncated { "+" } else { "" }
                    );
                }
                if out.result.is_some() {
                    self.preview = None;
                }
            } else if self.preview.as_ref().is_some_and(|p| p.start != pos) {
                return self.cancel("Start changed: press Y to plan again");
            }
        }
        if out.control.is_some() {
            self.output.clone_from(&out.control);
        }
        out.control
    }

    fn progress_label(&self, pos: BlockPos, status: OperationStatus) -> String {
        if let Some(OperationProgress::Stationary(progress)) = self.actor.operation_progress() {
            let detail = match progress {
                StationaryProgress::Wait { remaining, total } => {
                    format!("Wait {remaining}/{total}t left")
                }
                StationaryProgress::LookAt { error_deg, .. } => {
                    format!("LookAt | error={error_deg:.1} deg")
                }
                StationaryProgress::Scan {
                    pattern,
                    completed,
                    total,
                    dwell,
                    required,
                    restoring,
                } => {
                    let phase = if restoring && status == OperationStatus::Running {
                        "restoring".into()
                    } else {
                        format!("dwell={dwell}/{required}")
                    };
                    format!("Scan {pattern:?} | {completed}/{total} views | {phase}")
                }
            };
            return format!("{detail} | {status:?}");
        }
        if let Some(p) = self.actor.movement_progress() {
            let label = match status {
                OperationStatus::Running => format!("{:?}", p.phase),
                OperationStatus::Completed => "Arrived".into(),
                OperationStatus::Failed(reason) => failure_label(reason),
                other => format!("{other:?}"),
            };
            let mut message = format!(
                "Dynamic {label} | replans={} | {}t left | segments+{}",
                p.replans, p.remaining_ticks, p.continuations
            );
            if p.partial && status == OperationStatus::Running {
                message += " PARTIAL";
            }
            if let Some(reason) = p.last_failure {
                message += &format!(" | last {}", failure_label(reason));
            }
            message
        } else {
            match status {
                OperationStatus::Running => "Fixed".into(),
                OperationStatus::Completed if self.preview.as_ref().is_some_and(|p| p.partial) => {
                    "Partial path ended; goal not confirmed".into()
                }
                OperationStatus::Completed if Some(pos) == self.target => "Arrived".into(),
                OperationStatus::Completed => "Path ended away from goal".into(),
                OperationStatus::Failed(reason) => {
                    format!("Fixed stopped: {}", failure_label(reason))
                }
                other => format!("{other:?}"),
            }
        }
    }
}
