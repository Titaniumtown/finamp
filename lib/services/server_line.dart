import 'dart:async';
import 'dart:io';

import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/finamp_user_helper.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:get_it/get_it.dart';
import 'package:http/http.dart' as http;
import 'package:http/io_client.dart' as http;
import 'package:logging/logging.dart';
import 'package:path/path.dart' as path_helper;
import 'package:path_provider/path_provider.dart';

final _logger = Logger("ServerLine");

/// Finamp's connection to its server. With the RustyAmp engine in use everything goes through that, over the connection
/// the music comes in on; otherwise it is Dart's own HTTP client, as before.
abstract final class ServerLine {
  /// What the line was opened with, for the worker isolate to open one alike. Null if there is none.
  static Map<String, dynamic>? config;

  static String? _cacheDirectory;

  /// The configuration the engine and the line have in common: they share a connection if these are the same.
  static Map<String, dynamic> get shared => {"cache_dir": _cacheDirectory, "user_agent": "Finamp"};

  static final Map<String, void Function(Map<String, dynamic>)> _listeners = {};

  /// Whether RustyAmp is what plays, or will be.
  static bool get playsWithRustyAmp =>
      RustyAmpJustAudio.isAvailable &&
      (FinampSettingsHelper.finampSettings.useRustyAmp || Platform.environment.containsKey("RUSTYAMP_OUTPUT"));

  /// Whether requests go through it as well. A client certificate is something it has no way to present.
  static bool get _wanted => playsWithRustyAmp && FinampSettingsHelper.finampSettings.clientCertificate == null;

  /// Opens the line, before anything is asked of the server.
  static Future<void> start() async {
    if (Platform.isLinux || Platform.isAndroid) {
      // Streams the engine has fetched are kept here too; it does nothing with this unless it is turned on.
      _cacheDirectory = path_helper.join((await getApplicationCacheDirectory()).path, "rustyamp");
    }
    if (!_wanted) return;
    config = shared;
    final link = RustyAmpLink.main = RustyAmpLink.open({...shared, "reports": true});
    if (link == null) {
      config = null;
      return;
    }
    _logger.info("Requests go through RustyAmp");
    link.onEvent = (event) => _listeners[event["event"]]?.call(event);
  }

  /// Calls [listener] with the events of one kind that come over the line.
  static void listen(String event, void Function(Map<String, dynamic>) listener) => _listeners[event] = listener;

  /// The line, told which server and user it is for. Null if there is none, or nobody is signed in.
  static RustyAmpLink? get ready {
    final link = RustyAmpLink.main;
    if (link == null) return null;
    final users = GetIt.instance<FinampUserHelper>();
    final user = users.currentUser;
    if (user == null) return null;
    link.command({
      "op": "configure",
      "server": user.baseURL,
      "headers": users.authorizationHeaders,
      "account": "${user.serverId}/${user.id}",
    });
    return link;
  }

  /// For the worker isolate: opens a line of its own there, over the same connection.
  static RustyAmpLink? _workers;

  static void startWorker(Map<String, dynamic>? config) {
    if (config != null) _workers = RustyAmpLink.open(config);
  }

  /// A client for requests to the server.
  static http.Client client() {
    final link = RustyAmpLink.main ?? _workers;
    if (link != null) return RustyAmpHttpClient(link);
    return http.IOClient(
      // if we don't get a response by then, it's probably not worth it to wait any longer. this prevents the server
      // connection test from taking too long
      HttpClient()..connectionTimeout = const Duration(seconds: 10),
    );
  }
}
