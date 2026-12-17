use open_skydive::frame::{EncodeSpec, FrameService, RawFrame};

fn raw(rgba: Vec<u8>) -> RawFrame {
    RawFrame {
        width: 8,
        height: 8,
        rgba,
        display_id: "primary".into(),
        dpi_scale: 1.0,
        origin_x: 0.0,
        origin_y: 0.0,
    }
}

/// A click bound to a session's first frame must not be refused as "screen changed"
/// when the re-sample right before execution is identical.
///
/// The first frame of a session has nothing to compare against, so its own
/// `changed_ratio` is 1.0. An identical re-sample is not published, so reading that
/// field back reports a change that never happened.
#[test]
fn an_unchanged_resample_of_the_first_frame_reports_no_change() {
    let mut frames = FrameService::default();
    let first = frames
        .ingest(raw(vec![7; 8 * 8 * 4]), EncodeSpec::default(), 0, false)
        .unwrap()
        .expect("the first frame is published");
    assert_eq!(first.changed_ratio, 1.0, "a first frame has no predecessor");

    assert!(
        frames
            .ingest(raw(vec![7; 8 * 8 * 4]), EncodeSpec::default(), 10, false)
            .unwrap()
            .is_none(),
        "an identical re-sample is not published"
    );
    assert_eq!(
        frames.latest().unwrap().changed_ratio,
        1.0,
        "the published frame keeps its own stale ratio"
    );

    assert_eq!(
        frames.change_since(&first.id, first.seq),
        Some(0.0),
        "the action's own frame versus the newest observation is unchanged"
    );
}

#[test]
fn a_changed_resample_reports_the_real_ratio_and_an_evicted_frame_reports_none() {
    let mut frames = FrameService::default();
    let first = frames
        .ingest(raw(vec![7; 8 * 8 * 4]), EncodeSpec::default(), 0, false)
        .unwrap()
        .expect("the first frame is published");

    let mut changed = vec![7; 8 * 8 * 4];
    changed[0] = 250;
    frames
        .ingest(raw(changed), EncodeSpec::default(), 20, true)
        .unwrap();
    let ratio = frames
        .change_since(&first.id, first.seq)
        .expect("the bound frame is still buffered");
    assert!(ratio > 0.0 && ratio < 1.0, "one pixel changed: {ratio}");

    assert_eq!(frames.change_since("no-such-frame", 999), None);
}
