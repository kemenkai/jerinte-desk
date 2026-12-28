import 'dart:async';

import 'package:flutter/services.dart';
import 'package:flutter_hbb/models/android_input_capture.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  late List<String> log;
  CapturedMouse mouse([String tag = '']) => CapturedMouse(
        move: (dx, dy) => log.add('${tag}move $dx $dy'),
        button: (b, down) => log.add('$tag${down ? 'down' : 'up'} $b'),
        wheel: (x, y) => log.add('${tag}wheel $x $y'),
      );

  setUp(() => log = []);

  test('a press is sent after the move that came with it', () {
    mouse().onEvent(3, -2, 1, 0, 0);
    expect(log, ['move 3.0 -2.0', 'down 1']);
  });

  test('only buttons that changed are sent', () {
    final m = mouse();
    m.onEvent(0, 0, 1, 0, 0);
    m.onEvent(0, 0, 3, 0, 0);
    m.onEvent(1, 0, 3, 0, 0);
    m.onEvent(0, 0, 2, 0, 0);
    expect(log, ['down 1', 'down 2', 'move 1.0 0.0', 'up 1']);
  });

  test('all five buttons are known, others are not sent', () {
    mouse().onEvent(0, 0, 0x7f, 0, 0);
    expect(log, ['down 1', 'down 2', 'down 4', 'down 8', 'down 16']);
  });

  test('losing the capture releases what is held, once', () {
    final m = mouse();
    m.onEvent(0, 0, 5, 0, 0);
    log.clear();
    m.releaseAll();
    m.releaseAll();
    expect(log, ['up 1', 'up 4']);
  });

  test('parts of a wheel step add up; right is negative, up positive', () {
    final m = mouse();
    m.onEvent(0, 0, 0, 0, 0.5);
    expect(log, isEmpty);
    m.onEvent(0, 0, 0, 0, 0.5);
    m.onEvent(0, 0, 0, 1, -2);
    expect(log, ['wheel 0 1', 'wheel -1 -2']);
  });

  group('channel', () {
    const channel = MethodChannel('jerinte/input_capture');
    final messenger =
        TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger;
    late List<String> native;

    setUp(() {
      native = [];
      messenger.setMockMethodCallHandler(channel, (call) async {
        native.add('${call.method} ${call.arguments}');
        return true;
      });
    });
    tearDown(() => messenger.setMockMethodCallHandler(channel, null));

    Future<void> fromAndroid(String method, [dynamic args]) =>
        messenger.handlePlatformMessage(channel.name,
            channel.codec.encodeMethodCall(MethodCall(method, args)), (_) {});

    test('optional shortcut service check does not block ordinary keys',
        () async {
      messenger.setMockMethodCallHandler(channel, (call) async {
        if (call.method == 'key_service_enabled') {
          throw PlatformException(code: 'unavailable');
        }
        return true;
      });
      expect(await AndroidInputCapture.keyServiceEnabled(), isFalse);
      final capture = AndroidInputCapture(mouse());
      expect(await capture.enable(), isTrue);
      await capture.disable();
    });

    test('only Android confirms capture, including after a focus change',
        () async {
      final capture = AndroidInputCapture(mouse(),
          onCaptured: (value) => log.add('captured $value'));
      expect(capture.requested, isFalse);
      await capture.enable();
      expect(capture.requested, isTrue);
      expect(log, isEmpty);
      await fromAndroid('on_captured', true);
      await fromAndroid('on_mouse', [0.0, 0.0, 1, 0.0, 0.0]);
      await fromAndroid('on_captured', false);
      expect(capture.requested, isTrue);
      await fromAndroid('on_mouse', [1.0, 0.0, 1, 0.0, 0.0]);
      await fromAndroid('on_captured', true);
      await capture.disable();
      expect(capture.requested, isFalse);
      await fromAndroid('on_captured', true);
      expect(log, [
        'captured true',
        'down 1',
        'up 1',
        'captured false',
        'captured true',
        'captured false',
      ]);
    });

    test('active capture failure releases the mouse and ends forwarding',
        () async {
      final capture =
          AndroidInputCapture(mouse(), onFailed: () => log.add('failed'));
      await capture.enable();
      await fromAndroid('on_captured', true);
      await fromAndroid('on_mouse', [0.0, 0.0, 1, 0.0, 0.0]);
      await fromAndroid('on_capture_failed');
      expect(capture.requested, isFalse);
      await fromAndroid('on_mouse', [1.0, 0.0, 1, 0.0, 0.0]);
      expect(log, ['down 1', 'up 1', 'failed']);
      await capture.disable();
    });

    test('a rejected request reports failure without forwarding input',
        () async {
      messenger.setMockMethodCallHandler(channel, (call) async => false);
      final capture =
          AndroidInputCapture(mouse(), onFailed: () => log.add('failed'));
      expect(await capture.enable(), isFalse);
      await fromAndroid('on_mouse', [1.0, 0.0, 1, 0.0, 0.0]);
      expect(log, ['failed']);
    });

    test('late rejection cannot cancel a new request on a reused session',
        () async {
      final first = Completer<bool>();
      final capture =
          AndroidInputCapture(mouse(), onFailed: () => log.add('failed'));
      messenger.setMockMethodCallHandler(channel, (call) => first.future);
      final pending = capture.enable();
      messenger.setMockMethodCallHandler(channel, (call) async => true);
      await capture.disable();
      await capture.enable();
      first.complete(false);
      await pending;
      await fromAndroid('on_captured', true);
      await fromAndroid('on_mouse', [1.0, 0.0, 0, 0.0, 0.0]);
      expect(log, ['move 1.0 0.0']);
      await capture.disable();
    });

    test('events reach the session that holds the capture, until it ends',
        () async {
      final a = AndroidInputCapture(mouse('a '));
      final b = AndroidInputCapture(mouse('b '));
      await a.enable();
      await fromAndroid('on_captured', true);
      await fromAndroid('on_mouse', [1.0, 0.0, 1, 0.0, 0.0]);
      await b.enable();
      expect(a.requested, isFalse);
      expect(b.requested, isTrue);
      await fromAndroid('on_captured', true);
      await fromAndroid('on_mouse', [2.0, 0.0, 2, 0.0, 0.0]);
      // The session that lost the capture must not end the other's.
      await a.disable();
      await fromAndroid('on_captured', false);
      await b.disable();
      await fromAndroid('on_mouse', [3.0, 0.0, 1, 0.0, 0.0]);
      expect(log, [
        'a move 1.0 0.0',
        'a down 1',
        'a up 1',
        'b move 2.0 0.0',
        'b down 2',
        'b up 2',
      ]);
      expect(native,
          ['set_enabled true', 'set_enabled true', 'set_enabled false']);
    });
  });
}
