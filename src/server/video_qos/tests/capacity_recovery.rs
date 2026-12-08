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

const SOFTWARE_BASE: f32 = 6000.0;
const RESTRICT_AT: u32 = 20_000;
const RELEASE_AT: u32 = RESTRICT_AT + 3000;

fn software_session() -> VideoQoS {
    let mut qos = super::smoke::session(60, Quality::Custom(1.0));
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, true);
    // Fork: initialize the target through the viewer API before seeding its steady bitrate.
    qos.user_image_quality(1, 50 << 8);
    qos.ratio = 1.0;
    sync_software(&mut qos);
    for _ in 0..12 {
        qos.user_network_delay(1, 10);
    }
    qos
}

fn sync_software(qos: &mut VideoQoS) {
    let kbps = (SOFTWARE_BASE * qos.ratio()) as u32;
    qos.store_bitrate(kbps);
}

fn software_scenario(capacity: Vec<(u32, f64)>, seconds: u32) -> sim::Scenario {
    sim::Scenario {
        quality: Quality::Custom(1.0),
        base_kbps: Some(SOFTWARE_BASE as f64),
        ..scenario(false, capacity, seconds)
    }
}

fn force_window_cut(qos: &mut VideoQoS, delivered_kbps: f32) {
    sync_software(qos);
    let before = qos.ratio();
    let sent_bytes = (qos.bitrate() as f32 * 125.0) as usize;
    for _ in 0..10 {
        qos.advance_ms(100);
        qos.record_window_frame(DISPLAY, true);
        qos.record_window_wait(DISPLAY, Duration::from_millis(70));
    }
    qos.update_display_rates_with_ack(
        DISPLAY,
        sent_bytes,
        60,
        Duration::ZERO,
        Duration::from_secs(1),
        Some(delivered_kbps),
    );
    assert!(qos.ratio() < before, "the fixture must confirm a cut");
    sync_software(qos);
}

fn software_cut() -> VideoQoS {
    let mut qos = software_session();
    qos.advance_ms(30_000);
    force_window_cut(&mut qos, 1500.0);
    qos
}

// Fork: model sparse VP9 output independently of its nominal bitrate and ACK smoothing.
fn software_second(qos: &mut VideoQoS, share: f32, frames: usize, wait_ms: u64) {
    software_second_with_delay(qos, share, frames, wait_ms, 10);
}

fn software_second_with_delay(
    qos: &mut VideoQoS,
    share: f32,
    frames: usize,
    wait_ms: u64,
    delay_ms: u32,
) {
    sync_software(qos);
    let sent_kbps = qos.bitrate() as f32 * share;
    for _ in 0..10 {
        qos.advance_ms(100);
        qos.user_delivery(
            1,
            (sent_kbps * 12.5) as u64,
            Duration::from_millis(100),
            Duration::from_millis(100),
            delay_ms,
        );
    }
    qos.user_network_delay(1, delay_ms);
    for frame in 0..frames {
        qos.record_window_frame(DISPLAY, frame == 0 && wait_ms > 0);
    }
    qos.record_window_wait(DISPLAY, Duration::from_millis(wait_ms));
    qos.update_display_rates_with_ack(
        DISPLAY,
        (sent_kbps * 125.0) as usize,
        frames,
        Duration::from_millis(wait_ms),
        Duration::from_secs(1),
        Some(sent_kbps),
    );
    qos.update_display_data(DISPLAY, frames);
    sync_software(qos);
}

fn sustained_recovery(report: &sim::WindowReport, release_at: u32) -> u32 {
    let threshold = 5400;
    report
        .rates
        .windows(51)
        .find(|samples| {
            let first = samples.first().unwrap();
            let last = samples.last().unwrap();
            samples[0].0 >= release_at
                && samples.iter().all(|(_, nominal, _)| *nominal >= threshold)
                && (last.2 - first.2) as f64 * 8.0 / (last.0 - first.0) as f64
                    >= threshold as f64
        })
        .map(|samples| samples[0].0 - release_at)
        .unwrap_or_else(|| panic!("no five-second nominal/ACK recovery: {:?}", report.rates))
}

#[test]
fn vbr_recovers_within_ten_seconds_and_holds_for_five() {
    for (encoder, change_path) in [
        (sim::EncoderModel::Cbr, false),
        (sim::EncoderModel::Floor(320.0), false),
        (sim::EncoderModel::Floor(540.0), false),
        (sim::EncoderModel::Cbr, true),
    ] {
        let mut sc = software_scenario(
            vec![(0, 50_000.0), (RESTRICT_AT, 1500.0), (RELEASE_AT, 50_000.0)],
            40,
        );
        sc.encoder = encoder;
        sc.encoder_buffer_ms = Some((1000.0, 1000.0, 1000.0));
        let report = sim::run_with_window_events(&sc, software_session(), &mut |at, qos| {
            if change_path && at == RELEASE_AT + 400 {
                // Fork: replay the delayed restricted ACK without resetting the network FIFO.
                let nominal = qos.bitrate();
                qos.update_display_rates(DISPLAY, 0, 0, Duration::ZERO, Duration::from_secs(1));
                for _ in 0..10 {
                    qos.record_window_frame(DISPLAY, true);
                }
                qos.record_window_wait(DISPLAY, Duration::from_millis(700));
                qos.update_display_rates_with_ack(
                    DISPLAY,
                    nominal as usize * 125,
                    60,
                    Duration::ZERO,
                    Duration::from_secs(1),
                    Some(1572.0_f32.min(nominal as f32 * 0.5)),
                );
                sync_software(qos);
                assert!(qos.bitrate() <= 800, "late callback did not cut near 786 kbps");
                qos.path_changed(1);
            }
        });
        assert!(report
            .rates
            .iter()
            .filter(|(at, _, _)| (15_000..RESTRICT_AT).contains(at))
            .all(|(_, nominal, _)| *nominal >= 5400));
        assert!(report.rates.iter().any(|(at, nominal, _)| {
            (RESTRICT_AT..RELEASE_AT + 1000).contains(at) && *nominal < 3000
        }));
        assert!(sustained_recovery(&report, RELEASE_AT) <= 10_000);
        assert!(report.restarts_ms.is_empty());
    }
}

#[test]
fn latest_cut_then_path_change_preserves_the_first_target() {
    let mut qos = software_session();
    qos.advance_ms(30_000);
    force_window_cut(&mut qos, 4500.0);
    // Fork: a delayed callback reports a second cut after release, before clean recovery begins.
    qos.advance_ms(2400);
    qos.update_display_rates(DISPLAY, 0, 0, Duration::ZERO, Duration::from_secs(1));
    force_window_cut(&mut qos, 1572.0);
    assert!((qos.bitrate() as f32 - 786.0).abs() < 2.0);
    qos.advance_ms(100);
    qos.path_changed(1);
    let report = sim::run_with_window(&software_scenario(vec![(0, 50_000.0)], 18), qos);
    assert!(sustained_recovery(&report, 0) <= 10_000);
}

#[test]
fn sustained_half_restored_and_periodic_restrictions_drain_the_queue() {
    let mut periodic = vec![(0, 50_000.0)];
    for at in (RESTRICT_AT..80_000).step_by(10_000) {
        periodic.push((at, 1500.0));
        periodic.push((at + 3000, 50_000.0));
    }
    // Fork: a link that stays narrow must turn the trial back; the periodic one is released
    // within 3 s, where the one trial may well succeed.
    for (capacity, must_roll_back) in [
        (vec![(0, 50_000.0), (RESTRICT_AT, 1500.0)], true),
        (vec![(0, 50_000.0), (RESTRICT_AT, 1500.0), (RELEASE_AT, 3000.0)], true),
        (periodic, false),
    ] {
        // Fork: a trial is read from the recovery state, not guessed from a ratio jump: the end
        // of a drain also lifts the ratio by more than a probe step.
        let mut previous_ratio = 1.0;
        let mut probing = false;
        let mut trial_at: Option<u32> = None;
        let mut saw_rollback = false;
        let report = sim::run_with_window_events(
            &software_scenario(capacity.clone(), 80),
            software_session(),
            &mut |at, qos| {
                let ratio = qos.ratio();
                let now_probing = qos.capacity.fast_recovery_probing();
                if now_probing && !probing {
                    if let Some(started) = trial_at {
                        assert!(
                            at - started >= 60_000,
                            "fast recovery retried inside 60 s at {at} (first at {started})"
                        );
                    }
                    trial_at = Some(at);
                }
                if probing && !now_probing && ratio < previous_ratio * 0.98 {
                    saw_rollback = true;
                }
                probing = now_probing;
                previous_ratio = ratio;
            },
        );
        assert!(
            trial_at.is_some(),
            "the restricted link must exercise a trial"
        );
        assert!(
            saw_rollback || !must_roll_back,
            "the trial must return to a protective rate"
        );
        assert!(report.rates.last().unwrap().2 > 0);
        for &(at, capacity_kbps) in capacity.iter().skip(1) {
            if at + 8000 >= 80_000 {
                continue;
            }
            assert!(
                report.report.trace.iter().any(|(time, _, queue, _)| {
                    (at + 4000..at + 8000).contains(time) && *queue < 50
                }),
                "queue did not drain after {at} at {capacity_kbps} kbps"
            );
        }
        assert!(
            report.report.trace.last().unwrap().2 < 50,
            "{:?}",
            report.report.trace
        );
    }
}

#[test]
fn sparse_vp9_with_fifty_ms_waits_can_recover_and_idle_cannot() {
    for frames in 1..=3 {
        let mut qos = software_cut();
        for _ in 0..10 {
            qos.set_encoder_hardware(DISPLAY, false, 60);
            software_second(&mut qos, 0.75, frames, 50);
        }
        assert!(
            qos.bitrate() >= 5400,
            "frames={frames}, kbps={}",
            qos.bitrate()
        );
        // Fork: a trial that reached its ratio forgets the ceiling and leaves no pacing behind.
        assert!(!qos.capacity.fast_recovery_probing(), "frames={frames}");
        assert!(qos.pace_kbps().is_none(), "frames={frames}: {:?}", qos.pace_kbps());
    }
    let mut qos = software_cut();
    let before = qos.ratio();
    for _ in 0..12 {
        software_second(&mut qos, 0.4, 1, 0);
    }
    assert_eq!(qos.ratio(), before);
}

#[test]
fn same_target_keeps_recovery_but_lifecycle_changes_cancel_it() {
    for change in [
        "same",
        "target",
        "subscription",
        "users",
        "displays",
        "displays_same",
        "hardware",
    ] {
        let mut qos = software_cut();
        match change {
            "same" => qos.user_image_quality(1, 50 << 8),
            "target" => qos.user_image_quality(1, 45 << 8),
            "subscription" => qos.video_subscriptions_changed(qos.now(), false),
            "users" => {
                qos.users.insert(2, UserData::default());
            }
            "displays" => qos.new_display("second".to_owned()),
            "displays_same" => {
                // Fork: the same preset after a second display must not keep the recovery.
                qos.new_display("second".to_owned());
                qos.user_image_quality(1, 50 << 8);
            }
            "hardware" => qos.set_encoder_hardware(DISPLAY, true, 60),
            _ => unreachable!(),
        }
        let mut fast_step = false;
        for _ in 0..8 {
            let before = qos.ratio();
            software_second(&mut qos, 0.75, 1, 0);
            fast_step |= qos.ratio() > before * 1.35;
        }
        assert_eq!(fast_step, change == "same", "change={change}");
    }
}

#[test]
fn failed_probe_rolls_back_and_cooldown_survives_path_changes() {
    for failure in ["window", "delay", "delivery", "queue", "path"] {
        let mut qos = software_cut();
        let protected = 1500.0 * 0.85 / SOFTWARE_BASE;
        let mut probing = false;
        for _ in 0..8 {
            let before = qos.ratio();
            software_second(&mut qos, 0.75, 1, 0);
            if qos.ratio() > before * 1.35 {
                probing = true;
                break;
            }
        }
        assert!(probing, "the fixture must enter a probe");
        for _ in 0..3 {
            if qos.ratio() > protected * 1.1 {
                break;
            }
            software_second(&mut qos, 0.75, 1, 0);
        }
        assert!(
            qos.ratio() > protected * 1.1,
            "the probe must exceed its fallback"
        );
        match failure {
            "window" => {
                for _ in 0..2 {
                    software_second(&mut qos, 0.75, 1, 100);
                }
            }
            "delay" => {
                // The second's own 10 ms reply is averaged in: 400 keeps the pair over 150.
                for _ in 0..12 {
                    qos.user_network_delay(1, 400);
                }
                software_second(&mut qos, 0.75, 1, 0);
            }
            "delivery" | "queue" => {
                for _ in 0..if failure == "delivery" { 2 } else { 1 } {
                    qos.advance_ms(1000);
                    qos.user_delivery(
                        1,
                        (qos.bitrate() as f32 * 125.0) as u64,
                        Duration::from_secs(1),
                        Duration::from_secs(if failure == "delivery" { 2 } else { 1 }),
                        if failure == "queue" { 170 } else { 10 },
                    );
                }
                qos.update_display_rates_with_ack(
                    DISPLAY,
                    (qos.bitrate() as f32 * 125.0) as usize,
                    1,
                    Duration::ZERO,
                    Duration::from_secs(1),
                    Some(qos.bitrate() as f32),
                );
            }
            "path" => qos.path_changed(1),
            _ => unreachable!(),
        }
        if failure != "path" {
            assert!(qos.ratio() <= protected * 1.02, "failure={failure}");
        }
        qos.path_changed(1);
        // Fork: new cuts after forget_ceiling must not mint another fast trial in this minute.
        if qos.ratio() > 0.11 {
            qos.update_display_rates(DISPLAY, 0, 0, Duration::ZERO, Duration::from_secs(1));
            force_window_cut(&mut qos, 100.0);
        }
        for _ in 0..55 {
            let before = qos.ratio();
            software_second(&mut qos, 0.75, 1, 0);
            assert!(
                qos.ratio() <= before * 1.3,
                "failure={failure}: fast retry inside cooldown"
            );
        }
    }
}

#[test]
fn expiry_and_repeated_callbacks_do_not_create_fast_steps() {
    let mut qos = software_cut();
    software_second(&mut qos, 0.75, 1, 0);
    let before = qos.ratio();
    for _ in 0..10 {
        qos.update_display_rates_with_ack(
            DISPLAY,
            (qos.bitrate() as f32 * 125.0) as usize,
            1,
            Duration::ZERO,
            Duration::from_secs(1),
            Some(qos.bitrate() as f32),
        );
    }
    assert_eq!(qos.ratio(), before);
    qos.advance_ms(25_000);
    for _ in 0..6 {
        let before = qos.ratio();
        software_second(&mut qos, 0.75, 1, 0);
        assert!(
            qos.ratio() <= before * 1.3,
            "expired eligibility still steps rapidly"
        );
    }
}

// Fork: enter a trial and return the ratio it began from.
fn enter_trial(qos: &mut VideoQoS) -> f32 {
    for _ in 0..8 {
        let before = qos.ratio();
        software_second(qos, 0.75, 1, 0);
        if qos.capacity.fast_recovery_probing() {
            return before;
        }
    }
    panic!("the fixture must enter a trial");
}

#[test]
fn seventy_ms_above_baseline_can_start_and_complete_recovery() {
    let mut qos = software_cut();
    let mut started = false;
    for _ in 0..10 {
        software_second_with_delay(&mut qos, 0.75, 1, 0, 80);
        started |= qos.capacity.fast_recovery_probing();
    }
    assert!(started, "steady in-stream delay must allow a trial");
    assert!(qos.bitrate() >= SOFTWARE_BASE as u32 - 1);
    assert!(!qos.capacity.fast_recovery_probing());
}

#[test]
fn isolated_window_blocking_holds_the_trial_until_a_clean_second() {
    let mut qos = software_cut();
    enter_trial(&mut qos);
    for _ in 0..2 {
        let before = qos.ratio();
        software_second(&mut qos, 0.75, 1, 100);
        assert!(qos.capacity.fast_recovery_probing());
        assert_eq!(qos.ratio(), before, "a blocked second must hold the trial");
        software_second(&mut qos, 0.75, 1, 0);
        assert!(qos.ratio() > before, "a clean second must resume the trial");
    }
}

#[test]
fn repeated_window_blocking_or_blocking_with_a_queue_rolls_back() {
    for (seconds, delay_ms) in [(2, 10), (1, 170)] {
        let mut qos = software_cut();
        let from = enter_trial(&mut qos);
        for second in 0..seconds {
            software_second_with_delay(&mut qos, 0.75, 1, 100, delay_ms);
            if second + 1 < seconds {
                assert!(qos.capacity.fast_recovery_probing());
            }
        }
        assert!(!qos.capacity.fast_recovery_probing());
        assert!(qos.ratio() <= from * 1.001, "the trial must roll back");
    }
}

#[test]
fn overloaded_step_rolls_back_on_the_first_queue_over_threshold() {
    let mut qos = software_cut();
    let from = enter_trial(&mut qos);
    recovery_delivery_second(&mut qos, 1000, 80);
    assert!(qos.capacity.fast_recovery_probing());
    recovery_delivery_second(&mut qos, 1000, 170);
    assert!(!qos.capacity.fast_recovery_probing());
    assert!(qos.ratio() <= from * 1.001, "the overloaded step must roll back");
}

// Fork: keep each delivery a full interval so one short reply is not split into two groups.
fn recovery_delivery_second(qos: &mut VideoQoS, received_ms: u64, delay_ms: u32) {
    sync_software(qos);
    let bytes = (qos.bitrate() as f32 * 125.0) as u64;
    qos.advance_ms(1000);
    qos.user_delivery(
        1,
        bytes,
        Duration::from_secs(1),
        Duration::from_millis(received_ms),
        delay_ms,
    );
    qos.record_window_frame(DISPLAY, false);
    qos.update_display_rates_with_ack(
        DISPLAY,
        bytes as usize,
        1,
        Duration::ZERO,
        Duration::from_secs(1),
        Some(bytes as f32 * 8.0 / received_ms as f32),
    );
    sync_software(qos);
}

#[test]
fn one_short_interval_after_a_fast_step_can_catch_up() {
    let mut qos = software_cut();
    let from = enter_trial(&mut qos);
    assert!(
        qos.ratio() > from * 1.35,
        "the trial must take its first step"
    );
    for received_ms in [1176, 824] {
        let before = qos.ratio();
        recovery_delivery_second(&mut qos, received_ms, 10);
        assert!(qos.capacity.fast_recovery_probing());
        assert!(
            qos.ratio() >= before,
            "one short interval must not roll back"
        );
    }
    for _ in 0..6 {
        software_second(&mut qos, 0.75, 1, 0);
    }
    assert!(
        qos.bitrate() >= SOFTWARE_BASE as u32 - 1,
        "kbps={}",
        qos.bitrate()
    );
    assert!(!qos.capacity.fast_recovery_probing());
}

#[test]
fn persistent_shortfall_with_a_queue_rolls_back_immediately() {
    let mut qos = software_cut();
    let from = enter_trial(&mut qos);
    recovery_delivery_second(&mut qos, 1176, 10);
    assert!(qos.capacity.fast_recovery_probing());
    recovery_delivery_second(&mut qos, 1176, 70);
    assert!(!qos.capacity.fast_recovery_probing());
    assert!(
        qos.ratio() <= from * 1.001,
        "the queued trial must roll back"
    );
}

#[test]
fn a_trial_that_fails_after_a_path_change_returns_to_where_it_began() {
    // The path changes before the trial, as it does at a release: no ceiling is left to fall
    // back on, so the trial's own start is.
    let mut qos = software_cut();
    qos.advance_ms(100);
    qos.path_changed(1);
    let from = enter_trial(&mut qos);
    software_second(&mut qos, 0.75, 1, 0);
    assert!(qos.ratio() > from * 1.5, "the trial must have stepped twice");
    software_second(&mut qos, 0.75, 1, 100);
    assert!(qos.capacity.fast_recovery_probing());
    software_second(&mut qos, 0.75, 1, 100);
    assert!(!qos.capacity.fast_recovery_probing());
    assert!(
        qos.ratio() <= from * 1.001,
        "{} after a trial from {from}",
        qos.ratio()
    );
}

#[test]
fn a_trial_under_way_outlives_the_deadline_for_starting_one() {
    let mut qos = software_cut();
    enter_trial(&mut qos);
    // Fork: past the 25 s to start one, a clean trial goes on rather than falling back.
    qos.advance_ms(25_000);
    let before = qos.ratio();
    software_second(&mut qos, 0.75, 1, 0);
    assert!(
        qos.ratio() >= before,
        "{} fell from {before} at the deadline",
        qos.ratio()
    );
    for _ in 0..6 {
        software_second(&mut qos, 0.75, 1, 0);
    }
    assert!(!qos.capacity.fast_recovery_probing());
    assert!(qos.bitrate() >= 5400, "kbps={}", qos.bitrate());
}

#[test]
fn a_path_change_during_a_trial_ends_it_for_the_cooldown() {
    let mut qos = software_cut();
    enter_trial(&mut qos);
    qos.advance_ms(100);
    qos.path_changed(1);
    assert!(!qos.capacity.fast_recovery_probing());
    for _ in 0..20 {
        let before = qos.ratio();
        software_second(&mut qos, 0.75, 1, 0);
        assert!(!qos.capacity.fast_recovery_probing());
        assert!(qos.ratio() <= before * 1.3, "a fast step after the path change");
    }
}
