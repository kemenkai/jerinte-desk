import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/widgets/lan_discovery_ticker.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  testWidgets('discovers when shown, then on every interval, until removed',
      (tester) async {
    var ticks = 0;
    await tester.pumpWidget(LanDiscoveryTicker(
      interval: const Duration(seconds: 10),
      onTick: () => ticks++,
      child: const SizedBox(),
    ));
    expect(ticks, 1);

    await tester.pump(const Duration(seconds: 9));
    expect(ticks, 1);
    await tester.pump(const Duration(seconds: 1));
    expect(ticks, 2);
    await tester.pump(const Duration(seconds: 10));
    expect(ticks, 3);

    // The tab is left: the widget goes out of the tree.
    await tester.pumpWidget(const SizedBox());
    await tester.pump(const Duration(seconds: 60));
    expect(ticks, 3);
  });
}
