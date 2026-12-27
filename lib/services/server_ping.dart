import 'dart:async';
import 'dart:convert';

import 'package:http/http.dart' as http;
import 'package:logging/logging.dart';

final _logger = Logger("ServerPing");

/// Whether there is a Jellyfin server at [url] that answers this user within [limit]. [client] is closed afterwards.
Future<bool> pingServer(
  String url, {
  required Map<String, String> headers,
  required http.Client client,
  Duration limit = const Duration(seconds: 3),
}) async {
  final tooLate = Completer<void>();
  final timer = Timer(limit, tooLate.complete);
  try {
    final base = Uri.parse(url);
    final request = http.AbortableRequest(
      "GET",
      base.replace(pathSegments: [...base.pathSegments.where((part) => part.isNotEmpty), "System", "Endpoint"]),
      abortTrigger: tooLate.future,
    );
    request.headers.addAll(headers);
    request.followRedirects = false;
    final response = await http.Response.fromStream(await client.send(request));
    _logger.fine("$url answered ${response.statusCode}");
    if (response.statusCode != 200) return false;
    // Anything else that listens there does not say this.
    final body = jsonDecode(response.body);
    return body is Map && body.containsKey("IsInNetwork");
  } catch (e) {
    _logger.warning("$url could not be reached${tooLate.isCompleted ? " within ${limit.inSeconds} s" : ""}: $e");
    return false;
  } finally {
    timer.cancel();
    client.close();
  }
}
