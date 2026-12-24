import 'package:flutter_hbb/models/outgoing_sessions.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  late List<bool> told;
  late OutgoingSessions sessions;
  setUp(() {
    told = [];
    sessions = OutgoingSessions(told.add);
  });

  test('told at the first start and the last end only', () {
    final a = Object(), b = Object();
    sessions.started(a);
    sessions.started(b);
    sessions.ended(a);
    expect(told, [true]);
    sessions.ended(b);
    expect(told, [true, false]);
  });

  test('a session that starts or ends twice counts once', () {
    final a = Object();
    sessions.started(a);
    sessions.started(a);
    sessions.ended(a);
    sessions.ended(a);
    expect(told, [true, false]);
  });

  test('the same object can be used for the next session', () {
    final a = Object();
    sessions.started(a);
    sessions.ended(a);
    sessions.started(a);
    expect(told, [true, false, true]);
  });

  test('ending what never started says nothing', () {
    sessions.ended(Object());
    expect(told, isEmpty);
  });
}
