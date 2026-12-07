use super::*;

const BASE: f32 = 2073.0;
const TARGET: f32 = 12_438.0;
const DISPLAY: &str = "sim";

fn scenario(restart_only: bool, capacity_kbps: Vec<(u32, f64)>, seconds: u32) -> sim::Scenario {
    sim::Scenario {
        name: "capacity_recovery",
        seconds,
        limit: 60,
        quality: Quality::Custom(6.0),
        abr: true,
        content: sim::Content::Video,
        encoder: if restart_only {
            sim::EncoderModel::FixedRate
        } else {
            sim::EncoderModel::Cbr
        },
        link: sim::Link {
            capacity_kbps,
            wobble: 0.0,
            base_rtt_ms: 10.0,
            jitter_median_ms: 0.0,
            jitter_sigma: 0.0,
            loss_per_s: 0.0,
            stall_mean_interval_s: 0.0,
            stall_ms: (0.0, 0.0),
        },
        seed: 1,
        reports: true,
        send_buffer_kbit: None,
        source_fps: None,
        relay_cap_kbps: None,
        base_kbps: Some(BASE as f64),
        loop_wait: None,
        restart_only,
        encoder_sized_for: None,
        encoder_buffer_ms: None,
    }
}

fn recreate(qos: &mut VideoQoS) {
    qos.remove_display(DISPLAY);
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, false);
    qos.set_restartable(DISPLAY, true);
    qos.set_encoder_hardware(DISPLAY, true, 60);
    let ratio = qos.ratio_for_creation();
    qos.store_bitrate_at(ratio, (BASE * ratio) as u32);
}

fn cut_prefix(restart_only: bool) -> VideoQoS {
    let mut qos = super::smoke::session(60, Quality::Custom(6.0));
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, !restart_only);
    if restart_only {
        qos.set_restartable(DISPLAY, true);
        qos.set_encoder_hardware(DISPLAY, true, 60);
    }
    qos.ratio = 6.0;
    qos.store_bitrate(TARGET as u32);
    qos.advance_ms(30_000);
    for _ in 0..12 {
        qos.user_network_delay(1, 10);
    }
    qos.update_display_rates_with_ack(
        DISPLAY,
        (TARGET * 125.0) as usize,
        60,
        Duration::ZERO,
        Duration::from_secs(1),
        Some(6952.0),
    );
    // Fork: replay three restricted ACK seconds while the video-loop rate callback is held up.
    let mut ack_bytes = 0_u64;
    let mut previous_ack_bytes = 0;
    for _ in 0..3 {
        previous_ack_bytes = ack_bytes;
        for _ in 0..10 {
            qos.advance_ms(100);
            qos.record_window_wait(DISPLAY, Duration::from_millis(70));
            qos.record_window_frame(DISPLAY, true);
        }
        ack_bytes += 187_500;
    }
    // Fork: the delayed callback at release +760 ms still reports the last restricted second.
    qos.advance_ms(60);
    qos.record_window_wait(DISPLAY, Duration::from_millis(700));
    for _ in 0..10 {
        qos.record_window_frame(DISPLAY, true);
        qos.advance_ms(70);
    }
    qos.update_display_rates_with_ack(
        DISPLAY,
        (TARGET * 125.0) as usize,
        60,
        Duration::ZERO,
        Duration::from_secs(1),
        Some((ack_bytes - previous_ack_bytes) as f32 * 8.0 / 1000.0),
    );
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.ratio() < 6.0 * 0.8, "the prefix must actually cut");
    if restart_only {
        assert!(qos.take_restart_request(DISPLAY));
        assert!(!qos.take_restart_request(DISPLAY));
        recreate(&mut qos);
    } else {
        let bitrate = (BASE * qos.ratio()) as u32;
        qos.store_bitrate(bitrate);
    }
    qos
}

fn passed_prefix(qos: &mut VideoQoS, raised_kbps: u64, received_ms: u64) {
    // Fork: probe totals include the cut's smoothed 528250-byte evidence and the clean delta.
    let cumulative_bytes = raised_kbps * (1000 + received_ms) / 8;
    qos.advance_ms(received_ms);
    qos.user_delivery(
        1,
        cumulative_bytes - 528_250,
        Duration::from_millis(received_ms),
        Duration::from_millis(received_ms),
        10,
    );
}

fn recovered_ms(report: &sim::WindowReport, target: f32) -> u32 {
    assert!(report.rates.first().unwrap().1 < (target * 0.9) as u32);
    assert!(report.rates.last().unwrap().2 > report.rates.first().unwrap().2);
    report
        .rates
        .windows(11)
        .find(|samples| {
            let first = samples.first().unwrap();
            let last = samples.last().unwrap();
            samples
                .iter()
                .all(|(_, nominal, _)| *nominal >= (target * 0.9) as u32)
                && (last.2 - first.2) as f64 * 8.0 / (last.0 - first.0) as f64
                    >= (target * 0.9) as f64
        })
        .map(|samples| samples.last().unwrap().0)
        .expect("nominal and one full ACK second must recover to 90% after the real cut")
}

#[test]
fn vbr_recovers_after_three_second_restriction_and_path_change() {
    let mut qos = cut_prefix(false);
    passed_prefix(&mut qos, 7128, 80);
    assert!((BASE * qos.ratio() - 7128.0 * 0.85).abs() < 2.0);
    assert!(BASE * qos.ratio() < TARGET * 0.9);
    qos.advance_ms(20);
    qos.path_changed(1);
    let report = sim::run_with_window(&scenario(false, vec![(0, 50_000.0)], 25), qos);
    // Fork: ordinary 1.25 steps still separate the corrected allowance from the target.
    assert!(760 + 80 + 20 + recovered_ms(&report, TARGET) <= 16_000);
    assert!(report.restarts_ms.is_empty());
}

#[test]
fn restart_only_keeps_its_existing_fast_recovery_without_duplicate_restart() {
    let mut qos = cut_prefix(true);
    passed_prefix(&mut qos, 20_000, 500);
    let report = sim::run_with_window(&scenario(true, vec![(0, 100_000.0)], 20), qos);
    // Fork: this allowance covers the target; the existing five-second restart gate applies.
    let target = TARGET * (1.0 + 1.0 / (1.0 + (TARGET - 2000.0) / 1000.0));
    assert!(760 + 500 + recovered_ms(&report, target) <= 8_000);
    assert_eq!(report.restarts_ms.len(), 1);
    assert!(report.restarts_ms[0] >= 4_500);
}

#[test]
fn sustained_restriction_does_not_recover_above_real_capacity() {
    let qos = cut_prefix(false);
    let report = sim::run_with_window(&scenario(false, vec![(0, 1500.0)], 25), qos);
    assert!(report.rates.last().unwrap().2 > 0);
    assert!(
        report
            .rates
            .iter()
            .filter(|(at, _, _)| *at >= 15_000)
            .all(|(_, nominal, _)| *nominal <= 1501),
        "{:?}",
        report.rates
    );
}

#[test]
fn restrictions_every_ten_seconds_do_not_repeat_fast_target_recovery() {
    let mut qos = cut_prefix(false);
    passed_prefix(&mut qos, 20_000, 500);
    let mut capacity = vec![(0, 100_000.0)];
    for at in (10_000..50_000).step_by(10_000) {
        capacity.push((at, 1500.0));
        capacity.push((at + 3000, 100_000.0));
    }
    let report = sim::run_with_window(&scenario(false, capacity, 50), qos);
    assert!(report
        .rates
        .iter()
        .any(|(at, nominal, _)| *at < 10_000 && *nominal >= (TARGET * 0.9) as u32));
    assert!(
        report
            .rates
            .iter()
            .any(|(at, nominal, _)| (10_000..20_000).contains(at)
                && *nominal < (TARGET * 0.8) as u32),
        "must cut on the next restriction"
    );
    assert!(
        report
            .rates
            .iter()
            .filter(|(at, _, _)| *at >= 20_000)
            .all(|(_, nominal, _)| *nominal < (TARGET * 0.9) as u32),
        "{:?}",
        report.rates
    );
}
