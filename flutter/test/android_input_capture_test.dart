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

    test('events reach the session that holds the capture, until it ends',
        () async {
      final a = AndroidInputCapture(mouse('a '));
      final b = AndroidInputCapture(mouse('b '));
      await a.enable();
      await fromAndroid('on_mouse', [1.0, 0.0, 1, 0.0, 0.0]);
      await b.enable();
      await fromAndroid('on_mouse', [2.0, 0.0, 2, 0.0, 0.0]);
      // The session that lost the capture must not end the other's.
      await a.disable();
      await fromAndroid('on_lost');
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
