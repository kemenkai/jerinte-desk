import 'package:flutter/services.dart';

/// Turns what Android reports of a captured mouse into moves, button changes and wheel steps.
class CapturedMouse {
  CapturedMouse({required this.move, required this.button, required this.wheel});

  final void Function(double dx, double dy) move;

  /// [button] is one bit, numbered alike by Android and Flutter: 1 left, 2 right, 4 middle,
  /// 8 back, 16 forward.
  final void Function(int button, bool down) button;

  /// Whole steps, positive to the left and up, as the peer expects them.
  final void Function(int x, int y) wheel;

  static const _buttons = [1, 2, 4, 8, 16];

  int _held = 0;
  double _wheelX = 0;
  double _wheelY = 0;

  /// [held] is the state of all buttons, so a press or release that was not reported by itself is
  /// made up for by the next event. [scrollX] and [scrollY] are positive to the right and up.
  void onEvent(
      double dx, double dy, int held, double scrollX, double scrollY) {
    // The move first: a press belongs where the pointer has got to.
    if (dx != 0 || dy != 0) move(dx, dy);
    _setHeld(held);
    // High resolution wheels report parts of a step.
    _wheelX -= scrollX;
    _wheelY += scrollY;
    final x = _wheelX.truncate();
    final y = _wheelY.truncate();
    _wheelX -= x;
    _wheelY -= y;
    if (x != 0 || y != 0) wheel(x, y);
  }

  void releaseAll() {
    _setHeld(0);
    _wheelX = _wheelY = 0;
  }

  void _setHeld(int held) {
    final changed = held ^ _held;
    _held = held;
    for (final b in _buttons) {
      if (changed & b != 0) button(b, held & b != 0);
    }
  }
}

/// The Dart side of `InputCapture.kt`. One session at a time holds the capture.
class AndroidInputCapture {
  AndroidInputCapture(this._mouse);

  final CapturedMouse _mouse;

  static const _channel = MethodChannel('jerinte/input_capture');
  static AndroidInputCapture? _active;

  /// False when this Android version cannot capture a mouse.
  Future<bool> enable() async {
    if (_active != this) _active?._mouse.releaseAll();
    _active = this;
    _channel.setMethodCallHandler(_onCall);
    return await _channel.invokeMethod<bool>('set_enabled', true) ?? false;
  }

  Future<void> disable() async {
    if (_active != this) return;
    _active = null;
    _mouse.releaseAll();
    await _channel.invokeMethod<bool>('set_enabled', false);
  }

  /// Whether Alt+Tab and the like reach the session: the user turned the key service on.
  static Future<bool> keyServiceEnabled() async =>
      await _channel.invokeMethod<bool>('key_service_enabled') ?? false;

  static Future<void> _onCall(MethodCall call) async {
    final mouse = _active?._mouse;
    if (mouse == null) return;
    switch (call.method) {
      case 'on_mouse':
        final a = call.arguments as List<dynamic>;
        mouse.onEvent(a[0] as double, a[1] as double, a[2] as int,
            a[3] as double, a[4] as double);
        break;
      case 'on_lost':
        mouse.releaseAll();
        break;
    }
  }
}
