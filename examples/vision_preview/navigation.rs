//! Live preview only: explicit selection, one plan per request, one fixed-path run.

use litmus_engine::action::TickContext;
use litmus_engine::control::BotActionBuilder;
use litmus_engine::ipc::proto::v1::{BotActionFrame, BotTickState, PaletteSync};
use litmus_engine::nav::{BlockPos, GaitPolicy, NavPlanner, PathStep, PlanResult};
use litmus_engine::skill::{PathFollower, Skill, SkillContext, SkillStatus};
use litmus_engine::vision::{
    BlockFace, FogOfWar, FogRayVisitor, HitGrid, NavPalette, VisibilityFrame,
};

#[derive(Clone, Copy, Debug)]
pub enum Command {
    Select,
    Plan,
    Execute,
    Cancel,
    ToggleMap,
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
    armed: bool,
    follower: Option<PathFollower>,
    pub message: String,
    pub show_map: bool,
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

    pub fn active(&self) -> bool {
        self.armed || self.follower.is_some()
    }

    pub fn cursor(&self) -> usize {
        self.follower
            .as_ref()
            .map_or(0, PathFollower::completed_steps)
    }

    pub fn admission(&self, target: BlockPos) -> Result<(), String> {
        let state = self.state.as_ref().ok_or("Waiting for observation")?;
        if !state.is_alive {
            return Err("Bot is dead".into());
        }
        SkillContext {
            tick: TickContext::new(state, &self.fog),
            visibility: &self.visibility,
        }
        .admit_walk_target(target)
        .map_err(|e| format!("Rejected: {e:?}"))
    }

    /// Manual controls win over Enter, including when both arrive in one input batch.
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
            if manual && matches!(cmd, Command::Execute) {
                self.message = "Release manual controls and turn off toggles before Enter".into();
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
            Command::Cancel => return self.cancel("Cancelled"),
            _ if self.active() => self.message = "Busy: Backspace to cancel first".into(),
            Command::Select => {
                self.preview = None;
                self.target = None;
                self.output = None;
                let hit = grid.get(grid.width() / 2, grid.height() / 2);
                self.message = if !hit.hit || hit.face != BlockFace::PosY {
                    "Rejected: aim at the TOP of a floor block".into()
                } else {
                    let goal = BlockPos::new(hit.block_x, hit.block_y + 1, hit.block_z);
                    self.target = Some(goal);
                    self.admission(goal)
                        .err()
                        .unwrap_or_else(|| "Selected | Y: plan".into())
                };
            }
            Command::Plan | Command::Execute => {
                if matches!(cmd, Command::Plan) {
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
        if matches!(cmd, Command::Execute) {
            if self.preview.is_none() {
                return Err("Press Y to preview first".into());
            }
            self.armed = true;
            return Ok("Armed: waiting for next server tick".into());
        }
        let profile = PathFollower::walking_profile(GaitPolicy::Walk);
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
        Ok("Preview | Enter: execute".into())
    }

    pub fn cancel(&mut self, reason: &str) -> Option<BotActionFrame> {
        self.armed = false;
        self.preview = None;
        self.message = reason.into();
        let stop = self.follower.take().map(|mut follower| {
            let mut out = BotActionBuilder::new(self.state.as_ref().unwrap().bot_id);
            follower.cancel(&mut out);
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
        self.state = Some(state);
        if reset {
            self.target = None;
            return self.cancel("Death, respawn or dimension change: cleared selection");
        }
        if self.follower.is_none() && self.preview.as_ref().is_some_and(|p| p.start != pos) {
            return self.cancel("Start changed: press Y to plan again");
        }
        if !advance {
            return None;
        }
        if std::mem::take(&mut self.armed) {
            if let Err(err) = self.admission(self.target.unwrap()) {
                return self.cancel(&err);
            }
            let preview = self.preview.as_ref().unwrap();
            let profile = PathFollower::walking_profile(GaitPolicy::Walk);
            match PathFollower::new(pos, preview.steps.clone(), &profile) {
                Ok(follower) => self.follower = Some(follower),
                Err(err) => return self.cancel(&format!("Rejected: {err:?}")),
            }
        }
        let follower = self.follower.as_mut()?;
        let state = self.state.as_ref().unwrap();
        let ctx = SkillContext {
            tick: TickContext::new(state, &self.fog),
            visibility: &self.visibility,
        };
        let mut out = BotActionBuilder::new(state.bot_id);
        let status = follower.tick(&ctx, &mut out);
        let preview = self.preview.as_ref().unwrap();
        self.message = match status {
            SkillStatus::Running => "Following".into(),
            SkillStatus::Completed if preview.partial => {
                "Partial path ended; goal not confirmed".into()
            }
            SkillStatus::Completed if Some(pos) == self.target => "Arrived".into(),
            SkillStatus::Completed => "Path ended away from goal".into(),
            other => format!("{other:?}"),
        };
        if status != SkillStatus::Running {
            self.follower = None;
            self.preview = None;
        }
        let frame = out.build();
        self.output = Some(frame.clone());
        Some(frame)
    }
}
