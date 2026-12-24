/// Tells Android when the first session to another device starts and when the last one ends; see
/// SessionService.kt.
class OutgoingSessions {
  OutgoingSessions(this._keepAlive);

  final void Function(bool on) _keepAlive;
  final _open = Set<Object>.identity();

  void started(Object session) {
    if (_open.add(session) && _open.length == 1) _keepAlive(true);
  }

  void ended(Object session) {
    if (_open.remove(session) && _open.isEmpty) _keepAlive(false);
  }
}
