import 'dart:async';
import 'dart:io';

import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:connectivity_plus/connectivity_plus.dart';
import 'package:finamp/components/global_snackbar.dart';
import 'package:finamp/l10n/app_localizations.dart';
import 'package:finamp/services/downloads_service.dart';
import 'package:finamp/services/data_source_service.dart';
import 'package:finamp/services/finamp_user_helper.dart';
import 'package:finamp/services/jellyfin_api_helper.dart';
import 'package:finamp/services/playon_service.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:get_it/get_it.dart';
import 'package:logging/logging.dart';
import 'package:riverpod_annotation/riverpod_annotation.dart';

import '../models/finamp_models.dart';
import 'finamp_settings_helper.dart';

part 'network_manager.g.dart';

final _networkAutomationLogger = Logger('Network Automation');

enum FinampConnectivityState { localNetwork, cellular, none }

enum ServerPingType { local, remote, active }

late List<ConnectivityResult> _latestConnectivity;
Timer? _playOnReconnectRetry;

Future<void> startNetworkAutomation() async {
  final container = GetIt.instance<ProviderContainer>();
  try {
    _latestConnectivity = await Connectivity().checkConnectivity().timeout(Duration(seconds: 3));
  } catch (e) {
    _networkAutomationLogger.severe("Error conducting initial connectivity check: $e", e);
    _latestConnectivity = [];
  }

  Connectivity().onConnectivityChanged.listen(_onConnectivityChange);

  container.listen(setLocalUrlProvider, (_, isLocal) {
    if (isLocal == null) return;
    final user = GetIt.instance<FinampUserHelper>().currentUser;
    if (user == null || user.isLocal == isLocal) return;

    _networkAutomationLogger.info('Setting active server to ${isLocal ? 'local' : 'public'}');
    user.update(newIsLocal: isLocal);
    // All that is fetched from here on comes from there, what is on its way included.
    RustyAmpJustAudio.refresh(tracks: false);
    _schedulePlayOnReconnect();
  }, fireImmediately: true);

  container.listen(setOfflineModeProvider, (_, isOffline) {
    if (isOffline == null || isOffline == FinampSettingsHelper.finampSettings.isOffline) {
      return;
    }
    _networkAutomationLogger.info('Setting offline mode to $isOffline');
    FinampSetters.setIsOffline(isOffline);
    if (!DataSourceService.willShowQueueReloadPrompt(isOffline: isOffline)) {
      GlobalSnackbar.message(
        (context) => AppLocalizations.of(context)!.autoOfflineNotification(isOffline ? 'enabled' : 'disabled'),
      );
    }
  }, fireImmediately: true);

  _tellEngine();
  container.listen(finampSettingsProvider.isOffline, (_, _) => _tellRustyAmp());

  container.listen(networkConnectivityProvider, (previous, value) {
    final state = value.value;
    if (state == null) return;

    if (previous?.value == FinampConnectivityState.localNetwork &&
        state == FinampConnectivityState.cellular &&
        _getDownloads() > 0 &&
        FinampSettingsHelper.finampSettings.requireWifiForDownloads &&
        (Platform.isAndroid || Platform.isIOS)) {
      GlobalSnackbar.message((context) => AppLocalizations.of(context)!.downloadPaused);
    }

    // Reconnect after every usable transport transition, including a return
    // from mobile data to Wi-Fi where the selected URL may not change.
    if (state != FinampConnectivityState.none) {
      _schedulePlayOnReconnect();
    }
  }, fireImmediately: true);
}

int _getDownloads() {
  final downloadsService = GetIt.instance<DownloadsService>();
  downloadsService.updateDownloadCounts();
  return downloadsService.downloadCounts['sync']! +
      downloadsService.downloadStatuses[DownloadItemState.enqueued]! +
      downloadsService.downloadStatuses[DownloadItemState.downloading]!;
}

Future<void> _reconnectPlayOnService() async {
  final playOnService = GetIt.instance<PlayOnService>();
  if (_latestConnectivity.contains(ConnectivityResult.none)) {
    playOnService.closeListener();
    return;
  }
  await playOnService.reconnectAfterNetworkChange();
}

void _schedulePlayOnReconnect() {
  _playOnReconnectRetry?.cancel();
  _playOnReconnectRetry = Timer(Duration.zero, () {
    _playOnReconnectRetry = null;
    unawaited(_reconnectPlayOnService());
  });
}

@riverpod
Future<FinampConnectivityState> networkConnectivity(Ref ref) async {
  // Avoid toggling offline mode for the brief transport gap that some
  // platforms report while handing Wi-Fi over to mobile data. Every network
  // callback invalidates this provider: Riverpod discards an older delayed
  // build, so only the latest rebuild may publish a connectivity state.
  await Future<void>.delayed(const Duration(seconds: 7));
  final results = _latestConnectivity;
  if (results.contains(ConnectivityResult.ethernet) || results.contains(ConnectivityResult.wifi)) {
    return FinampConnectivityState.localNetwork;
  }
  if (results.contains(ConnectivityResult.none)) return FinampConnectivityState.none;
  return FinampConnectivityState.cellular;
}

@riverpod
Future<bool?> serverReachability(Ref ref, ServerPingType target) async {
  // Let the connectivity provider settle before probing either address. This
  // replaces the separate local-address retry and gives every ping variant the
  // same hand-off semantics.
  final connectivity = ref.watch(networkConnectivityProvider);
  if (connectivity.isLoading || connectivity.value == null) return null;

  final state = connectivity.requireValue;
  if (state == FinampConnectivityState.none) return false;

  final api = GetIt.instance<JellyfinApiHelper>();
  switch (target) {
    case ServerPingType.local:
      // Never probe a private address after Android has reported that the
      // local transport is gone: select the public endpoint immediately.
      return state == FinampConnectivityState.localNetwork ? api.pingLocalServer() : false;
    case ServerPingType.remote:
      return api.pingPublicServer();
    case ServerPingType.active:
      // Do not ping the URL that was active before a hand-off: it can still
      // point at the just-lost local route, which would turn auto-offline on
      // before the public fallback is selected. Wait for route selection and
      // reuse the reachability result for that selected endpoint instead.
      final useLocalUrl = ref.watch(setLocalUrlProvider);
      if (useLocalUrl == null) return null;
      return ref.watch(serverReachabilityProvider(useLocalUrl ? ServerPingType.local : ServerPingType.remote)).value;
  }
}

@riverpod
bool? setOfflineMode(Ref ref) {
  if (!ref.watch(finampSettingsProvider.autoOfflineListenerActive)) return null;

  switch (ref.watch(finampSettingsProvider.autoOffline)) {
    case AutoOfflineOption.disconnected:
      final state = ref.watch(networkConnectivityProvider).value;
      return state == null ? null : state == FinampConnectivityState.none;
    case AutoOfflineOption.network:
      final state = ref.watch(networkConnectivityProvider).value;
      return state == null ? null : state != FinampConnectivityState.localNetwork;
    case AutoOfflineOption.unreachable:
      final reachable = ref.watch(serverReachabilityProvider(ServerPingType.active)).value;
      return reachable == null ? null : !reachable;
    case AutoOfflineOption.disabled:
      return null;
  }
}

@riverpod
bool? setLocalUrl(Ref ref) {
  final user = ref.watch(FinampUserHelper.finampCurrentUserProvider);
  if (user == null) return null;
  if (!user.preferLocalNetwork) return false;
  return ref.watch(serverReachabilityProvider(ServerPingType.local)).value;
}

bool _toldOnline = true;

/// What RustyAmp keeps its figures of a network under.
String _networkId = "local";

/// Tells the RustyAmp engine what the device is connected through.
void _tellEngine() {
  final online = !_latestConnectivity.contains(ConnectivityResult.none);
  final mobile =
      _latestConnectivity.isNotEmpty &&
      !_latestConnectivity.contains(ConnectivityResult.wifi) &&
      !_latestConnectivity.contains(ConnectivityResult.ethernet);
  // Without a connection it is still about the last one.
  if (online) _networkId = mobile ? "cellular" : "local";
  RustyAmpJustAudio.setNetwork(id: _networkId, online: online, metered: _networkId == "cellular");
}

/// Tells RustyAmp, both what plays and the line to the server, that the connection is another one or gone. In offline
/// mode the line is to leave the server alone.
void _tellRustyAmp() {
  _tellEngine();
  RustyAmpLink.main?.networkChanged(
    online: !_latestConnectivity.contains(ConnectivityResult.none) && !FinampSettingsHelper.finampSettings.isOffline,
    metered: _networkId == "cellular",
  );
}

Future<void> _onConnectivityChange(List<ConnectivityResult> connections) async {
  _networkAutomationLogger.info('Network change: ${connections.join(', ')}');
  _latestConnectivity = connections;

  final online = !connections.contains(ConnectivityResult.none);
  if (online != _toldOnline || online) {
    _tellRustyAmp();
    _toldOnline = online;
  }

  // Drop stale pooled sockets straight away. The background worker handles
  // this as a normal task, so a reset can run while an older request unwinds.
  unawaited(GetIt.instance<JellyfinApiHelper>().resetNetworkConnections());

  final container = GetIt.instance<ProviderContainer>();
  container.invalidate(networkConnectivityProvider);
  // Each family argument is its own provider instance. Refresh every route:
  // local selection, public fail-over and the active-url offline check.
  for (final target in ServerPingType.values) {
    container.invalidate(serverReachabilityProvider(target));
  }
  // setLocalUrlProvider watches the local reachability provider and therefore
  // invalidates itself when that dependency rebuilds.

  if (connections.contains(ConnectivityResult.none)) {
    _playOnReconnectRetry?.cancel();
    GetIt.instance<PlayOnService>().closeListener();
  }
}
