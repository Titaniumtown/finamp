import 'dart:async';
import 'dart:convert';
import 'dart:ffi';
import 'dart:io';
import 'dart:typed_data';

import 'package:ffi/ffi.dart';
import 'package:http/http.dart' as http;
import 'package:logging/logging.dart';

import 'rustyamp_bindings.dart';

final _logger = Logger("RustyAmpLink");

typedef _Answered = Void Function(Uint64, Int32, Pointer<Utf8>, Pointer<Uint8>, Size);

/// What came back for a request.
class RustyAmpAnswer {
  const RustyAmpAnswer(this.status, this.headers, this.body, {required this.remembered});

  final int status;
  final Map<String, String> headers;
  final Uint8List body;

  /// It is one from before, given without waiting for the server.
  final bool remembered;
}

/// Goes with the requests made inside [run]: they are for a screen, and can
/// be broken off when that is gone. Their answers can be remembered as well:
/// the next time, the last one is there at once and the server is asked
/// behind the scenes. For what a screen shows, never for anything that
/// must know how things stand.
class ScreenRequests {
  const ScreenRequests._(this.tag, {required this.remember});

  static const _zoneKey = #rustyAmpScreenRequests;
  static int _tags = 0;
  static final Map<String, void Function()> _waiting = {};

  /// Tells who was given a remembered answer, when it did not hold.
  final String tag;

  final bool remember;

  /// What was asked for around here, if anything.
  static ScreenRequests? get current => Zone.current[_zoneKey] as ScreenRequests?;

  /// Runs [body] so that its requests may be answered from memory, with
  /// [remember]. [onChanged] is then called, at most once, if one of those
  /// answers turns out not to hold any more: ask again, and the new one is
  /// there. The function given back is for when nobody looks any more: it
  /// ends that, and with `breakOff` whatever is still being asked as well.
  static (Future<T>, void Function({required bool breakOff})) run<T>(
    Future<T> Function() body, {
    required bool remember,
    void Function()? onChanged,
  }) {
    final tag = "${_tags++}";
    if (onChanged != null) _waiting[tag] = onChanged;
    var done = false;
    final result = runZoned(
      body,
      zoneValues: {_zoneKey: ScreenRequests._(tag, remember: remember)},
    ).whenComplete(() => done = true);
    return (
      result,
      ({required breakOff}) {
        _waiting.remove(tag);
        if (breakOff && !done) RustyAmpLink.main?.command({"op": "cancel", "tag": tag});
      },
    );
  }

  /// [body] as it can be sent to another isolate, with what [current] and
  /// [PatientRequests.current] are here.
  static Future<T> Function(A) carrying<A, T>(Future<T> Function(A) body) {
    final (asked, patience) = (current, PatientRequests.current);
    if (asked == null && patience == null) return body;
    return (argument) =>
        runZoned(() => body(argument), zoneValues: {_zoneKey: asked, PatientRequests._zoneKey: patience});
  }

  static void _changed(List<dynamic> tags) {
    for (final tag in tags) {
      _waiting.remove(tag)?.call();
    }
  }
}

/// Requests that can wait: they go along with whatever is fetched next, a
/// track above all, while the radio is on for that anyway.
abstract final class PatientRequests {
  static const _zoneKey = #rustyAmpPatientRequests;

  /// How long those made here can wait, if they can.
  static Duration? get current => Zone.current[_zoneKey] as Duration?;

  /// Runs [body], whose requests can wait for [patience] at the longest.
  static T run<T>(Duration patience, T Function() body) => runZoned(body, zoneValues: {_zoneKey: patience});

  /// None of them waits any longer.
  static void hurry() => RustyAmpLink.main?.command({"op": "hurry"});
}

/// The application's line to its server through RustyAmp: the same
/// connection, thread and certificates the tracks come over. It is there
/// whether anything plays or not, and does by itself what the application
/// would otherwise have to be awake for.
class RustyAmpLink {
  RustyAmpLink._(this._library, this._link, this._listener);

  /// The one the application's own isolate uses, if there is one.
  static RustyAmpLink? main;

  final _LinkLibrary _library;
  Pointer<Void> _link;
  final NativeCallable<_Answered> _listener;
  final Map<int, Completer<RustyAmpAnswer>> _waiting = {};

  /// Called with everything that is not the answer to a request.
  void Function(Map<String, dynamic> event)? onEvent;

  /// Opens a line. [config] is that of the engine; with `"reports": true`
  /// it is the one that keeps reports for later. Null if there is no
  /// engine here, or it is one from before there were lines.
  static RustyAmpLink? open(Map<String, dynamic> config) {
    final file = RustyAmp.findLibrary();
    if (file == null) return null;
    final _LinkLibrary library;
    try {
      library = _LinkLibrary(DynamicLibrary.open(file));
    } on ArgumentError catch (e) {
      _logger.warning("This RustyAmp has no line for the application: $e");
      return null;
    }
    late final RustyAmpLink link;
    final listener = NativeCallable<_Answered>.listener((
      int number,
      int status,
      Pointer<Utf8> text,
      Pointer<Uint8> body,
      int length,
    ) {
      final head = text.toDartString();
      library.freeString(text);
      final bytes = body == nullptr ? Uint8List(0) : Uint8List.fromList(body.asTypedList(length));
      library.freeBytes(body, length);
      if (link._link != nullptr) link._answered(number, status, head, bytes);
    });
    // Waiting for answers does not keep a program from ending.
    listener.keepIsolateAlive = false;
    final text = jsonEncode(config).toNativeUtf8();
    final pointer = library.create(text, listener.nativeFunction);
    malloc.free(text);
    if (pointer == nullptr) {
      _logger.warning("RustyAmp could not open a line: ${library.lastError().toDartString()}");
      listener.close();
      return null;
    }
    return link = RustyAmpLink._(library, pointer, listener);
  }

  void _answered(int number, int status, String head, Uint8List body) {
    if (number == 0) {
      final event = jsonDecode(head) as Map<String, dynamic>;
      if (event["event"] == "changed") ScreenRequests._changed(event["tags"] as List);
      onEvent?.call(event);
      return;
    }
    final waiting = _waiting.remove(number);
    if (waiting == null) return;
    if (status == 0) {
      waiting.completeError(RustyAmpException(head));
      return;
    }
    final said = jsonDecode(head) as Map<String, dynamic>;
    final headers = <String, String>{};
    for (final pair in said["headers"] as List) {
      final [name as String, value as String] = pair as List;
      headers.update(name, (before) => "$before,$value", ifAbsent: () => value);
    }
    waiting.complete(RustyAmpAnswer(status, headers, body, remembered: said["remembered"] == true));
  }

  /// Sends a request. When [abort] completes, it is broken off. With
  /// [keep], the answer is one that never changes: it is fetched only once
  /// under that name.
  Future<RustyAmpAnswer> send(
    String method,
    Uri url, {
    Map<String, String> headers = const {},
    List<int> body = const [],
    bool follow = false,
    String? keep,
    Future<void>? abort,
  }) {
    if (_link == nullptr) return Future.error(RustyAmpException("the line is closed"));
    final screen = ScreenRequests.current;
    final text = jsonEncode({
      "method": method,
      "url": url.toString(),
      "headers": headers,
      "follow": follow,
      if (screen != null) ...{"tag": screen.tag, "remember": screen.remember && method == "GET"},
      if (keep case final kept?) "keep": kept,
      if (PatientRequests.current case final patience?) "along": patience.inMilliseconds / 1000,
    }).toNativeUtf8();
    final bytes = body.isEmpty ? nullptr : malloc<Uint8>(body.length);
    if (bytes != nullptr) bytes.asTypedList(body.length).setAll(0, body);
    final number = _library.send(_link, text, bytes, body.length);
    malloc.free(text);
    if (bytes != nullptr) malloc.free(bytes);
    if (number == 0) return Future.error(RustyAmpException(_library.lastError().toDartString()));
    final waiting = _waiting[number] = Completer<RustyAmpAnswer>();
    abort?.whenComplete(() {
      if (_waiting.remove(number) == null || _link == nullptr) return;
      _library.cancel(_link, number);
      waiting.completeError(http.RequestAbortedException(url));
    });
    return waiting.future;
  }

  /// Gives the line a command: see `rustyamp/capi/src/link.rs`.
  void command(Map<String, dynamic> command) {
    if (_link == nullptr) return;
    final text = jsonEncode(command).toNativeUtf8();
    final result = _library.command(_link, text);
    malloc.free(text);
    if (result != 0) throw RustyAmpException(_library.lastError().toDartString());
  }

  int _networks = 0;

  /// The device is connected through something else now, or not at all.
  void networkChanged({required bool online, required bool metered}) =>
      command({"op": "network", "id": "${_networks++}", "online": online, "metered": metered});

  /// Tells the server how playback stands. One that [counts], a track that
  /// begins or ends, is kept until the server has it. With [repeat], that
  /// is said again every so often until the next report, with the place
  /// playback has got to by then: nobody has to wake up for it.
  void report(String path, Map<String, dynamic> body, {required bool counts, RustyAmpRepeat? repeat}) => command({
    "op": "report",
    "path": path,
    "body": body,
    "counts": counts,
    if (repeat != null) "repeat": {"path": repeat.path, "body": repeat.body, "seconds": repeat.every.inSeconds},
  });

  void close() {
    if (_link == nullptr) return;
    final link = _link;
    _link = nullptr;
    _library.free(link);
    _listener.close();
    for (final waiting in _waiting.values) {
      waiting.completeError(RustyAmpException("the line was closed"));
    }
    _waiting.clear();
  }
}

class RustyAmpRepeat {
  const RustyAmpRepeat(this.path, this.body, this.every);

  final String path;
  final Map<String, dynamic> body;
  final Duration every;
}

/// The server could not be reached, or the connection failed. Dart's own
/// client says so with an exception that is both of these too, and what
/// may be tried again is told by it.
class _LineException extends http.ClientException implements SocketException {
  _LineException(super.message, super.uri);

  @override
  InternetAddress? get address => null;
  @override
  OSError? get osError => null;
  @override
  int? get port => null;
}

/// Sends the requests of anything that takes a [http.Client] over a
/// [RustyAmpLink].
class RustyAmpHttpClient extends http.BaseClient {
  RustyAmpHttpClient(this._link);

  final RustyAmpLink _link;

  @override
  Future<http.StreamedResponse> send(http.BaseRequest request) async {
    final body = await request.finalize().toBytes();
    final RustyAmpAnswer answer;
    try {
      answer = await _link.send(
        request.method,
        request.url,
        headers: request.headers,
        body: body,
        follow: request.followRedirects,
        abort: request is http.Abortable ? request.abortTrigger : null,
      );
    } on RustyAmpException catch (e) {
      // Broken off by `ScreenRequests`.
      if (e.message == "broken off") throw http.RequestAbortedException(request.url);
      throw _LineException(e.message, request.url);
    }
    return http.StreamedResponse(
      http.ByteStream.fromBytes(answer.body),
      answer.status,
      contentLength: answer.body.length,
      request: request,
      headers: answer.headers,
      isRedirect: answer.status >= 300 && answer.status < 400 && answer.headers.containsKey("location"),
    );
  }
}

class _LinkLibrary {
  _LinkLibrary(DynamicLibrary library)
    : create = library
          .lookupFunction<
            Pointer<Void> Function(Pointer<Utf8>, Pointer<NativeFunction<_Answered>>),
            Pointer<Void> Function(Pointer<Utf8>, Pointer<NativeFunction<_Answered>>)
          >("rustyamp_link_new"),
      command = library
          .lookupFunction<Int32 Function(Pointer<Void>, Pointer<Utf8>), int Function(Pointer<Void>, Pointer<Utf8>)>(
            "rustyamp_link_command",
          ),
      send = library
          .lookupFunction<
            Uint64 Function(Pointer<Void>, Pointer<Utf8>, Pointer<Uint8>, Size),
            int Function(Pointer<Void>, Pointer<Utf8>, Pointer<Uint8>, int)
          >("rustyamp_link_send"),
      cancel = library.lookupFunction<Void Function(Pointer<Void>, Uint64), void Function(Pointer<Void>, int)>(
        "rustyamp_link_cancel",
      ),
      free = library.lookupFunction<Void Function(Pointer<Void>), void Function(Pointer<Void>)>("rustyamp_link_free"),
      freeBytes = library.lookupFunction<Void Function(Pointer<Uint8>, Size), void Function(Pointer<Uint8>, int)>(
        "rustyamp_free_bytes",
      ),
      freeString = library.lookupFunction<Void Function(Pointer<Utf8>), void Function(Pointer<Utf8>)>(
        "rustyamp_free_string",
      ),
      lastError = library.lookupFunction<Pointer<Utf8> Function(), Pointer<Utf8> Function()>("rustyamp_last_error");

  final Pointer<Void> Function(Pointer<Utf8>, Pointer<NativeFunction<_Answered>>) create;
  final int Function(Pointer<Void>, Pointer<Utf8>) command;
  final int Function(Pointer<Void>, Pointer<Utf8>, Pointer<Uint8>, int) send;
  final void Function(Pointer<Void>, int) cancel;
  final void Function(Pointer<Void>) free;
  final void Function(Pointer<Uint8>, int) freeBytes;
  final void Function(Pointer<Utf8>) freeString;
  final Pointer<Utf8> Function() lastError;
}
