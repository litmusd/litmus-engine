//! Wire projections of personal actor data only. No access to the world mirror.
use super::pb;
use litmus_engine::engine::{BotHandle, EngineEvent};
use litmus_engine::operation::{InterruptReason, OperationStatus, StationaryProgress};
use litmus_engine::reflex::RecoveryOutcome;
use litmus_engine::runtime::{BotActor, OperationProgress, OperationResult};

fn reason(r: InterruptReason) -> String {
    use InterruptReason::*;
    match r {
        DamageTaken => "damage_taken",
        LowAir => "low_air",
        InLava => "in_lava",
        Death => "death",
        DimensionChanged => "dimension_changed",
        ControllerStop => "controller_stop",
        Respawned => "respawned",
    }
    .into()
}

fn target(h: BotHandle, a: &BotActor) -> pb::Target {
    pb::Target {
        bot_id: h.bot_id.0,
        actor_gen: h.actor_gen,
        control_epoch: a.control_epoch().generation(),
    }
}

pub fn bot(h: BotHandle, a: &BotActor, last: Option<OperationResult>) -> pb::Bot {
    let obs = a.observation();
    pb::Bot {
        target: Some(target(h, a)),
        name: String::new(),
        observed: obs.is_some(),
        alive: obs.as_ref().is_some_and(|o| o.state.is_alive),
        server_tick: obs.map_or(0, |o| o.server_tick),
        active_reflex: a.active_reflex().map(reason).unwrap_or_default(),
        navigation_blocked: a.navigation_blocked(),
        current_operation: progress(a),
        last_result: last.map(terminal),
    }
}

fn progress(a: &BotActor) -> Option<pb::Progress> {
    let mut p = pb::Progress {
        execution_id: a.active_execution()?.sequence(),
        ..Default::default()
    };
    p.r#type = match a.operation_progress()? {
        OperationProgress::MoveTo(m) => {
            p.phase = format!("{:?}", m.phase).to_lowercase();
            p.completed_steps = Some(m.completed_steps as u32);
            p.replans = Some(m.replans);
            p.remaining_ticks = Some(m.remaining_ticks);
            "move_to"
        }
        OperationProgress::Stationary(StationaryProgress::Wait { remaining, .. }) => {
            p.remaining_ticks = Some(remaining.into());
            "wait"
        }
        OperationProgress::Stationary(StationaryProgress::Scan {
            completed,
            total,
            restoring,
            ..
        }) => {
            p.completed_steps = Some(completed.into());
            p.total_steps = Some(total.into());
            p.phase = if restoring { "restoring" } else { "scanning" }.into();
            "scan"
        }
        OperationProgress::Stationary(StationaryProgress::LookAt { error_deg, .. }) => {
            p.error_deg = Some(error_deg);
            "look_at"
        }
    }
    .into();
    Some(p)
}

fn point([x, y, z]: [f32; 3]) -> pb::Point {
    pb::Point {
        x: x.into(),
        y: y.into(),
        z: z.into(),
    }
}

pub fn observation(
    h: BotHandle,
    a: &BotActor,
    _: Option<OperationResult>,
) -> Option<pb::Observation> {
    let o = a.observation()?;
    let s = o.state;
    let visible_entities = o
        .visible_entities
        .iter()
        .map(|v| pb::Sighting {
            id: v.entity.entity_id,
            position: Some(point(v.entity.pos)),
            entity_type: v.entity.entity_type.clone(),
            source_tick: v.source_tick,
            observed_tick: s.server_tick,
        })
        .collect();
    Some(pb::Observation {
        target: Some(target(h, a)),
        server_tick: s.server_tick,
        dimension: s.dimension.clone(),
        position: Some(pb::Point {
            x: s.x,
            y: s.y,
            z: s.z,
        }),
        yaw: s.yaw,
        pitch: s.pitch,
        health: s.health,
        food: s.food,
        air: s.air,
        alive: s.is_alive,
        in_water: s.in_water,
        in_lava: s.in_lava,
        visible_entities,
        active_reflex: o.active_reflex.map(reason).unwrap_or_default(),
        navigation_blocked: o.navigation_blocked,
    })
}

fn terminal(result: OperationResult) -> pb::Event {
    let mut ev = pb::Event {
        r#type: "operation.finished".into(),
        bot_id: result.bot_id.0,
        execution_id: result.execution_id.sequence(),
        server_tick: result.server_tick,
        ..Default::default()
    };
    ev.status = match result.status {
        OperationStatus::Completed => "succeeded",
        OperationStatus::Cancelled => "cancelled",
        OperationStatus::Failed(f) => {
            ev.reason = format!("{f:?}");
            "failed"
        }
        OperationStatus::Interrupted(r) => {
            ev.r#type = "operation.interrupted".into();
            ev.reason = reason(r);
            "interrupted"
        }
        OperationStatus::Running => unreachable!("non-terminal result"),
    }
    .into();
    ev
}

pub fn events(ev: EngineEvent) -> Vec<pb::Event> {
    let mut out = Vec::new();
    if let Some(result) = ev.result {
        let mut e = terminal(result);
        e.scan_summary = ev.scan_summary.map(|s| pb::ScanSummary {
            viewpoints_completed: s.viewpoints_completed.into(),
            truncated: s.truncated,
            entities_seen: s
                .entities_seen
                .into_iter()
                .map(|v| pb::Sighting {
                    id: v.entity_id,
                    position: Some(point(v.position)),
                    source_tick: v.source_tick,
                    observed_tick: v.observed_tick,
                    ..Default::default()
                })
                .collect(),
        });
        out.push(e);
    }
    if let Some(r) = ev.reflex_started {
        out.push(pb::Event {
            r#type: "reflex.started".into(),
            bot_id: ev.bot_id.0,
            reason: reason(r),
            ..Default::default()
        });
    }
    if let Some(report) = ev.reflex_report {
        let status = match report.outcome {
            RecoveryOutcome::Stopped => "stopped",
            RecoveryOutcome::Recovered => "recovered",
            RecoveryOutcome::TimedOut => "timed_out",
            RecoveryOutcome::Preempted(_) => "preempted",
        };
        out.push(pb::Event {
            r#type: "reflex.finished".into(),
            bot_id: ev.bot_id.0,
            reason: reason(report.reason),
            status: status.into(),
            server_tick: report.finished_tick,
            ..Default::default()
        });
    }
    out
}
