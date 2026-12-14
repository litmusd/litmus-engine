//! Shared, read-only movement predicates for A* and execution. No world access.
use super::{BlockPos, MoveProfile, PathStep};
use crate::vision::{FogOfWar, NavCell};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InvalidReason {
    OffRoute,
    CornerBlocked,
    MissingSupport,
    BodyBlocked,
    TakeoffBlocked,
    DropChanged,
    ClimbBlocked,
    SwimBlocked,
    Unsupported,
}

#[inline]
pub fn corners(fog: &FogOfWar, from: BlockPos, to: BlockPos) -> bool {
    from.x == to.x
        || from.z == to.z
        || (fog.has_body_clearance(to.x, from.y, from.z)
            && fog.has_body_clearance(from.x, from.y, to.z))
}

#[inline]
pub fn walkable(below: NavCell, feet: NavCell, head: NavCell) -> bool {
    below.is_standable_floor() && feet.is_passable() && head.is_passable()
}

#[inline]
pub fn swimmable(water: bool, feet: NavCell, head: NavCell) -> bool {
    water && (feet.is_water() || feet.is_passable()) && (head.is_water() || head.is_passable())
}

pub fn climbable(fog: &FogOfWar, from: BlockPos, to: BlockPos) -> bool {
    (fog.get(from.x, from.y, from.z).is_climbable() || fog.get(to.x, to.y, to.z).is_climbable())
        && fog.has_body_clearance(to.x, to.y, to.z)
        && (to.y > from.y || !fog.get(to.x, to.y - 1, to.z).is_hazard())
}

/// First landing in this column. Water at the lip is a swim edge, not a drop.
pub fn landing(fog: &FogOfWar, lip: BlockPos, profile: &MoveProfile) -> Option<(BlockPos, bool)> {
    if !fog.has_body_clearance(lip.x, lip.y, lip.z) {
        return None;
    }
    for depth in 1..=i32::from(profile.max_drop) {
        let p = lip.offset(0, -depth, 0);
        let cell = fog.get(p.x, p.y, p.z);
        if cell.is_water() && profile.allow_water && depth > 1 {
            return Some((p, true));
        }
        if !cell.is_passable() {
            return None;
        }
        if fog.get(p.x, p.y - 1, p.z).is_standable_floor() {
            return Some((p, false));
        }
    }
    None
}

fn floor(fog: &FogOfWar, to: BlockPos) -> Result<(), InvalidReason> {
    let below = fog.get(to.x, to.y - 1, to.z);
    if walkable(
        below,
        fog.get(to.x, to.y, to.z),
        fog.get(to.x, to.y + 1, to.z),
    ) {
        Ok(())
    } else if below.is_standable_floor() {
        Err(InvalidReason::BodyBlocked)
    } else {
        Err(InvalidReason::MissingSupport)
    }
}

/// `committed` means an airborne jump/drop. The launch surface no longer matters,
/// but the landing still must be safe. Unknown cells never count as clearance.
pub fn validate(
    fog: &FogOfWar,
    from: BlockPos,
    step: PathStep,
    profile: &MoveProfile,
    committed: bool,
) -> Result<(), InvalidReason> {
    use InvalidReason::*;
    let to = step.end_pos();
    let span = from.chebyshev_xz(to);
    let dy = i64::from(to.y) - i64::from(from.y);
    if !committed && !corners(fog, from, to) {
        return Err(CornerBlocked);
    }
    match step {
        PathStep::MoveTo { .. } if span == 1 && dy == 0 => floor(fog, to),
        PathStep::StepUp { .. } if span == 1 && dy == 1 => {
            if !committed {
                let support = fog.get(from.x, from.y - 1, from.z).is_standable_floor();
                let water = fog.get(from.x, from.y, from.z).is_water();
                if !(support || water) || !fog.get(from.x, from.y + 2, from.z).is_passable() {
                    return Err(TakeoffBlocked);
                }
                if !corners(fog, from.offset(0, 1, 0), to) {
                    return Err(CornerBlocked);
                }
            }
            floor(fog, to)
        }
        PathStep::FallTo { .. } if span == 1 && dy < 0 => {
            let lip = BlockPos::new(to.x, from.y, to.z);
            if committed {
                if profile.allow_water
                    && fog.get(to.x, to.y, to.z).is_water()
                    && fog.get(to.x, to.y + 1, to.z).is_passable()
                {
                    return Ok(());
                }
                return floor(fog, to);
            }
            if landing(fog, lip, profile).is_some_and(|(p, _)| p == to) {
                Ok(())
            } else {
                Err(DropChanged)
            }
        }
        PathStep::ClimbTo { .. } if span == 0 && dy.abs() == 1 => (profile.allow_climb
            && climbable(fog, from, to))
        .then_some(())
        .ok_or(ClimbBlocked),
        PathStep::SwimTo { .. } if (span == 0 && dy == 1) || (span == 1 && dy == 0) => {
            let feet = fog.get(to.x, to.y, to.z);
            let below = fog.get(to.x, to.y - 1, to.z);
            let water = below.is_water() || (span == 1 && feet.is_water());
            (profile.allow_water && swimmable(water, feet, fog.get(to.x, to.y + 1, to.z)))
                .then_some(())
                .ok_or(SwimBlocked)
        }
        _ => Err(Unsupported),
    }
}
