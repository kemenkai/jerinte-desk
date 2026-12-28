import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';

/// Turns what Android reports of a captured mouse into moves, button changes and wheel steps.
class CapturedMouse {
  CapturedMouse(
      {required this.move, required this.button, required this.wheel});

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
  void onEvent(double dx, double dy, int held, double scrollX, double scrollY) {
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

/// The Dart side of InputCapture.kt. One session at a time holds the capture.
class AndroidInputCapture {
  AndroidInputCapture(this._mouse, {this.onCaptured, this.onFailed});

  final CapturedMouse _mouse;
  final ValueChanged<bool>? onCaptured;
  final VoidCallback? onFailed;
  bool _captured = false;
  int _request = 0;

  static const _channel = MethodChannel('jerinte/input_capture');
  static AndroidInputCapture? _active;

  // Keep the user's request while Android temporarily releases the pointer.
  bool get requested => _active == this;

  /// Returns whether Android accepted the request. Only on_captured confirms it.
  Future<bool> enable() async {
    final request = ++_request;
    if (_active != this) _active?._setCaptured(false);
    _active = this;
    _channel.setMethodCallHandler(_onCall);
    var accepted = false;
    try {
      accepted = await _channel.invokeMethod<bool>('set_enabled', true) == true;
    } on PlatformException catch (error) {
      debugPrint('Could not request Android pointer capture: $error');
    } on MissingPluginException catch (error) {
      debugPrint('Android pointer capture is unavailable: $error');
    }
    if (!accepted && _active == this && request == _request) _fail();
    return accepted;
  }

  Future<void> disable() async {
    if (_active != this) return;
    _active = null;
    _setCaptured(false);
    try {
      await _channel.invokeMethod<bool>('set_enabled', false);
    } on PlatformException catch (error) {
      debugPrint('Could not release Android pointer capture: $error');
    } on MissingPluginException catch (error) {
      debugPrint('Android pointer capture is unavailable: $error');
    }
  }

  /// Whether the user has enabled forwarding of system shortcuts such as Alt+Tab.
  static Future<bool> keyServiceEnabled() async {
    try {
      return await _channel.invokeMethod<bool>('key_service_enabled') ?? false;
    } on PlatformException catch (error) {
      debugPrint('Could not check the keyboard service: $error');
    } on MissingPluginException catch (error) {
      debugPrint('Keyboard service is unavailable: $error');
    }
    return false;
  }

  void _setCaptured(bool captured) {
    if (_captured == captured) return;
    _captured = captured;
    if (!captured) _mouse.releaseAll();
    onCaptured?.call(captured);
  }

  void _fail() {
    _active = null;
    _setCaptured(false);
    onFailed?.call();
  }

  static Future<void> _onCall(MethodCall call) async {
    final active = _active;
    if (active == null) return;
    switch (call.method) {
      case 'on_mouse':
        if (!active._captured) return;
        final a = call.arguments as List<dynamic>;
        active._mouse.onEvent(a[0] as double, a[1] as double, a[2] as int,
            a[3] as double, a[4] as double);
        break;
      case 'on_captured':
        active._setCaptured(call.arguments == true);
        break;
      case 'on_capture_failed':
        active._fail();
        break;
    }
  }
}
