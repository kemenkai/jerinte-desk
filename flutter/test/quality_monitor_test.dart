import 'dart:convert';
import 'dart:io';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/quality_monitor_view.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

// The real Chinese table, src/lang/cn.rs, looked up as src/lang.rs does (see service_status_test.dart).
Map<String, String> loadCn() {
  final text = File('../src/lang/cn.rs').readAsStringSync();
  return {
    for (final m in RegExp(r'^\s*\("((?:[^"\\]|\\.)*)", "((?:[^"\\]|\\.)*)"\),$',
            multiLine: true)
        .allMatches(text))
      m.group(1)!: m.group(2)!
  };
}

final cn = loadCn();

String tr(String name) {
  final m = RegExp(r'\{(.*?)\}').firstMatch(name);
  final key = m == null ? name : name.replaceFirst(m.group(0)!, '{}');
  final s = cn[key] ?? key;
  return m == null ? s : s.replaceAll('{}', m.group(1)!);
}

const ids = [
  'rendezvous_wss',
  'rendezvous_tcp',
  'rendezvous_udp',
  'relay_tcp',
  'relay_wss',
  'api_https',
  'webrtc',
  'kcp',
  'udp_punch',
  'direct_tcp',
];

Map<String, dynamic> channel(String id, String state, {Map<String, dynamic>? extra}) => {
      'id': id,
      'entry': id.startsWith('rendezvous') ? 'wan' : null,
      'host': 'example.com',
      'port': 443,
      'proxy': null,
      'state': state,
      'detail': null,
      'rtt_ms': 28,
      'checked_ago_s': 3,
      'source': 'probe',
      'stun': null,
      'ice': null,
      ...?extra,
    };

String fullJson() => jsonEncode({
      'active_transport': 'WebRTC',
      'direct': true,
      'connect_ms': 420,
      'probe_interval_s': 10,
      'channels': [
        for (final id in ids)
          channel(
            id,
            id == 'webrtc'
                ? 'in_use'
                : id == 'udp_punch'
                    ? 'not_tried'
                    : id == 'rendezvous_udp'
                        ? 'disabled'
                        : id == 'kcp'
                            ? 'unreachable'
                            : 'reachable',
            extra: id == 'webrtc'
                ? {
                    'ice': {
                      'state': 'connected',
                      'relayed': false,
                    },
                    'stun': {
                      'server': 'stun.example.com:3478',
                      'state': 'reachable',
                      'rtt_ms': 40,
                      'mapped_family': 'ipv4',
                      'error': null,
                      'checked_ago_s': 5,
                    },
                  }
                : id == 'rendezvous_udp'
                    ? {'detail': 'udp_probe_unsupported'}
                    : id == 'kcp'
                        ? {'detail': 'connection refused by 127.0.0.1'}
                        : null,
          ),
      ],
    });

final _sessionId = UuidValue('00000000-0000-0000-0000-000000000000');

class _FakeFFI implements FFI {
  @override
  UuidValue get sessionId => _sessionId;
  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

Future<void> pump(WidgetTester tester, double width,
    {required ChannelSnapshot? snapshot,
    required bool expanded,
    VoidCallback? onToggle}) async {
  final max = qualityMonitorMaxSize(Size(width, 800), expanded: expanded);
  tester.view.physicalSize = Size(width, 800);
  tester.view.devicePixelRatio = 1;
  addTearDown(tester.view.reset);
  await tester.pumpWidget(MaterialApp(
    home: Scaffold(
      body: Align(
        alignment: Alignment.topRight,
        child: QualityMonitorPanel(
          metrics: const [Text('Speed 1MB/s'), Text('FPS 30')],
          snapshot: snapshot,
          expanded: expanded,
          onToggle: onToggle ?? () {},
          tr: tr,
          maxWidth: max.width,
          maxHeight: max.height,
        ),
      ),
    ),
  ));
}

void main() {
  group('parsing', () {
    test('a full snapshot', () {
      final s = parseChannelSnapshot(fullJson())!;
      expect(s.activeTransport, 'WebRTC');
      expect(s.direct, isTrue);
      expect(s.connectMs, 420);
      expect(s.probeIntervalS, 10);
      expect(s.channels.map((c) => c.id), ids);
      final w = s.channels.firstWhere((c) => c.id == 'webrtc');
      expect(w.ice!.state, 'connected');
      expect(w.ice!.relayed, isFalse);
      expect(w.stun!.server, 'stun.example.com:3478');
      expect(w.stun!.rttMs, 40);
      expect(s.channels.first.address, 'example.com:443');
    });

    test('a partial one, with nulls and odd types', () {
      final s = parseChannelSnapshot({
        'connect_ms': '12',
        'channels': [
          {'id': 'kcp'},
          {'id': 'api_https', 'port': 'x', 'rtt_ms': 3.0, 'stun': 5},
          'not a map',
        ],
      })!;
      expect(s.activeTransport, isNull);
      expect(s.connectMs, 12);
      expect(s.channels.length, 2);
      expect(s.channels[0].state, isNull);
      expect(s.channels[1].port, isNull);
      expect(s.channels[1].rttMs, 3);
      expect(s.channels[1].stun, isNull);
    });

    test('garbage gives no snapshot, unknown values are kept raw', () {
      expect(parseChannelSnapshot('not json'), isNull);
      expect(parseChannelSnapshot(null), isNull);
      expect(parseChannelSnapshot('[1]'), isNull);
      final c = parseChannelSnapshot({
        'channels': [
          {'id': 'quic', 'state': 'weird', 'detail': 'boom'}
        ]
      })!
          .channels
          .single;
      expect(channelName(c.id, tr), 'quic');
      expect(channelStateText(c.state, tr), 'weird');
      expect(channelDetailText(c.detail, tr), 'boom');
      expect(channelColor(c.state), channelColor('not_tried'));
    });

    test('formatting', () {
      expect(channelDetailText('udp_probe_unsupported', tr), 'UDP 无法探测');
      expect(agoText(3, tr), '3 秒前');
      expect(agoText(null, tr), '');
      expect(
          headerText(parseChannelSnapshot(fullJson())!, tr),
          'WebRTC · 建连 420 毫秒 · 每 10 秒更新');
    });

    testWidgets('parses and displays raced TCP handshake details', (tester) async {
      final snapshot = parseChannelSnapshot({
        'channels': [
          {
            'id': 'rendezvous_tcp',
            'state': 'in_use',
            'tcp_race_count': 3,
            'tcp_handshake_ms': 5,
          }
        ]
      })!;
      final row = snapshot.channels.single;
      expect(row.tcpRaceCount, 3);
      expect(row.tcpHandshakeMs, 5);
      expect(tcpRaceText(row, tr), 'TCP 5 毫秒 · 3 次握手');
      expect(tr('TCP {5} ms'), 'TCP 5 毫秒');
      expect(tr('{3} handshakes'), '3 次握手');
      await pump(
        tester,
        400,
        snapshot: snapshot,
        expanded: true,
      );
      expect(find.text('TCP 5 毫秒 · 3 次握手'), findsOneWidget);
    });
  });

  group('the model', () {
    test('collapsed by default, toggling writes the option', () {
      final store = <String, String>{};
      final writes = <String>[];
      final model = QualityMonitorModel(WeakReference(_FakeFFI()),
          getOption: (k) => store[k] ?? '',
          setOption: (k, v) {
            store[k] = v;
            writes.add('$k=$v');
          });
      expect(model.expanded, isFalse);
      model.toggleExpanded();
      expect(model.expanded, isTrue);
      expect(store[kOptionQualityMonitorExpanded], 'Y');
      model.toggleExpanded();
      expect(model.expanded, isFalse);
      expect(writes, [
        '$kOptionQualityMonitorExpanded=Y',
        '$kOptionQualityMonitorExpanded=N',
      ]);
      // A second model starts from what was written.
      store[kOptionQualityMonitorExpanded] = 'Y';
      final again = QualityMonitorModel(WeakReference(_FakeFFI()),
          getOption: (k) => store[k] ?? '', setOption: (k, v) {});
      expect(again.expanded, isTrue);
    });

    test('the channel event is stored, a bad one is ignored', () {
      final model = QualityMonitorModel(WeakReference(_FakeFFI()),
          getOption: (k) => '', setOption: (k, v) {});
      model.updateChannelStatus({'data': fullJson()});
      expect(model.channels!.channels.length, 10);
      model.updateChannelStatus({'data': 'oops'});
      expect(model.channels!.channels.length, 10);
    });
  });

  group('details and sizes', () {
    test('every detail code the Rust side emits is translated', () {
      const emitted = [
        'udp_probe_unsupported',
        'udp_nat_timeout',
        'symmetric_nat',
        'not_used',
        'lost_race',
        'no_webrtc_answer',
        'udp_punch_not_used',
        'not_configured',
        'public_api',
        'disabled_by_option',
        'force_relay',
        'proxy',
        'timeout',
        'http_5xx',
        'sym_class_unknown',
        'sym_cgnat',
        'sym_ip_varies',
        'sym_ip_mismatch',
        'sym_peer_old',
        'sym_peer_not_cone',
        'sym_stun_fail',
        'sym_miss_r1',
        'sym_miss_r2',
        'sym_miss_r3',
        'sym_hit_r1',
        'sym_hit_r2',
        'sym_hit_r3',
        'sym_deadline',
        'sym_kcp_fail',
        'sym_cooldown',
        'sym_source_cooldown',
      ];
      expect(kChannelDetailCodes.keys.toList(), emitted);
      for (final code in emitted) {
        final text = channelDetailText(code, tr);
        expect(text, isNot(code));
        expect(cn[kChannelDetailCodes[code]], isNotNull, reason: code);
        expect(text, isNot(kChannelDetailCodes[code]), reason: code);
      }
      expect(channelDetailText('lost_race', tr), '未使用（其他通道先连上）');
      expect(channelDetailText('no_webrtc_answer', tr), '未收到 WebRTC 应答');
    });

    test('every key the view uses has a Chinese text', () {
      for (final id in ids) {
        expect(channelName(id, tr), isNot(id));
        expect(channelShortName(id, tr), isNot(id));
      }
      for (final st in [
        kQmInUse,
        kQmReachable,
        kQmUnreachable,
        kQmNotTried,
        kQmDisabled,
        kQmChecking
      ]) {
        expect(channelStateText(st, tr), isNot(st));
      }
    });

    test('an IPv6 host is bracketed', () {
      expect(ChannelInfo({'host': '::1', 'port': 443}).address, '[::1]:443');
      expect(ChannelInfo({'host': '[::1]', 'port': 443}).address, '[::1]:443');
      expect(ChannelInfo({'host': 'example.com'}).address, 'example.com');
    });

    test('the size formula', () {
      var z = qualityMonitorMaxSize(const Size(1280, 800), expanded: true);
      expect(z, const Size(420, 600));
      z = qualityMonitorMaxSize(const Size(1280, 800), expanded: false);
      expect(z.width, 260);
      z = qualityMonitorMaxSize(const Size(400, 300), expanded: true);
      expect(z, const Size(376, 225));
      z = qualityMonitorMaxSize(const Size(10, 10), expanded: true);
      expect(z.width, 0);
    });

    testWidgets('a long entry name does not overflow at 400 px',
        (tester) async {
      final snap = parseChannelSnapshot({
        'channels': [
          for (final id in ids)
            channel(id, 'reachable', extra: {
              'entry': 'a-very-long-entry-name-of-some-office-' * 3,
              'host': 'a-very-long-host-name.example.com',
            })
        ]
      });
      await pump(tester, 400, snapshot: snap, expanded: true);
      expect(tester.takeException(), isNull);
    });

    testWidgets('a long host is cut short, not its port', (tester) async {
      final snap = parseChannelSnapshot({
        'channels': [
          for (final id in ids)
            channel(id, 'reachable', extra: {
              'host': 'a-very-long-host-name-of-some-office.example.com',
              'port': 8443,
            })
        ]
      });
      await pump(tester, 400, snapshot: snap, expanded: true);
      expect(tester.takeException(), isNull);
      // Every server row shows its port whole, as a text of its own.
      expect(find.text(':8443'), findsWidgets);
    });
  });

  group('the app in the background', () {
    final sent = <String>[];
    QualityMonitorModel make({bool show = false}) {
      sent.clear();
      return QualityMonitorModel(WeakReference(_FakeFFI()),
          getOption: (k) => '',
          setOption: (k, v) {},
          getShow: (id) async => show,
          setSessionOption: (id, n, v) => sent.add('$n=$v'));
    }

    test('pauses even while the monitor is not shown yet, and resumes',
        () {
      final m = make();
      m.onAppVisibility(_sessionId, false);
      m.onAppVisibility(_sessionId, false);
      m.onAppVisibility(_sessionId, true);
      m.onAppVisibility(_sessionId, true);
      expect(sent, ['quality-monitor-visible=N', 'quality-monitor-visible=Y']);
    });

    test('a pause before the session knew is sent once the check is done',
        () async {
      final m = make(show: true);
      m.onAppVisibility(_sessionId, false);
      sent.clear();
      await m.checkShowQualityMonitor(_sessionId);
      expect(m.show, isTrue);
      expect(sent, ['quality-monitor-visible=N']);
      // In the foreground the check sends nothing.
      m.onAppVisibility(_sessionId, true);
      sent.clear();
      await m.checkShowQualityMonitor(_sessionId);
      expect(sent, isEmpty);
    });

    test('a reset forgets the last session, the pause included', () async {
      final m = make(show: true);
      await m.checkShowQualityMonitor(_sessionId);
      m.updateChannelStatus({'data': fullJson()});
      m.onAppVisibility(_sessionId, false);
      m.reset();
      expect(m.show, isFalse);
      expect(m.channels, isNull);
      sent.clear();
      // The new session's first background is not short-circuited.
      m.onAppVisibility(_sessionId, false);
      expect(sent, ['quality-monitor-visible=N']);
    });
  });

  group('the panel', () {
    testWidgets('collapsed: the metrics and the dot line, no rows',
        (tester) async {
      await pump(tester, 400,
          snapshot: parseChannelSnapshot(fullJson()), expanded: false);
      expect(find.text('Speed 1MB/s'), findsOneWidget);
      expect(find.byType(ChannelDot), findsNWidgets(10));
      expect(find.byType(ChannelRow), findsNothing);
      expect(find.text('信令W'), findsOneWidget);
      expect(find.byIcon(Icons.expand_more), findsOneWidget);
    });

    testWidgets('collapsed without data: a checking line', (tester) async {
      await pump(tester, 400, snapshot: null, expanded: false);
      expect(find.text('检测中'), findsOneWidget);
      expect(find.byType(ChannelDot), findsOneWidget);
    });

    testWidgets('expanded: ten rows in order with state and detail',
        (tester) async {
      await pump(tester, 400,
          snapshot: parseChannelSnapshot(fullJson()), expanded: true);
      final rows = tester.widgetList<ChannelRow>(find.byType(ChannelRow));
      expect(rows.map((r) => r.c.id), ids);
      expect(find.text('信令 WSS'), findsOneWidget);
      expect(find.text('外网'), findsWidgets);
      expect(find.text('使用中'), findsOneWidget);
      expect(find.text('可连通'), findsWidgets);
      expect(find.text('不可达'), findsOneWidget);
      expect(find.text('UDP 无法探测'), findsOneWidget);
      expect(find.text('connection refused by 127.0.0.1'), findsOneWidget);
      expect(find.textContaining('ICE connected'), findsOneWidget);
      expect(find.textContaining('stun.example.com:3478'), findsOneWidget);
      expect(find.text('WebRTC · 建连 420 毫秒 · 每 10 秒更新'), findsOneWidget);
      expect(find.byIcon(Icons.expand_less), findsOneWidget);
    });

    testWidgets('a reachable WebRTC row keeps its lost-race detail',
        (tester) async {
      final snapshot = parseChannelSnapshot({
        'active_transport': 'Relay',
        'channels': [
          {
            'id': 'webrtc',
            'state': 'reachable',
            'detail': 'lost_race',
            'ice': {'state': 'checking', 'relayed': false},
          }
        ],
      })!;
      await pump(tester, 400, snapshot: snapshot, expanded: true);
      expect(find.textContaining('未使用（其他通道先连上）'), findsOneWidget);
      expect(find.textContaining('ICE 检测中'), findsOneWidget);
    });

    testWidgets('the button calls back', (tester) async {
      var n = 0;
      await pump(tester, 400,
          snapshot: parseChannelSnapshot(fullJson()),
          expanded: false,
          onToggle: () => n++);
      await tester.tap(find.byKey(const ValueKey('quality-monitor-toggle')));
      expect(n, 1);
    });

    // The panel sits over a "remote" layer, as in the session pages.
    Future<void> pumpOver(WidgetTester tester,
        {required bool expanded,
        required VoidCallback onToggle,
        required VoidCallback onRemoteTap}) async {
      tester.view.physicalSize = const Size(400, 800);
      tester.view.devicePixelRatio = 1;
      addTearDown(tester.view.reset);
      final max =
          qualityMonitorMaxSize(const Size(400, 800), expanded: expanded);
      await tester.pumpWidget(MaterialApp(
        home: Scaffold(
          body: Stack(children: [
            Positioned.fill(
              child: GestureDetector(
                key: const ValueKey('remote'),
                behavior: HitTestBehavior.opaque,
                onTap: onRemoteTap,
              ),
            ),
            Align(
              alignment: Alignment.topRight,
              child: QualityMonitorPanel(
                metrics: const [Text('Speed 1MB/s'), Text('FPS 30')],
                snapshot: parseChannelSnapshot(fullJson()),
                expanded: expanded,
                onToggle: onToggle,
                tr: tr,
                maxWidth: max.width,
                maxHeight: max.height,
              ),
            ),
          ]),
        ),
      ));
    }

    testWidgets('collapsed: the body is click-through', (tester) async {
      var remote = 0, toggle = 0;
      await pumpOver(tester,
          expanded: false, onToggle: () => toggle++, onRemoteTap: () => remote++);
      // The text is under an IgnorePointer: the tap is meant to miss it.
      await tester.tap(find.text('Speed 1MB/s'), warnIfMissed: false);
      expect(remote, 1);
      expect(toggle, 0);
    });

    testWidgets('collapsed: the button only toggles', (tester) async {
      var remote = 0, toggle = 0;
      await pumpOver(tester,
          expanded: false, onToggle: () => toggle++, onRemoteTap: () => remote++);
      await tester.tap(find.byKey(const ValueKey('quality-monitor-toggle')));
      expect(toggle, 1);
      expect(remote, 0);
    });

    testWidgets('expanded: the body is not click-through', (tester) async {
      var remote = 0, toggle = 0;
      await pumpOver(tester,
          expanded: true, onToggle: () => toggle++, onRemoteTap: () => remote++);
      await tester.tap(find.text('Speed 1MB/s'));
      expect(remote, 0);
      await tester.tap(find.byKey(const ValueKey('quality-monitor-toggle')));
      expect(toggle, 1);
      expect(remote, 0);
    });

    for (final width in [400.0, 1280.0]) {
      for (final expanded in [false, true]) {
        testWidgets('no overflow at $width, expanded=$expanded',
            (tester) async {
          await pump(tester, width,
              snapshot: parseChannelSnapshot(fullJson()), expanded: expanded);
          expect(tester.takeException(), isNull);
        });
      }
    }
  });
}
