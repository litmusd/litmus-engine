use litmus_engine::action::TickContext;
use litmus_engine::control::BotActionBuilder;
use litmus_engine::ipc::proto::v1::{
    BotEvent, BotEventBatch, BotEventType, BotTickState, HeldActionMode,
};
use litmus_engine::nav::{BlockPos, GaitPolicy, PathStep};
use litmus_engine::operation::{
    InterruptReason, Operation, OperationContext, OperationStatus, PathFollower,
};
use litmus_engine::reflex::{
    LOW_AIR, OperationKind, RECOVERY_TICKS, RecoveryOutcome, ReflexController,
};
use litmus_engine::vision::{FogOfWar, NavCell, VisibilityFrame};

fn bot() -> BotTickState {
    BotTickState {
        bot_id: 7,
        server_tick: 1,
        is_alive: true,
        x: 0.5,
        y: 64.0,
        z: 0.5,
        health: 20.0,
        air: 300,
        ..Default::default()
    }
}

fn events(tick: u64, kinds: &[BotEventType]) -> BotEventBatch {
    BotEventBatch {
        bot_id: 7,
        server_tick: tick,
        events: kinds
            .iter()
            .map(|kind| BotEvent {
                r#type: *kind as i32,
                ..Default::default()
            })
            .collect(),
    }
}

#[test]
fn damage_batch_and_state_edges_interrupt_once_including_skipped_ticks() {
    let mut r = ReflexController::default();
    let mut s = bot();
    let fog = FogOfWar::new();
    let batch = events(
        2,
        &[
            BotEventType::BotEventDamageTaken,
            BotEventType::BotEventChatReceived,
        ],
    );
    r.events(&batch);
    r.events(&batch);
    assert!(r.tick(&TickContext::new(&s, &fog), 1, None).is_none());
    s.server_tick = 3;
    s.health = 16.0;
    s.hurt_time = 10;
    let start = BlockPos::new(0, 64, 0);
    let mut follower = PathFollower::new(
        start,
        vec![PathStep::MoveTo {
            target: start.offset(1, 0, 0),
        }],
        &PathFollower::walking_profile(GaitPolicy::Walk),
    )
    .unwrap();
    let tick = TickContext::new(&s, &fog);
    let response = r
        .tick(&tick, 3, Some((OperationKind::FixedPath, &mut follower)))
        .unwrap();
    let report = response.report.unwrap();
    assert_eq!(report.bot_id, 7);
    assert_eq!(report.position, start);
    assert_eq!(report.operation, Some(OperationKind::FixedPath));
    assert_eq!(report.reason, InterruptReason::DamageTaken);
    assert_eq!(report.outcome, RecoveryOutcome::Stopped);
    assert!(response.controls.has_movement && !response.controls.jump);
    assert_eq!(
        response.controls.use_mode,
        HeldActionMode::HeldActionNone as i32
    );
    let mut out = BotActionBuilder::new(7);
    assert_eq!(
        follower.tick(
            &OperationContext {
                tick,
                visibility: &VisibilityFrame::default()
            },
            &mut out
        ),
        OperationStatus::Interrupted(InterruptReason::DamageTaken)
    );
    assert!(out.is_empty());
    r.events(&batch);
    s.server_tick += 1;
    s.hurt_time -= 1;
    assert!(r.tick(&TickContext::new(&s, &fog), 4, None).is_none());
    s.server_tick += 1;
    s.health -= 1.0;
    assert_eq!(
        r.tick(&TickContext::new(&s, &fog), 5, None)
            .unwrap()
            .interrupt,
        Some(InterruptReason::DamageTaken)
    );
}

#[test]
fn ordinary_swimming_is_not_an_emergency_and_air_recovery_has_hysteresis() {
    let mut r = ReflexController::default();
    let mut s = bot();
    let fog = FogOfWar::new();
    s.in_water = true;
    assert!(r.tick(&TickContext::new(&s, &fog), 1, None).is_none());
    s.server_tick = 2;
    s.air = LOW_AIR;
    s.health -= 2.0;
    let frame = r.tick(&TickContext::new(&s, &fog), 2, None).unwrap();
    assert_eq!(frame.interrupt, Some(InterruptReason::LowAir));
    assert!(frame.controls.jump && frame.report.is_none());
    assert_eq!(frame.controls.forward, 0.0);
    assert!(r.tick(&TickContext::new(&s, &fog), 2, None).is_none());
    s.server_tick = 3;
    s.air += 1;
    let frame = r.tick(&TickContext::new(&s, &fog), 3, None).unwrap();
    assert!(frame.controls.jump && frame.interrupt.is_none() && frame.report.is_none());
    s.server_tick = 4;
    s.air = 130;
    let frame = r.tick(&TickContext::new(&s, &fog), 4, None).unwrap();
    let report = frame.report.unwrap();
    assert_eq!(report.outcome, RecoveryOutcome::Recovered);
    assert_eq!((report.started_tick, report.finished_tick), (2, 4));
    assert!(!frame.controls.jump && !r.blocks_navigation());
}

#[test]
fn timeout_stops_once_and_does_not_immediately_restart() {
    for lava in [false, true] {
        let mut r = ReflexController::default();
        let mut s = bot();
        let fog = FogOfWar::new();
        s.in_water = !lava;
        s.air = 10;
        s.in_lava = lava;
        let first = r.tick(&TickContext::new(&s, &fog), 1, None).unwrap();
        assert!(first.controls.jump);
        assert_eq!(first.controls.forward, 0.0);
        s.server_tick = 1000;
        assert!(
            r.tick(&TickContext::new(&s, &fog), 1, None)
                .unwrap()
                .report
                .is_none()
        );
        s.server_tick += 1;
        let last = r
            .tick(&TickContext::new(&s, &fog), 1 + RECOVERY_TICKS, None)
            .unwrap();
        assert_eq!(last.report.unwrap().outcome, RecoveryOutcome::TimedOut);
        assert!(!last.controls.jump);
        s.server_tick += 1;
        assert!(
            r.tick(&TickContext::new(&s, &fog), 2 + RECOVERY_TICKS, None)
                .is_none()
        );
        assert!(r.blocks_navigation());
        s.in_water = false;
        s.in_lava = false;
        s.server_tick += 1;
        assert!(
            r.tick(&TickContext::new(&s, &fog), 3 + RECOVERY_TICKS, None)
                .is_none()
        );
        assert!(!r.blocks_navigation());
    }
}

#[test]
fn lava_uses_known_bank_and_death_overrides_all_recovery_controls() {
    let mut r = ReflexController::default();
    let mut s = bot();
    let mut fog = FogOfWar::new();
    s.in_water = true;
    s.air = 40;
    r.tick(&TickContext::new(&s, &fog), 1, None);
    s.in_lava = true;
    s.server_tick = 2;
    fog.set(1, 63, 0, NavCell::Hazard);
    fog.record_bot_contact(-1, 64, 0, true, false, false);
    let frame = r.tick(&TickContext::new(&s, &fog), 2, None).unwrap();
    assert_eq!(
        frame.report.unwrap().outcome,
        RecoveryOutcome::Preempted(InterruptReason::InLava)
    );
    assert_eq!(r.active(), Some(InterruptReason::InLava));
    assert!(frame.controls.jump && frame.controls.forward > 0.0);
    assert_eq!(frame.controls.yaw, 90.0);
    s.is_alive = false;
    s.server_tick = 3;
    r.events(&events(
        3,
        &[
            BotEventType::BotEventDeath,
            BotEventType::BotEventDamageTaken,
        ],
    ));
    let frame = r.tick(&TickContext::new(&s, &fog), 3, None).unwrap();
    assert_eq!(
        frame.report.unwrap().outcome,
        RecoveryOutcome::Preempted(InterruptReason::Death)
    );
    assert!(!frame.controls.jump && frame.controls.forward == 0.0);
    assert!(r.active().is_none());
    s.server_tick += 1;
    assert!(r.tick(&TickContext::new(&s, &fog), 4, None).is_none());
}

#[test]
fn simultaneous_death_beats_damage_and_lava_then_respawn_and_dimension_reset() {
    let mut r = ReflexController::default();
    let mut s = bot();
    let fog = FogOfWar::new();
    s.in_lava = true;
    s.is_alive = false;
    r.events(&events(
        1,
        &[
            BotEventType::BotEventDeath,
            BotEventType::BotEventDamageTaken,
        ],
    ));
    assert_eq!(
        r.tick(&TickContext::new(&s, &fog), 1, None)
            .unwrap()
            .interrupt,
        Some(InterruptReason::Death)
    );
    s.in_lava = false;
    s.is_alive = true;
    s.server_tick = 2;
    assert_eq!(
        r.tick(&TickContext::new(&s, &fog), 2, None)
            .unwrap()
            .interrupt,
        Some(InterruptReason::Respawned)
    );
    s.dimension = "other".into();
    s.server_tick = 3;
    assert_eq!(
        r.tick(&TickContext::new(&s, &fog), 3, None)
            .unwrap()
            .interrupt,
        Some(InterruptReason::DimensionChanged)
    );
}
