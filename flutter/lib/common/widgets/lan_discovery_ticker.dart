import 'dart:async';

import 'package:flutter/widgets.dart';

/// Runs [onTick] when it is shown and then every [interval], for as long as it
/// stays in the tree. The Discovered tab is only built while it is the current
/// one, so leaving the tab ends the discovery.
class LanDiscoveryTicker extends StatefulWidget {
  final Widget child;
  final VoidCallback onTick;
  final Duration interval;

  const LanDiscoveryTicker({
    Key? key,
    required this.child,
    required this.onTick,
    this.interval = const Duration(seconds: 10),
  }) : super(key: key);

  @override
  State<LanDiscoveryTicker> createState() => _LanDiscoveryTickerState();
}

class _LanDiscoveryTickerState extends State<LanDiscoveryTicker> {
  Timer? _timer;

  @override
  void initState() {
    super.initState();
    widget.onTick();
    _timer = Timer.periodic(widget.interval, (_) => widget.onTick());
  }

  @override
  void dispose() {
    _timer?.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) => widget.child;
}
