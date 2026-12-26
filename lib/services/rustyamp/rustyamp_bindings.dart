import 'dart:convert';
import 'dart:ffi';
import 'dart:io';

import 'package:ffi/ffi.dart';
import 'package:path/path.dart' as path;

/// Where playback is, as the engine tells it.
final class _RaPosition extends Struct {
  @Uint64()
  external int id;
  @Int64()
  external int positionUs;
  @Int32()
  external int paused;
}

class RustyAmpPosition {
  const RustyAmpPosition(this.id, this.position);

  /// The id the item was given when it was handed to the engine.
  final int id;
  final Duration position;
}

class RustyAmpException implements Exception {
  RustyAmpException(this.message);
  final String message;
  @override
  String toString() => "RustyAmpException: $message";
}

/// The RustyAmp audio engine, loaded from its shared library.
///
/// Every call returns at once: the engine does its work on threads of its
/// own and reports back through [onEvent].
class RustyAmp {
  RustyAmp._(this._library, this._handle, this._listener);

  final _Library _library;
  Pointer<Void> _handle;
  final NativeCallable<Void Function(Pointer<Utf8>)> _listener;
  final Pointer<_RaPosition> _position = calloc<_RaPosition>();

  /// Called with each event the engine reports, on the isolate that
  /// created the engine.
  void Function(Map<String, dynamic> event)? onEvent;

  /// The file the engine is in, if it is there to be loaded.
  static bool? _onAndroid;

  static String? findLibrary() {
    if (Platform.isAndroid) {
      // Part of the app, if it was built with it: found by name.
      if (_onAndroid == null) {
        try {
          DynamicLibrary.open("librustyamp.so");
          _onAndroid = true;
        } catch (e) {
          _onAndroid = false;
        }
      }
      return _onAndroid! ? "librustyamp.so" : null;
    }
    final name = Platform.isWindows
        ? "rustyamp.dll"
        : Platform.isMacOS
        ? "librustyamp.dylib"
        : "librustyamp.so";
    final beside = path.dirname(Platform.resolvedExecutable);
    final candidates = [
      Platform.environment["RUSTYAMP_LIBRARY"],
      path.join(beside, "lib", name),
      path.join(beside, name),
    ];
    for (final candidate in candidates) {
      if (candidate != null && File(candidate).existsSync()) {
        return candidate;
      }
    }
    return null;
  }

  /// Starts an engine. Throws if the library is not there or the engine
  /// cannot start (no sound device, for instance).
  static RustyAmp start(Map<String, dynamic> config) {
    final file = findLibrary();
    if (file == null) {
      throw RustyAmpException("the RustyAmp library was not found");
    }
    final library = _Library(DynamicLibrary.open(file));
    final text = jsonEncode(config).toNativeUtf8();
    final handle = library.create(text);
    malloc.free(text);
    if (handle == nullptr) {
      throw RustyAmpException(library.lastError().toDartString());
    }
    late final RustyAmp engine;
    final listener = NativeCallable<Void Function(Pointer<Utf8>)>.listener((Pointer<Utf8> text) {
      final event = text.toDartString();
      library.freeString(text);
      if (engine._handle == nullptr) return;
      engine.onEvent?.call(jsonDecode(event) as Map<String, dynamic>);
    });
    engine = RustyAmp._(library, handle, listener);
    library.setListener(handle, listener.nativeFunction);
    return engine;
  }

  String get version => _library.version().toDartString();

  /// Gives the engine a command. Throws if the engine refuses it.
  void command(Map<String, dynamic> command) {
    if (_handle == nullptr) return;
    final text = jsonEncode(command).toNativeUtf8();
    final result = _library.command(_handle, text);
    malloc.free(text);
    if (result != 0) {
      throw RustyAmpException(_library.lastError().toDartString());
    }
  }

  /// Asks the engine something: `{"q": "usage"}` for how much has been
  /// fetched over each network and how much is kept. Throws if it cannot
  /// be answered.
  Map<String, dynamic> query(Map<String, dynamic> question) {
    if (_handle == nullptr) return {};
    final text = jsonEncode(question).toNativeUtf8();
    final answer = _library.query(_handle, text);
    malloc.free(text);
    if (answer == nullptr) {
      throw RustyAmpException(_library.lastError().toDartString());
    }
    final decoded = jsonDecode(answer.toDartString()) as Map<String, dynamic>;
    _library.freeString(answer);
    return decoded;
  }

  /// Where playback is, or null if nothing is playing.
  RustyAmpPosition? get position {
    if (_handle == nullptr || _library.position(_handle, _position) == 0) return null;
    return RustyAmpPosition(_position.ref.id, Duration(microseconds: _position.ref.positionUs));
  }

  /// 1.0 leaves the audio as it is, 0.0 is silence.
  set volume(double volume) {
    if (_handle != nullptr) _library.setVolume(_handle, volume);
  }

  void dispose() {
    if (_handle == nullptr) return;
    final handle = _handle;
    _handle = nullptr;
    _library.setListener(handle, nullptr);
    _library.free(handle);
    _listener.close();
    calloc.free(_position);
  }
}

class _Library {
  _Library(DynamicLibrary library)
    : create = library.lookupFunction<Pointer<Void> Function(Pointer<Utf8>), Pointer<Void> Function(Pointer<Utf8>)>(
        "rustyamp_new",
      ),
      free = library.lookupFunction<Void Function(Pointer<Void>), void Function(Pointer<Void>)>("rustyamp_free"),
      setListener = library
          .lookupFunction<
            Void Function(Pointer<Void>, Pointer<NativeFunction<Void Function(Pointer<Utf8>)>>),
            void Function(Pointer<Void>, Pointer<NativeFunction<Void Function(Pointer<Utf8>)>>)
          >("rustyamp_set_listener"),
      command = library
          .lookupFunction<Int32 Function(Pointer<Void>, Pointer<Utf8>), int Function(Pointer<Void>, Pointer<Utf8>)>(
            "rustyamp_command",
          ),
      query = library
          .lookupFunction<
            Pointer<Utf8> Function(Pointer<Void>, Pointer<Utf8>),
            Pointer<Utf8> Function(Pointer<Void>, Pointer<Utf8>)
          >("rustyamp_query"),
      position = library
          .lookupFunction<
            Int32 Function(Pointer<Void>, Pointer<_RaPosition>),
            int Function(Pointer<Void>, Pointer<_RaPosition>)
          >("rustyamp_position", isLeaf: true),
      setVolume = library.lookupFunction<Void Function(Pointer<Void>, Float), void Function(Pointer<Void>, double)>(
        "rustyamp_set_volume",
        isLeaf: true,
      ),
      lastError = library.lookupFunction<Pointer<Utf8> Function(), Pointer<Utf8> Function()>("rustyamp_last_error"),
      freeString = library.lookupFunction<Void Function(Pointer<Utf8>), void Function(Pointer<Utf8>)>(
        "rustyamp_free_string",
      ),
      version = library.lookupFunction<Pointer<Utf8> Function(), Pointer<Utf8> Function()>("rustyamp_version");

  final Pointer<Void> Function(Pointer<Utf8>) create;
  final void Function(Pointer<Void>) free;
  final void Function(Pointer<Void>, Pointer<NativeFunction<Void Function(Pointer<Utf8>)>>) setListener;
  final int Function(Pointer<Void>, Pointer<Utf8>) command;
  final Pointer<Utf8> Function(Pointer<Void>, Pointer<Utf8>) query;
  final int Function(Pointer<Void>, Pointer<_RaPosition>) position;
  final void Function(Pointer<Void>, double) setVolume;
  final Pointer<Utf8> Function() lastError;
  final void Function(Pointer<Utf8>) freeString;
  final Pointer<Utf8> Function() version;
}
