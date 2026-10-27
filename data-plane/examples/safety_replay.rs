//! Deterministic model replay: never constructs a driver or connects to hardware.
use apex_kinetic_data_plane::safety::{MotorDecision, SafetyController, StopReason};

fn emit(step: &str, decision: MotorDecision) {
    let reason = decision
        .stop_reason
        .map_or("none".to_string(), |reason| format!("{reason:?}"));
    println!("{{\"schema\":\"apex.safety.replay.v1\",\"synthetic\":true,\"step\":\"{step}\",\"left\":{},\"right\":{},\"reason\":\"{reason}\"}}", decision.left, decision.right);
}

fn main() {
    let mut controller = SafetyController::new(500, 11_000, 300);
    controller.advance_generation(1);
    controller.command(1, 80, 80, 100).unwrap();
    let moving = controller.decide(150, true, Some(12_000), Some(500));
    assert_eq!(moving.left, 80);
    emit("authorized-motion", moving);

    controller.command(1, 0, 0, 200).unwrap();
    assert_eq!(
        controller.command(1, 80, 80, 100),
        Err(StopReason::StaleCommand)
    );
    let stopped = controller.decide(250, true, Some(12_000), Some(500));
    assert_eq!((stopped.left, stopped.right), (0, 0));
    emit("delayed-motion-rejected-stop-preserved", stopped);

    controller.command(1, 80, 80, 300).unwrap();
    let obstacle = controller.decide(350, true, Some(12_000), Some(100));
    assert_eq!(obstacle.stop_reason, Some(StopReason::Obstacle));
    emit("obstacle-interlock", obstacle);

    let expired = controller.decide(801, true, Some(12_000), Some(500));
    assert_eq!(expired.stop_reason, Some(StopReason::StaleCommand));
    emit("watchdog-expired", expired);

    controller.advance_generation(2);
    assert_eq!(
        controller.command(1, 80, 80, 900),
        Err(StopReason::StaleGeneration)
    );
    let revoked = controller.decide(900, true, Some(12_000), Some(500));
    assert_eq!(revoked.stop_reason, Some(StopReason::NoCommand));
    emit("old-authority-rejected", revoked);
}
