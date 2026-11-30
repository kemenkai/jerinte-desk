import 'dart:convert';

import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/quality_monitor_view.dart';
import 'package:flutter_hbb/consts.dart';
import 'package:flutter_hbb/models/model.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:uuid/uuid.dart';

// The Chinese of src/lang/cn.rs, looked up as src/lang.rs does (see service_status_test.dart).
const cn = {
  'Signaling WSS': '信令 WSS',
  'Signaling TCP': '信令 TCP',
  'Signaling UDP': '信令 UDP',
  'Relay TCP': '中继 TCP',
  'Relay WSS': '中继 WSS',
  'API': 'API',
  'WebRTC': 'WebRTC',
  'KCP': 'KCP',
  'UDP hole punching': 'UDP 打洞',
  'Direct TCP': '直连 TCP',
  'Sig WSS': '信令W',
  'In use': '使用中',
  'Reachable': '可连通',
  'Unreachable': '不可达',
  'Not tried': '未尝试',
  'Disabled': '已禁用',
  'Checking': '检测中',
  'UDP cannot be probed': 'UDP 无法探测',
  'Relayed': '中继',
  'Direct connection': '直连',
  'lan': '内网',
  'wan': '外网',
  '{} s ago': '{} 秒前',
  'updated every {} s': '每 {} 秒更新',
  'connected in {} ms': '建连 {} 毫秒',
  'Expand': '展开',
  'Collapse': '收起',
};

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
                      'local_addr': '127.0.0.1:1000',
                      'remote_addr': '127.0.0.1:2000',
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
          maxWidth: width >= 800 ? 420 : width - 24,
          maxHeight: 520,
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
      expect(w.ice!.remoteAddr, '127.0.0.1:2000');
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
      expect(find.textContaining('127.0.0.1:2000'), findsOneWidget);
      expect(find.textContaining('stun.example.com:3478'), findsOneWidget);
      expect(find.text('WebRTC · 建连 420 毫秒 · 每 10 秒更新'), findsOneWidget);
      expect(find.byIcon(Icons.expand_less), findsOneWidget);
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
