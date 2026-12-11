//! `capacity` through the controller's own doors, where the simulation does not go: the relay's
//! limit, the encoder that takes a new bitrate only by being created again, the word for the
//! viewer, and who is measured at all.
use super::*;

const DISPLAY: &str = "wiring";
/// As the simulation: the bitrate at ratio 1, in kbps.
const BASE_KBPS: f32 = 6000.0;

/// One viewer of one display at a custom quality of `target`, the stream at its target.
fn session(target: f32) -> VideoQoS {
    let mut qos = super::smoke::session(60, Quality::Custom(target));
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, true);
    qos.ratio = target;
    sync(&mut qos);
    qos
}

/// What the video loop does on every frame: the encoder takes the ratio and says its bitrate.
fn sync(qos: &mut VideoQoS) {
    let bitrate = (BASE_KBPS * qos.ratio()) as u32;
    qos.store_bitrate(bitrate);
}

/// One second in which the stream put out `share` of its bitrate and the probe came back after
/// `delay` ms, the path having delivered `delivered` of what was sent (1 for all of it).
fn second(qos: &mut VideoQoS, delay: u32, delivered: f32, share: f32) {
    second_of(qos, delay, delivered, share, 60);
}

/// The same, with the bitrate's `share` going out in `frames` frames.
fn second_of(qos: &mut VideoQoS, delay: u32, delivered: f32, share: f32, frames: usize) {
    qos.advance_ms(1000);
    sync(qos);
    let kbps = BASE_KBPS * qos.ratio() * share;
    let bytes = (kbps * 1000.0 / 8.0) as u64;
    if delivered > 0.0 {
        // The bytes of a second, which took the viewer `1 / delivered` seconds to receive.
        qos.user_delivery(
            1,
            bytes,
            Duration::from_secs(1),
            Duration::from_secs_f32(1.0 / delivered),
            delay,
        );
    }
    qos.user_network_delay(1, delay);
    qos.cut_on_delivery(1);
    sync(qos);
    qos.update_display_rates(
        DISPLAY,
        bytes as usize,
        frames,
        Duration::ZERO,
        Duration::from_secs(1),
    );
    // The video loop counts every frame it hands to the encoder, sent or not.
    qos.update_display_data(DISPLAY, 60);
    sync(qos);
}

fn settle(qos: &mut VideoQoS) {
    for _ in 0..30 {
        second(qos, 10, 1.0, 1.0);
    }
}

fn window_second(qos: &mut VideoQoS, wait_ms: u64, delivered_kbps: Option<f32>) {
    qos.advance_ms(1000);
    sync(qos);
    qos.record_window_wait(DISPLAY, Duration::from_millis(wait_ms));
    if wait_ms >= 100 {
        // Ten held-up frames over 700 ms (a still screen's two or three would prove nothing).
        for _ in 0..10 {
            qos.record_window_frame(DISPLAY, true);
            qos.advance_ms(70);
        }
    }
    qos.update_display_rates_with_ack(
        DISPLAY,
        800_000,
        60,
        Duration::ZERO,
        Duration::from_secs(1),
        delivered_kbps,
    );
    sync(qos);
}

#[test]
fn ack_window_cuts_a_narrowed_path_in_one_second() {
    let mut qos = session(6.4);
    let before = qos.ratio();
    window_second(&mut qos, 120, Some(3_000.0));
    assert!(qos.ratio() < before, "ratio {} was not cut", qos.ratio());
    assert!(qos.ratio() >= qos.min_ratio());
    assert!(qos.ratio() < before * 0.8);
}

#[test]
fn high_rate_with_random_loss_does_not_cut_without_window_blocking() {
    let mut qos = session(6.4);
    let before = qos.ratio();
    for _ in 0..5 {
        window_second(&mut qos, 0, Some(49_000.0));
    }
    assert_eq!(qos.ratio(), before);
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn random_loss_blocking_the_window_but_delivering_the_target_does_not_cut() {
    // 3% loss: SCTP retransmits stall the window now and then, yet the ACKs still advance
    // at about the target rate, so the delivered-rate condition keeps the direct cut off.
    let mut qos = session(6.4);
    let before = qos.ratio();
    let target = qos.bitrate() as f32;
    for _ in 0..5 {
        window_second(&mut qos, 120, Some(target * 0.95));
    }
    assert_eq!(qos.ratio(), before);
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn window_blocking_does_not_raise_the_rate() {
    let mut qos = session(6.4);
    let before = qos.ratio();
    for _ in 0..3 {
        window_second(&mut qos, 120, Some(50_000.0));
        qos.update_display_data(DISPLAY, 60);
    }
    assert!(qos.ratio() <= before);
}

#[test]
fn window_blocking_holds_startup_rate_and_missing_ack_keeps_legacy_path() {
    let mut qos = super::smoke::session(60, Quality::Balanced);
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.user_image_quality(1, 300 << 8);
    qos.set_support_changing_quality(DISPLAY, true);
    sync(&mut qos);
    assert!(qos.capacity.starting());
    let before = qos.ratio();
    for _ in 0..3 {
        window_second(&mut qos, 120, None);
        qos.update_display_data(DISPLAY, 60);
    }
    assert_eq!(qos.ratio(), before);
    assert!(!qos.capacity.has_ceiling());

    let mut old_peer = session(6.4);
    let before = old_peer.ratio();
    old_peer.update_display_rates(DISPLAY, 800_000, 60, Duration::ZERO, Duration::from_secs(1));
    assert_eq!(old_peer.ratio(), before);
    assert!(!old_peer.capacity.has_ceiling());
}

#[test]
fn a_full_path_is_left_in_one_step_and_the_viewer_is_told() {
    let mut qos = session(3.5);
    settle(&mut qos);
    assert_eq!(qos.ratio(), 3.5);
    assert_eq!(qos.qos_state(), 0);
    // The path delivers 10 of the 21 Mbps: replies come later and later.
    let mut at = Vec::new();
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
        at.push(qos.ratio());
    }
    let after = qos.ratio();
    assert!(
        after < 3.5 * 0.3,
        "well below the 10 Mbps the path carried, to send the queue: {at:?}"
    );
    assert_eq!(qos.qos_state(), 1, "lowered for the network");
    // With the queue sent, just below what the path carried, and no further for half a minute
    // on good replies.
    for _ in 0..20 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    let kbps = BASE_KBPS * qos.ratio();
    assert!(
        (8_000.0..=9_500.0).contains(&kbps),
        "{kbps} kbps under a 10 Mbps path"
    );
    assert_eq!(qos.qos_state(), 1, "still not what was asked for");
    // Then past it by small steps, and with the path carrying all of it, back to the target,
    // which the viewer is told too.
    for _ in 0..60 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert_eq!(qos.ratio(), 3.5);
    assert_eq!(qos.qos_state(), 0);
}

#[test]
fn a_hardware_encoder_braked_on_the_first_late_reply_is_still_cut_by_what_the_path_carried() {
    // Sixty frames a second, twice its bitrate: 42 Mbps into a path that carries 10.
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, true, 30);
    for _ in 0..10 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    assert!((qos.overshoot() - 2.0).abs() < 0.01);
    let before = qos.ratio();
    // The first late reply: the path fell short. The frame rate is braked for it, and in the
    // next second the encoder puts out a fifth of what it did: less than the path carries, and
    // it all arrives, in less time than it was sent in, the reply late again.
    // The cut comes with the second late reply or, the bitrate having been looked at less than
    // three seconds before, with the next look at it.
    second(&mut qos, 1100, 10.0 / 42.0, 2.0);
    let sent = BASE_KBPS * qos.ratio() * 0.4;
    for delay in [1200, 1300] {
        if !qos.capacity.has_ceiling() {
            second(&mut qos, delay, 10_000.0 / sent, 0.4);
        }
    }
    assert!(qos.capacity.has_ceiling(), "cut by the path's measure");
    assert_eq!(qos.qos_state(), 1);
    // With the queue sent the stream settles under the 10 Mbps, at the sixty frames a second
    // it comes back to.
    for _ in 0..12 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    let out = BASE_KBPS * qos.ratio() * 2.0;
    assert!(
        (8_000.0..=9_500.0).contains(&out),
        "{out} kbps out under a 10 Mbps path, from ratio {before}"
    );
}

#[test]
fn a_path_that_falls_short_again_under_its_ceiling_is_measured_again() {
    // Sixty frames a second, twice its bitrate; brought under a path of 10 Mbps.
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, true, 30);
    for _ in 0..10 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 42.0, 2.0);
    }
    for _ in 0..12 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    assert!(qos.capacity.has_ceiling());
    let out = BASE_KBPS * qos.ratio() * 2.0;
    assert!((8_000.0..=9_500.0).contains(&out), "{out} kbps out");
    // The path now carries 4 Mbps. The first late reply brakes the frame rate, the encoder
    // sends a fifth of what it did, and that arrives faster than it was sent: not the queue of
    // the cut before, which is long gone, but a path that fell short anew.
    second(&mut qos, 1100, 4_000.0 / out, 2.0);
    let braked = BASE_KBPS * qos.ratio() * 0.4;
    for delay in [1200, 1300] {
        second(&mut qos, delay, 4_000.0 / braked, 0.4);
    }
    for _ in 0..12 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    let out = BASE_KBPS * qos.ratio() * 2.0;
    assert!(
        (3_000.0..=3_900.0).contains(&out),
        "{out} kbps out under a path of 4 Mbps"
    );
}

#[test]
fn a_clean_reply_ends_the_wait_for_the_queue_on_a_still_screen_too() {
    let mut qos = session(3.5);
    settle(&mut qos);
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    assert!(qos.capacity.has_ceiling());
    let low = BASE_KBPS * qos.ratio();
    assert!(low < 5_500.0, "{low} kbps while the queue is sent");
    // The screen stops changing: a frame a second. The replies come back clean, and what the
    // stream may put out is what it settles at, without waiting out the time reckoned for a
    // queue that is gone. (The ratio itself is raised when the screen changes again.)
    for _ in 0..3 {
        second_of(&mut qos, 10, 1.0, 0.02, 1);
    }
    let allowed = BASE_KBPS * qos.max_ratio();
    assert!(
        (8_000.0..=9_500.0).contains(&allowed),
        "{allowed} kbps allowed under a 10 Mbps path"
    );
}

#[test]
fn a_pause_the_path_catches_up_from_is_not_a_full_path() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // The path stops for most of a second, then delivers what was held and what is sent, at
    // twice the stream's rate, the reply late once more for the queue on its way out. It
    // carries the stream: no ceiling is made of it.
    second(&mut qos, 900, 0.2, 1.0);
    second(&mut qos, 600, 2.0, 1.0);
    second(&mut qos, 10, 1.0, 1.0);
    assert!(
        !qos.capacity.has_ceiling(),
        "what two late replies come to is left to the table"
    );
}

#[test]
fn late_replies_with_everything_delivered_are_left_to_the_table() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // The replies are late, but all that was sent arrived in the time it was sent in: the path
    // is not full.  The table's cut, and no ceiling.
    for _ in 0..3 {
        second(&mut qos, 400, 1.0, 1.0);
    }
    assert!(
        qos.ratio() < 3.5 && qos.ratio() > 3.5 * 0.4,
        "{}",
        qos.ratio()
    );
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn a_still_screen_says_nothing_of_the_path() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // Hardly anything to send, and less of it arrives than was sent: not a measure of the path.
    for delay in [300, 400, 500] {
        second(&mut qos, delay, 0.5, 0.02);
    }
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn a_viewer_that_does_not_say_when_is_as_it_always_was() {
    let mut qos = super::smoke::session(30, Quality::Balanced);
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, true);
    for _ in 0..30 {
        second(&mut qos, 10, 0.0, 1.0);
    }
    for _ in 0..6 {
        second(&mut qos, 1200, 0.0, 1.0);
    }
    assert!(!qos.capacity.has_ceiling());
    assert_eq!(qos.qos_state(), 1, "a cut by the table is told as well");
}

#[test]
fn two_viewers_or_two_displays_are_not_measured() {
    for extra in ["viewer", "display"] {
        let mut qos = session(3.5);
        settle(&mut qos);
        if extra == "viewer" {
            qos.users.insert(2, qos.users[&1].clone());
        } else {
            qos.new_display("second".to_owned());
            qos.set_support_changing_quality("second", true);
        }
        for delay in [1100, 2200, 3300] {
            second(&mut qos, delay, 10.0 / 21.0, 1.0);
        }
        assert!(!qos.capacity.has_ceiling(), "with a second {extra}");
    }
}

#[test]
fn a_session_through_the_relay_stays_under_its_limit() {
    let mut qos = session(3.5);
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    for _ in 0..5 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    let kbps = BASE_KBPS * qos.ratio();
    assert!(
        (9_500.0..=10_050.0).contains(&kbps),
        "{kbps} kbps under a 10 Mbps relay"
    );
    assert_eq!(
        qos.qos_state(),
        0,
        "the relay's limit is not a cut for the network"
    );

    // A hardware encoder that puts out twice its bitrate is held to the limit by what it really
    // sends.
    qos.set_encoder_hardware(DISPLAY, true, 30);
    for _ in 0..8 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    let kbps = BASE_KBPS * qos.ratio() * 2.0;
    assert!(
        (9_000.0..=10_500.0).contains(&kbps),
        "{kbps} kbps really sent"
    );

    // A direct viewer is not limited.
    let mut qos = session(3.5);
    qos.relay_cap_kbps = 10_000;
    settle(&mut qos);
    assert_eq!(qos.ratio(), 3.5);
}

#[test]
fn a_high_target_is_climbed_to_once_the_frame_rate_has_started() {
    let mut qos = super::smoke::session(60, Quality::Balanced);
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, true);
    qos.user_image_quality(1, 300 << 8); // custom 300%: ratio 6
    assert_eq!(
        qos.ratio(),
        capacity::START_RATIO,
        "from the best preset's level"
    );
    let mut seconds = 0;
    while qos.ratio() < 6.0 {
        second(&mut qos, 10, 1.0, 1.0);
        seconds += 1;
        assert!(seconds < 30, "stuck at {}", qos.ratio());
        if qos.fps() < 60 {
            assert_eq!(
                qos.ratio(),
                capacity::START_RATIO,
                "not before the frame rate is up"
            );
        }
    }
    assert!(seconds <= 12, "{seconds} s to the target");
    // The same quality set again does not start over; a preset is taken at once.
    qos.user_image_quality(1, 300 << 8);
    assert_eq!(qos.ratio(), 6.0);
    qos.user_image_quality(1, ImageQuality::Best.value());
    assert_eq!(qos.ratio(), BR_BEST);
}

/// One viewer of one display whose encoder, a hardware one, takes a new bitrate only by being
/// created again, and was created for the sixty frames a second the viewer allows.
fn restart_only_session() -> VideoQoS {
    let mut qos = session(3.5);
    qos.set_support_changing_quality(DISPLAY, false);
    qos.set_restartable(DISPLAY, true);
    qos.set_encoder_hardware(DISPLAY, true, 60);
    qos
}

#[test]
fn an_encoder_that_cannot_change_is_created_again_for_a_full_path() {
    let mut qos = restart_only_session();
    // Nothing is asked of an encoder created a moment ago.
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    assert_eq!(qos.ratio(), 3.5);
    // Later a full path brings it down, straight to where the stream settles.
    for _ in 0..30 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    let kbps = BASE_KBPS * qos.ratio;
    assert!(
        (8_000.0..=9_000.0).contains(&kbps),
        "{kbps} kbps under a 10 Mbps path"
    );
    assert_eq!(qos.qos_state(), 1);
    // The video loop starts over with the new encoder.
    recreate(&mut qos);
    // Late replies without a full path do not bring it down, and good ones do not bring it
    // back before its time.
    for _ in 0..25 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    // After half a minute: half again, not all the way.
    let before = qos.ratio;
    for _ in 0..6 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    assert!(!qos.take_restart_request(DISPLAY), "asked once");
    assert!(
        (qos.ratio - before * 1.5).abs() < 1e-3,
        "{} from {before}",
        qos.ratio
    );
    assert_eq!(qos.qos_state(), 1, "not back yet");
    // A viewer coming and going does not let go of an encoder that is held down: the stream
    // is where it is, and stays "lowered".
    recreate(&mut qos);
    qos.viewers_changed();
    for _ in 0..10 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!((qos.ratio - before * 1.5).abs() < 1e-3);
    assert!(!qos.take_restart_request(DISPLAY));
    assert_eq!(qos.qos_state(), 1);
    // After half a minute more, half again would come within a tenth of the target: all the
    // way, by a restart, and the viewer is told.
    for _ in 0..22 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    assert_eq!(qos.ratio, 3.5);
    assert_eq!(qos.qos_state(), 0);
    recreate(&mut qos);
    for _ in 0..400 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY), "nothing more to ask");
}

#[test]
fn a_try_for_more_that_ends_in_a_cut_is_waited_longer_after() {
    let mut qos = restart_only_session();
    for _ in 0..30 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    // The path carries 10 of the 21 Mbps, and goes on doing so. An encoder is brought down no
    // sooner than five seconds after it was created.
    let cut = |qos: &mut VideoQoS| {
        let mut asked = false;
        for delay in [1100, 2200, 3300, 3300, 3300, 3300] {
            second_at(qos, delay, 10_000.0 / qos.bitrate() as f32);
            asked = qos.take_restart_request(DISPLAY);
            if asked {
                break;
            }
        }
        assert!(asked);
        recreate(qos);
    };
    cut(&mut qos);
    let low = qos.ratio;
    // Half a minute, and it is tried half again higher, which the path does not carry.
    let mut waited = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_at(&mut qos, 10, 1.0);
        waited += 1;
        assert!(waited < 40);
    }
    assert!((30..=32).contains(&waited), "{waited} s");
    recreate(&mut qos);
    assert!(qos.ratio > low * 1.4);
    cut(&mut qos);
    // The next try comes after a minute.
    let mut waited = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_at(&mut qos, 10, 1.0);
        waited += 1;
        assert!(waited < 80);
    }
    assert!((60..=62).contains(&waited), "{waited} s");
    // It ends in a cut again, and the wait would be two minutes. But the viewer goes and
    // another comes, on a path of its own: for that one the wait is the first again.
    recreate(&mut qos);
    cut(&mut qos);
    qos.viewers_changed();
    let mut waited = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_at(&mut qos, 10, 1.0);
        waited += 1;
        assert!(waited < 80);
    }
    assert!((30..=32).contains(&waited), "{waited} s");
}

#[test]
fn an_encoder_that_puts_out_more_than_it_was_brought_down_to_is_created_once_more() {
    // Sixty frames a second: the encoder puts out twice its bitrate, which was seen.
    let mut qos = restart_only_session();
    for _ in 0..30 {
        second_out(&mut qos, 10, 1.0, 2.0);
    }
    assert!((qos.overshoot() - 2.0).abs() < 0.01);
    // The path carries 10 of the 42 Mbps really sent: the encoder is created again for 8.5 of
    // real output.
    for delay in [1100, 2200, 3300] {
        second_out(&mut qos, delay, 10.0 / 42.0, 2.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    let to = qos.ratio;
    assert!(
        (BASE_KBPS * to * 2.0 - 8_500.0).abs() < 300.0,
        "ratio {to} for 8.5 Mbps out"
    );
    // Its bitrate is not proportional to the ratio: at the new one it puts out 2.6 times it,
    // 11 Mbps. Seen in a second of its own, and corrected two seconds after the encoder was
    // created, without waiting for the path to fill again.
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out(&mut qos, 10, 1.0, 2.6);
        seconds += 1;
        assert!(seconds < 10);
    }
    assert!((2..=4).contains(&seconds), "{seconds} s");
    assert!(
        (BASE_KBPS * qos.ratio * 2.6 - 8_500.0).abs() < 300.0,
        "ratio {} for 8.5 Mbps out",
        qos.ratio
    );
    assert_eq!(qos.qos_state(), 1);
}

#[test]
fn an_encoder_that_cannot_change_is_held_to_the_relays_limit_too() {
    let mut qos = restart_only_session();
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    // 21 Mbps asked for through a relay of 10: created again for the limit, once it has run
    // five seconds, and not counted as lowered for the network.
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_at(&mut qos, 10, 1.0);
        seconds += 1;
        assert!(seconds < 10);
    }
    recreate(&mut qos);
    assert!((BASE_KBPS * qos.ratio - 10_000.0).abs() < 100.0);
    assert_eq!(qos.qos_state(), 0);
    // At the limit it stays, and is not created again and again for a ratio that hardly moves.
    for _ in 0..60 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    // Sixty frames a second now: it puts out twice its bitrate, 20 Mbps through a relay of 10.
    // That is seen though the ratio asked for is not quite the one it runs at, and it is
    // created again for the limit.
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out(&mut qos, 10, 1.0, 2.0);
        seconds += 1;
        assert!(seconds < 10);
    }
    recreate(&mut qos);
    let out = BASE_KBPS * qos.ratio * 2.0;
    assert!((out - 10_000.0).abs() < 100.0, "{out} kbps out");
    // And at thirty again, for good, it is let back up to the limit.
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out(&mut qos, 10, 1.0, 1.0);
        seconds += 1;
        assert!(seconds < 20);
    }
    recreate(&mut qos);
    assert!((BASE_KBPS * qos.ratio - 10_000.0).abs() < 100.0);
    assert_eq!(qos.qos_state(), 0);
}

/// The video loop starts over with a new encoder of the same kind, at the ratio and for the frame
/// rate it reads.
fn recreate(qos: &mut VideoQoS) {
    qos.remove_display(DISPLAY);
    qos.new_display(DISPLAY.to_owned());
    let ratio = qos.ratio_for_creation();
    qos.store_bitrate_at(ratio, (BASE_KBPS * ratio) as u32);
    qos.set_support_changing_quality(DISPLAY, false);
    qos.set_restartable(DISPLAY, true);
    let fps = qos.asked_fps();
    qos.set_encoder_hardware(DISPLAY, true, fps);
}

#[test]
fn a_custom_quality_moved_is_given_to_an_encoder_that_cannot_change_by_a_restart() {
    let mut qos = restart_only_session();
    recreate(&mut qos);
    for _ in 0..5 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY), "nothing moved");
    // The viewer drags the slider to 300% and on to 250% and back: the ratio follows at once,
    // the encoder once, and when it has run five seconds since it was last created.
    recreate(&mut qos);
    qos.user_image_quality(1, 300 << 8);
    for quality in [250, 300, 300, 300] {
        qos.user_image_quality(1, quality << 8);
        second_at(&mut qos, 10, 1.0);
        assert!(!qos.take_restart_request(DISPLAY));
    }
    assert_eq!(qos.ratio, 6.0);
    second_at(&mut qos, 10, 1.0);
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    assert_eq!(
        qos.bitrate(),
        (BASE_KBPS * 6.0) as u32,
        "its bitrate is the ratio's again"
    );
    for _ in 0..60 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY), "once");
    assert_eq!(qos.qos_state(), 0);
}

/// For the restart-only encoder: its bitrate is the one it was created with, which the test
/// keeps in step by hand where the video loop would have restarted.
fn sync_at(qos: &mut VideoQoS) {
    let bitrate = (BASE_KBPS * qos.ratio) as u32;
    qos.store_bitrate(bitrate);
}

fn second_at(qos: &mut VideoQoS, delay: u32, delivered: f32) {
    second_out(qos, delay, delivered, 1.0);
}

/// The same, the encoder putting out `share` of its bitrate.
fn second_out(qos: &mut VideoQoS, delay: u32, delivered: f32, share: f32) {
    second_out_of(qos, delay, delivered, share, 60);
}

/// The same, in `frames` frames.
fn second_out_of(qos: &mut VideoQoS, delay: u32, delivered: f32, share: f32, frames: usize) {
    qos.advance_ms(1000);
    let bytes = (qos.bitrate() as f32 * share * 1000.0 / 8.0) as u64;
    qos.user_delivery(
        1,
        bytes,
        Duration::from_secs(1),
        Duration::from_secs_f32(1.0 / delivered),
        delay,
    );
    qos.user_network_delay(1, delay);
    qos.cut_on_delivery(1);
    qos.update_display_rates(
        DISPLAY,
        bytes as usize,
        frames,
        Duration::ZERO,
        Duration::from_secs(1),
    );
    qos.update_display_data(DISPLAY, frames);
}

#[test]
fn an_encoder_that_may_not_be_created_again_keeps_its_bitrate() {
    let mut qos = session(3.5);
    qos.set_support_changing_quality(DISPLAY, false);
    // Not restartable: Wayland, or a recording under way.
    for _ in 0..40 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    for delay in [1100, 2200, 3300, 3300, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    assert_eq!(qos.ratio(), 3.5);
}

#[test]
fn a_path_a_little_too_narrow_brings_the_encoder_down_as_well() {
    let mut qos = restart_only_session();
    for _ in 0..40 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    // The path delivers 96% of what is sent, second after second. An encoder left a little over
    // what the path carries would stay over it for good: it is created again for just under,
    // which costs a tenth of a second. So small a cut is not one the viewer is told of.
    for delay in [300, 400, 500] {
        second(&mut qos, delay, 0.96, 1.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    let kbps = BASE_KBPS * qos.ratio;
    assert!(
        (0.80 * 21_000.0..=0.83 * 21_000.0).contains(&kbps),
        "{kbps} kbps under a path that carries 96% of 21 Mbps"
    );
    assert_eq!(qos.qos_state(), 0);
}

#[test]
fn an_encoder_at_the_floor_is_not_created_again_and_again() {
    // Brought down as far as the ratio goes, a hardware encoder still puts out more than the
    // path was seen to carry: another one at the same ratio would put out the same.
    let mut qos = restart_only_session();
    for _ in 0..30 {
        second_out(&mut qos, 10, 1.0, 2.0);
    }
    for delay in [1100, 2200, 3300] {
        second_out(&mut qos, delay, 0.02, 2.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    let floor = qos.ratio;
    let mut asked = 0;
    for _ in 0..30 {
        second_out(&mut qos, 10, 1.0, 2.0);
        if qos.take_restart_request(DISPLAY) {
            asked += 1;
            recreate(&mut qos);
        }
    }
    assert!(qos.ratio >= floor, "{} from {floor}", qos.ratio);
    assert!(asked <= 2, "created again {asked} times in half a minute");
}

#[test]
fn a_preset_is_held_to_the_same_distance_between_restarts() {
    // The best preset on an encoder that takes a new bitrate only by being created again: the
    // controller says when, as for a custom quality, and the video loop does not create it
    // again for every ratio the controller passes through (`check_qos` asks `restart_only`).
    let mut qos = super::smoke::session(60, Quality::Best);
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.ratio = BR_BEST;
    sync(&mut qos);
    qos.set_support_changing_quality(DISPLAY, false);
    qos.set_restartable(DISPLAY, true);
    qos.set_encoder_hardware(DISPLAY, true, 60);
    assert!(qos.restart_only() && !qos.in_vbr_state());
    for _ in 0..10 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    // The viewer takes the balanced preset: the ratio follows, and the encoder is asked for
    // once.
    qos.user_image_quality(1, ImageQuality::Balanced.value());
    second_at(&mut qos, 10, 1.0);
    assert_eq!(qos.ratio, BR_BALANCED);
    assert!(qos.take_restart_request(DISPLAY));
    assert!(!qos.take_restart_request(DISPLAY));
}

#[test]
fn every_display_is_asked_for_itself() {
    let mut qos = restart_only_session();
    for _ in 0..40 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    // A second display's loop started meanwhile: both are asked, each once.
    qos.new_display("second".to_owned());
    qos.set_support_changing_quality("second", false);
    qos.set_restartable("second", true);
    let before = qos.ratio;
    sync_at(&mut qos);
    for _ in 0..40 {
        second_at(&mut qos, 10, 1.0);
        qos.update_display_data("second", 60);
    }
    assert!(qos.ratio > before);
    for name in [DISPLAY, "second"] {
        assert!(qos.take_restart_request(name), "{name}");
        assert!(!qos.take_restart_request(name), "{name} once");
    }
}

#[test]
fn an_encoder_held_down_is_let_go_when_it_may_no_longer_be_created_again() {
    let mut qos = restart_only_session();
    for _ in 0..40 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    assert!(qos.ratio < 3.5);
    // A recording starts: the loop starts over with an encoder that may not be created again
    // for the network.  It is created once more, at the target, and left alone.
    qos.remove_display(DISPLAY);
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, false);
    qos.set_restartable(DISPLAY, false);
    sync_at(&mut qos);
    second_at(&mut qos, 10, 1.0);
    assert_eq!(qos.ratio, 3.5);
    assert!(qos.take_restart_request(DISPLAY));
    assert_eq!(qos.qos_state(), 0);
    for _ in 0..40 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
}

#[test]
fn a_quality_that_comes_while_the_encoder_is_created_is_climbed_to_as_well() {
    // The display is there, its encoder not yet: what it can do is not known.
    for follows in [true, false] {
        let mut qos = super::smoke::session(60, Quality::Balanced);
        qos.abr_config = true;
        qos.new_display(DISPLAY.to_owned());
        qos.user_image_quality(1, 300 << 8); // custom 300%: ratio 6
        assert_eq!(qos.ratio(), capacity::START_RATIO);
        // The encoder is created at the target, whatever it turns out to be.
        assert_eq!(qos.ratio_for_creation(), 6.0);
        qos.set_support_changing_quality(DISPLAY, follows);
        if follows {
            // It follows the ratio: brought to where the climb is, which goes on.
            assert_eq!(qos.ratio(), capacity::START_RATIO);
            assert!(qos.capacity.starting());
        } else {
            // It does not: it has its target, as it always did, and there is no climb.
            assert_eq!(qos.ratio(), 6.0);
            assert!(!qos.capacity.starting());
            assert_eq!(qos.ratio_for_creation(), 6.0);
        }
    }
}

#[test]
fn a_viewer_coming_or_going_is_not_the_network_coming_back() {
    let mut qos = session(3.5);
    settle(&mut qos);
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    assert_eq!(qos.qos_state(), 1);
    let lowered = qos.ratio();
    // Another viewer opens and closes: the stream is where it was, and still lowered.
    qos.users.insert(2, qos.users[&1].clone());
    qos.viewers_changed();
    assert_eq!((qos.ratio(), qos.qos_state()), (lowered, 1));
    qos.users.remove(&2);
    qos.viewers_changed();
    assert_eq!((qos.ratio(), qos.qos_state()), (lowered, 1));
    // What the path carried is forgotten with it, so the way back is the plain one, and once
    // the stream is back the viewer is told.
    for _ in 0..60 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert_eq!((qos.ratio(), qos.qos_state()), (3.5, 0));
}

#[test]
fn a_hardware_encoder_is_held_to_a_limit_by_what_it_puts_out() {
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, true, 30);
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    // A hardware encoder is taken to put out a thirtieth of its bitrate a frame, twice its
    // bitrate at these sixty frames a second, until two seconds show that this one keeps to
    // its bitrate: once its frame rate is seen the stream is at half the relay's limit, and
    // comes up to it.
    second(&mut qos, 10, 1.0, 1.0);
    second(&mut qos, 10, 1.0, 1.0);
    let started = BASE_KBPS * qos.ratio();
    assert!((started - 5_000.0).abs() < 100.0, "{started} kbps at first");
    for _ in 0..25 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    let settled = qos.ratio();
    assert!((BASE_KBPS * settled - 10_000.0).abs() < 100.0);
    // One second a third over its bitrate, as one of many key frames is: not taken for the
    // encoder, and nothing moves for it.
    second(&mut qos, 10, 1.0, 1.3);
    assert_eq!(qos.overshoot(), 1.0);
    assert_eq!(qos.ratio(), settled);
    for _ in 0..3 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert_eq!(qos.ratio(), settled);
    // Sixty frames a second: twice its bitrate, second after second. The stream comes under
    // the relay's limit by what is really sent, and stays there.
    for _ in 0..8 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    assert!((qos.overshoot() - 2.0).abs() < 0.01);
    let out = BASE_KBPS * qos.ratio() * 2.0;
    assert!(
        (out - 10_000.0).abs() < 300.0,
        "{out} kbps out under 10 Mbps"
    );
    // Thirty again: it keeps to its bitrate, which is believed with the first second that says
    // so, and the stream is back by the ordinary way up.
    for _ in 0..18 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert_eq!(qos.overshoot(), 1.0);
    assert!(
        (qos.ratio() - settled).abs() < settled * 0.02,
        "{} of {settled}",
        qos.ratio()
    );
}

#[test]
fn a_software_encoder_is_never_taken_to_put_out_more_than_its_bitrate() {
    // It keeps to its bitrate over time. A second over it (a change of scene, whole frames
    // where others were left out) is not held against it, under a limit or not.
    let mut qos = session(3.5);
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    for _ in 0..6 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    let settled = qos.ratio();
    for share in [2.0, 0.4, 1.6, 2.0, 2.0, 2.0] {
        second(&mut qos, 10, 1.0, share);
        assert_eq!(qos.ratio(), settled);
        assert_eq!(qos.overshoot(), 1.0);
    }
    // And what a hardware encoder was seen to put out is not carried over to it.
    qos.set_encoder_hardware(DISPLAY, true, 30);
    for _ in 0..4 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    assert!((qos.overshoot() - 2.0).abs() < 0.01);
    qos.set_encoder_hardware(DISPLAY, false, 30);
    assert_eq!(qos.overshoot(), 1.0);
}

#[test]
fn an_encoder_that_leaves_frames_out_is_not_brought_down_for_its_whole_frames() {
    // Under a limit of 1 Mbps an encoder makes of a picture that is new in every frame one
    // frame of 500 kbit in some seconds, two or three in others: 1 Mbps on the whole. No second
    // of it is taken for what the encoder puts out, hardware or not, and the ratio stays where
    // the limit put it.
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, true, 30);
    qos.relay_cap_kbps = 1_000;
    qos.user_relayed(1, true);
    for _ in 0..25 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    let settled = qos.ratio();
    assert!((BASE_KBPS * settled - 1_000.0).abs() < 20.0);
    for frames in [3, 1, 2, 3, 1, 2, 2, 3, 1, 2, 2, 2] {
        second_of(&mut qos, 10, 1.0, frames as f32 * 0.5, frames);
        assert_eq!(qos.ratio(), settled, "after a second of {frames} frames");
        assert_eq!(qos.overshoot(), 1.0);
    }
}

#[test]
fn a_cut_under_the_relays_limit_is_told_as_any_other() {
    // The default through the relay: the stream rides the relay's limit, not the target.
    let mut qos = session(3.5);
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    for _ in 0..10 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert!((BASE_KBPS * qos.ratio() - 10_000.0).abs() < 300.0);
    assert_eq!(qos.qos_state(), 0);
    // The path carries 4 of the 10 Mbps.
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 0.4, 1.0);
    }
    assert!(BASE_KBPS * qos.ratio() < 4_000.0);
    assert_eq!(qos.qos_state(), 1, "lowered below what the relay allows");
}

#[test]
fn the_climb_that_ends_on_a_queue_is_not_raised_in_the_same_breath() {
    let mut qos = super::smoke::session(60, Quality::Balanced);
    qos.abr_config = true;
    qos.new_display(DISPLAY.to_owned());
    qos.set_support_changing_quality(DISPLAY, true);
    qos.user_image_quality(1, 300 << 8);
    let mut seconds = 0;
    while qos.ratio() < 3.0 {
        second(&mut qos, 10, 1.0, 1.0);
        seconds += 1;
        assert!(seconds < 30);
    }
    // Replies 70 ms late: a queue is forming.  With the second of them the average says so, and
    // the climb ends where it is.
    second(&mut qos, 80, 1.0, 1.0);
    second(&mut qos, 80, 1.0, 1.0);
    assert!(!qos.capacity.starting());
    let reached = qos.ratio();
    assert!(reached < 6.0);
    // For the next three seconds the ordinary way up, which such replies still allow, does not
    // add to it.
    for _ in 0..2 {
        second(&mut qos, 80, 1.0, 1.0);
        assert_eq!(qos.ratio(), reached);
    }
    // With good replies again it goes on, by the ordinary way.
    for _ in 0..12 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert!(qos.ratio() > reached);
}

#[test]
fn what_was_sent_over_a_limit_brings_the_ratio_down_once() {
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, true, 30);
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    for _ in 0..10 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    let settled = qos.ratio();
    // A second at 1.3 times its bitrate: 13 Mbps for a limit of 10.  The ratio comes down by
    // 10/13, whether the way up is due in the same second or not, and not by its square.
    for _ in 0..4 {
        second(&mut qos, 10, 1.0, 1.3);
        let least = settled * (10.0 / 13.0) * 0.97;
        assert!(qos.ratio() >= least, "{} of {settled}", qos.ratio());
    }
}

#[test]
fn lowered_stays_said_when_more_is_asked_of_a_full_path() {
    let mut qos = session(3.5);
    settle(&mut qos);
    for delay in [1100, 2200, 3300] {
        second(&mut qos, delay, 10.0 / 21.0, 1.0);
    }
    assert_eq!(qos.qos_state(), 1);
    // The viewer asks for still more: the stream is as short of it as it was.
    qos.user_image_quality(1, 300 << 8);
    assert_eq!(qos.qos_state(), 1);
    // The viewer settles for a preset the stream is above: nothing is lowered any more.
    qos.user_image_quality(1, ImageQuality::Low.value());
    assert_eq!(qos.qos_state(), 0);
}

#[test]
fn a_hardware_encoder_is_set_to_put_out_its_bitrate_at_the_frame_rate_allowed() {
    use scrap::codec::FpsSizing;
    // Created for sixty frames a second, it is set to its bitrate there.
    let sizing = FpsSizing::new(60);
    assert_eq!(sizing.bitrate(6_000), 6_000);
    // Thirty are allowed: twice its bitrate, every frame getting a thirtieth of the bitrate it
    // puts out at thirty; and so for every bitrate after that, until another frame rate.
    let sizing = sizing.resized(30);
    assert_eq!((sizing.sized(), sizing.bitrate(6_000)), (30, 12_000));
    assert_eq!(sizing.bitrate(3_000), 6_000);
    // Ten: no more than twice its bitrate, so it is sized for thirty and puts out a third of its
    // bitrate at ten.
    let sizing = sizing.resized(10);
    assert_eq!((sizing.sized(), sizing.bitrate(6_000)), (30, 12_000));
    // Sixty again, and none asked for: its bitrate.
    let sizing = sizing.resized(60);
    assert_eq!((sizing.sized(), sizing.bitrate(6_000)), (60, 6_000));
    assert_eq!(sizing.resized(0), sizing);
    // Created for thirty and asked for sixty: half.
    let sizing = FpsSizing::new(30).resized(60);
    assert_eq!((sizing.sized(), sizing.bitrate(6_000)), (60, 3_000));
}

#[test]
fn a_hardware_encoder_sized_for_the_frame_rate_is_taken_at_its_bitrate() {
    let mut qos = session(3.5);
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    // Sized for the sixty frames a second the viewer allows, it puts out its bitrate: from the
    // first second the stream is held to the relay's limit, and not to half of it.
    qos.set_encoder_hardware(DISPLAY, true, 60);
    for _ in 0..3 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert_eq!(qos.overshoot(), 1.0);
    assert!((BASE_KBPS * qos.ratio() - 10_000.0).abs() < 100.0);
}

#[test]
fn a_lower_frame_rate_allowed_is_not_reckoned_at_the_frames_before_it() {
    let mut qos = session(3.5);
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    // An encoder sized for thirty at sixty frames a second: twice its bitrate.
    qos.set_encoder_hardware(DISPLAY, true, 30);
    for _ in 0..5 {
        second(&mut qos, 10, 1.0, 2.0);
    }
    assert!((qos.overshoot() - 2.0).abs() < 0.01);
    // The viewer allows thirty now: the sixty frames of the seconds before do not count, and it
    // is taken at its bitrate at once.
    qos.user_custom_fps(1, 30);
    assert_eq!(qos.overshoot(), 1.0);
}

#[test]
fn an_encoder_that_cannot_change_is_created_again_for_a_higher_frame_rate_once() {
    let mut qos = restart_only_session();
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    // Created for thirty frames a second, as through a relay the viewer first asks for, and
    // brought to the relay's limit for it; then the viewer allows sixty, and it puts out twice
    // its bitrate.
    qos.user_custom_fps(1, 30);
    recreate(&mut qos);
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out_of(&mut qos, 10, 1.0, 1.0, 30);
        seconds += 1;
        assert!(seconds < 10);
    }
    recreate(&mut qos);
    assert!((BASE_KBPS * qos.ratio - 10_000.0).abs() < 100.0);
    qos.user_custom_fps(1, 60);
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out(&mut qos, 10, 1.0, 2.0);
        seconds += 1;
        // Once the stream may have run at sixty for ten seconds (`FPS_RISEN_FOR`).
        assert!(seconds <= 12);
    }
    // Created again for sixty, at the same ratio: it puts out its bitrate again, the relay's
    // limit, and is not created once more for the limit.
    recreate(&mut qos);
    assert!((BASE_KBPS * qos.ratio - 10_000.0).abs() < 100.0);
    for _ in 0..30 {
        second_out(&mut qos, 10, 1.0, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
}

#[test]
fn an_encoder_that_cannot_change_follows_a_frame_rate_that_moves_far_and_not_near() {
    let mut qos = restart_only_session();
    for _ in 0..10 {
        second_at(&mut qos, 10, 1.0);
    }
    // The viewer's decoder allows a little less now and then: not worth a restart.
    for fps in [54, 58, 50, 60] {
        qos.user_custom_fps(1, fps);
        for _ in 0..10 {
            second_at(&mut qos, 10, 1.0);
        }
        assert!(!qos.take_restart_request(DISPLAY), "{fps} fps");
    }
    // It allows thirty: the encoder created for sixty puts out half its bitrate, and is created
    // again for thirty once that has lasted half a minute (`FPS_FALLEN_FOR`).
    qos.user_custom_fps(1, 30);
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out_of(&mut qos, 10, 1.0, 0.5, 30);
        seconds += 1;
        assert!(seconds <= 32);
    }
    recreate(&mut qos);
    for _ in 0..30 {
        second_out_of(&mut qos, 10, 1.0, 1.0, 30);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    // And a little more than it was created for, now and then: not worth a restart either.
    qos.user_custom_fps(1, 36);
    for _ in 0..10 {
        second_out_of(&mut qos, 10, 1.0, 1.0, 36);
    }
    assert!(!qos.take_restart_request(DISPLAY));
}

#[test]
fn an_encoder_held_down_is_not_created_again_for_a_lower_frame_rate() {
    let mut qos = restart_only_session();
    for _ in 0..40 {
        second_at(&mut qos, 10, 1.0);
    }
    // Brought down for a path that carries 10 of the 21 Mbps.
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_at(&mut qos, 1100 + seconds * 300, 10.0 / 21.0);
        seconds += 1;
        assert!(seconds < 15);
    }
    recreate(&mut qos);
    assert_eq!(qos.qos_state(), 1);
    // The viewer allows thirty frames a second: held down, the encoder putting out less does no
    // harm, and the wait to step back up is not started anew for a restart.
    qos.user_custom_fps(1, 30);
    for _ in 0..20 {
        second_out_of(&mut qos, 10, 1.0, 0.5, 30);
        assert!(!qos.take_restart_request(DISPLAY));
    }
}

#[test]
fn a_congested_path_does_not_keep_an_encoder_from_being_created_for_a_higher_frame_rate() {
    let mut qos = restart_only_session();
    // Created for thirty frames a second; the viewer allows sixty and it puts out twice its
    // bitrate, 42 Mbps on a path of 30: replies come late. Brought down to where an encoder
    // created for sixty would settle, it would hardly come down at all (no restart for the
    // path is worth it); it is created again for the frame rate all the same.
    qos.user_custom_fps(1, 30);
    recreate(&mut qos);
    qos.user_custom_fps(1, 60);
    for _ in 0..6 {
        second_out(&mut qos, 10, 1.0, 2.0);
    }
    let _ = qos.take_restart_request(DISPLAY);
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out(&mut qos, 1100 + seconds * 300, 30.0 / 42.0, 2.0);
        seconds += 1;
        assert!(seconds < 10);
    }
    recreate(&mut qos);
    assert_eq!(qos.capacity.overshoot_at(60, qos.asked_fps()), 1.0);
}

#[test]
fn a_second_display_with_a_software_encoder_is_not_reckoned_with() {
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, true, 60);
    // Another display's encoder is a software one, created when thirty were allowed: it keeps to
    // its bitrate at any frame rate, and says nothing of the hardware one's.
    qos.new_display("second".to_owned());
    qos.set_support_changing_quality("second", true);
    qos.set_encoder_hardware("second", false, 30);
    assert!(!qos.fps_risen());
    assert_eq!(qos.overshoot(), 1.0);
}

#[test]
fn the_second_an_encoder_is_sized_anew_in_says_nothing_of_it() {
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, true, 60);
    for _ in 0..3 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert_eq!(qos.overshoot(), 1.0);
    // Sized for thirty in the middle of a second that ran at sixty and so put out its bitrate:
    // not taken for an encoder that, sized for thirty, puts out half at sixty frames.
    qos.set_encoder_hardware(DISPLAY, true, 30);
    second(&mut qos, 10, 1.0, 1.0);
    second(&mut qos, 10, 1.0, 2.0);
    assert!((qos.overshoot() - 2.0).abs() < 0.01);
}

#[test]
fn a_software_encoder_is_paced_to_the_limit_the_stream_is_held_under() {
    let mut qos = session(3.5);
    qos.set_encoder_hardware(DISPLAY, false, 60);
    // Direct, nothing measured yet: no limit, nothing paced.
    second(&mut qos, 10, 1.0, 1.0);
    assert_eq!(qos.pace_kbps(), None);
    // Through a relay of 10 Mbps: paced a fifth over it, so that an encoder that keeps to the
    // limit is never held.
    qos.relay_cap_kbps = 10_000;
    qos.user_relayed(1, true);
    second(&mut qos, 10, 1.0, 1.0);
    assert_eq!(qos.pace_kbps(), Some(12_000.0));
    // A paced second is one of a changing screen, however few frames it had.
    assert_eq!(VideoQoS::frames_or_paced(1, true), DYNAMIC_SCREEN_THRESHOLD);
    assert_eq!(VideoQoS::frames_or_paced(1, false), 1);
    assert_eq!(VideoQoS::frames_or_paced(30, true), 30);
}

/// A probe for the delivery alone came back after `delay` ms: in the `ms` since the one before
/// it the stream put out its bitrate, of which the path delivered the share `delivered`.
fn between(qos: &mut VideoQoS, ms: u64, delay: u32, delivered: f32) {
    qos.advance_ms(ms);
    let bytes = (BASE_KBPS * qos.ratio() * ms as f32 / 8.0) as u64;
    qos.user_delivery(
        1,
        bytes,
        Duration::from_millis(ms),
        Duration::from_secs_f32(ms as f32 / 1000.0 / delivered),
        delay,
    );
    qos.cut_on_delivery(1);
    sync(qos);
}

#[test]
fn a_full_path_is_left_on_the_deliveries_before_the_late_replies_confirm_it() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // The path delivers 10 of the 21 Mbps. The probe the delay is taken from waits behind the
    // queue; the ones for the delivery come back meanwhile, each later than the last.
    between(&mut qos, 500, 300, 10.0 / 21.0);
    assert_eq!(qos.ratio(), 3.5, "one interval alone says nothing");
    assert!(!qos.capacity.has_ceiling());
    between(&mut qos, 500, 850, 10.0 / 21.0);
    // Two of them in a row, the path short in each and each behind a queue: brought down at
    // once, to well below what the path carried, and the viewer is told. No late reply of the
    // parent's has come yet.
    assert!(qos.capacity.has_ceiling());
    assert!(qos.ratio() < 3.5 * 0.3, "{}", qos.ratio());
    assert_eq!(qos.qos_state(), 1);
    // The last reply the delay was taken from is one from before the queue, and clean: the
    // queue is not taken for sent on that, while the probes for the delivery still meet it.
    let down = qos.ratio();
    // Held to where it was brought down to, not to the 8.5 Mbps it settles at with the queue
    // sent.
    let most = allowed(&mut qos);
    assert!(most < down * 1.05, "{most} is no longer {down}");
    // The replies that follow are late for the queue of that cut, and nothing more is cut.
    second(&mut qos, 1400, 1.0, 1.0);
    second(&mut qos, 900, 1.2, 1.0);
    assert!(qos.ratio() >= down, "{} after {down}", qos.ratio());
}

#[test]
fn a_path_a_little_short_is_left_to_the_late_replies() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // Short by a twentieth, the probes later and later: over half a second the probes' own
    // jitter comes to as much, and the queue grows slowly. Nothing on the deliveries alone.
    between(&mut qos, 500, 300, 0.95);
    between(&mut qos, 500, 450, 0.95);
    between(&mut qos, 500, 600, 0.95);
    assert_eq!(qos.ratio(), 3.5);
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn a_reply_of_a_connection_that_is_no_viewer_cuts_nothing() {
    let mut qos = session(3.5);
    settle(&mut qos);
    between(&mut qos, 500, 300, 10.0 / 21.0);
    qos.advance_ms(500);
    qos.user_delivery(
        1,
        (BASE_KBPS * 3.5 * 500.0 / 8.0) as u64,
        Duration::from_millis(500),
        Duration::from_millis(1050),
        850,
    );
    // A file transfer of the same viewer has probes of its own: its replies are none of the
    // stream's.
    qos.cut_on_delivery(7);
    assert_eq!(qos.ratio(), 3.5);
    qos.cut_on_delivery(1);
    assert!(qos.ratio() < 3.5 * 0.3, "{}", qos.ratio());
}

#[test]
fn a_pause_does_not_bring_the_stream_down_on_the_deliveries() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // The path stops for most of a second: one interval far short, the next caught up.
    between(&mut qos, 500, 700, 0.2);
    between(&mut qos, 500, 400, 2.5);
    assert_eq!(qos.ratio(), 3.5);
    assert!(!qos.capacity.has_ceiling());
    // Short in two intervals, but at rates far apart: a probe held back for what was lost
    // before it, or a pause that began in the first and ended in the second. Left to the
    // replies the parent counts.
    between(&mut qos, 500, 700, 0.2);
    between(&mut qos, 500, 900, 0.8);
    assert_eq!(qos.ratio(), 3.5);
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn a_short_queue_or_replies_on_time_do_not_bring_the_stream_down_on_the_deliveries() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // A little short, the probes hardly late: jitter.
    between(&mut qos, 500, 180, 0.9);
    between(&mut qos, 500, 220, 0.9);
    assert_eq!(qos.ratio(), 3.5);
    assert!(!qos.capacity.has_ceiling());
    // Short, but the probes on time: no queue stands.
    between(&mut qos, 500, 60, 0.5);
    between(&mut qos, 500, 60, 0.5);
    assert_eq!(qos.ratio(), 3.5);
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn the_deliveries_alone_do_not_cut_for_more_than_one_viewer_or_display() {
    let mut qos = session(3.5);
    settle(&mut qos);
    qos.new_display("another".to_owned());
    between(&mut qos, 500, 300, 10.0 / 21.0);
    between(&mut qos, 500, 850, 10.0 / 21.0);
    assert_eq!(qos.ratio(), 3.5);
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn an_encoder_that_cannot_change_is_created_again_on_the_deliveries_too() {
    let mut qos = restart_only_session();
    settle(&mut qos);
    assert!(!qos.take_restart_request(DISPLAY));
    between(&mut qos, 500, 300, 10.0 / 21.0);
    between(&mut qos, 500, 850, 10.0 / 21.0);
    // Looked at when the video loop's second ends, as every restart is.
    assert_eq!(qos.ratio(), 3.5);
    sync(&mut qos);
    qos.update_display_rates(
        DISPLAY,
        (BASE_KBPS * 3.5 * 1000.0 / 8.0) as usize,
        60,
        Duration::ZERO,
        Duration::from_secs(1),
    );
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.take_restart_request(DISPLAY));
    assert!(qos.ratio() < 3.5 * 0.6, "{}", qos.ratio());
}

/// The video loop's second ends, the stream having put out its bitrate: the most the stream is
/// allowed from here, the limits worked out anew.
fn allowed(qos: &mut VideoQoS) -> f32 {
    sync(qos);
    let bytes = (BASE_KBPS * qos.ratio() * 1000.0 / 8.0) as usize;
    qos.update_display_rates(DISPLAY, bytes, 60, Duration::ZERO, Duration::from_secs(1));
    qos.max_ratio()
}

/// The stream of `session(3.5)` was brought down on the deliveries, on a path that delivered
/// 10 of its 21 Mbps: the ratio it was brought to.
fn brought_down(qos: &mut VideoQoS) -> f32 {
    between(qos, 500, 300, 10.0 / 21.0);
    between(qos, 500, 850, 10.0 / 21.0);
    assert!(qos.capacity.has_ceiling());
    qos.ratio()
}

/// A probe for the delivery came back after `delay` ms: `kbit` more arrived since the one before
/// it, which came `ms` before.
fn arrived(qos: &mut VideoQoS, ms: u64, delay: u32, kbit: f32) {
    qos.advance_ms(ms);
    qos.user_delivery(
        1,
        (kbit * 1000.0 / 8.0) as u64,
        Duration::from_millis(ms),
        Duration::from_millis(ms),
        delay,
    );
    qos.cut_on_delivery(1);
    sync(qos);
}

#[test]
fn a_path_that_came_back_while_its_queue_was_sent_is_not_held_to_what_it_carried_meanwhile() {
    let mut qos = session(3.5);
    settle(&mut qos);
    let down = brought_down(&mut qos);
    assert!(allowed(&mut qos) < down * 1.05);
    // The path fell short for a second and carries the stream again: the 11 Mbit that were
    // behind the probe the cut was made on are there 400 ms after it, when the next probe meets
    // no queue. With the second the cut was made on (21 Mbit in 2.1 s) that is 32 Mbit in 2.5 s:
    // the path carried 12.8 Mbps since it fell short, not the 10 it was taken for, and the
    // stream is not kept sending a queue that is gone.
    arrived(&mut qos, 400, 12, 11_000.0);
    let kbps = BASE_KBPS * allowed(&mut qos);
    assert!((10_500.0..=11_300.0).contains(&kbps), "{kbps} kbps");
    assert!(BASE_KBPS * qos.ratio() <= kbps + 1.0);
    // The longer it fell short, the more was behind, and the more that says: 25 Mbit in the
    // second after the cut come to 14.8 Mbps in all.
    let mut qos = session(3.5);
    settle(&mut qos);
    brought_down(&mut qos);
    arrived(&mut qos, 500, 400, 12_500.0);
    arrived(&mut qos, 500, 12, 12_500.0);
    let kbps = BASE_KBPS * allowed(&mut qos);
    assert!((12_200.0..=13_000.0).contains(&kbps), "{kbps} kbps");
    // From there it tries for more as under any ceiling, and with the path carrying all of it
    // is back at what was asked for.
    for _ in 0..90 {
        second(&mut qos, 10, 1.0, 1.0);
    }
    assert_eq!(qos.ratio(), 3.5);
    assert_eq!(qos.qos_state(), 0);
}

#[test]
fn a_queue_that_leaves_as_fast_as_the_path_was_taken_to_carry_raises_nothing() {
    let mut qos = session(3.5);
    settle(&mut qos);
    brought_down(&mut qos);
    // The path still carries 10 Mbps: 5 Mbit arrive in every half second for as long as the
    // queue stands, and when a probe meets none the 10 Mbps it was taken for is what it was.
    for _ in 0..5 {
        arrived(&mut qos, 500, 400, 5_000.0);
    }
    arrived(&mut qos, 500, 12, 5_000.0);
    assert!(qos.capacity.has_ceiling());
    let kbps = BASE_KBPS * allowed(&mut qos);
    assert!(kbps < 9_000.0, "{kbps} kbps under a 10 Mbps path");
    // And a path that was idle when the probe came back says nothing either: little arrived,
    // in a long time.
    let mut qos = session(3.5);
    settle(&mut qos);
    brought_down(&mut qos);
    arrived(&mut qos, 500, 400, 5_000.0);
    arrived(&mut qos, 3_000, 12, 100.0);
    assert!(BASE_KBPS * allowed(&mut qos) < 9_000.0);
}

/// The encoder of `restart_only_session` is created again for a path that delivers 10 of the 21
/// Mbps, on the deliveries.
fn restarted_down(qos: &mut VideoQoS) {
    between(qos, 500, 300, 10.0 / 21.0);
    between(qos, 500, 850, 10.0 / 21.0);
    second(qos, 900, 10.0 / 21.0, 1.0);
    assert!(qos.take_restart_request(DISPLAY));
    recreate(qos);
    assert!(qos.ratio() < 3.5 * 0.6, "{}", qos.ratio());
}

#[test]
fn an_encoder_that_cannot_change_goes_up_at_once_for_a_path_that_came_back() {
    let mut qos = restart_only_session();
    settle(&mut qos);
    restarted_down(&mut qos);
    let down = qos.ratio();
    // The queue leaves at once: with the 20 Mbit that were behind, the path carried 14.5 Mbps
    // since it fell short, not 10.
    arrived(&mut qos, 400, 12, 20_000.0);
    // The encoder is created again for that as soon as one may be, five seconds after the
    // last, and not after the half minute it waits before it tries a path that is not known to
    // carry more.
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_at(&mut qos, 10, 1.0);
        seconds += 1;
        assert!(seconds < 12, "still at {}", qos.ratio());
    }
    assert!((4..=7).contains(&seconds), "{seconds} s");
    let kbps = BASE_KBPS * qos.ratio();
    assert!(
        qos.ratio() > down * 1.2 && (11_900.0..=12_700.0).contains(&kbps),
        "{kbps} kbps"
    );
    // Held to what was measured, which is not a try for more: the ceiling stands.
    assert!(qos.capacity.has_ceiling());
}

#[test]
fn an_encoder_over_what_a_path_that_came_back_some_allows_is_brought_to_that_once() {
    // Sixty frames a second, twice its bitrate, on a path that carries 10 of the 42 Mbps: the
    // encoder is created again for 8.5 Mbps of real output.
    let mut qos = restart_only_session();
    for _ in 0..30 {
        second_out(&mut qos, 10, 1.0, 2.0);
    }
    for delay in [1100, 2200, 3300] {
        second_out(&mut qos, delay, 10.0 / 42.0, 2.0);
    }
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    // The three seconds up to then took 12.6 s to arrive, 126 Mbit; the 50 Mbit behind them
    // one more, when a probe meets no queue: 12.9 Mbps in all, where the path was taken to
    // carry 10, and that is the ceiling.
    qos.advance_ms(1000);
    let second = Duration::from_secs(1);
    qos.user_delivery(1, 50_000_000 / 8, second, second, 12);
    qos.cut_on_delivery(1);
    // At its new ratio the encoder puts out 2.95 times its bitrate, 12.5 Mbps: over the 11
    // that ceiling allows. It is created again for that, and not once more for a ceiling that
    // was raised.
    let mut restarts = Vec::new();
    for second in 1..=14 {
        second_out(&mut qos, 10, 1.0, 2.95);
        if qos.take_restart_request(DISPLAY) {
            recreate(&mut qos);
            restarts.push(second);
        }
    }
    assert_eq!(restarts.len(), 1, "{restarts:?}");
    let out = BASE_KBPS * qos.ratio * 2.95;
    assert!((out - 11_000.0).abs() < 300.0, "{out} kbps out");
}

#[test]
fn an_encoder_that_cannot_change_is_sent_back_at_once_only_once_in_a_while() {
    let mut qos = restart_only_session();
    settle(&mut qos);
    // The path fell short and came back: the encoder is created again for what it carried
    // meanwhile five seconds on.
    restarted_down(&mut qos);
    let first = qos.ratio();
    arrived(&mut qos, 400, 12, 20_000.0);
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_at(&mut qos, 10, 1.0);
        seconds += 1;
        assert!(seconds < 12);
    }
    recreate(&mut qos);
    assert!(qos.ratio() > first * 1.2, "{} after {first}", qos.ratio());
    // Ten seconds later it falls short again, and its queue leaves as fast: a path that comes
    // and goes. The encoder stays where it was brought to, and tries for more after the wait it
    // always had, not at once.
    for _ in 0..10 {
        second_at(&mut qos, 10, 1.0);
    }
    let share = 10.0 / (BASE_KBPS * qos.ratio() / 1000.0);
    between(&mut qos, 500, 300, share);
    between(&mut qos, 500, 850, share);
    second(&mut qos, 900, share, 1.0);
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    let down = qos.ratio();
    arrived(&mut qos, 400, 12, 11_000.0);
    for _ in 0..20 {
        second_at(&mut qos, 10, 1.0);
        assert!(!qos.take_restart_request(DISPLAY));
        assert_eq!(qos.ratio(), down);
    }
}

#[test]
fn a_cut_the_late_replies_confirm_is_asked_how_fast_its_queue_leaves_as_well() {
    let mut qos = session(3.5);
    settle(&mut qos);
    // Found the way it always was, by the replies the delay is taken from: a second apart,
    // and no probes between them.
    for delay in [1100, 2200, 3300] {
        if !qos.capacity.has_ceiling() {
            second(&mut qos, delay, 10.0 / 21.0, 1.0);
        }
    }
    assert!(qos.capacity.has_ceiling());
    assert!(BASE_KBPS * allowed(&mut qos) < 9_000.0);
    // Then the path carries the stream again: what was behind that reply arrives within half
    // a second. With the two seconds the cut was made on, 13.2 Mbps.
    arrived(&mut qos, 500, 12, 20_000.0);
    let kbps = BASE_KBPS * allowed(&mut qos);
    assert!((10_800.0..=11_600.0).contains(&kbps), "{kbps} kbps");
}

/// One second of `fps` frames, `blocked(i)` saying which of them the window held up (for
/// `wait_ms` each), then the second's rates with `delivered_kbps` acknowledged.
fn alternating_second(
    qos: &mut VideoQoS,
    fps: u64,
    wait_ms: u64,
    blocked: impl Fn(u64) -> bool,
    delivered_kbps: f32,
) {
    for i in 0..fps {
        qos.advance_ms(1000 / fps);
        sync(qos);
        let held = blocked(i);
        if held {
            qos.record_window_wait(DISPLAY, Duration::from_millis(wait_ms));
        }
        qos.record_window_frame(DISPLAY, held);
    }
    qos.update_display_rates_with_ack(
        DISPLAY,
        400_000,
        fps as usize,
        Duration::ZERO,
        Duration::from_secs(1),
        Some(delivered_kbps),
    );
    sync(qos);
}

/// Seconds until the first cut, with 3 Mbps acknowledged against the 7.2 Mbps target.
fn seconds_to_first_cut(fps: u64, wait_ms: u64, blocked: impl Fn(u64) -> bool + Copy) -> usize {
    let mut qos = session(7200.0 / BASE_KBPS);
    let before = qos.ratio();
    for second in 1..=5 {
        alternating_second(&mut qos, fps, wait_ms, blocked, 3_000.0);
        if qos.ratio() < before {
            return second;
        }
    }
    panic!("never cut, ratio {}", qos.ratio());
}

#[test]
fn ack_window_cuts_when_blocked_and_unblocked_frames_alternate() {
    // Every other frame at 22 fps, 40 ms each: 440 ms waited, half the frames held up.
    assert!(seconds_to_first_cut(22, 40, |i| i % 2 == 0) <= 2);
    // 70% of the frames at 30 fps, 20 ms each: 420 ms waited.
    assert!(seconds_to_first_cut(30, 20, |i| i % 10 < 7) <= 2);
}

#[test]
fn ack_window_alternating_with_random_loss_delivering_the_target_does_not_cut() {
    let mut qos = session(7200.0 / BASE_KBPS);
    let before = qos.ratio();
    for _ in 0..10 {
        alternating_second(&mut qos, 24, 40, |i| i % 2 == 0, 7200.0 * 0.95);
    }
    assert_eq!(qos.ratio(), before);
    assert!(!qos.capacity.has_ceiling());
}

#[test]
fn ack_window_isolated_blocking_does_not_cut() {
    let mut qos = session(7200.0 / BASE_KBPS);
    let before = qos.ratio();
    for _ in 0..10 {
        // Three held-up frames of 25, a few ms each, with little delivered.
        alternating_second(&mut qos, 25, 20, |i| i % 8 == 0 && i < 24, 3_000.0);
    }
    assert_eq!(qos.ratio(), before);
}

/// The restart-only encoder of the field test: target 7.2 Mbps, 22 fps.
fn restart_only_at_7_2_mbps() -> VideoQoS {
    let mut qos = session(7200.0 / BASE_KBPS);
    qos.set_support_changing_quality(DISPLAY, false);
    qos.set_restartable(DISPLAY, true);
    qos.set_encoder_hardware(DISPLAY, true, 60);
    qos
}

/// A restart-only display (VAAPI) at 7.2 Mbps, as `alternating_second` drives it, with the
/// once-a-second step of the controller after each second. Returns the seconds until a restart
/// was asked for, and the ratio it asked for.
fn restart_after_window(delivered_kbps: f32, blocked: impl Fn(u64) -> bool + Copy) -> Option<(f32, f32)> {
    let mut qos = restart_only_at_7_2_mbps();
    // The encoder has run for a while: no restart is held off for being created a moment ago.
    qos.advance_ms(30_000);
    let before = qos.ratio();
    for second in 1..=5 {
        alternating_second(&mut qos, 22, 40, blocked, delivered_kbps);
        qos.update_display_data(DISPLAY, 22);
        if qos.take_restart_request(DISPLAY) {
            return Some((second as f32, qos.ratio() / before));
        }
    }
    None
}

#[test]
fn restart_only_encoder_is_restarted_lower_by_the_window_signal() {
    // 22 fps, every other frame held up: the ACKs carry 3 of 7.2 Mbps.
    let (seconds, ratio) = restart_after_window(3_000.0, |i| i % 2 == 0).expect("no restart");
    eprintln!("SIM restart after {seconds} s, ratio x{ratio}");
    assert!(seconds <= 3.0, "{seconds} s");
    assert!(ratio < 0.7 && ratio > 0.2, "ratio factor {ratio}");
}

#[test]
fn restart_only_encoder_is_not_restarted_when_the_acks_carry_the_target() {
    assert_eq!(restart_after_window(7200.0 * 0.95, |i| i % 2 == 0), None);
}

#[test]
fn restart_only_encoder_without_a_window_signal_is_as_before() {
    // Never held up: nothing to say, with a fully good path.
    assert_eq!(restart_after_window(3_000.0, |_| false), None);
    // A signal that is stale is not taken: it expires after 1.5 s.
    let mut qos = restart_only_at_7_2_mbps();
    qos.window_signal = Some((qos.now(), 3_000.0));
    qos.advance_ms(2000);
    assert_eq!(qos.fresh_window_signal(), None);
    qos.update_display_data(DISPLAY, 22);
    assert!(!qos.take_restart_request(DISPLAY));
}

/// Seconds of a quiet encoder: `fps` frames a second, `held(second, i)` of them held up by the
/// window for 50 ms each, with 3 Mbps acknowledged against the 7.2 Mbps nominal.
fn quiet_seconds(qos: &mut VideoQoS, seconds: u64, fps: u64, held: impl Fn(u64, u64) -> bool) -> bool {
    for second in 0..seconds {
        alternating_second(qos, fps, 50, |i| held(second, i), 3_000.0);
        qos.update_display_data(DISPLAY, fps as usize);
        if qos.take_restart_request(DISPLAY) {
            return true;
        }
    }
    false
}

#[test]
fn a_still_screen_with_every_frame_held_by_a_keyframe_does_not_cut() {
    for fps in [2, 5] {
        let mut qos = session(7200.0 / BASE_KBPS);
        let before = qos.ratio();
        quiet_seconds(&mut qos, 10, fps, |_, _| true);
        assert_eq!(qos.ratio(), before, "VBR at {fps} fps");
        let mut qos = restart_only_at_7_2_mbps();
        qos.advance_ms(30_000);
        assert!(!quiet_seconds(&mut qos, 10, fps, |_, _| true), "restart-only at {fps} fps");
    }
}

#[test]
fn one_large_keyframe_holding_three_frames_does_not_cut() {
    let first_three = |second: u64, i: u64| second == 0 && i < 3;
    let mut qos = session(7200.0 / BASE_KBPS);
    let before = qos.ratio();
    quiet_seconds(&mut qos, 10, 30, first_three);
    assert_eq!(qos.ratio(), before);
    let mut qos = restart_only_at_7_2_mbps();
    qos.advance_ms(30_000);
    assert!(!quiet_seconds(&mut qos, 10, 30, first_three));
}

#[test]
fn subscription_topology_forgets_a_learned_window_ceiling_and_suppresses_measurement() {
    for restart_only in [false, true] {
        for separate_viewers in [false, true] {
            let mut qos = if restart_only {
                restart_only_at_7_2_mbps()
            } else {
                session(7200.0 / BASE_KBPS)
            };
            qos.advance_ms(30_000);
            window_second(&mut qos, 500, Some(3_000.0));
            if restart_only {
                qos.update_display_data(DISPLAY, 60);
                assert!(qos.take_restart_request(DISPLAY));
                recreate(&mut qos);
            }
            assert!(qos.capacity.has_ceiling());
            let down = qos.ratio();
            assert!(down < 7200.0 / BASE_KBPS);
            qos.video_subscriptions_changed(qos.now(), false);
            assert!(!qos.capacity.has_ceiling());
            assert_eq!(qos.ratio_for_creation(), down);
            assert_eq!(qos.max_ratio(), 7200.0 / BASE_KBPS);
            assert_eq!(qos.pace_kbps(), None);

            // Fork: the registry has two subscriptions before its second encoder exists.
            for _ in 0..3 {
                window_second(&mut qos, 500, Some(100.0));
                between(&mut qos, 500, 300, 0.1);
                between(&mut qos, 500, 850, 0.1);
                qos.update_display_data(DISPLAY, 60);
                assert_eq!(qos.ratio(), down);
                assert!(!qos.capacity.has_ceiling());
                assert!(!qos.take_restart_request(DISPLAY));
                assert_eq!(qos.fresh_window_signal(), None);
            }
            if separate_viewers {
                qos.users.insert(2, qos.users[&1].clone());
            }
            qos.new_display("second".to_owned());
            qos.set_support_changing_quality("second", !restart_only);
            qos.set_restartable("second", restart_only);
            qos.set_encoder_hardware("second", restart_only, 60);
            window_second(&mut qos, 500, Some(100.0));
            between(&mut qos, 500, 300, 0.1);
            between(&mut qos, 500, 850, 0.1);
            qos.update_display_data(DISPLAY, 60);
            assert_eq!(qos.ratio(), down);
            assert!(!qos.capacity.has_ceiling());
            assert!(!qos.take_restart_request(DISPLAY));
            assert!(!qos.take_restart_request("second"));
            qos.remove_display("second");
            qos.users.remove(&2);
            let returned_at = qos.now();
            qos.video_subscriptions_changed(returned_at, true);
            assert_eq!(qos.ratio_for_creation(), down);
            assert_eq!(qos.fresh_window_signal(), None);
            qos.advance_ms(5_000);
            window_second(&mut qos, 500, Some(100.0));
            if restart_only {
                qos.update_display_data(DISPLAY, 60);
                assert!(qos.take_restart_request(DISPLAY));
            }
            assert!(qos.capacity.has_ceiling());
            assert!(qos.ratio() < down);
            qos.video_subscriptions_changed(returned_at, true);
            assert!(qos.capacity.has_ceiling(), "a delayed duplicate notification");
        }
    }
}

#[test]
fn subscription_return_requires_wholly_fresh_ack_and_probe_intervals() {
    for restart_only in [false, true] {
        let mut qos = if restart_only {
            restart_only_at_7_2_mbps()
        } else {
            session(7200.0 / BASE_KBPS)
        };
        qos.advance_ms(30_000);
        window_second(&mut qos, 500, Some(3_000.0));
        between(&mut qos, 500, 300, 0.1);
        qos.video_subscriptions_changed(qos.now(), false);
        qos.video_subscriptions_changed(qos.now(), true);
        let before = qos.ratio();
        qos.update_display_data(DISPLAY, 60);
        assert_eq!(qos.ratio(), before);
        assert!(!qos.take_restart_request(DISPLAY));
        assert!(!qos.capacity.has_ceiling());

        // Fork: this ACK second straddles the boundary despite ending after it.
        qos.advance_ms(700);
        qos.record_window_wait(DISPLAY, Duration::from_millis(700));
        for _ in 0..10 {
            qos.record_window_frame(DISPLAY, true);
        }
        qos.update_display_rates_with_ack(
            DISPLAY,
            800_000,
            60,
            Duration::ZERO,
            Duration::from_secs(1),
            Some(100.0),
        );
        qos.update_display_data(DISPLAY, 60);
        assert_eq!(qos.ratio(), before);
        assert!(!qos.take_restart_request(DISPLAY));
        assert_eq!(qos.fresh_window_signal(), None);
        assert!(!qos.capacity.has_ceiling());

        // Fork: 1.2 s since return covers the 500 ms send interval, but not its 850 ms delay.
        between(&mut qos, 500, 850, 0.1);
        between(&mut qos, 500, 850, 0.1);
        qos.update_display_data(DISPLAY, 60);
        assert_eq!(qos.ratio(), before);
        assert!(!qos.take_restart_request(DISPLAY));
        assert!(!qos.capacity.has_ceiling(), "only one wholly fresh probe");
        between(&mut qos, 500, 850, 0.1);
        if restart_only {
            qos.update_display_data(DISPLAY, 60);
            assert!(qos.take_restart_request(DISPLAY));
        }
        assert!(qos.capacity.has_ceiling());
        assert!(qos.ratio() < before);
    }
}

#[test]
fn vaapi_recreation_keeps_the_ceiling_and_topology_keeps_its_creation_cooldown() {
    let mut qos = restart_only_at_7_2_mbps();
    qos.advance_ms(30_000);
    window_second(&mut qos, 500, Some(3_000.0));
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.take_restart_request(DISPLAY));
    let down = qos.ratio();
    recreate(&mut qos);
    assert!(qos.capacity.has_ceiling());
    assert_eq!(qos.ratio_for_creation(), down);
    qos.advance_ms(2_000);
    qos.video_subscriptions_changed(qos.now(), true);
    assert_eq!(qos.ratio_for_creation(), down);
    window_second(&mut qos, 500, Some(1_500.0));
    qos.update_display_data(DISPLAY, 60);
    assert!(!qos.take_restart_request(DISPLAY), "3.7 s since creation");
    assert!(!qos.capacity.has_ceiling());
    assert_eq!(qos.ratio(), down);
    qos.advance_ms(1_400);
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.take_restart_request(DISPLAY), "5.1 s since creation");
    assert!(qos.ratio() < down);
    let lower = qos.ratio();
    recreate(&mut qos);
    assert!(qos.capacity.has_ceiling());
    assert_eq!(qos.ratio_for_creation(), lower);
    for _ in 0..2 {
        window_second(&mut qos, 500, Some(750.0));
        qos.update_display_data(DISPLAY, 60);
        assert!(!qos.take_restart_request(DISPLAY));
        assert_eq!(qos.ratio(), lower);
        assert!(qos.capacity.has_ceiling());
    }
    window_second(&mut qos, 500, Some(750.0));
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.take_restart_request(DISPLAY), "new creation's 5 s cooldown");
    assert!(qos.ratio() < lower);
}

/// The frame rate the viewer allows, second by second: `(fps, seconds)` in turn, over and over.
fn fps_schedule(phases: &[(u32, u32)], at_s: u32) -> u32 {
    let cycle: u32 = phases.iter().map(|(_, seconds)| seconds).sum();
    let mut at = at_s % cycle;
    for (fps, seconds) in phases {
        if at < *seconds {
            return *fps;
        }
        at -= seconds;
    }
    unreachable!()
}

/// Two minutes of the simulation with an encoder that takes a new bitrate only by being created
/// again, created for `start_fps`, on a path that carries all of it, while the viewer's decoder
/// allows the frame rates of `phases`: how often the encoder was created again.
fn restarts_while_the_frame_rate_moves(start_fps: u32, phases: &[(u32, u32)]) -> u32 {
    let sc = sim::Scenario {
        name: "frame_rate_moves",
        seconds: 120,
        limit: 60,
        quality: Quality::Custom(6.0),
        abr: true,
        content: sim::Content::Video,
        encoder: sim::EncoderModel::FixedRate,
        link: sim::Link {
            capacity_kbps: vec![(0, 100_000.0)],
            wobble: 0.0,
            base_rtt_ms: 10.0,
            jitter_median_ms: 1.0,
            jitter_sigma: 0.3,
            loss_per_s: 0.0,
            stall_mean_interval_s: 0.0,
            stall_ms: (0.0, 0.0),
        },
        seed: 1,
        reports: true,
        send_buffer_kbit: None,
        source_fps: None,
        relay_cap_kbps: None,
        base_kbps: Some(2073.0),
        loop_wait: None,
        restart_only: true,
        encoder_sized_for: None,
        encoder_buffer_ms: None,
    };
    let mut qos = super::smoke::session(60, Quality::Custom(6.0));
    qos.abr_config = true;
    qos.user_auto_adjust_fps(1, start_fps);
    qos.new_display("sim".to_owned());
    qos.set_support_changing_quality("sim", false);
    qos.set_restartable("sim", true);
    qos.set_encoder_hardware("sim", true, start_fps);
    qos.ratio = 6.0;
    let report = sim::run_with_window_events(&sc, qos, &mut |now, qos| {
        if now % 1000 == 0 {
            qos.user_auto_adjust_fps(1, fps_schedule(phases, now / 1000));
        }
    });
    report.report.restarts
}

/// 36 and 60 frames a second in turn, three to five seconds each.
const SIXTY_AND_THIRTY_SIX: [(u32, u32); 6] =
    [(60, 3), (36, 4), (60, 5), (36, 3), (60, 4), (36, 5)];
/// What a viewer's decoder allowed on a VAAPI session that was created again 21 times in three
/// and a half minutes for it (2026-12-07), a few seconds each.
const AS_MEASURED: [(u32, u32); 21] = [
    (42, 5),
    (30, 10),
    (52, 10),
    (45, 5),
    (30, 6),
    (42, 8),
    (28, 7),
    (43, 12),
    (28, 15),
    (60, 5),
    (36, 5),
    (27, 14),
    (41, 22),
    (60, 5),
    (46, 5),
    (33, 16),
    (45, 5),
    (31, 5),
    (48, 5),
    (36, 5),
    (28, 5),
];

#[test]
fn a_frame_rate_that_goes_back_and_forth_does_not_create_the_encoder_again_and_again() {
    for (name, restarts) in [
        (60, &SIXTY_AND_THIRTY_SIX[..], "36/60 from 60"),
        (36, &SIXTY_AND_THIRTY_SIX[..], "36/60 from 36"),
        (60, &AS_MEASURED[..], "as measured from 60"),
        (30, &AS_MEASURED[..], "as measured from 30"),
    ]
    .map(|(start_fps, phases, name)| {
        let restarts = restarts_while_the_frame_rate_moves(start_fps, phases);
        println!("{name}: created again {restarts} times in two minutes");
        (name, restarts)
    }) {
        assert!(restarts <= 2, "{name}: created again {restarts} times");
    }
}

#[test]
fn an_encoder_created_for_too_few_frames_is_created_again_while_the_frame_rate_goes_back_and_forth()
{
    // Created for 36 while the viewer allows 60 half the time: it puts out more than its
    // bitrate then, and is created again, for 60.
    let restarts = restarts_while_the_frame_rate_moves(36, &SIXTY_AND_THIRTY_SIX);
    assert!(restarts >= 1);
}

#[test]
fn a_frame_rate_that_rose_and_stayed_is_created_again_for_in_ten_seconds() {
    let mut qos = restart_only_session();
    qos.user_custom_fps(1, 36);
    recreate(&mut qos);
    for _ in 0..40 {
        second_out_of(&mut qos, 10, 1.0, 1.0, 36);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    // Sixty from now on: an encoder created for 36 puts out 60 / 36 of its bitrate.
    qos.user_custom_fps(1, 60);
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out(&mut qos, 10, 1.0, 60.0 / 36.0);
        seconds += 1;
        assert!(seconds <= 12, "not created again for sixty");
    }
    assert!(seconds >= 9, "created again after {seconds} s");
    recreate(&mut qos);
    assert_eq!(qos.asked_fps(), 60);
}

#[test]
fn a_frame_rate_that_fell_and_stayed_is_created_again_for_in_half_a_minute() {
    let mut qos = restart_only_session();
    for _ in 0..10 {
        second_at(&mut qos, 10, 1.0);
    }
    assert!(!qos.take_restart_request(DISPLAY));
    // 36 from now on: an encoder created for 60 puts out 36 / 60 of its bitrate, which does no
    // harm; it is created again for the picture, once the frame rate has stayed down.
    qos.user_custom_fps(1, 36);
    let mut seconds = 0;
    while !qos.take_restart_request(DISPLAY) {
        second_out_of(&mut qos, 10, 1.0, 36.0 / 60.0, 36);
        seconds += 1;
        assert!(seconds <= 32, "not created again for 36");
    }
    assert!(seconds >= 29, "created again after {seconds} s");
}

#[test]
fn a_frame_rate_up_for_a_moment_does_not_create_the_encoder_again() {
    let mut qos = restart_only_session();
    qos.user_custom_fps(1, 36);
    recreate(&mut qos);
    for _ in 0..40 {
        second_out_of(&mut qos, 10, 1.0, 1.0, 36);
    }
    qos.user_custom_fps(1, 60);
    for _ in 0..4 {
        second_out(&mut qos, 10, 1.0, 60.0 / 36.0);
    }
    qos.user_custom_fps(1, 36);
    for _ in 0..60 {
        second_out_of(&mut qos, 10, 1.0, 1.0, 36);
    }
    assert!(!qos.take_restart_request(DISPLAY));
}

/// `seconds` of the viewer allowing the frame rates of `phases` in turn, the encoder created
/// again whenever it is asked to be: the frame rates it was created again for.
fn created_again_for(qos: &mut VideoQoS, phases: &[(u32, u32)], seconds: u32) -> Vec<u32> {
    let mut created = Vec::new();
    for at in 0..seconds {
        let fps = fps_schedule(phases, at);
        qos.user_custom_fps(1, fps);
        // An encoder created for another frame rate puts out its bitrate in that proportion.
        let encoder = qos.displays[DISPLAY].fps;
        second_out_of(qos, 10, 1.0, fps as f32 / encoder as f32, fps as usize);
        if qos.take_restart_request(DISPLAY) {
            recreate(qos);
            created.push(qos.asked_fps());
        }
    }
    created
}

#[test]
fn an_encoder_is_created_again_for_the_most_allowed_of_late_and_not_for_each_step_up() {
    let mut qos = restart_only_session();
    qos.user_custom_fps(1, 30);
    recreate(&mut qos);
    assert!(created_again_for(&mut qos, &[(30, 1)], 40).is_empty());
    // 40 and 60 in turn, both more than an encoder created for 30 is fit for: created again
    // once, for 60, and not first for 40 and then for 60.
    let created = created_again_for(&mut qos, &[(40, 4), (60, 3), (40, 5), (60, 4)], 120);
    assert_eq!(created, [60]);
}

#[test]
fn a_frame_rate_that_falls_back_and_forth_does_not_create_the_encoder_again() {
    let mut qos = restart_only_session();
    // 50 of the 60 the encoder was created for: within reach.
    assert!(created_again_for(&mut qos, &[(50, 1)], 40).is_empty());
    // 40 and 50 in turn: the encoder puts out less than its bitrate at 40, which does no harm,
    // and never for half a minute on end.
    let created = created_again_for(&mut qos, &[(40, 4), (50, 3), (40, 5), (50, 4)], 120);
    assert!(created.is_empty(), "{created:?}");
}

/// The path to the viewer of a VAAPI session at 300 % (7.2 Mbps real at 720p, as measured on
/// 2026-12-10) carries `capacity_kbps` from each moment on: the run, with the in-flight window
/// and the ACKs as the video loop has them.
fn vaapi_on_path(
    capacity_kbps: Vec<(u32, f64)>,
    seconds: u32,
    sized_for: Option<f64>,
) -> sim::WindowReport {
    let sc = sim::Scenario {
        name: "vaapi_on_path",
        seconds,
        limit: 60,
        quality: Quality::Custom(6.0),
        abr: true,
        content: sim::Content::Video,
        encoder: sim::EncoderModel::FixedRate,
        link: sim::Link {
            capacity_kbps,
            wobble: 0.0,
            base_rtt_ms: 10.0,
            jitter_median_ms: 1.0,
            jitter_sigma: 0.3,
            loss_per_s: 0.0,
            stall_mean_interval_s: 0.0,
            stall_ms: (0.0, 0.0),
        },
        seed: 1,
        reports: true,
        send_buffer_kbit: None,
        source_fps: None,
        relay_cap_kbps: None,
        base_kbps: Some(1000.0),
        loop_wait: None,
        restart_only: true,
        encoder_sized_for: sized_for,
        encoder_buffer_ms: None,
    };
    let mut qos = super::smoke::session(60, Quality::Custom(6.0));
    qos.abr_config = true;
    qos.new_display("sim".to_owned());
    qos.set_support_changing_quality("sim", false);
    qos.set_restartable("sim", true);
    qos.set_encoder_hardware("sim", true, 60);
    qos.ratio = 6.0;
    sim::run_with_window(&sc, qos)
}

/// The ratios the encoder was created with, and when, from `from_ms` on.
fn created_with(report: &sim::WindowReport, from_ms: u32) -> Vec<(u32, f32)> {
    let mut created: Vec<(u32, f32)> = Vec::new();
    let mut last = None;
    for &(at, _, _, ratio) in &report.report.trace {
        if last != Some(ratio) {
            if at >= from_ms {
                created.push((at, ratio));
            }
            last = Some(ratio);
        }
    }
    created
}

/// The cuts among `created_with`: each time the encoder was created again lower than it was.
fn cuts(created: &[(u32, f32)]) -> usize {
    created
        .windows(2)
        .filter(|pair| pair[1].1 < pair[0].1)
        .count()
}

/// When the encoder was first created at the viewer's target again, among `created_with`.
fn back_at_target(created: &[(u32, f32)]) -> Option<u32> {
    created
        .iter()
        .find(|(_, ratio)| *ratio >= 6.0)
        .map(|(at, _)| *at)
}

#[test]
fn an_encoder_cut_for_a_short_narrowing_is_not_cut_again_by_the_ceiling_it_left() {
    // The encoder puts out twice its nominal bitrate (its frames sized for thirty, at sixty) and
    // the path is narrowed for three seconds, from 30 s on: cut, then not once more after the
    // path opens again, where before it was cut again for what it was cut to.
    let r = vaapi_on_path(
        vec![(0, 100_000.0), (30_000, 1_500.0), (33_000, 100_000.0)],
        240,
        Some(30.0),
    );
    let created = created_with(&r, 29_000);
    assert_eq!(cuts(&created), 0, "{created:?}");
    assert!(created[0].1 < 1.0, "{created:?}");
    // Fresh evidence permits bounded steps back within 35 seconds of the narrowing ending.
    assert!(
        back_at_target(&created).is_some_and(|at| at <= 68_000),
        "{created:?}"
    );
    // Narrowed to 3 Mbps: the cut that follows in the first second the window is open again
    // stays (the path has carried more than its ceiling for a second only), not the next one.
    let r = vaapi_on_path(
        vec![(0, 100_000.0), (30_000, 3_000.0), (33_000, 100_000.0)],
        240,
        Some(30.0),
    );
    let created = created_with(&r, 29_000);
    assert_eq!(cuts(&created), 1, "{created:?}");
    assert!(
        back_at_target(&created).is_some_and(|at| at <= 68_000),
        "{created:?}"
    );
}

#[test]
fn an_encoder_on_a_path_still_narrow_is_still_cut_to_what_it_carries() {
    for sized_for in [None, Some(45.0), Some(30.0)] {
        for kbps in [3_000.0, 5_000.0] {
            let r = vaapi_on_path(vec![(0, 100_000.0), (30_000, kbps)], 240, sized_for);
            let created = created_with(&r, 29_000);
            // Cut, and soon cut again while it puts out more than the path settles at.
            assert!(
                created.len() >= 2 && created[1].0 < 45_000 && created[1].1 < created[0].1,
                "{sized_for:?} {kbps}: {created:?}"
            );
            // 350, not 300: a fast try that failed is tried again once an ordinary step has held,
            // which on a path that stays narrow costs at most one more cut in these 240 s (sized
            // for 45 at 3 Mbps: 282 -> 315 ms, the longest delay unchanged at 580 ms), and saves
            // a whole ordinary wait where the loss that failed it is gone.
            assert!(
                r.report.queue_p95_ms < 350,
                "{sized_for:?} {kbps}: queue p95 {} ms",
                r.report.queue_p95_ms
            );
        }
    }
    // Opened from 2 to 6 Mbps, still under what the encoder put out: the second second over the
    // ceiling does not come before the cut that the encoder still needs (one second would).
    let r = vaapi_on_path(
        vec![(0, 100_000.0), (30_000, 2_000.0), (33_000, 6_000.0)],
        240,
        Some(45.0),
    );
    let created = created_with(&r, 29_000);
    assert!(
        created.len() >= 2 && created[1].0 < 40_000 && created[1].1 < created[0].1,
        "{created:?}"
    );
}

/// Cut by the window to a path of 3 Mbps and created again, the encoder then putting out half
/// again what it was brought down to (as VAAPI's H.264 does at a lower bitrate); then seconds
/// in which the ACKs carry `delivered_kbps`, more than the ceiling, the window held up for
/// `wait_ms` of each: whether the ceiling is still there, and whether the encoder was asked to be
/// created again.
fn over_the_ceiling(wait_ms: u64, delivered_kbps: f32) -> (bool, bool) {
    let mut qos = restart_only_at_7_2_mbps();
    qos.advance_ms(30_000);
    window_second(&mut qos, 500, Some(3_000.0));
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    let ratio = qos.ratio();
    qos.store_bitrate_at(ratio, (BASE_KBPS * ratio * 1.5) as u32);
    assert!(qos.capacity.has_ceiling());
    for _ in 0..4 {
        window_second(&mut qos, wait_ms, Some(delivered_kbps));
        qos.store_bitrate_at(ratio, (BASE_KBPS * ratio * 1.5) as u32);
        qos.update_display_data(DISPLAY, 60);
        if qos.take_restart_request(DISPLAY) {
            return (qos.capacity.has_ceiling(), true);
        }
    }
    (qos.capacity.has_ceiling(), false)
}

#[test]
fn a_path_that_carries_more_than_its_ceiling_with_the_window_open_lets_go_of_it() {
    // The window open: the narrowing is gone, the ceiling with it, and the encoder is not cut
    // for it once more.
    assert_eq!(over_the_ceiling(0, 6_000.0), (false, false));
    // The window held up all the while: the path carries more than it did, but not what is sent;
    // the ceiling holds, and the encoder is brought under it.
    assert_eq!(over_the_ceiling(500, 6_000.0), (true, true));
}

fn restart_recovery_second(
    qos: &mut VideoQoS,
    ack_share: Option<f32>,
    queue_ms: Option<u32>,
    wait_ms: u64,
    frames: usize,
) {
    restart_recovery_second_measured(
        qos,
        Duration::from_secs(1),
        ack_share,
        queue_ms,
        wait_ms,
        frames,
    );
}

/// As `restart_recovery_second`, with the video loop's own measure of the second, which may be
/// a little off the controller's clock.
fn restart_recovery_second_measured(
    qos: &mut VideoQoS,
    elapsed: Duration,
    ack_share: Option<f32>,
    queue_ms: Option<u32>,
    wait_ms: u64,
    frames: usize,
) {
    qos.advance_ms(1000);
    let nominal = qos.bitrate() as f32;
    let bytes = (nominal * 125.0) as usize;
    if let Some(queue_ms) = queue_ms {
        qos.user_delivery(
            1,
            bytes as u64,
            Duration::from_secs(1),
            Duration::from_secs(1),
            10 + queue_ms,
        );
        qos.user_network_delay(1, 10 + queue_ms);
    }
    qos.record_window_wait(DISPLAY, Duration::from_millis(wait_ms));
    qos.update_display_rates_with_ack(
        DISPLAY,
        bytes,
        frames,
        Duration::ZERO,
        elapsed,
        ack_share.map(|share| nominal * share),
    );
    qos.update_display_data(DISPLAY, frames);
}

fn restart_recovery_at(ratio: f32) -> VideoQoS {
    let mut qos = restart_only_at_7_2_mbps();
    qos.user_image_quality(1, 300 << 8);
    qos.ratio = 6.0;
    sync(&mut qos);
    qos.advance_ms(30_000);
    qos.user_network_delay(1, 10);
    window_second(&mut qos, 600, Some(3_000.0));
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.take_restart_request(DISPLAY));
    // The hardware's creation result is supplied just as in the nonlinear-output tests.
    qos.ratio = ratio;
    recreate(&mut qos);
    qos.path_changed(1);
    qos
}

#[test]
fn restart_fast_recovery_needs_three_complete_seconds_at_each_new_rate() {
    for start in [0.10, 0.49, 1.03] {
        let mut qos = restart_recovery_at(start);
        let began = qos.now();
        let mut created = began;
        while qos.ratio() < 6.0 {
            let before = qos.ratio();
            for second in 1..=5 {
                restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
                let asked = qos.take_restart_request(DISPLAY);
                assert_eq!(asked, second == 5, "{start}: second {second}");
                if asked {
                    assert!(qos.now().duration_since(created) >= Duration::from_secs(5));
                    assert!((qos.ratio() - (before * 3.0).min(6.0)).abs() < 0.001);
                    created = qos.now();
                    recreate(&mut qos);
                } else {
                    assert_eq!(qos.ratio(), before);
                }
            }
        }
        assert!(qos.now().duration_since(began) <= Duration::from_secs(20));
    }
}

fn restart_floor_oversend_second(qos: &mut VideoQoS, delivered_kbps: Option<f32>) {
    for frame in 0..40 {
        qos.advance_ms(25);
        qos.record_window_frame(DISPLAY, frame < 10);
    }
    qos.user_delivery(
        1,
        50_000,
        Duration::from_secs(1),
        Duration::from_secs(1),
        10,
    );
    qos.user_network_delay(1, 10);
    qos.record_window_wait(DISPLAY, Duration::from_millis(350));
    qos.update_display_rates_with_ack(
        DISPLAY,
        50_000,
        40,
        Duration::ZERO,
        Duration::from_secs(1),
        delivered_kbps,
    );
    qos.update_display_data(DISPLAY, 40);
}

#[test]
fn restart_floor_oversend_recovers_despite_its_nominal_window() {
    let mut qos = restart_recovery_at(0.10);
    qos.store_bitrate_at(0.10, 200);
    for second in 1..=5 {
        restart_floor_oversend_second(&mut qos, Some(400.0));
        assert_eq!(qos.take_restart_request(DISPLAY), second == 5);
        assert!((qos.ratio() - if second == 5 { 0.30 } else { 0.10 }).abs() < 0.001);
    }
}

#[test]
fn restart_floor_oversend_can_also_take_the_ordinary_step() {
    let mut qos = restart_recovery_at(0.10);
    qos.store_bitrate_at(0.10, 200);
    for second in 1..=30 {
        restart_floor_oversend_second(&mut qos, Some(250.0));
        assert_eq!(qos.take_restart_request(DISPLAY), second == 30);
        assert!((qos.ratio() - if second == 30 { 0.15 } else { 0.10 }).abs() < 0.001);
    }
}

#[test]
fn restart_floor_window_still_blocks_without_fresh_oversend_acks() {
    for delivered in [Some(100.0), Some(249.0), None] {
        let mut qos = restart_recovery_at(0.10);
        qos.store_bitrate_at(0.10, 200);
        restart_floor_oversend_second(&mut qos, Some(400.0));
        assert!(!qos.take_restart_request(DISPLAY));
        for _ in 0..35 {
            restart_floor_oversend_second(&mut qos, delivered);
            assert!(!qos.take_restart_request(DISPLAY));
            assert_eq!(qos.ratio(), 0.10);
        }
    }
}

#[test]
fn restart_fast_recovery_counts_seconds_measured_a_little_longer_than_they_came() {
    // In the field the video loop's second came out up to a millisecond longer than the time
    // between two of them on the controller's clock, and half the healthy seconds broke the run.
    for extra_us in [300, 900, 50_000] {
        let mut qos = restart_recovery_at(0.49);
        qos.advance_ms(5_000);
        for second in 1..=3 {
            restart_recovery_second_measured(
                &mut qos,
                Duration::from_secs(1) + Duration::from_micros(extra_us),
                Some(1.0),
                Some(0),
                0,
                60,
            );
            assert_eq!(qos.take_restart_request(DISPLAY), second == 3, "{extra_us}: {second}");
        }
        assert!((qos.ratio() - 1.47).abs() < 0.001);
    }
}

#[test]
fn restart_fast_recovery_still_breaks_its_run_on_a_missed_second() {
    let mut qos = restart_recovery_at(0.49);
    qos.advance_ms(5_000);
    for _ in 0..2 {
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        assert!(!qos.take_restart_request(DISPLAY));
    }
    // One callback lost: the next sample comes two seconds after the last.
    qos.advance_ms(1000);
    for _ in 0..2 {
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        assert!(!qos.take_restart_request(DISPLAY));
        assert_eq!(qos.ratio(), 0.49);
    }
    restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
    assert!(qos.take_restart_request(DISPLAY));
}

#[test]
fn restart_fast_recovery_restarts_its_evidence_run_after_an_unhealthy_second() {
    for start in [0.10, 0.49, 1.03] {
        for (ack, queue, wait, frames) in [
            (None, Some(0), 0, 60),
            (Some(1.0), Some(50), 0, 60),
            (Some(1.0), Some(0), 100, 60),
            (Some(1.0), None, 0, 60),
            (Some(1.0), Some(0), 0, 1),
            (Some(3.0), Some(0), 0, 60),
        ] {
            let mut qos = restart_recovery_at(start);
            qos.advance_ms(5_000);
            for _ in 0..2 {
                restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
                assert!(!qos.take_restart_request(DISPLAY));
            }
            restart_recovery_second(&mut qos, ack, queue, wait, frames);
            assert!(!qos.take_restart_request(DISPLAY));
            for _ in 0..2 {
                restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
                assert!(!qos.take_restart_request(DISPLAY));
                assert_eq!(qos.ratio(), start);
            }
            restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
            assert!(qos.take_restart_request(DISPLAY));
            assert!(qos.ratio() <= start * 3.0);
        }
    }
}

#[test]
fn restart_fast_recovery_does_not_count_seconds_the_window_limited_with_short_waits() {
    // Frames held up by the window without one long wait: limited all the same, and no evidence
    // that the path keeps up.
    let mut qos = restart_recovery_at(0.49);
    qos.advance_ms(5_000);
    restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
    assert!(!qos.take_restart_request(DISPLAY));
    for _ in 0..2 {
        qos.advance_ms(500);
        for _ in 0..60 {
            qos.record_window_frame(DISPLAY, true);
        }
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        assert!(!qos.take_restart_request(DISPLAY));
        assert_eq!(qos.ratio(), 0.49);
    }
    for _ in 0..2 {
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        assert!(!qos.take_restart_request(DISPLAY));
        assert_eq!(qos.ratio(), 0.49);
    }
    restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
    assert!(qos.take_restart_request(DISPLAY));
}

#[test]
fn failed_fast_recovery_including_a_try_at_target_keeps_the_growing_wait() {
    for start in [0.49, 2.1] {
        let mut qos = restart_recovery_at(start);
        for _ in 0..5 {
            restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        }
        assert!(qos.take_restart_request(DISPLAY));
        assert_eq!(qos.ratio(), (start * 3.0).min(6.0));
        recreate(&mut qos);
        for wait in [60, 120] {
            qos.advance_ms(5_000);
            let high = qos.ratio();
            window_second(&mut qos, 600, Some(300.0));
            qos.update_display_data(DISPLAY, 60);
            assert!(qos.take_restart_request(DISPLAY));
            assert!(qos.ratio() < high);
            recreate(&mut qos);
            qos.path_changed(1);
            let low = qos.ratio();
            for second in 1..wait {
                restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
                assert!(
                    !qos.take_restart_request(DISPLAY),
                    "{start}: {second} of {wait}"
                );
                assert_eq!(qos.ratio(), low);
            }
            restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
            assert!(
                qos.take_restart_request(DISPLAY),
                "ordinary try after {wait} s"
            );
            assert!((qos.ratio() - low * 1.5).abs() < 0.001);
            recreate(&mut qos);
        }
    }
}

#[test]
fn forgetting_the_ceiling_does_not_skip_a_failed_fast_recoverys_wait() {
    let mut qos = restart_recovery_at(0.49);
    for _ in 0..5 {
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
    }
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    qos.advance_ms(5_000);
    window_second(&mut qos, 600, Some(300.0));
    qos.update_display_data(DISPLAY, 60);
    assert!(qos.take_restart_request(DISPLAY));
    recreate(&mut qos);
    let low = qos.ratio();
    let nominal = qos.bitrate();
    let since_cut = qos.now();
    // The encoder carries more than the old ceiling without raising the requested ratio.
    qos.store_bitrate_at(low, nominal * 2);
    for _ in 0..2 {
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        assert!(!qos.take_restart_request(DISPLAY));
    }
    assert!(!qos.capacity.has_ceiling());
    qos.store_bitrate_at(low, nominal);
    while qos.now().duration_since(since_cut) < Duration::from_secs(59) {
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        assert!(!qos.take_restart_request(DISPLAY));
        assert_eq!(qos.ratio(), low);
    }
    restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
    assert!(qos.take_restart_request(DISPLAY));
    assert!((qos.ratio() - low * 1.5).abs() < 0.001);
    recreate(&mut qos);
    // That ordinary step held for as long as a fast one asks: the path carries more than when the
    // fast try failed (as when the loss that failed it is gone), and fast steps resume at once
    // instead of after another ordinary wait.
    for second in 1..=5 {
        restart_recovery_second(&mut qos, Some(1.0), Some(0), 0, 60);
        assert_eq!(qos.take_restart_request(DISPLAY), second == 5);
    }
    assert!((qos.ratio() - low * 1.5 * 3.0).abs() < 0.001);
}

/// Five healthy seconds, at the last of which a fast step is taken, to three times the ratio.
/// Returns the instant of the step.
fn restart_fast_step(qos: &mut VideoQoS) -> Instant {
    let before = qos.ratio();
    for second in 1..=5 {
        restart_recovery_second(qos, Some(1.0), Some(0), 0, 60);
        assert_eq!(qos.take_restart_request(DISPLAY), second == 5, "second {second}");
    }
    assert!((qos.ratio() - before * 3.0).abs() < 0.001);
    let at = qos.now();
    recreate(qos);
    at
}

/// The fast step just taken meets congestion before the encoder may be created again (in the
/// field, 2 s after it): it fails without a cut, and the stream stays where it took it.
fn restart_fast_step_fails_without_a_cut(qos: &mut VideoQoS) {
    let tried = qos.ratio();
    window_second(qos, 600, Some(100.0));
    qos.update_display_data(DISPLAY, 60);
    assert!(!qos.take_restart_request(DISPLAY));
    assert_eq!(qos.ratio(), tried);
}

/// Healthy seconds until an ordinary step, which is to come `wait` after `since`.
fn restart_ordinary_step_after(qos: &mut VideoQoS, since: Instant, wait: Duration) {
    let before = qos.ratio();
    while !qos.take_restart_request(DISPLAY) {
        assert!(qos.now().duration_since(since) < wait + Duration::from_secs(2));
        restart_recovery_second(qos, Some(1.0), Some(0), 0, 60);
    }
    assert!(qos.now().duration_since(since) >= wait);
    assert!((qos.ratio() - before * 1.5).abs() < 0.001);
    recreate(qos);
}

#[test]
fn an_ordinary_step_ends_a_fast_try_that_failed_without_a_cut() {
    let wait = Duration::from_secs(30);
    let mut qos = restart_recovery_at(0.10);
    let tried = restart_fast_step(&mut qos);
    restart_fast_step_fails_without_a_cut(&mut qos);
    // No cut, no longer wait: the first ordinary step comes the first wait after the try.
    restart_ordinary_step_after(&mut qos, tried, wait);
    // That step held for as long as a fast one asks: the stream is no longer where the failed
    // try took it, and fast steps resume. In the field they waited for one more ordinary step.
    let tried = restart_fast_step(&mut qos);
    // One more that fails without a cut holds them off again, though the ordinary step before
    // it held: the stream is where this try took it.
    restart_fast_step_fails_without_a_cut(&mut qos);
    restart_ordinary_step_after(&mut qos, tried, wait);
}

#[test]
fn a_single_ack_peak_on_a_permanently_narrow_path_does_not_restart_fast_recovery() {
    for peak in [false, true] {
        let mut path = vec![(0, 100_000.0), (30_000, 1_500.0)];
        if peak {
            path.extend([(50_000, 100_000.0), (51_000, 1_500.0)]);
        }
        let report = vaapi_on_path(path, 240, Some(30.0));
        let created = created_with(&report, 29_000);
        assert!(back_at_target(&created).is_none(), "{created:?}");
        assert!(report.report.queue_p95_ms < 300);
        let raises: Vec<_> = created
            .windows(2)
            .filter(|pair| pair[1].1 > pair[0].1)
            .collect();
        assert!(!raises.is_empty(), "{created:?}");
        for pair in raises.windows(2) {
            assert!(pair[1][1].0 - pair[0][1].0 >= 60_000, "{created:?}");
        }
    }
}


