import 'dart:async';

import 'package:flutter_hbb/models/user_model.dart';
import 'package:flutter_test/flutter_test.dart';

class _FakeTimer implements Timer {
  final Duration delay;
  final void Function() _callback;
  bool _active = true;

  _FakeTimer(this.delay, this._callback);

  @override
  bool get isActive => _active;

  @override
  int get tick => 0;

  @override
  void cancel() {
    _active = false;
  }

  void fire() {
    if (!_active) return;
    _active = false;
    _callback();
  }
}

void main() {
  test('coalesces concurrent triggers into one attempt without overlap',
      () async {
    var attempts = 0;
    final completer = Completer<RecoveryOutcome>();
    final timers = <_FakeTimer>[];
    final scheduler = RecoveryScheduler(
      attempt: () {
        attempts++;
        return completer.future;
      },
      createTimer: (delay, cb) {
        final timer = _FakeTimer(delay, cb);
        timers.add(timer);
        return timer;
      },
    );

    scheduler.trigger();
    scheduler.trigger();
    scheduler.trigger();
    expect(attempts, 1);

    completer.complete(RecoveryOutcome.retry);
    await Future<void>.delayed(Duration.zero);

    expect(attempts, 1);
    expect(timers.map((t) => t.delay.inSeconds), [5]);
    expect(scheduler.isScheduled, isTrue);
  });

  test('backs off 5,10,20,40,60s, then gives the round up', () async {
    var attempts = 0;
    final timers = <_FakeTimer>[];
    final scheduler = RecoveryScheduler(
      attempt: () async {
        attempts++;
        return RecoveryOutcome.retry;
      },
      createTimer: (delay, cb) {
        final timer = _FakeTimer(delay, cb);
        timers.add(timer);
        return timer;
      },
    );

    scheduler.trigger();
    for (final expected in [5, 10, 20, 40, 60]) {
      await Future<void>.delayed(Duration.zero);
      expect(timers.last.delay.inSeconds, expected);
      timers.last.fire();
    }
    await Future<void>.delayed(Duration.zero);
    expect(attempts, 6);
    expect(timers.length, 5);
    expect(scheduler.isScheduled, isFalse);

    // A new trigger starts a new round from the first step.
    scheduler.trigger();
    await Future<void>.delayed(Duration.zero);
    expect(attempts, 7);
    expect(timers.last.delay.inSeconds, 5);
  });

  test('stops on success', () async {
    var outcome = RecoveryOutcome.retry;
    var attempts = 0;
    final timers = <_FakeTimer>[];
    final scheduler = RecoveryScheduler(
      attempt: () async {
        attempts++;
        return outcome;
      },
      createTimer: (delay, cb) {
        final timer = _FakeTimer(delay, cb);
        timers.add(timer);
        return timer;
      },
    );

    scheduler.trigger();
    await Future<void>.delayed(Duration.zero);
    expect(timers.last.delay.inSeconds, 5);
    outcome = RecoveryOutcome.done;
    timers.last.fire();
    await Future<void>.delayed(Duration.zero);
    expect(attempts, 2);
    expect(scheduler.isScheduled, isFalse);
    expect(timers.length, 1);
  });

  test('stops scheduled and in-flight retries when entering background',
      () async {
    var attempts = 0;
    Completer<RecoveryOutcome>? inFlight;
    final timers = <_FakeTimer>[];
    final scheduler = RecoveryScheduler(
      attempt: () {
        attempts++;
        inFlight = Completer<RecoveryOutcome>();
        return inFlight!.future;
      },
      createTimer: (delay, cb) {
        final timer = _FakeTimer(delay, cb);
        timers.add(timer);
        return timer;
      },
    );

    scheduler.trigger();
    expect(attempts, 1);
    inFlight!.complete(RecoveryOutcome.retry);
    await Future<void>.delayed(Duration.zero);
    expect(timers.single.isActive, isTrue);

    scheduler.setForeground(false);
    expect(timers.single.isActive, isFalse);
    expect(scheduler.isScheduled, isFalse);
    scheduler.trigger();
    expect(attempts, 1);

    // An attempt still in flight when backgrounded must not reschedule.
    scheduler.setForeground(true);
    scheduler.trigger();
    expect(attempts, 2);
    final staleAttempt = inFlight!;
    scheduler.setForeground(false);
    staleAttempt.complete(RecoveryOutcome.retry);
    await Future<void>.delayed(Duration.zero);
    expect(scheduler.isScheduled, isFalse);
    expect(timers, hasLength(1));
  });
}
