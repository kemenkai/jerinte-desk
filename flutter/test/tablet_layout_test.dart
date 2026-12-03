import 'package:flutter/material.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:flutter_hbb/common.dart';
import 'package:flutter_hbb/mobile/pages/home_page.dart';

class _TestPage extends StatelessWidget implements PageShape {
  const _TestPage(this.title, this.icon);

  @override
  final String title;

  @override
  final Widget icon;

  @override
  final List<Widget> appBarActions = const [];

  @override
  Widget build(BuildContext context) => const SizedBox.shrink();
}

Future<void> pumpNavigation(WidgetTester tester, Size size) async {
  tester.view.physicalSize = size;
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  await tester.pumpWidget(MaterialApp(
    home: Builder(
      // The rail needs a bounded height, as it has in the home page's Row.
      builder: (context) => Column(
        crossAxisAlignment: CrossAxisAlignment.stretch,
        children: [
          Text(isTabletLayout(context) ? 'tablet' : 'phone'),
          Expanded(
            child: HomePageNavigation(
              pages: const [
                _TestPage('Connection', Icon(Icons.connected_tv)),
                _TestPage('Settings', Icon(Icons.settings)),
              ],
              selectedIndex: 0,
              onSelected: (_) {},
            ),
          ),
        ],
      ),
    ),
  ));
}

void main() {
  // The mobile app's layout, as on an Android tablet or phone.
  setUp(() => debugTabletPlatformOverride = true);
  tearDown(() => debugTabletPlatformOverride = null);

  testWidgets('a desktop window is never a tablet layout, however large', (tester) async {
    debugTabletPlatformOverride = false;
    await pumpNavigation(tester, const Size(1600, 1000));
    expect(find.text('phone'), findsOneWidget);
  });

  testWidgets('detects tablet layout at a 600 logical pixel shortest side',
      (tester) async {
    await pumpNavigation(tester, const Size(600, 800));
    expect(find.text('tablet'), findsOneWidget);
    await pumpNavigation(tester, const Size(599, 800));
    expect(find.text('phone'), findsOneWidget);
  });

  testWidgets('uses NavigationRail on tablets and bottom navigation on phones',
      (tester) async {
    await pumpNavigation(tester, const Size(800, 1000));
    expect(find.byType(NavigationRail), findsOneWidget);
    expect(find.byType(BottomNavigationBar), findsNothing);
    await pumpNavigation(tester, const Size(400, 800));
    expect(find.byType(BottomNavigationBar), findsOneWidget);
    expect(find.byType(NavigationRail), findsNothing);
  });
}
