//! Local emergency movement, restricted to the bot's own observations.
use crate::action::{TickContext, horizontal_yaw_to};
use crate::control::{BotActionBuilder, MovementInput};

pub(super) fn rise(out: BotActionBuilder) -> BotActionBuilder {
    out.movement(MovementInput {
        jump: true,
        ..MovementInput::stop()
    })
}

/// Prefer a known adjacent dry bank. Never aim through an unknown column.
/// If no bank is visible from here, try to rise rather than guessing a direction.
pub(super) fn leave_lava(ctx: &TickContext<'_>, out: BotActionBuilder) -> BotActionBuilder {
    let pos = ctx.feet_block();
    let mut out = rise(out);
    for dy in [0, 1] {
        for (dx, dz) in [(1, 0), (-1, 0), (0, 1), (0, -1)] {
            let p = pos.offset(dx, dy, dz);
            if !ctx.fog.is_standable(p.x, p.y, p.z) {
                continue;
            }
            if let Some(yaw) = horizontal_yaw_to(ctx.pos(), p.feet_center()) {
                out = out.look_at_angles(yaw, 0.0).movement(MovementInput {
                    forward: 1.0,
                    jump: true,
                    ..MovementInput::stop()
                });
                return out;
            }
        }
    }
    out
}
