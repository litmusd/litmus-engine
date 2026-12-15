use litmus_engine::action::TickContext;
use litmus_engine::control::BotActionBuilder;
use litmus_engine::ipc::proto::v1::BotTickState;
use litmus_engine::operation::*;
use litmus_engine::vision::{FogOfWar, VisibilityFrame};

fn context<'a>(
    state: &'a BotTickState,
    fog: &'a FogOfWar,
    visibility: &'a VisibilityFrame,
) -> OperationContext<'a> {
    OperationContext {
        tick: TickContext::new(state, fog),
        visibility,
    }
}

#[test]
fn rejects_invalid_targets_and_durations_before_execution() {
    let state = BotTickState::default();
    let fog = FogOfWar::new();
    let frame = VisibilityFrame::default();
    let ctx = context(&state, &fog, &frame);
    for req in [
        LookAtRequest::angles(f32::NAN, 0.0),
        LookAtRequest::angles(1.0, 91.0),
        LookAtRequest::point(ctx.tick.eye_pos()),
        LookAtRequest::point([f64::INFINITY, 0.0, 0.0]),
    ] {
        assert!(matches!(
            Stationary::look(req, &ctx),
            Err(OperationRejection::InvalidTarget)
        ));
    }
    for ticks in [0, 1201] {
        assert!(Stationary::wait(WaitRequest { ticks }, &ctx).is_err());
    }
    assert!(
        Stationary::scan(
            ScanRequest {
                dwell_ticks: 0,
                ..ScanRequest::new(ScanPattern::Ground)
            },
            &ctx
        )
        .is_err()
    );
}

#[test]
fn look_confirms_observed_angles_and_times_out_without_feedback() {
    let state = BotTickState {
        yaw: 179.0,
        ..Default::default()
    };
    let fog = FogOfWar::new();
    let frame = VisibilityFrame::default();
    let ctx = context(&state, &fog, &frame);
    let mut look = Stationary::look(LookAtRequest::angles(-179.0, 0.0), &ctx).unwrap();
    let mut out = BotActionBuilder::new(1);
    assert_eq!(look.tick_at(1, &ctx, &mut out), OperationStatus::Completed);
    let mut out = BotActionBuilder::new(1);
    assert_eq!(look.cancel(&mut out), OperationStatus::Completed);
    assert!(out.is_empty());
    let mut look = Stationary::look(LookAtRequest::point([5.0, 1.0, 0.0]), &ctx).unwrap();
    assert_eq!(look.tick_at(1, &ctx, &mut out), OperationStatus::Running);
    let control = out.build();
    assert!(control.has_look && control.has_movement && control.forward == 0.0);
    assert_eq!(control.yaw, -90.0);
    let mut out = BotActionBuilder::new(1);
    assert_eq!(
        look.tick_at(15, &ctx, &mut out),
        OperationStatus::Failed(OperationFailure::Timeout)
    );
    assert!(!out.build().has_look);
}

#[test]
fn sweep_requires_consecutive_samples_and_never_replays_missing_ticks() {
    let mut state = BotTickState {
        pitch: 12.0,
        ..Default::default()
    };
    let fog = FogOfWar::new();
    let frame = VisibilityFrame::default();
    let mut scan = Stationary::scan(
        ScanRequest::new(ScanPattern::Horizon),
        &context(&state, &fog, &frame),
    )
    .unwrap();
    for (now, pitch, expected) in [(5, 12.0, 1), (7, 30.0, 0), (10, 12.0, 1), (10, 12.0, 1)] {
        state.pitch = pitch;
        scan.tick_at(
            now,
            &context(&state, &fog, &frame),
            &mut BotActionBuilder::new(1),
        );
        assert!(
            matches!(scan.progress(),StationaryProgress::Scan{completed:0,dwell,..} if dwell==expected)
        );
    }
    assert_eq!(
        scan.tick_at(
            100,
            &context(&state, &fog, &frame),
            &mut BotActionBuilder::new(1)
        ),
        OperationStatus::Failed(OperationFailure::Timeout)
    );
}
