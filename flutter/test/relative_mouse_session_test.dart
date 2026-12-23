import 'package:flutter_hbb/models/input_model.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_hbb/models/state_model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

class _FFI extends Fake implements FFI {
  @override
  final sessionId = const Uuid().v4obj();
  @override
  var id = '';
  @override
  final connType = ConnType.defaultConn;
}

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  // The observer is also what makes Android capture the mouse.
  for (final reused in [true, false]) {
    test('the mode is ${reused ? '' : 'not '}observed after a session ended',
        () async {
      final states = stateGlobal.relativeMouseModeState;
      states.clear();
      final ffi = _FFI();
      final input = InputModel(WeakReference(ffi));
      for (final peer in ['first', 'second', 'third']) {
        final observed = reused || peer == 'first';
        ffi.id = peer;
        // Nothing of the session before is left.
        expect(input.relativeMouseMode.value, isFalse, reason: peer);
        input.relativeMouseMode.value = true;
        await pumpEventQueue();
        expect(states[peer], observed ? isTrue : isNull, reason: peer);
        input.disposeRelativeMouseMode(reused: reused);
        await pumpEventQueue();
        expect(states, isEmpty, reason: peer);
        if (!reused) input.relativeMouseMode.value = false;
      }
    });
  }
}
