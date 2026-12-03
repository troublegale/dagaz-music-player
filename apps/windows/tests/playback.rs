use dagaz_protocol::{PlaybackState, Repeat};
use dagaz_windows::playback::{PlaybackController, Reconcile};
use uuid::Uuid;

#[test]
fn reconnect_reconciles_before_reporting_and_duplicate_start_is_safe() {
    let device = Uuid::new_v4();
    let other = Uuid::new_v4();
    let track = Uuid::new_v4();
    let mut controller = PlaybackController::new(device);
    let mut state = PlaybackState {
        epoch: 5,
        owner_device_id: Some(device),
        track_id: Some(track),
        queue: vec![track, track],
        play_order: vec![1, 0],
        queue_index: Some(1),
        position_ms: 900,
        paused: false,
        repeat: Repeat::All,
        shuffle_seed: Some(2),
        last_report_sequence: 4,
    };
    assert!(controller.report(900, false).is_none());
    assert_eq!(controller.reconcile(state.clone()), Reconcile::Apply);
    assert_eq!(controller.report(901, false).unwrap().queue_index, 1);
    controller.disconnect();
    assert!(controller.report(902, false).is_none());
    assert_eq!(controller.reconcile(state.clone()), Reconcile::Keep);
    assert!(controller.report(902, false).unwrap().sequence > 5);
    controller.disconnect();
    controller.mark_offline_change();
    state.last_report_sequence = 6;
    assert_eq!(controller.reconcile(state.clone()), Reconcile::PublishLocal);
    assert!(controller.report(903, false).is_none());

    controller.disconnect();
    state.epoch += 1;
    state.owner_device_id = Some(other);
    assert_eq!(controller.reconcile(state.clone()), Reconcile::Stop);
    assert!(controller.report(904, false).is_none());
    let operation = Uuid::new_v4();
    assert!(!controller.accept_start(operation, &state));
    state.epoch += 1;
    state.owner_device_id = Some(device);
    state.paused = true;
    assert_eq!(controller.reconcile(state.clone()), Reconcile::Apply);
    state.paused = false;
    assert!(controller.accept_start(operation, &state));
    assert!(!controller.accept_start(operation, &state));
}
