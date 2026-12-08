import 'dart:async';
import 'dart:convert';

import 'package:bot_toast/bot_toast.dart';
import 'package:flutter/material.dart';
import 'package:flutter_hbb/common/hbbs/hbbs.dart';
import 'package:flutter_hbb/models/ab_model.dart';
import 'package:get/get.dart';

import '../common.dart';
import '../utils/http_service.dart' as http;
import 'model.dart';
import 'platform_model.dart';

enum RecoveryOutcome { done, retry, stop }

/// Schedules foreground network recovery retries without FFI dependencies.
class RecoveryScheduler {
  static const backoffDelays = [
    Duration(seconds: 5),
    Duration(seconds: 10),
    Duration(seconds: 20),
    Duration(seconds: 40),
    Duration(seconds: 60),
  ];

  final Future<RecoveryOutcome> Function() _attempt;
  final Timer Function(Duration, void Function()) _createTimer;
  bool isForeground = true;
  bool _inFlight = false;
  int _backoffIndex = 0;
  int _gen = 0;
  Timer? _timer;

  RecoveryScheduler({
    required Future<RecoveryOutcome> Function() attempt,
    Timer Function(Duration, void Function()) createTimer = Timer.new,
  })  : _attempt = attempt,
        _createTimer = createTimer;

  bool get isScheduled => _timer != null;

  void setForeground(bool foreground) {
    if (isForeground == foreground) return;
    isForeground = foreground;
    if (!foreground) stop();
  }

  void trigger() {
    if (!isForeground || _inFlight) return;
    _timer?.cancel();
    _timer = null;
    _backoffIndex = 0;
    _run();
  }

  void stop() {
    _gen++;
    _timer?.cancel();
    _timer = null;
    _backoffIndex = 0;
    _inFlight = false;
  }

  Future<void> _run() async {
    if (!isForeground || _inFlight) return;
    _inFlight = true;
    final gen = _gen;
    var outcome = RecoveryOutcome.retry;
    try {
      outcome = await _attempt();
    } catch (_) {}
    if (gen != _gen) return;
    _inFlight = false;
    // A bounded round: an error that outlasts it waits for the next network
    // change or return to the foreground rather than retrying every minute.
    if (outcome != RecoveryOutcome.retry ||
        !isForeground ||
        _backoffIndex >= backoffDelays.length) {
      stop();
      return;
    }
    final delay = backoffDelays[_backoffIndex++];
    _timer = _createTimer(delay, () {
      _timer = null;
      _run();
    });
  }
}

class UserModel {
  final RxString userName = ''.obs;
  final RxString displayName = ''.obs;
  final RxString avatar = ''.obs;
  final RxBool isAdmin = false.obs;
  final RxString networkError = ''.obs;
  // True when networkError carries a server-reported error rather than a
  // connectivity failure; netWorkErrorWidget hides the network tip then.
  final RxBool networkErrorFromServer = false.obs;
  bool get isLogin => userName.isNotEmpty;
  String get displayNameOrUserName =>
      displayName.value.trim().isEmpty ? userName.value : displayName.value;
  String get accountLabelWithHandle {
    final username = userName.value.trim();
    if (username.isEmpty) {
      return '';
    }
    final preferred = displayName.value.trim();
    if (preferred.isEmpty || preferred == username) {
      return username;
    }
    return '$preferred (@$username)';
  }

  WeakReference<FFI> parent;
  bool _refreshing = false;
  Future<bool>? _inFlightRefresh;
  int _requestGen = 0;
  late final RecoveryScheduler recovery =
      RecoveryScheduler(attempt: _runRecoveryAttempt);

  UserModel(this.parent) {
    userName.listen((p0) {
      // When user name becomes empty, show login button
      // When user name becomes non-empty:
      //  For _updateLocalUserInfo, network error will be set later
      //  For login success, should clear network error
      networkError.value = '';
    });
  }

  void invalidateRefresh() {
    _requestGen++;
    _refreshing = false;
    _inFlightRefresh = null;
  }

  void _releaseRefresh(int gen, Completer<bool> completer, bool ok) {
    if (gen == _requestGen) {
      _refreshing = false;
      _inFlightRefresh = null;
    }
    if (!completer.isCompleted) completer.complete(ok);
  }

  bool _hasToken() =>
      !bind.isDisableAccount() &&
      bind.mainGetLocalOption(key: 'access_token').isNotEmpty;

  Future<RecoveryOutcome> _runRecoveryAttempt() async {
    final ab = parent.target?.abModel;
    final group = parent.target?.groupModel;
    final listFailed = (ab?.lastPullFailed ?? false) ||
        (ab?.abPullError.isNotEmpty ?? false) ||
        (group?.lastPullFailed ?? false) ||
        ((group?.groupLoadError.isNotEmpty ?? false) &&
            !group!.groupLoadError.value.toLowerCase().contains('disabled'));
    if (!_hasToken() ||
        (networkError.isEmpty && !listFailed && !_refreshing)) {
      return RecoveryOutcome.done;
    }
    invalidateRefresh();
    final userOk = await refreshCurrentUser(updateOther: false);
    if (!_hasToken() || !isLogin) return RecoveryOutcome.stop;
    if (!userOk) {
      return networkErrorFromServer.value
          ? RecoveryOutcome.stop
          : RecoveryOutcome.retry;
    }
    final results = await Future.wait([
      if (ab != null)
        ab.pullAbWithResult(force: ForcePullAb.listAndCurrent, quiet: false),
      if (group != null) group.pullWithResult(force: true, quiet: false),
    ]);
    if (!_hasToken() || !isLogin) return RecoveryOutcome.stop;
    return results.any((ok) => !ok)
        ? RecoveryOutcome.retry
        : RecoveryOutcome.done;
  }

  Future<bool> refreshCurrentUser({bool updateOther = true}) async {
    if (bind.isDisableAccount()) return true;
    if (_refreshing) return await (_inFlightRefresh ?? Future.value(false));
    _refreshing = true;
    final gen = ++_requestGen;
    final completer = Completer<bool>();
    _inFlightRefresh = completer.future;
    var ok = false;
    var runOtherModels = false;
    networkError.value = '';
    networkErrorFromServer.value = false;
    final token = bind.mainGetLocalOption(key: 'access_token');
    if (token == '') {
      _releaseRefresh(gen, completer, true);
      if (updateOther && gen == _requestGen) await updateOtherModels();
      return true;
    }
    _updateLocalUserInfo();
    try {
      final url = await bind.mainGetApiServer();
      final body = {
        'id': await bind.mainGetMyId(),
        'uuid': await bind.mainGetUuid()
      };
      if (gen != _requestGen) return false;
      final response = await http.post(Uri.parse('$url/api/currentUser'),
          headers: {
            'Content-Type': 'application/json',
            'Authorization': 'Bearer $token'
          },
          body: json.encode(body));
      if (gen != _requestGen) return false;
      final status = response.statusCode;
      if (status == 401 || status == 400) {
        await reset(resetOther: status == 401);
        return false;
      }
      final data = json.decode(decode_http_response(response));
      final error = data['error'];
      if (error != null) {
        // The only failure known to come from the server itself, so the
        // check-your-network tip does not apply. Flag before the message is
        // set in the catch below so rebuilds read a consistent pair.
        networkErrorFromServer.value = true;
        throw error;
      }
      _parseAndUpdateUser(UserPayload.fromJson(data));
      networkError.value = '';
      networkErrorFromServer.value = false;
      ok = true;
      runOtherModels = true;
    } catch (e) {
      if (gen != _requestGen) return false;
      debugPrint('Failed to refreshCurrentUser: $e');
      // Surface failures in the address book / group tabs, which offer a
      // retry. Anything not flagged above -- transport errors, non-JSON or
      // unexpected-schema bodies (e.g. a filter's block page) -- keeps the
      // check-your-network tip.
      if (networkError.value.isEmpty) networkError.value = e.toString();
      runOtherModels = true;
    } finally {
      _releaseRefresh(gen, completer, ok);
    }
    if (runOtherModels && updateOther && gen == _requestGen) {
      await updateOtherModels();
    }
    return ok;
  }

  static Map<String, dynamic>? getLocalUserInfo() {
    final userInfo = bind.mainGetLocalOption(key: 'user_info');
    if (userInfo == '') {
      return null;
    }
    try {
      return json.decode(userInfo);
    } catch (e) {
      debugPrint('Failed to get local user info "$userInfo": $e');
    }
    return null;
  }

  _updateLocalUserInfo() {
    final userInfo = getLocalUserInfo();
    if (userInfo != null) {
      userName.value = (userInfo['name'] ?? '').toString();
      displayName.value = (userInfo['display_name'] ?? '').toString();
      avatar.value = (userInfo['avatar'] ?? '').toString();
    }
  }

  Future<void> reset({bool resetOther = false}) async {
    invalidateRefresh();
    recovery.stop();
    networkError.value = '';
    networkErrorFromServer.value = false;
    await bind.mainSetLocalOption(key: 'access_token', value: '');
    await bind.mainSetLocalOption(key: 'user_info', value: '');
    if (resetOther) {
      await gFFI.abModel.reset();
      await gFFI.groupModel.reset();
    }
    userName.value = '';
    displayName.value = '';
    avatar.value = '';
  }

  _parseAndUpdateUser(UserPayload user) {
    userName.value = user.name;
    displayName.value = user.displayName;
    avatar.value = user.avatar;
    isAdmin.value = user.isAdmin;
    bind.mainSetLocalOption(key: 'user_info', value: jsonEncode(user));
    if (isWeb) {
      // ugly here, tmp solution
      bind.mainSetLocalOption(key: 'verifier', value: user.verifier ?? '');
    }
  }

  // update ab and group status
  static Future<void> updateOtherModels() async {
    await Future.wait([
      gFFI.abModel.pullAb(force: ForcePullAb.listAndCurrent, quiet: false),
      gFFI.groupModel.pull()
    ]);
  }

  Future<void> logOut({String? apiServer}) async {
    invalidateRefresh();
    recovery.stop();
    final tag = gFFI.dialogManager.showLoading(translate('Waiting'));
    try {
      final url = apiServer ?? await bind.mainGetApiServer();
      final authHeaders = getHttpHeaders();
      authHeaders['Content-Type'] = "application/json";
      await http
          .post(Uri.parse('$url/api/logout'),
              body: jsonEncode({
                'id': await bind.mainGetMyId(),
                'uuid': await bind.mainGetUuid(),
              }),
              headers: authHeaders)
          .timeout(Duration(seconds: 2));
    } catch (e) {
      debugPrint("request /api/logout failed: err=$e");
    } finally {
      await reset(resetOther: true);
      gFFI.dialogManager.dismissByTag(tag);
    }
  }

  /// throw [RequestException]
  Future<LoginResponse> login(LoginRequest loginRequest) async {
    final url = await bind.mainGetApiServer();
    final resp = await http.post(Uri.parse('$url/api/login'),
        body: jsonEncode(loginRequest.toJson()));

    final Map<String, dynamic> body;
    try {
      body = jsonDecode(decode_http_response(resp));
    } catch (e) {
      debugPrint("login: jsonDecode resp body failed: ${e.toString()}");
      if (resp.statusCode != 200) {
        BotToast.showText(
            contentColor: Colors.red, text: 'HTTP ${resp.statusCode}');
      }
      rethrow;
    }
    if (resp.statusCode != 200) {
      throw RequestException(resp.statusCode, body['error'] ?? '');
    }
    if (body['error'] != null) {
      throw RequestException(0, body['error']);
    }

    return getLoginResponseFromAuthBody(body);
  }

  LoginResponse getLoginResponseFromAuthBody(Map<String, dynamic> body) {
    final LoginResponse loginResponse;
    try {
      loginResponse = LoginResponse.fromJson(body);
    } catch (e) {
      debugPrint("login: jsonDecode LoginResponse failed: ${e.toString()}");
      rethrow;
    }

    final isLogInDone = loginResponse.type == HttpType.kAuthResTypeToken &&
        loginResponse.access_token != null;
    if (isLogInDone) {
      invalidateRefresh();
      recovery.stop();
      networkError.value = '';
      networkErrorFromServer.value = false;
      if (loginResponse.user != null) {
        _parseAndUpdateUser(loginResponse.user!);
      }
    }

    return loginResponse;
  }

  /// Throws on network failures, non-success responses, and invalid response
  /// data. Returns an empty list when no API server is configured or a
  /// successful response contains no third-party login options.
  static Future<List<dynamic>> queryOidcLoginOptions() async {
    final url = await bind.mainGetApiServer();
    if (url.trim().isEmpty) return [];
    final resp = await http.get(Uri.parse('$url/api/login-options'));
    const successStatusCodeStart = 200;
    const successStatusCodeEnd = 300;
    if (resp.statusCode < successStatusCodeStart ||
        resp.statusCode >= successStatusCodeEnd) {
      throw RequestException(
          resp.statusCode, resp.reasonPhrase ?? 'Request failed');
    }
    final List<String> ops = [];
    for (final item in jsonDecode(resp.body)) {
      ops.add(item as String);
    }
    for (final item in ops) {
      if (item.startsWith('common-oidc/')) {
        return jsonDecode(item.substring('common-oidc/'.length));
      }
    }
    return ops
        .where((item) => item.startsWith('oidc/'))
        .map((item) => {'name': item.substring('oidc/'.length)})
        .toList();
  }
}
