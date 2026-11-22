use jingchen_backend::audio::{frames_for_duration, AudioBlock, CaptureCoordinator, CaptureError, TimingQuality};

fn block<'a>(
    start: u64,
    data: &'a [f32],
    callback: f64,
    adc: Option<(f64, f64)>,
) -> AudioBlock<'a> {
    AudioBlock {
        sample_start: start,
        data,
        callback_monotonic_seconds: callback,
        capture_delay_seconds: adc.map(|(capture, callback)| callback - capture),
        capture_clock_verified: true,
        input_overflow: false,
    }
}

#[test]
fn overlapping_sessions_get_exact_warmup_and_frames_from_shared_stream() {
    let mut stream = CaptureCoordinator::new(16, 1).unwrap();
    let early = stream.request(0.5, 10.0).unwrap();
    let late = stream.request(0.5, 10.25).unwrap();
    let samples: Vec<f32> = (0..16).map(|n| n as f32).collect();
    let retained = stream
        .push_block(block(0, &samples, 11.0, Some((20.0, 21.0))))
        .unwrap();
    assert_eq!(retained.len(), 2);
    assert_eq!(
        (
            retained[0].capture_id,
            retained[0].sample_start,
            retained[0].sample_end
        ),
        (early, 0, 8)
    );
    assert_eq!(retained[0].data, &samples[1..9]);
    assert_eq!(
        (
            retained[1].capture_id,
            retained[1].sample_start,
            retained[1].sample_end
        ),
        (late, 0, 8)
    );
    assert_eq!(retained[1].data, &samples[5..13]);
    assert!(stream.snapshot(early).unwrap().complete);
    assert!(stream.snapshot(late).unwrap().complete);
    assert_eq!(
        stream.snapshot(late).unwrap().bounds.unwrap().attach_sample,
        4
    );
}

#[test]
fn adc_boundary_rounds_up_and_interleaved_channels_remain_paired() {
    let mut stream = CaptureCoordinator::new(8, 2).unwrap();
    // Request between the first and second sample; attach to the next sample.
    let capture = stream.request(0.25, 10.0625).unwrap();
    let samples: Vec<f32> = (0..16).map(|n| n as f32).collect();
    let retained = stream
        .push_block(block(0, &samples, 11.0, Some((20.0, 21.0))))
        .unwrap();
    let bounds = stream.snapshot(capture).unwrap().bounds.unwrap();
    assert_eq!(
        (
            bounds.attach_sample,
            bounds.warmup_frames,
            bounds.retained_start
        ),
        (1, 1, 2)
    );
    assert_eq!(retained[0].data, &samples[4..8]);
    assert_eq!(bounds.timing_quality, TimingQuality::EstimatedCaptureClock);
    assert_eq!((retained[0].sample_start, retained[0].sample_end), (0, 2));
}

#[test]
fn no_adc_clock_uses_a_later_safe_block_boundary() {
    let mut stream = CaptureCoordinator::new(100, 1).unwrap();
    let capture = stream.request(0.05, 1.0).unwrap();
    let first = [0.0; 4];
    assert!(stream
        .push_block(block(0, &first, 1.0, None))
        .unwrap()
        .is_empty());
    assert!(stream.snapshot(capture).unwrap().bounds.is_none());
    assert!(stream
        .push_block(block(4, &first, 1.1, Some((f64::NAN, 1.0))))
        .unwrap()
        .is_empty());
    let bounds = stream.snapshot(capture).unwrap().bounds.unwrap();
    assert_eq!(bounds.timing_quality, TimingQuality::CallbackBoundary);
    assert_eq!(
        (
            bounds.attach_sample,
            bounds.retained_start,
            bounds.retained_end
        ),
        (8, 13, 18)
    );
    let third: Vec<f32> = (8..20).map(|n| n as f32).collect();
    let retained = stream.push_block(block(8, &third, 1.2, None)).unwrap();
    assert_eq!(retained[0].data, &third[5..10]);
    assert!(stream.snapshot(capture).unwrap().complete);
}

#[test]
fn freeze_preserves_exact_partial_prefix_and_other_session_continues() {
    let mut stream = CaptureCoordinator::new(20, 1).unwrap();
    let first = stream.request(0.5, 10.0).unwrap();
    let second = stream.request(0.5, 10.0).unwrap();
    let data = [1.0; 5];
    let chunks = stream
        .push_block(block(0, &data, 10.25, Some((20.0, 20.25))))
        .unwrap();
    assert_eq!(chunks[0].sample_end, 4);
    let frozen = stream.freeze(first).unwrap();
    assert_eq!(frozen.retained_frames, 4);
    assert!(!frozen.complete);
    let more = [2.0; 10];
    let chunks = stream
        .push_block(block(5, &more, 10.75, Some((20.25, 20.75))))
        .unwrap();
    assert_eq!(chunks.len(), 1);
    assert_eq!(
        (
            chunks[0].capture_id,
            chunks[0].sample_start,
            chunks[0].sample_end
        ),
        (second, 4, 10)
    );
    assert_eq!(stream.snapshot(first).unwrap().retained_frames, 4);
    assert!(stream.snapshot(second).unwrap().complete);
}

#[test]
fn gaps_latch_fault_and_never_advance_or_mark_capture_complete() {
    let mut stream = CaptureCoordinator::new(20, 1).unwrap();
    let id = stream.request(1.0, 10.0).unwrap();
    let data = [0.0; 5];
    stream
        .push_block(block(0, &data, 10.25, Some((20.0, 20.25))))
        .unwrap();
    assert_eq!(
        stream.push_block(block(6, &data, 10.5, None)),
        Err(CaptureError::Gap {
            expected: 5,
            actual: 6
        })
    );
    assert_eq!(stream.next_sample(), 5);
    assert_eq!(
        stream.fault(),
        Some(&CaptureError::Gap {
            expected: 5,
            actual: 6
        })
    );
    assert_eq!(stream.request(1.0, 11.0), Err(CaptureError::StreamFaulted));
    assert_eq!(
        stream.push_block(block(5, &data, 10.5, None)),
        Err(CaptureError::StreamFaulted)
    );
    let frozen = stream.freeze(id).unwrap();
    assert_eq!(frozen.retained_frames, 4);
    assert!(!frozen.complete);
}

#[test]
fn device_reported_overflow_is_a_fault_even_if_sample_numbers_look_contiguous() {
    let mut stream = CaptureCoordinator::new(20, 1).unwrap();
    let id = stream.request(1.0, 10.0).unwrap();
    let data = [0.0; 5];
    stream
        .push_block(block(0, &data, 10.25, Some((20.0, 20.25))))
        .unwrap();
    let mut overflow = block(5, &data, 10.5, None);
    overflow.input_overflow = true;
    assert_eq!(
        stream.push_block(overflow),
        Err(CaptureError::InputOverflow)
    );
    assert_eq!(stream.freeze(id).unwrap().retained_frames, 4);
    assert_eq!(stream.next_sample(), 5);
}

#[test]
fn validation_rejects_bad_configuration_and_malformed_audio() {
    assert_eq!(
        CaptureCoordinator::new(0, 1).unwrap_err(),
        CaptureError::InvalidSampleRate
    );
    assert_eq!(
        CaptureCoordinator::new(10, 0).unwrap_err(),
        CaptureError::InvalidChannelCount
    );
    assert_eq!(frames_for_duration(10, 0.10001).unwrap(), 2);
    assert_eq!(
        frames_for_duration(10, f64::NAN),
        Err(CaptureError::InvalidDuration)
    );
    assert_eq!(
        frames_for_duration(10, f64::MAX),
        Err(CaptureError::SampleIndexOverflow)
    );
    let mut stream = CaptureCoordinator::new(10, 2).unwrap();
    assert_eq!(
        stream.request(-1.0, 1.0),
        Err(CaptureError::InvalidDuration)
    );
    assert_eq!(
        stream.request(1.0, f64::NAN),
        Err(CaptureError::InvalidTimestamp)
    );
    assert_eq!(
        stream.push_block(block(0, &[1.0], 1.0, None)),
        Err(CaptureError::InvalidBlock)
    );
    assert_eq!(stream.fault(), Some(&CaptureError::InvalidBlock));
}

#[test]
fn closing_registration_preserves_existing_owner_until_released() {
    let mut stream = CaptureCoordinator::new(10, 1).unwrap();
    let id = stream.request(0.1, 0.0).unwrap();
    stream.close_requests();
    assert_eq!(stream.request(0.1, 0.0), Err(CaptureError::NotAccepting));
    let data = [0.0; 2];
    assert_eq!(
        stream
            .push_block(block(0, &data, 0.2, Some((0.0, 0.2))))
            .unwrap()[0]
            .sample_end,
        1
    );
    assert_eq!(stream.release(id).unwrap().retained_frames, 1);
    assert_eq!(stream.owner_count(), 0);
}

#[test]
fn delayed_trigger_is_rejected_without_stopping_the_existing_session() {
    let mut stream = CaptureCoordinator::new(20, 1).unwrap();
    let original = stream.request(0.4, 10.0).unwrap();
    stream.push_block(block(0, &[1.0; 5], 10.25, Some((20.0, 20.25)))).unwrap();
    assert!(matches!(stream.request(0.2, 10.10), Err(CaptureError::TriggerTooLate { .. })));
    assert!(stream.fault().is_none());
    // The boundary is half-open: a trigger exactly at the processed end is safe.
    let on_boundary = stream.request(0.2, 10.25).unwrap();
    let next = [2.0; 5];
    let chunks = stream.push_block(block(5, &next, 10.5, Some((20.25, 20.5)))).unwrap();
    assert_eq!(chunks.len(), 2);
    assert!(stream.snapshot(original).unwrap().complete);
    assert!(stream.snapshot(on_boundary).unwrap().complete);
}

#[test]
fn unavailable_or_noncausal_time_never_claims_precise_alignment() {
    let mut late = CaptureCoordinator::new(10, 1).unwrap();
    let id = late.request(0.1, 1.0).unwrap();
    late.push_block(block(0, &[0.0; 5], 2.0, Some((20.5, 21.0)))).unwrap();
    let bounds = late.snapshot(id).unwrap().bounds.unwrap();
    assert_eq!(bounds.timing_quality, TimingQuality::EstimatedLateStart);
    assert!(bounds.attach_monotonic_seconds > bounds.requested_monotonic_seconds);

    let mut unknown = CaptureCoordinator::new(10, 1).unwrap();
    let id = unknown.request(0.1, 1.0).unwrap();
    // An alleged capture end far in the future is not a usable ADC span.
    unknown.push_block(block(0, &[0.0; 5], 1.1, Some((20.0, 20.01)))).unwrap();
    assert_eq!(unknown.snapshot(id).unwrap().bounds.unwrap().timing_quality, TimingQuality::CallbackBoundary);
    assert!(matches!(unknown.request(0.1, 1.05), Err(CaptureError::TriggerTooLate { .. })));
    assert_eq!(unknown.push_block(block(5, &[0.0; 5], 1.0, None)), Err(CaptureError::InvalidTimestamp));
}

#[test]
fn unverified_cpal_clock_is_preserved_as_an_estimate_not_an_approved_clock() {
    let mut stream = CaptureCoordinator::new(20,1).unwrap();
    let id = stream.request(0.1,10.0).unwrap();
    let samples = [0.0; 5];
    let mut input = block(0,&samples,10.25,Some((20.0,20.25)));
    input.capture_clock_verified = false;
    stream.push_block(input).unwrap();
    assert_eq!(stream.snapshot(id).unwrap().bounds.unwrap().timing_quality,TimingQuality::UnverifiedCaptureClock);
}
