use super::*;
use crate::ipc::proto::v1::{BotEvent, BotEventBatch, BotEventType};
use crate::operation::InterruptReason::*;
use crate::reflex::{OperationKind, RecoveryOutcome::*};

fn damage(tick: u64) -> BotEventBatch {
    BotEventBatch {
        bot_id: 1,
        server_tick: tick,
        events: vec![BotEvent {
            r#type: BotEventType::BotEventDamageTaken as i32,
            ..Default::default()
        }],
    }
}

fn submerged(tick: u64, hits: &HitGrid) -> Observation<'_> {
    let mut input = view(tick, 0, hits);
    input.state.in_water = true;
    input.state.air = 80;
    input
}

#[test]
fn state_damage_interrupts_movement_but_lava_beats_batched_damage() {
    let hits = floor();
    for lava in [false, true] {
        let mut actor = ready();
        actor
            .start_operation(actor.control_epoch(), request())
            .unwrap();
        let mut moving = view(11, 0, &hits);
        moving.state.health = 20.0;
        assert!(actor.tick(moving).control.unwrap().forward > 0.0);
        let mut hurt = view(12, 0, &hits);
        hurt.state.health = 18.0;
        hurt.state.in_lava = lava;
        if lava {
            actor.ingest_events(&damage(12));
        }
        let out = actor.tick(hurt);
        let expected = if lava { InLava } else { DamageTaken };
        assert_eq!(out.reflex_started, Some(expected));
        assert_eq!(
            out.result.unwrap().status,
            OperationStatus::Interrupted(expected)
        );
        if !lava {
            assert_stop(&out);
        }
    }
}

#[test]
fn ordered_damage_survives_coalescing_and_interrupts_replanning_once() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let id = actor.start_operation(epoch, request()).unwrap();
    actor.ingest_events(&BotEventBatch {
        bot_id: 2,
        ..damage(11)
    });
    actor.ingest_events(&damage(13));
    assert!(actor.tick(view(11, 0, &floor())).control.unwrap().forward > 0.0);
    let blocked = actor.tick(Observation {
        cells: &[(BlockPos::new(0, 65, 1), NavCell::Solid)],
        ..view(12, 0, &floor())
    });
    assert_stop(&blocked);
    assert_eq!(actor.active_execution(), Some(id));
    let out = actor.tick(view(15, 0, &floor()));
    assert_stop(&out);
    assert_eq!(out.reflex_started, Some(DamageTaken));
    assert_eq!(
        out.result,
        Some(OperationResult {
            bot_id: actor.id(),
            execution_id: id,
            status: OperationStatus::Interrupted(DamageTaken),
            server_tick: 15
        })
    );
    let report = out.reflex_report.unwrap();
    assert_eq!(
        (report.operation, report.outcome),
        (Some(OperationKind::MoveTo), Stopped)
    );
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::StaleEpoch)
    );
    actor.ingest_events(&damage(15));
    for tick in [15, 16] {
        assert_eq!(
            actor.tick(view(tick, 0, &floor())),
            RuntimeOutput::default()
        );
    }
}

#[test]
fn recovery_owns_controls_across_epoch_abort_and_never_resumes() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let id = actor.start_operation(epoch, request()).unwrap();
    actor.tick(view(11, 0, &floor()));
    let out = actor.tick(submerged(12, &floor()));
    assert_eq!(out.reflex_started, Some(LowAir));
    assert!(out.reflex_report.is_none());
    assert_eq!(
        out.result.unwrap().status,
        OperationStatus::Interrupted(LowAir)
    );
    assert!(out.control.unwrap().jump);
    assert_eq!(
        actor.cancel_operation(epoch, id),
        Err(CancelError::StaleEpoch)
    );
    let current = actor.control_epoch();
    assert_eq!(
        actor.start_operation(current, request()),
        Err(StartError::ReflexActive)
    );
    assert_eq!(
        actor.abort_control_epoch(current).unwrap(),
        RuntimeOutput::default()
    );
    let after = actor.control_epoch();
    assert_ne!(after, current);
    let ongoing = actor.tick(submerged(13, &floor()));
    assert!(ongoing.control.unwrap().jump);
    assert!(ongoing.reflex_started.is_none() && ongoing.result.is_none());
    let recovered = actor.tick(view(14, 0, &floor()));
    assert_stop(&recovered);
    assert_eq!(recovered.reflex_report.unwrap().outcome, Recovered);
    assert!(recovered.result.is_none() && recovered.reflex_started.is_none());
    assert_eq!(actor.control_epoch(), after);
    assert_eq!(actor.tick(view(15, 0, &floor())), RuntimeOutput::default());
}

#[test]
fn cancellation_before_observation_is_final_even_with_pending_damage() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let id = actor.start_operation(epoch, request()).unwrap();
    actor.ingest_events(&damage(11));
    assert_eq!(
        actor
            .cancel_operation(epoch, id)
            .unwrap()
            .result
            .unwrap()
            .status,
        OperationStatus::Cancelled
    );
    let out = actor.tick(view(11, 0, &floor()));
    assert_eq!(out.reflex_started, Some(DamageTaken));
    assert_eq!(out.reflex_report.unwrap().operation, None);
    assert!(out.result.is_none());
}

#[test]
fn frozen_idle_recovery_times_out_only_after_sixty_simulated_ticks() {
    let mut actor = ready();
    let before = actor.control_epoch();
    let hits = floor();
    let out = actor.tick(Observation {
        advancement: Advancement::Frozen,
        ..submerged(11, &hits)
    });
    assert_eq!(out.reflex_started, Some(LowAir));
    assert!(out.result.is_none());
    let epoch = actor.control_epoch();
    assert_ne!(before, epoch);
    for (tick, advancement) in [
        (800, Advancement::Frozen),
        (900, Advancement::Step),
        (958, Advancement::Realtime),
    ] {
        let out = actor.tick(Observation {
            advancement,
            ..submerged(tick, &hits)
        });
        assert!(out.control.unwrap().jump);
        assert!(out.reflex_report.is_none());
    }
    let timeout = actor.tick(submerged(959, &hits));
    assert_stop(&timeout);
    assert_eq!(timeout.reflex_report.unwrap().outcome, TimedOut);
    assert_eq!(actor.active_reflex(), None);
    assert!(actor.navigation_blocked());
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::NavigationBlocked)
    );
    assert_eq!(actor.tick(submerged(960, &hits)), RuntimeOutput::default());
    actor.tick(view(961, 0, &hits));
    assert!(!actor.navigation_blocked());
    actor.start_operation(epoch, request()).unwrap();
}

#[test]
fn lava_then_death_preempt_recovery_without_finishing_twice() {
    let mut actor = ready();
    let hits = floor();
    actor
        .start_operation(actor.control_epoch(), request())
        .unwrap();
    let out = actor.tick(submerged(11, &hits));
    assert!(out.result.is_some());
    let epoch = actor.control_epoch();
    let mut lava = view(12, 0, &hits);
    lava.state.in_lava = true;
    let out = actor.tick(lava);
    assert_eq!(out.reflex_started, Some(InLava));
    assert_eq!(out.reflex_report.unwrap().outcome, Preempted(InLava));
    assert!(out.result.is_none());
    assert_eq!(actor.active_reflex(), Some(InLava));
    assert_ne!(epoch, actor.control_epoch());
    let epoch = actor.control_epoch();
    let mut dead = view(13, 0, &hits);
    dead.state.is_alive = false;
    let out = actor.tick(dead);
    assert_stop(&out);
    assert_eq!(out.reflex_started, Some(Death));
    assert_eq!(out.reflex_report.unwrap().outcome, Preempted(Death));
    assert!(out.result.is_none());
    assert_ne!(epoch, actor.control_epoch());
    let epoch = actor.control_epoch();
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::Dead)
    );
    assert_eq!(
        actor.tick(view(14, 0, &hits)).reflex_started,
        Some(Respawned)
    );
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::StaleEpoch)
    );
    // Same dimension: no new corridor cells supplied since the first observation.
    actor
        .start_operation(actor.control_epoch(), request())
        .unwrap();
}

#[test]
fn dimension_change_clears_old_fog_before_recording_new_cells() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    actor.start_operation(epoch, request()).unwrap();
    let hits = floor();
    let mut changed = view(11, 0, &hits);
    changed.state.dimension = "other".into();
    let cells = corridor();
    let out = actor.tick(Observation {
        cells: &cells[..3],
        ..changed
    });
    assert_stop(&out);
    assert_eq!(
        out.result.unwrap().status,
        OperationStatus::Interrupted(DimensionChanged)
    );
    let current = actor.control_epoch();
    assert_ne!(current, epoch);
    assert_eq!(
        actor.start_operation(current, request()),
        Err(StartError::Rejected(OperationRejection::TargetNotStandable))
    );
    let mut next = view(12, 0, &hits);
    next.state.dimension = "other".into();
    actor.tick(Observation {
        cells: &cells[3..],
        ..next
    });
    actor.start_operation(current, request()).unwrap();
    let mut next = view(13, 0, &hits);
    next.state.dimension = "other".into();
    assert!(actor.tick(next).control.unwrap().forward > 0.0);
}

#[test]
fn reset_discards_recovery_pending_events_and_detector_history() {
    let mut actor = ready();
    actor.tick(submerged(11, &floor()));
    actor.ingest_events(&damage(12));
    assert_stop(&actor.reset());
    assert_eq!(actor.active_reflex(), None);
    assert_eq!(actor.tick(view(1, 0, &floor())), RuntimeOutput::default());
    assert_eq!(actor.tick(view(12, 0, &floor())), RuntimeOutput::default());
}
