use open_skydive::platform::ActionOperation;
use open_skydive::repeat::{RepeatConfig, RepeatGuard, RepeatSample};

#[test]
fn repeat_guard_is_disabled_when_no_threshold_is_requested_but_parameters_enable_it() {
    let mut disabled = RepeatGuard::new(RepeatConfig::disabled());
    let sample = RepeatSample::from_operation(&ActionOperation::Key {
        keys: vec!["Enter".into()],
    });
    for n in 0..20 {
        assert!(disabled.record(sample.clone(), n).is_ok());
    }
    let config = RepeatConfig::with_window(Some(3), None).unwrap();
    let mut enabled = RepeatGuard::new(config);
    assert!(enabled.record(sample.clone(), 1).is_ok());
    assert!(enabled.record(sample.clone(), 2).is_ok());
    assert!(enabled.record(sample, 3).is_err());
}
