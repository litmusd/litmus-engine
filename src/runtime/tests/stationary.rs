use super::*;
use crate::operation::{
    InterruptReason, LookAtRequest, ScanPattern, ScanRequest, StationaryProgress, WaitRequest,
};
use crate::reflex::OperationKind;

#[test]
fn wait_uses_elapsed_simulation_time_and_completes_once() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    let id = actor
        .start_operation(epoch, OperationRequest::Wait(WaitRequest { ticks: 40 }))
        .unwrap();
    assert_eq!(
        actor.start_operation(epoch, request()),
        Err(StartError::Busy)
    );
    assert_stop(&actor.tick(view(11, 0, &floor())));
    assert_eq!(
        actor.tick(Observation {
            advancement: Advancement::Frozen,
            ..view(900, 0, &floor())
        }),
        RuntimeOutput::default()
    );
    actor.tick(Observation {
        advancement: Advancement::Step,
        ..view(950, 0, &floor())
    });
    actor.tick(view(987, 0, &floor()));
    assert!(matches!(
        actor.operation_progress(),
        Some(OperationProgress::Stationary(StationaryProgress::Wait {
            remaining: 1,
            ..
        }))
    ));
    let out = actor.tick(view(988, 0, &floor()));
    assert_stop(&out);
    let result = out.result.unwrap();
    assert_eq!(
        (result.execution_id, result.status),
        (id, OperationStatus::Completed)
    );
    assert_eq!(actor.tick(view(989, 0, &floor())), RuntimeOutput::default());
}

#[test]
fn reflex_preempts_each_stationary_operation_without_restoring_camera() {
    for (req, kind) in [
        (
            OperationRequest::Wait(WaitRequest { ticks: 40 }),
            OperationKind::Wait,
        ),
        (
            OperationRequest::LookAt(LookAtRequest::angles(90.0, 0.0)),
            OperationKind::LookAt,
        ),
        (
            OperationRequest::Scan(ScanRequest::new(ScanPattern::Horizon)),
            OperationKind::Scan,
        ),
    ] {
        let mut actor = ready();
        actor.start_operation(actor.control_epoch(), req).unwrap();
        actor.tick(view(11, 0, &floor()));
        let hits = floor();
        let mut damage = view(12, 0, &hits);
        damage.state.hurt_time = 4;
        let out = actor.tick(damage);
        assert_stop(&out);
        assert!(!out.control.unwrap().has_look && out.scan_summary.is_none());
        assert_eq!(
            out.result.unwrap().status,
            OperationStatus::Interrupted(InterruptReason::DamageTaken)
        );
        assert_eq!(out.reflex_report.unwrap().operation, Some(kind));
        assert_eq!(actor.tick(view(13, 0, &hits)), RuntimeOutput::default());
    }
}

#[test]
fn scans_confirm_every_view_and_optional_restoration() {
    for (pattern, restore, count) in [
        (ScanPattern::Ground, false, 5),
        (ScanPattern::Horizon, true, 5),
        (ScanPattern::Surroundings, true, 10),
    ] {
        let mut actor = ready();
        let hits = floor();
        let mut state = view(11, 0, &hits);
        state.state.yaw = 35.0;
        state.state.pitch = -10.0;
        actor.tick(state);
        let req = ScanRequest {
            restore_orientation: restore,
            ..ScanRequest::new(pattern)
        };
        actor
            .start_operation(actor.control_epoch(), OperationRequest::Scan(req))
            .unwrap();
        let mut angles = (35.0, -10.0);
        let mut visited = Vec::new();
        for tick in 12..60 {
            let mut input = view(tick, 0, &hits);
            (input.state.yaw, input.state.pitch) = angles;
            let out = actor.tick(input);
            let frame = out.control.unwrap();
            assert!(frame.has_look && frame.forward == 0.0);
            angles = (frame.yaw, frame.pitch);
            if visited.last() != Some(&angles) {
                visited.push(angles);
            }
            if let Some(result) = out.result {
                assert_eq!(result.status, OperationStatus::Completed);
                assert_eq!(out.scan_summary.unwrap().viewpoints_completed, count);
                break;
            }
        }
        assert!(actor.is_idle());
        assert_eq!(visited.len(), usize::from(count) + usize::from(restore));
        assert_eq!(angles == (35.0, -10.0), restore);
        assert_eq!(
            visited[0].1,
            if pattern == ScanPattern::Horizon {
                12.0
            } else {
                55.0
            }
        );
    }
}

#[test]
fn frozen_scan_does_not_dwell_and_abort_emits_no_look() {
    let mut actor = ready();
    let epoch = actor.control_epoch();
    actor
        .start_operation(
            epoch,
            OperationRequest::Scan(ScanRequest::new(ScanPattern::Ground)),
        )
        .unwrap();
    let hits = floor();
    for tick in 11..20 {
        let mut input = view(tick, 0, &hits);
        input.advancement = Advancement::Frozen;
        input.state.pitch = 55.0;
        assert_eq!(actor.tick(input), RuntimeOutput::default());
    }
    assert!(matches!(
        actor.operation_progress(),
        Some(OperationProgress::Stationary(StationaryProgress::Scan {
            completed: 0,
            dwell: 0,
            ..
        }))
    ));
    let out = actor.abort_control_epoch(epoch).unwrap();
    assert!(!out.control.unwrap().has_look && out.scan_summary.is_none());
    assert_eq!(out.result.unwrap().status, OperationStatus::Cancelled);
}
