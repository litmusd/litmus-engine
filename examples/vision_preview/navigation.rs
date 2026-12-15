//! Live preview: compare a validated fixed path with a goal-driven MoveTo.

use litmus_engine::action::TickContext;
use litmus_engine::control::BotActionBuilder;
use litmus_engine::ipc::proto::v1::{BotActionFrame, BotTickState, PaletteSync};
use litmus_engine::nav::{BlockPos, GaitPolicy, MoveProfile, NavPlanner, PathStep, PlanResult};
use litmus_engine::operation::{
    InterruptReason, MoveTo, MoveToRequest, Operation, OperationContext, OperationFailure,
    OperationStatus, PathFollower,
};
use litmus_engine::reflex::{InterruptionReport, OperationKind, ReflexController};
use litmus_engine::vision::{FogOfWar, FogRayVisitor, HitGrid, NavPalette, VisibilityFrame};

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Select,
    Plan,
    Execute,
    Dynamic,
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

    pub fn advance(&mut self, tick: u64) -> bool {
        !self.frozen
            || self
                .steps
                .pop_front_if(|requested| *requested <= tick)
                .is_some()
    }
}

pub struct Preview {
    start: BlockPos,
    pub steps: Vec<PathStep>,
    pub partial: bool,
    pub description: String,
}

enum Run {
    Fixed(Box<PathFollower>),
    Dynamic(Box<MoveTo>),
}

impl Run {
    fn operation(&mut self) -> (OperationKind, &mut dyn Operation) {
        match self {
            Self::Fixed(f) => (OperationKind::FixedPath, f.as_mut()),
            Self::Dynamic(m) => (OperationKind::MoveTo, m.as_mut()),
        }
    }
}

fn failure_label(reason: OperationFailure) -> String {
    match reason {
        OperationFailure::PathInvalidated { index, reason, .. } => {
            format!("step {}: {reason:?}", index + 1)
        }
        other => format!("{other:?}"),
    }
}

#[derive(Default)]
pub struct Navigation {
    pub fog: FogOfWar,
    palette: NavPalette,
    names: std::collections::HashMap<u32, String>,
    visibility: VisibilityFrame,
    planner: NavPlanner,
    pub state: Option<Box<BotTickState>>,
    pub target: Option<BlockPos>,
    pub preview: Option<Preview>,
    armed: Option<Command>,
    run: Option<Run>,
    paused_ticks: u64,
    pub reflex: ReflexController,
    pub history: std::collections::VecDeque<InterruptionReport>,
    pub message: String,
    pub show_map: bool,
    land_only: bool,
    pub output: Option<BotActionFrame>,
}

pub fn feet(state: &BotTickState) -> BlockPos {
    BlockPos::from_f64(state.x, state.y, state.z)
}

impl Navigation {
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

    /// Call before scanning. Never carry personal terrain across dimensions.
    pub fn visitor(&mut self, state: &BotTickState) -> FogRayVisitor<'_> {
        if self
            .state
            .as_ref()
            .is_some_and(|old| old.dimension != state.dimension)
        {
            self.fog.clear();
        }
        FogRayVisitor::new(&mut self.fog, &self.palette)
    }

    pub fn profile(&self) -> MoveProfile {
        MoveProfile {
            allow_water: !self.land_only,
            ..PathFollower::walking_profile(GaitPolicy::Walk)
        }
    }

    pub fn active(&self) -> bool {
        self.armed.is_some() || self.run.is_some()
    }

    fn follower(&self) -> Option<&PathFollower> {
        match self.run.as_ref()? {
            Run::Fixed(f) => Some(f),
            Run::Dynamic(m) => m.follower(),
        }
    }

    pub fn cursor(&self) -> usize {
        self.follower().map_or(0, PathFollower::completed_steps)
    }

    pub fn route(&self) -> &[PathStep] {
        if let Some(f) = self.follower() {
            f.steps()
        } else {
            self.preview.as_ref().map_or(&[], |p| &p.steps)
        }
    }

    pub fn admission(&self, target: BlockPos) -> Result<(), String> {
        let state = self.state.as_ref().ok_or("Waiting for observation")?;
        if !state.is_alive {
            return Err("Bot is dead".into());
        }
        OperationContext {
            tick: TickContext::new(state, &self.fog),
            visibility: &self.visibility,
        }
        .admit_walk_target(target)
        .map_err(|e| format!("Rejected: {e:?}"))
    }

    /// Manual controls win over both modes, even in the same input batch.
    pub fn input(
        &mut self,
        manual: bool,
        commands: impl Iterator<Item = Command>,
        grid: &HitGrid,
    ) -> Option<BotActionFrame> {
        let mut stop = if manual && self.active() {
            self.cancel("Manual override")
        } else {
            None
        };
        for cmd in commands {
            if manual && matches!(cmd, Command::Execute | Command::Dynamic) {
                self.message = "Release manual controls and turn off toggles before running".into();
            } else if let Some(frame) = self.command(cmd, grid) {
                stop = Some(frame);
            }
        }
        stop
    }

    /// Operate on exactly the image shown, including while the server is paused.
    fn command(&mut self, cmd: Command, grid: &HitGrid) -> Option<BotActionFrame> {
        match cmd {
            Command::ToggleMap => self.show_map = !self.show_map,
            _ if self.reflex.blocks_navigation() => {
                self.message = "Navigation suspended until the hazard clears".into();
            }
            Command::Cancel => return self.cancel("Cancelled"),
            _ if self.active() => self.message = "Busy: Backspace to cancel first".into(),
            Command::ToggleWater => {
                self.land_only = !self.land_only;
                self.preview = None;
                self.message = "Water policy changed | Y: preview | B: dynamic".into();
            }
            Command::Select => {
                self.preview = None;
                self.target = None;
                self.output = None;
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
        let start = feet(self.state.as_ref().unwrap());
        if matches!(cmd, Command::Execute | Command::Dynamic) {
            if matches!(cmd, Command::Execute) && self.preview.is_none() {
                return Err("Press Y to preview first".into());
            }
            self.armed = Some(cmd);
            return Ok("Armed: waiting for next server tick".into());
        }
        let profile = self.profile();
        let (steps, partial, description) = match self
            .planner
            .plan(&self.fog, start, target, 0, &profile)
        {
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

    pub fn cancel(&mut self, reason: &str) -> Option<BotActionFrame> {
        self.armed = None;
        self.preview = None;
        self.message = reason.into();
        let stop = self.run.take().map(|mut run| {
            let mut out = BotActionBuilder::new(self.state.as_ref().unwrap().bot_id);
            run.operation().1.cancel(&mut out);
            out.build()
        });
        self.output.clone_from(&stop);
        stop
    }

    /// Called only on fresh ticks, never on key repeats, socket timeouts or redraws.
    pub fn observe(
        &mut self,
        state: Box<BotTickState>,
        grid: &HitGrid,
        advance: bool,
    ) -> Option<BotActionFrame> {
        let pos = feet(&state);
        let reset = self
            .state
            .as_ref()
            .is_some_and(|old| old.dimension != state.dimension || old.is_alive != state.is_alive);
        self.visibility.update(&state, grid);
        self.fog.record_bot_contact(
            pos.x,
            pos.y,
            pos.z,
            state.on_ground,
            state.in_water,
            state.in_lava,
        );
        if !advance && let Some(old) = &self.state {
            self.paused_ticks += state.server_tick.saturating_sub(old.server_tick);
        }
        self.state = Some(state);
        let state = self.state.as_ref().unwrap();
        let tick = TickContext::new(state, &self.fog);
        let now = state.server_tick - self.paused_ticks;
        if let Some(response) = self
            .reflex
            .tick(&tick, now, self.run.as_mut().map(Run::operation))
        {
            // Never let the old follower or an armed preview take control after recovery.
            self.armed = None;
            self.run = None;
            self.preview = None;
            if reset
                || matches!(
                    response.interrupt,
                    Some(
                        InterruptReason::Death
                            | InterruptReason::Respawned
                            | InterruptReason::DimensionChanged
                    )
                )
            {
                self.target = None;
            }
            if let Some(reason) = response.interrupt {
                self.message = format!("Interrupted: {reason:?}");
            }
            if let Some(report) = response.report {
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
            self.output = Some(response.controls.clone());
            return Some(response.controls);
        }
        if !state.is_alive || self.reflex.blocks_navigation() {
            return None;
        }
        if self.run.is_none() && self.preview.as_ref().is_some_and(|p| p.start != pos) {
            return self.cancel("Start changed: press Y to plan again");
        }
        if !advance {
            return None;
        }
        let ctx = OperationContext {
            tick,
            visibility: &self.visibility,
        };
        if let Some(mode) = self.armed.take() {
            if let Err(err) = self.admission(self.target.unwrap()) {
                return self.cancel(&err);
            }
            self.paused_ticks = 0;
            let profile = self.profile();
            let run = if matches!(mode, Command::Dynamic) {
                let request = MoveToRequest {
                    profile,
                    ..MoveToRequest::walking(self.target.unwrap())
                };
                MoveTo::start(request, &ctx).map(|m| Run::Dynamic(Box::new(m)))
            } else {
                let preview = self.preview.as_ref().unwrap();
                PathFollower::new(pos, preview.steps.clone(), &profile)
                    .map(|f| Run::Fixed(Box::new(f)))
            };
            match run {
                Ok(run) => self.run = Some(run),
                Err(err) => return self.cancel(&format!("Rejected: {err:?}")),
            }
        }
        let mut out = BotActionBuilder::new(state.bot_id);
        let status = match self.run.as_mut()? {
            Run::Fixed(f) => {
                let status = f.tick(&ctx, &mut out);
                self.message = match status {
                    OperationStatus::Running => "Fixed".into(),
                    OperationStatus::Completed if self.preview.as_ref().unwrap().partial => {
                        "Partial path ended; goal not confirmed".into()
                    }
                    OperationStatus::Completed if Some(pos) == self.target => "Arrived".into(),
                    OperationStatus::Completed => "Path ended away from goal".into(),
                    OperationStatus::Failed(reason) => {
                        format!("Fixed stopped: {}", failure_label(reason))
                    }
                    other => format!("{other:?}"),
                };
                status
            }
            Run::Dynamic(m) => {
                let status = m.tick_at(state.server_tick - self.paused_ticks, &ctx, &mut out);
                let p = m.progress();
                let label = match status {
                    OperationStatus::Running => format!("{:?}", p.phase),
                    OperationStatus::Completed => "Arrived".into(),
                    OperationStatus::Failed(reason) => failure_label(reason),
                    other => format!("{other:?}"),
                };
                self.message = format!(
                    "Dynamic {label} | replans={} | {}t left | segments+{}",
                    p.replans, p.remaining_ticks, p.continuations
                );
                if p.partial && status == OperationStatus::Running {
                    self.message.push_str(" PARTIAL");
                }
                if let Some(reason) = p.last_failure {
                    self.message += &format!(" | last {}", failure_label(reason));
                }
                status
            }
        };
        if status != OperationStatus::Running {
            self.run = None;
            self.preview = None;
        }
        let frame = out.build();
        self.output = Some(frame.clone());
        Some(frame)
    }
}
