// The channel part of the quality monitor: what the session's connection paths are doing, as the
// `update_channel_status` event (made by src/channel_monitor.rs) reports them. Parsing and
// formatting are pure and the widgets take their data and the translation as arguments, so that
// all of it can be tested without the FFI.
import 'dart:convert';

import 'package:flutter/material.dart';

typedef Translate = String Function(String);

const String kQmInUse = 'in_use';
const String kQmReachable = 'reachable';
const String kQmUnreachable = 'unreachable';
const String kQmNotTried = 'not_tried';
const String kQmDisabled = 'disabled';
const String kQmChecking = 'checking';

int? _int(dynamic v) {
  if (v is num) return v.toInt();
  if (v is String) return int.tryParse(v);
  return null;
}

String? _str(dynamic v) {
  if (v == null) return null;
  final s = v.toString();
  return s.isEmpty ? null : s;
}

Map<String, dynamic>? _map(dynamic v) =>
    v is Map ? v.map((k, v) => MapEntry(k.toString(), v)) : null;

class StunInfo {
  final String? server, state, mappedFamily, error;
  final int? rttMs, checkedAgoS;
  StunInfo(Map<String, dynamic> m)
      : server = _str(m['server']),
        state = _str(m['state']),
        mappedFamily = _str(m['mapped_family']),
        error = _str(m['error']),
        rttMs = _int(m['rtt_ms']),
        checkedAgoS = _int(m['checked_ago_s']);
}

class IceInfo {
  final String? state;
  final bool? relayed;
  IceInfo(Map<String, dynamic> m)
      : state = _str(m['state']),
        relayed = m['relayed'] is bool ? m['relayed'] as bool : null;
}

class ChannelInfo {
  final String id;
  final String? entry, host, proxy, state, detail, source;
  final int? port, rttMs, checkedAgoS, tcpRaceCount, tcpHandshakeMs;
  final StunInfo? stun;
  final IceInfo? ice;
  ChannelInfo(Map<String, dynamic> m)
      : id = _str(m['id']) ?? '',
        entry = _str(m['entry']),
        host = _str(m['host']),
        proxy = _str(m['proxy']),
        state = _str(m['state']),
        detail = _str(m['detail']),
        source = _str(m['source']),
        port = _int(m['port']),
        rttMs = _int(m['rtt_ms']),
        checkedAgoS = _int(m['checked_ago_s']),
        tcpRaceCount = _int(m['tcp_race_count']),
        tcpHandshakeMs = _int(m['tcp_handshake_ms']),
        stun = _map(m['stun']) == null ? null : StunInfo(_map(m['stun'])!),
        ice = _map(m['ice']) == null ? null : IceInfo(_map(m['ice'])!);

  /// The host as shown: an IPv6 address has colons of its own, and is put in brackets.
  String? get shownHost {
    if (host == null) return null;
    return host!.contains(':') && !host!.startsWith('[') ? '[$host]' : host!;
  }

  String? get address {
    final h = shownHost;
    if (h == null) return null;
    return port == null ? h : '$h:$port';
  }
}

class ChannelSnapshot {
  final String? activeTransport;
  final bool? direct;
  final int? connectMs, probeIntervalS;
  final List<ChannelInfo> channels;
  ChannelSnapshot(
      {this.activeTransport,
      this.direct,
      this.connectMs,
      this.probeIntervalS,
      this.channels = const []});
}

/// Parses the event's `data` (a JSON string or an already decoded map); null for what is not a
/// snapshot at all. Missing or odd fields become null, unknown ids and states are kept.
ChannelSnapshot? parseChannelSnapshot(dynamic raw) {
  try {
    final m = _map(raw is String ? jsonDecode(raw) : raw);
    if (m == null) return null;
    final list = m['channels'];
    return ChannelSnapshot(
      activeTransport: _str(m['active_transport']),
      direct: m['direct'] is bool ? m['direct'] as bool : null,
      connectMs: _int(m['connect_ms']),
      probeIntervalS: _int(m['probe_interval_s']),
      channels: list is List
          ? [
              for (final c in list)
                if (_map(c) != null) ChannelInfo(_map(c)!)
            ]
          : const [],
    );
  } catch (_) {
    return null;
  }
}

// Keys are English, so that without a translation the text reads well.
const _names = {
  'rendezvous_wss': 'Signaling WSS',
  'rendezvous_tcp': 'Signaling TCP',
  'rendezvous_udp': 'Signaling UDP',
  'relay_tcp': 'Relay TCP',
  'relay_wss': 'Relay WSS',
  'api_https': 'API',
  'webrtc': 'WebRTC',
  'kcp': 'KCP',
  'udp_punch': 'UDP hole punching',
  'direct_tcp': 'Direct TCP',
};
const _shortNames = {
  'rendezvous_wss': 'Sig WSS',
  'rendezvous_tcp': 'Sig TCP',
  'rendezvous_udp': 'Sig UDP',
  'relay_tcp': 'Rly TCP',
  'relay_wss': 'Rly WSS',
  'api_https': 'API',
  'webrtc': 'WebRTC',
  'kcp': 'KCP',
  'udp_punch': 'Punch',
  'direct_tcp': 'Direct',
};
const _states = {
  kQmInUse: 'In use',
  kQmReachable: 'Reachable',
  kQmUnreachable: 'Unreachable',
  kQmNotTried: 'Not tried',
  kQmDisabled: 'Disabled',
  kQmChecking: 'Checking',
};
/// The codes src/channel_monitor.rs gives as `detail`; any other text is an error to show as is.
const kChannelDetailCodes = {
  'udp_probe_unsupported': 'UDP cannot be probed',
  'udp_nat_timeout': 'UDP NAT test timed out',
  'symmetric_nat': 'Symmetric NAT, UDP not used',
  'not_used': 'Not used in this session',
  'lost_race': 'Not used (another channel connected first)',
  'no_webrtc_answer': 'No WebRTC answer',
  'udp_punch_not_used': 'UDP hole punching not used',
  'not_configured': 'Not configured',
  'public_api': 'Public API address, not probed',
  'disabled_by_option': 'Turned off by an option',
  'force_relay': 'Relay is forced',
  'proxy': 'Disabled because a proxy is set',
  'timeout': 'Timed out',
  'http_5xx': 'Server error (HTTP 5xx)',
  'sym_class_unknown': 'NAT type not determined yet',
  'sym_cgnat': 'Carrier-grade NAT, no hole punching',
  'sym_ip_varies': 'Several exit IPs, no hole punching',
  'sym_ip_mismatch': 'Exit IP differs from the one the server sees',
  'sym_peer_old': 'Peer does not support port-prediction punching',
  'sym_peer_not_cone': 'Peer is also behind a symmetric NAT',
  'sym_stun_fail': 'STUN did not answer',
  'sym_miss_r1': 'Port prediction missed (round 1)',
  'sym_miss_r2': 'Port prediction missed (round 2)',
  'sym_miss_r3': 'Port prediction missed (round 3)',
  'sym_hit_r1': 'Port prediction hit (round 1)',
  'sym_hit_r2': 'Port prediction hit (round 2)',
  'sym_hit_r3': 'Port prediction hit (round 3)',
  'sym_deadline': 'Port prediction timed out',
  'sym_kcp_fail': 'Punched through, but the connection failed',
  'sym_cooldown': 'Skipped after recent failures',
  'sym_source_cooldown': 'Skipped: the peer was asked moments ago',
};

String channelName(String id, Translate tr) =>
    _names.containsKey(id) ? tr(_names[id]!) : id;

String channelShortName(String id, Translate tr) =>
    _shortNames.containsKey(id) ? tr(_shortNames[id]!) : id;

String channelStateText(String? state, Translate tr) =>
    state == null ? '' : (_states.containsKey(state) ? tr(_states[state]!) : state);

/// A known code is translated, anything else is an error text and shown as it is.
String channelDetailText(String? detail, Translate tr) =>
    detail == null
        ? ''
        : (kChannelDetailCodes.containsKey(detail) ? tr(kChannelDetailCodes[detail]!) : detail);

Color channelColor(String? state) {
  switch (state) {
    case kQmInUse:
      return const Color(0xFF4CAF50);
    case kQmReachable:
      return const Color(0xFF42A5F5);
    case kQmUnreachable:
      return const Color(0xFFEF5350);
    case kQmChecking:
      return const Color(0xFFFFB300);
  }
  return const Color(0xFF9E9E9E);
}

String agoText(int? s, Translate tr) =>
    s == null ? '' : tr('{$s} s ago');

String rttText(int? ms) => ms == null ? '' : '$ms ms';

String tcpRaceText(ChannelInfo c, Translate tr) =>
    c.tcpRaceCount == null || c.tcpHandshakeMs == null || c.tcpRaceCount! <= 1
        ? ''
        : '${tr('TCP {${c.tcpHandshakeMs}} ms')} · ${tr('{${c.tcpRaceCount}} handshakes')}';

String entryText(String? entry, Translate tr) =>
    entry == null ? '' : tr(entry);

/// The header's second line: the transport in use, how long the connection took, the cadence.
String headerText(ChannelSnapshot s, Translate tr) => [
      if (s.activeTransport != null) s.activeTransport!,
      if (s.connectMs != null) tr('connected in {${s.connectMs}} ms'),
      if (s.probeIntervalS != null)
        tr('updated every {${s.probeIntervalS}} s'),
    ].join(' · ');

const _kText = Color.fromARGB(255, 210, 210, 210);
const _kDim = Color.fromARGB(255, 150, 150, 150);

class ChannelDot extends StatelessWidget {
  final String? state;
  const ChannelDot(this.state, {super.key});
  @override
  Widget build(BuildContext context) => Container(
      width: 8,
      height: 8,
      decoration:
          BoxDecoration(color: channelColor(state), shape: BoxShape.circle));
}

/// The one compact line of coloured dots with short labels, there in both views of the monitor;
/// without data yet, a "checking" line.
class ChannelSummaryLine extends StatelessWidget {
  final ChannelSnapshot? snapshot;
  final Translate tr;
  const ChannelSummaryLine(this.snapshot, this.tr, {super.key});

  @override
  Widget build(BuildContext context) {
    final channels = snapshot?.channels ?? const <ChannelInfo>[];
    if (channels.isEmpty) {
      return Row(mainAxisSize: MainAxisSize.min, children: [
        const ChannelDot(kQmChecking),
        const SizedBox(width: 4),
        Text(tr(_states[kQmChecking]!),
            style: const TextStyle(color: _kText, fontSize: 11)),
      ]);
    }
    return Wrap(spacing: 6, runSpacing: 2, children: [
      for (final c in channels)
        Row(mainAxisSize: MainAxisSize.min, children: [
          ChannelDot(c.state),
          const SizedBox(width: 2),
          Text(channelShortName(c.id, tr),
              style: const TextStyle(color: _kText, fontSize: 10)),
        ]),
    ]);
  }
}

class ChannelRow extends StatelessWidget {
  final ChannelInfo c;
  final Translate tr;
  const ChannelRow(this.c, this.tr, {super.key});

  Widget _small(String s, {Color color = _kDim}) =>
      Text(s, style: TextStyle(color: color, fontSize: 10));

  @override
  Widget build(BuildContext context) {
    final showDetail = c.state != kQmInUse &&
        (c.state != kQmReachable || c.detail == 'lost_race');
    final detail = showDetail ? channelDetailText(c.detail, tr) : '';
    final tcpRace = tcpRaceText(c, tr);
    final ice = c.ice;
    final iceLine = ice == null
        ? ''
        : [
            if (ice.state != null) 'ICE ${channelStateText(ice.state, tr)}',
            if (ice.relayed != null)
              tr(ice.relayed! ? 'Relayed' : 'Direct connection'),
          ].join(' · ');
    final stun = c.stun;
    final stunLine = stun == null
        ? ''
        : [
            'STUN',
            if (stun.server != null) stun.server!,
            if (stun.state != null) channelStateText(stun.state, tr),
            if (stun.rttMs != null) rttText(stun.rttMs),
            if (stun.error != null) stun.error!,
          ].join(' · ');
    final sub = [
      if (iceLine.isNotEmpty) iceLine,
      if (detail.isNotEmpty) detail,
      if (tcpRace.isNotEmpty) tcpRace,
    ].join(' · ');
    return Padding(
      padding: const EdgeInsets.symmetric(vertical: 2),
      child: Column(crossAxisAlignment: CrossAxisAlignment.start, children: [
        Row(crossAxisAlignment: CrossAxisAlignment.center, children: [
          ChannelDot(c.state),
          const SizedBox(width: 4),
          Flexible(
              flex: 3,
              child: Text(channelName(c.id, tr),
                  maxLines: 1,
                  overflow: TextOverflow.ellipsis,
                  style: const TextStyle(color: Colors.white, fontSize: 11))),
          if (c.entry != null) ...[
            const SizedBox(width: 4),
            Flexible(
              flex: 2,
              child: Container(
                padding: const EdgeInsets.symmetric(horizontal: 3),
                decoration: BoxDecoration(
                    border: Border.all(color: _kDim),
                    borderRadius: BorderRadius.circular(3)),
                child: Text(entryText(c.entry, tr),
                    maxLines: 1,
                    overflow: TextOverflow.ellipsis,
                    style: const TextStyle(color: _kDim, fontSize: 10)),
              ),
            ),
          ],
          const SizedBox(width: 6),
          // A long host is cut short, never the port: the port is what one looks for.
          Expanded(
              flex: 4,
              child: Row(children: [
                Flexible(
                    child: Text(c.shownHost ?? '',
                        overflow: TextOverflow.ellipsis,
                        maxLines: 1,
                        style: const TextStyle(color: _kText, fontSize: 10))),
                if (c.shownHost != null && c.port != null)
                  Text(':${c.port}',
                      maxLines: 1,
                      style: const TextStyle(color: _kText, fontSize: 10)),
              ])),
        ]),
        Padding(
          padding: const EdgeInsets.only(left: 12),
          child: Wrap(spacing: 6, children: [
            Text(channelStateText(c.state, tr),
                style: TextStyle(color: channelColor(c.state), fontSize: 10)),
            if (c.rttMs != null) _small(rttText(c.rttMs)),
            if (c.checkedAgoS != null) _small(agoText(c.checkedAgoS, tr)),
          ]),
        ),
        if (sub.isNotEmpty)
          Padding(
              padding: const EdgeInsets.only(left: 12), child: _small(sub)),
        if (stunLine.isNotEmpty)
          Padding(
              padding: const EdgeInsets.only(left: 12),
              child: _small(stunLine)),
      ]),
    );
  }
}

/// The largest the monitor may be in the space it is given (the page, or its safe area): 420 wide
/// at most when expanded, 260 collapsed, and always a margin left; three quarters of the height,
/// the rows scrolling in it.
Size qualityMonitorMaxSize(Size available, {required bool expanded}) {
  final w = (available.width - 24).clamp(0.0, expanded ? 420.0 : 260.0);
  final h = (available.height * 0.75).clamp(0.0, double.infinity);
  return Size(w.toDouble(), h.toDouble());
}

/// The monitor's panel: [metrics] (the speed, fps and the rest, as they were), then the channel
/// line (collapsed) or the channel rows (expanded). Bounded in size, the rows scrolling.
class QualityMonitorPanel extends StatelessWidget {
  final List<Widget> metrics;
  final ChannelSnapshot? snapshot;
  final bool expanded;
  final VoidCallback onToggle;
  final Translate tr;
  final double maxWidth;
  final double maxHeight;
  final Color? background;
  const QualityMonitorPanel({
    super.key,
    required this.metrics,
    required this.snapshot,
    required this.expanded,
    required this.onToggle,
    required this.tr,
    required this.maxWidth,
    required this.maxHeight,
    this.background,
  });

  @override
  Widget build(BuildContext context) {
    final s = snapshot;
    final header = s == null ? '' : headerText(s, tr);
    final tip = tr(expanded ? 'Collapse' : 'Expand');
    // The toggle is drawn on top of the body (see below) so the body can be click-through while
    // collapsed; this placeholder keeps its slot in the layout.
    const buttonSize = 22.0;
    final button = Positioned(
      top: 8,
      right: 8,
      child: MouseRegion(
        // Local to the monitor: the pointer over the button is not the remote one.
        cursor: SystemMouseCursors.basic,
        child: Tooltip(
          message: tip,
          child: InkWell(
            key: const ValueKey('quality-monitor-toggle'),
            mouseCursor: SystemMouseCursors.basic,
            onTap: onToggle,
            child: Padding(
              padding: const EdgeInsets.all(2),
              child: Icon(expanded ? Icons.expand_less : Icons.expand_more,
                  size: 18, color: Colors.white),
            ),
          ),
        ),
      ),
    );
    final body = MouseRegion(
      // Local to the monitor once expanded; collapsed, the remote shows through.
      cursor: SystemMouseCursors.basic,
      opaque: expanded,
      child: Container(
        constraints: BoxConstraints(maxWidth: maxWidth, maxHeight: maxHeight),
        padding: const EdgeInsets.all(8),
        color: background ?? const Color(0xCC1E1E1E),
        child: SingleChildScrollView(
          child: Column(
            mainAxisSize: MainAxisSize.min,
            crossAxisAlignment: CrossAxisAlignment.start,
            children: [
              Row(children: [
                Expanded(
                    child: header.isEmpty
                        ? const SizedBox.shrink()
                        : Text(header,
                            maxLines: 2,
                            overflow: TextOverflow.ellipsis,
                            style:
                                const TextStyle(color: _kText, fontSize: 10))),
                const SizedBox(width: buttonSize, height: buttonSize),
              ]),
              ...metrics,
              const SizedBox(height: 4),
              if (!expanded)
                ChannelSummaryLine(s, tr)
              else if (s == null || s.channels.isEmpty)
                ChannelSummaryLine(s, tr)
              else
                for (final c in s.channels) ChannelRow(c, tr),
            ],
          ),
        ),
      ),
    );
    return Stack(children: [
      // Collapsed (the default), nothing but the toggle takes a pointer, so clicks, hover and the
      // wheel reach the remote image below; expanded, the channel rows scroll and are local.
      IgnorePointer(ignoring: !expanded, child: body),
      button,
    ]);
  }
}
