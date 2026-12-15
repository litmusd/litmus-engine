//! Live terminal HUD. Terrain markers are depth tested against the displayed rays;
//! the north-up inset uses only the bot's personal fog, never the shared world.

use std::io::{self, Write};

use crossterm::{cursor::MoveTo, queue, terminal};
use litmus_engine::action::TickContext;
use litmus_engine::nav::{BlockPos, PathStep};
use litmus_engine::vision::{CameraBasis, DEFAULT_FOV_X_DEG, DEFAULT_FOV_Y_DEG, HitGrid, NavCell};

use super::navigation::{Navigation, feet};

#[derive(Default)]
pub struct Display {
    pub header: String,
    pub rgb: Vec<[u8; 3]>,
}

fn coords(p: BlockPos) -> String {
    format!("({},{},{})", p.x, p.y, p.z)
}

fn step_style(step: PathStep) -> (&'static str, char, u8) {
    match step {
        PathStep::MoveTo { .. } => ("MoveStraight", '*', 46),
        PathStep::StepUp { .. } => ("JumpUp", '^', 226),
        PathStep::FallTo { .. } => ("DropDown", 'v', 208),
        PathStep::SwimTo { .. } => ("Swim", '~', 39),
        PathStep::ClimbTo { .. } => ("Climb", 'H', 165),
        _ => ("Unsupported", '!', 196),
    }
}

fn project(
    grid: &HitGrid,
    basis: &CameraBasis,
    eye: [f64; 3],
    pos: BlockPos,
) -> Option<(usize, usize)> {
    let [x, y, z] = pos.feet_center();
    let delta = [
        (x - eye[0]) as f32,
        (y + 0.12 - eye[1]) as f32,
        (z - eye[2]) as f32,
    ];
    let dot = |a: [f32; 3]| a[0] * delta[0] + a[1] * delta[1] + a[2] * delta[2];
    let depth = dot(basis.forward);
    if depth <= 0.0 {
        return None;
    }
    let u = 0.5 + 0.5 * dot(basis.right) / (depth * (DEFAULT_FOV_X_DEG.to_radians() / 2.0).tan());
    let v = 0.5 - 0.5 * dot(basis.up) / (depth * (DEFAULT_FOV_Y_DEG.to_radians() / 2.0).tan());
    if !(0.0..1.0).contains(&u) || !(0.0..1.0).contains(&v) {
        return None;
    }
    let col = (u * grid.width() as f32) as usize;
    let row = (v * grid.height() as f32) as usize;
    let hit = grid.get(col, row);
    if hit.hit && hit.dist + 0.25 < dot(delta).sqrt() {
        return None;
    }
    Some((col, row / 2))
}

fn map_cell(nav: &Navigation, p: BlockPos) -> char {
    let cells = [-1, 0, 1].map(|dy| nav.fog().get(p.x, p.y + dy, p.z));
    if cells.contains(&NavCell::Hazard) {
        '!'
    } else if cells.contains(&NavCell::Water) {
        '~'
    } else if nav.fog().is_standable(p.x, p.y, p.z) {
        '.'
    } else if cells[1..].iter().any(|c| c.blocks_movement()) {
        '#'
    } else if cells.contains(&NavCell::Unknown) {
        '?'
    } else {
        ' '
    }
}

fn map(nav: &Navigation, center: BlockPos) -> Vec<String> {
    const R: i32 = 8;
    let mut rows = vec![format!(" N ^    y={:<8}", center.y)];
    let mut cells = (-R..=R)
        .map(|dz| {
            (-R..=R)
                .map(|dx| map_cell(nav, center.offset(dx, 0, dz)))
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let mut mark = |p: BlockPos, ch| {
        if p.chebyshev_xz(center) <= R as u32 {
            cells[(p.z - center.z + R) as usize][(p.x - center.x + R) as usize] = ch;
        }
    };
    for &step in &nav.route()[nav.cursor()..] {
        mark(step.end_pos(), step_style(step).1);
    }
    if let Some(target) = nav.target {
        mark(target, 'T');
    }
    mark(center, 'B');
    rows.extend(cells.into_iter().map(|row| row.into_iter().collect()));
    rows
}

impl Display {
    pub fn draw(
        &self,
        nav: &Navigation,
        max_dist: f32,
        ascii: bool,
        frozen: bool,
    ) -> io::Result<()> {
        let Some(obs) = nav.actor.observation() else {
            return Ok(());
        };
        let state = obs.state;
        let grid = nav.actor.perception_debug().unwrap().hits;
        let entities = obs.visible_entities;
        let (w, h) = terminal::size().unwrap_or((120, 36));
        let mut out = io::BufWriter::new(io::stdout().lock());
        let mut line = |row: u16, text: &str| -> io::Result<()> {
            if row < h {
                queue!(out, MoveTo(0, row))?;
                write!(
                    out,
                    "\x1b[2K{}",
                    text.chars()
                        .filter(|c| !c.is_control())
                        .take(w as usize)
                        .collect::<String>()
                )?;
            }
            Ok(())
        };
        line(0, &self.header)?;
        line(
            1,
            &format!(
                "{}H water:{} T target Y plan Enter fixed B move O look F1-3 scan F4 wait Backspace stop Tab map P pause ] step Q quit",
                if frozen { "FROZEN | " } else { "" },
                if nav.profile().allow_water {
                    "ON"
                } else {
                    "OFF"
                }
            ),
        )?;
        let hit = grid.get(grid.width() / 2, grid.height() / 2);
        let aim = if hit.hit {
            let name = nav.block_name(hit.state_id).unwrap_or("block");
            format!(
                "{} #{} {} {:?}",
                name,
                hit.state_id,
                coords(BlockPos::new(hit.block_x, hit.block_y, hit.block_z)),
                hit.face
            )
        } else {
            "sky / no hit".into()
        };
        let goal = nav
            .target
            .map(|t| {
                format!(
                    "{} {}",
                    coords(t),
                    if nav.active() {
                        "locked"
                    } else if nav.admission(t).is_ok() {
                        "visible + standable"
                    } else {
                        "selected"
                    }
                )
            })
            .unwrap_or_else(|| "-".into());
        line(2, &format!("Aim: {aim} | Feet target: {goal}"))?;
        let mut progress = nav.message.clone();
        if let Some(plan) = &nav.preview {
            progress += &format!(" | {}", plan.description);
        }
        let route = nav.route();
        if !route.is_empty() {
            let cursor = nav.cursor();
            progress += &format!(" | {cursor}/{}", route.len());
            for &step in route[cursor..].iter().take(2) {
                progress += &format!(" > {}{}", step_style(step).0, coords(step.end_pos()));
            }
        }
        line(3, &progress)?;
        let run = if let Some(id) = obs.active_execution {
            format!("Run #{}", id.sequence())
        } else if nav.actor.preview_armed() {
            "Armed".into()
        } else if let Some(last) = nav.last_result {
            format!(
                "Last #{} {}",
                last.execution_id.sequence(),
                match last.status {
                    litmus_engine::operation::OperationStatus::Completed => "completed",
                    litmus_engine::operation::OperationStatus::Cancelled => "cancelled",
                    litmus_engine::operation::OperationStatus::Interrupted(_) => "interrupted",
                    _ => "failed",
                }
            )
        } else {
            "Idle".into()
        };
        let mut control = format!(
            "Epoch {} | {run} | Feet {}",
            obs.control_epoch.generation(),
            coords(feet(state))
        );
        if let Some(f) = &nav.output {
            control += &format!(
                " | Last nav: fwd={:.2} strafe={:.2} jump={} sprint={}",
                f.forward, f.strafe, f.jump, f.sprint
            );
            if f.has_look {
                control += &format!(" yaw={:.1} pitch={:.1}", f.yaw, f.pitch);
            }
        }
        line(4, &control)?;
        let reflex = match obs.active_reflex {
            Some(reason) => format!("{reason:?}"),
            None if !state.is_alive => "Dead".into(),
            None if obs.navigation_blocked => "Timed out: manual control".into(),
            None => "Idle".into(),
        };
        let mut safety = format!(
            "HP {:.1}/{:.1} | Air {} | Reflex: {reflex}",
            state.health, state.max_health, state.air
        );
        for report in nav.history.iter().rev().take(2) {
            let operation = report
                .operation
                .map_or_else(|| "idle".into(), |k| format!("{k:?}"));
            safety += &format!(
                " | #{} {operation} {:?}: {:?}",
                report.started_tick, report.reason, report.outcome
            );
        }
        line(5, &safety)?;
        const HEADER_ROWS: u16 = 6;
        let cols = grid.width().min(w as usize);
        let rows = (grid.height() / 2).min(h.saturating_sub(HEADER_ROWS) as usize);
        let left = grid.width() / 2 - cols / 2;
        let top = grid.height() / 4 - rows / 2;
        for j in 0..rows {
            queue!(out, MoveTo(0, j as u16 + HEADER_ROWS))?;
            let y = (top + j) * 2;
            for x in left..left + cols {
                if ascii {
                    write!(
                        out,
                        "{}",
                        super::ascii_pixel(grid, entities, max_dist, x, y)
                    )?;
                } else {
                    let i = y * grid.width() + x;
                    let [r, g, b] = self.rgb[i];
                    let [a, c, d] = self.rgb[i + grid.width()];
                    write!(out, "\x1b[38;2;{r};{g};{b};48;2;{a};{c};{d}m▀")?;
                }
            }
            write!(out, "\x1b[0m")?;
        }
        let basis = CameraBasis::from_mc_degrees(state.yaw, state.pitch);
        let eye = TickContext::new(state, nav.fog()).eye_pos();
        let mut mark = |(x, y): (usize, usize), glyph, color: u8| -> io::Result<()> {
            if (left..left + cols).contains(&x) && (top..top + rows).contains(&y) {
                queue!(
                    out,
                    MoveTo((x - left) as u16, (y - top) as u16 + HEADER_ROWS)
                )?;
                if ascii {
                    write!(out, "{glyph}")?;
                } else {
                    write!(out, "\x1b[48;5;0;38;5;{color}m{glyph}\x1b[0m")?;
                }
            }
            Ok(())
        };
        for &step in route[nav.cursor()..].iter().rev() {
            if let Some(point) = project(grid, &basis, eye, step.end_pos()) {
                let (_, ch, color) = step_style(step);
                mark(point, ch, color)?;
            }
        }
        if let Some(t) = nav.target
            && let Some(point) = project(grid, &basis, eye, t)
        {
            mark(point, 'T', 15)?;
        }
        mark((grid.width() / 2, grid.height() / 4), '+', 15)?;
        if nav.show_map && cols >= 38 {
            for (i, text) in map(nav, feet(state)).iter().take(rows).enumerate() {
                queue!(out, MoveTo((cols - 18) as u16, i as u16 + HEADER_ROWS))?;
                write!(out, "|{text}")?;
            }
        }
        out.flush()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use litmus_engine::vision::RayHit;

    #[test]
    fn projection_respects_depth_camera_and_half_block_rows() {
        let mut grid = HitGrid::new(120, 60);
        let eye = [0.5, 65.62, 0.5];
        let basis = CameraBasis::from_mc_degrees(0.0, 0.0);
        let goal = BlockPos::new(0, 64, 10);
        assert_eq!(project(&grid, &basis, eye, goal), Some((60, 18)));
        assert_eq!(project(&grid, &basis, eye, goal.offset(0, 0, -20)), None);
        assert_eq!(project(&grid, &basis, eye, goal.offset(15, 0, 0)), None);
        grid.as_mut_slice().fill(RayHit {
            hit: true,
            ..RayHit::miss(1.0)
        });
        assert_eq!(project(&grid, &basis, eye, goal), None);
    }

    #[test]
    fn north_up_map_distinguishes_known_and_unknown_terrain() {
        let mut nav = Navigation::new(7, 64.0);
        let center = BlockPos::new(0, 64, 0);
        nav.actor.tick(litmus_engine::runtime::Observation {
            state: Box::new(crate::v1::BotTickState {
                bot_id: 7,
                is_alive: true,
                y: 64.0,
                ..Default::default()
            }),
            advancement: litmus_engine::runtime::Advancement::Realtime,
            hits: &HitGrid::new(1, 1),
            cells: &[
                (center.offset(0, -1, -1), NavCell::Solid),
                (center.offset(0, 0, -1), NavCell::Passable),
                (center.offset(0, 1, -1), NavCell::Passable),
                (center.offset(1, 0, 0), NavCell::Solid),
                (center.offset(-1, -1, 0), NavCell::Water),
                (center.offset(0, -1, 1), NavCell::Hazard),
            ],
        });
        nav.target = Some(center.offset(0, 0, -2));
        let rows = map(&nav, center);
        assert_eq!(rows[7].as_bytes()[8], b'T');
        assert_eq!(rows[8].as_bytes()[8], b'.');
        assert_eq!(&rows[9][6..11], "?~B#?");
        assert_eq!(rows[10].as_bytes()[8], b'!');
    }
}
