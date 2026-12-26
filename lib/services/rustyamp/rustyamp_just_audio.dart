import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:finamp/models/finamp_models.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/services.dart';
import 'package:just_audio_platform_interface/just_audio_platform_interface.dart';
import 'package:logging/logging.dart';

import 'rustyamp_bindings.dart';

final _logger = Logger("RustyAmp");

/// Plays through the RustyAmp engine in place of just_audio's usual
/// backend. just_audio keeps the queue, its order and its modes, as it
/// does with any backend; the engine is told only what plays now and
/// what comes after it, and does the playing: decoding, fetching and
/// caching streams, choosing their quality, and the joins between tracks.
class RustyAmpJustAudio extends JustAudioPlatform {
  RustyAmpJustAudio._(this._config, this._server);

  final Map<String, dynamic> _config;
  final Map<String, dynamic> Function() _server;
  final Map<String, RustyAmpPlayer> _players = {};

  static Map<String, dynamic> _network = {"online": true};

  /// Says what the device is connected through, whenever that changes:
  /// [id] names the network (the engine remembers what each one carries),
  /// [metered] says it is paid for by the byte. Without a connection the
  /// engine asks nothing of the server and gives up on nothing; fetches
  /// go on by themselves once this says there is one again.
  static void setNetwork({String? id, required bool online, bool metered = false}) {
    _network = {"id": id, "online": online, "metered": metered};
    final platform = JustAudioPlatform.instance;
    if (platform is RustyAmpJustAudio) {
      for (final player in platform._players.values) {
        player._engine.command({"op": "network", ..._network});
      }
    }
  }

  static Map<String, dynamic> _power = {"in_sight": true, "offload": false};

  /// Says how much the engine may put off to save power. While the app is
  /// not [inSight] the output takes more audio at a time. With [offload],
  /// it may then be handed seconds ahead to hardware that plays it by
  /// itself, on the Android devices that have it.
  static void setPower({required bool inSight, required bool offload}) {
    if (_power["in_sight"] == inSight && _power["offload"] == offload) return;
    _power = {"in_sight": inSight, "offload": offload};
    final platform = JustAudioPlatform.instance;
    if (platform is RustyAmpJustAudio) {
      for (final player in platform._players.values) {
        player._engine.command({"op": "power", ..._power});
      }
    }
  }

  /// What is known of a track's loudness, as the engine's `level` has it
  /// (`track_gain_db`, or `gain_db` for a gain to use as it is); null
  /// when nothing is known. Given what the app attached to the track
  /// (its `tag`) and to those that play before and after it, since an
  /// album's tracks are leveled together when they are played together.
  /// Asked when a track is handed to the engine and whenever
  /// [syncLevels] is called or the queue changes.
  static Map<String, double>? Function(dynamic tag, dynamic before, dynamic after)? levelOf;

  /// Asks [levelOf] again for the tracks the engine has, and tells it
  /// what has changed. The track that is playing glides to its new gain.
  static void syncLevels() {
    final platform = JustAudioPlatform.instance;
    if (platform is RustyAmpJustAudio) {
      for (final player in platform._players.values) {
        player._syncLevels();
      }
    }
  }

  /// Whether playback goes through this engine.
  static bool get isActive => JustAudioPlatform.instance is RustyAmpJustAudio;

  /// Has the engine take up settings that have changed: what [server]
  /// gives and, with [tracks], what is said of the tracks that have not
  /// started yet (their gains).
  static void refresh({bool tracks = true}) {
    final platform = JustAudioPlatform.instance;
    if (platform is RustyAmpJustAudio) {
      for (final player in platform._players.values) {
        if (player._serverSent == null) continue;
        player._sendServer();
        if (tracks) {
          player._syncUpcoming();
          player._syncLevels();
        }
      }
    }
  }

  /// Counts up whenever playback has come to go through another output:
  /// the listener chose one, the system moved it (headphones were
  /// plugged in), or one came back. Ask [output] for what it is now.
  static final ValueNotifier<int> outputChanged = ValueNotifier(0);

  /// The outputs there are to play through, with the one in use:
  /// `{"outputs": [{"id", "name", "system", "kind", "connection",
  /// "default", "rate", "lowest_rate", "highest_rate", "exclusive"}],
  /// "current": {…, "through": {…}}, "chosen": {"device", …},
  /// "engine_rate": …}`. Looking takes a moment. Null if no player is
  /// running.
  static Map<String, dynamic>? outputs() => _ask("outputs");

  /// The output in use, as the `current` of [outputs] and at once. When
  /// it follows the system's choice, its `through` is the output that
  /// choice is at the moment, where the system says.
  static Map<String, dynamic>? output() => _ask("output");

  /// What is done to the audio between the track heard and the output:
  /// the engine's answer to "signal". Null when nothing plays.
  static Map<String, dynamic>? signal() {
    final signal = _ask("signal");
    return signal == null || signal.isEmpty ? null : signal;
  }

  /// Whether a track is spoken word, given what the app attached to it.
  /// Such tracks are never faded, and may have their pauses cut short.
  static bool Function(dynamic tag)? isSpeech;

  /// Fades everything to silence (0), or back (1), while playback goes
  /// on.
  static void fade(double to, Duration over) {
    final platform = JustAudioPlatform.instance;
    if (platform is RustyAmpJustAudio) {
      for (final player in platform._players.values) {
        player._engine.command({"op": "fade", "to": to, "ms": over.inMilliseconds});
      }
    }
  }

  static Map<String, dynamic>? _ask(String question) {
    final platform = JustAudioPlatform.instance;
    if (platform is! RustyAmpJustAudio || platform._players.isEmpty) return null;
    try {
      return platform._players.values.first._engine.query({"q": question});
    } on RustyAmpException {
      return null;
    }
  }

  /// How much the engine has fetched over each network, and how much it
  /// keeps: `{"networks": [{"id": …, "bytes": …, "bits_per_second": …}],
  /// "cache_bytes": …}`. Null if no player is running.
  static Map<String, dynamic>? usage() {
    final platform = JustAudioPlatform.instance;
    if (platform is! RustyAmpJustAudio || platform._players.isEmpty) return null;
    return platform._players.values.first._engine.query({"q": "usage"});
  }

  /// Whether the engine is there to be used on this machine.
  static bool get isAvailable => RustyAmp.findLibrary() != null;

  /// Makes RustyAmp the backend of every player created from now on.
  ///
  /// [config] is the engine's configuration (where its cache is, for
  /// instance). [server] is asked, whenever tracks are handed over, which
  /// server they come from and what to send with requests to it:
  /// `{"jellyfin": {"server": "https://…"}, "headers": {…}, "ceiling":
  /// 128000, "fades": "sweet"}`: the most bits per second to stream at, if
  /// there is a limit, and how one track goes over into the next ("off",
  /// "crossfade" or "sweet").
  static void registerWith({required Map<String, dynamic> config, required Map<String, dynamic> Function() server}) {
    JustAudioPlatform.instance = RustyAmpJustAudio._(config, server);
  }

  @override
  Future<AudioPlayerPlatform> init(InitRequest request) async {
    if (_players.containsKey(request.id)) {
      throw PlatformException(code: "error", message: "Player ${request.id} already exists!");
    }
    final RustyAmp engine;
    try {
      engine = RustyAmp.start(_config);
    } on RustyAmpException catch (e) {
      throw PlatformException(code: "error", message: e.message);
    }
    _logger.info("RustyAmp ${engine.version} started for player ${request.id}");
    engine.command({"op": "network", ..._network});
    engine.command({"op": "power", ..._power});
    return _players[request.id] = RustyAmpPlayer(request.id, engine, _server);
  }

  @override
  Future<DisposePlayerResponse> disposePlayer(DisposePlayerRequest request) async {
    _players.remove(request.id)?.release();
    return DisposePlayerResponse();
  }

  @override
  Future<DisposeAllPlayersResponse> disposeAllPlayers(DisposeAllPlayersRequest request) async {
    for (final player in _players.values) {
      player.release();
    }
    _players.clear();
    return DisposeAllPlayersResponse();
  }
}

/// One entry of the queue. The same track may be in the queue twice, so
/// entries are told apart by being different objects.
class _Entry {
  _Entry(this.source);
  final AudioSourceMessage source;

  /// Where the track is on its album. Kept, since the whole queue is
  /// looked through whenever it changes.
  late final ({String? album, int? disc, int? track}) place = () {
    final source = this.source;
    final tag = source is UriAudioSourceMessage ? source.tag : null;
    final item = tag is FinampQueueItem ? (tag.item.extras ?? const <String, dynamic>{})["itemJson"] : null;
    if (item is! Map) return (album: null, disc: null, track: null);
    final (album, disc, track) = (item["AlbumId"], item["ParentIndexNumber"], item["IndexNumber"]);
    return (
      album: album is String && album.isNotEmpty ? album : null,
      disc: disc is int ? disc : null,
      track: track is int ? track : null,
    );
  }();
}

class RustyAmpPlayer extends AudioPlayerPlatform {
  RustyAmpPlayer(super.id, this._engine, this._server) {
    _engine.onEvent = _onEvent;
  }

  /// How many tracks after the playing one the engine is told of. It
  /// starts fetching and decoding the first of them ahead of time.
  static const _lookAhead = 2;

  /// How many tracks beyond those are fetched into the engine's cache
  /// ahead of time, when the connection is not paid for by the byte.
  static const _cacheAhead = 4;

  final RustyAmp _engine;
  final Map<String, dynamic> Function() _server;
  final _eventController = StreamController<PlaybackEventMessage>.broadcast();
  final _dataController = StreamController<PlayerDataMessage>.broadcast();

  List<_Entry> _playlist = [];
  List<int> _shuffleOrder = [];
  bool _shuffling = false;
  LoopModeMessage _loopMode = LoopModeMessage.off;
  bool _playing = false;
  ProcessingStateMessage _state = ProcessingStateMessage.idle;

  /// The entry that plays, and the entries the engine was last told come
  /// after it.
  _Entry? _current;
  List<_Entry> _upcoming = [];
  List<_Entry> _cachedAhead = [];

  /// Which entry each id handed to the engine stands for. The engine is
  /// given a fresh id every time, so that an entry may come up again.
  final Map<int, _Entry> _handedOver = {};
  int _nextId = 1;

  /// The engine reports from threads of its own, so word of a queue that
  /// has since been replaced can still arrive. Ids below this are of such
  /// a queue; and until the new one has been heard from, what does not
  /// name a track (that the queue ended, say) is about the old one.
  int _firstLiveId = 1;
  bool _awaitingNewQueue = false;

  /// The position to report until the engine has caught up with a jump.
  Duration? _jumpedTo;
  DateTime _jumpedAt = DateTime.fromMillisecondsSinceEpoch(0);
  Duration _lastPosition = Duration.zero;

  String? _serverSent;
  int? _errorCode;
  String? _errorMessage;
  bool _released = false;

  @override
  Stream<PlaybackEventMessage> get playbackEventMessageStream => _eventController.stream;

  @override
  Stream<PlayerDataMessage> get playerDataMessageStream => _dataController.stream;

  // ---- The queue as it will play ----

  /// The indexes of [_playlist] in the order they play.
  List<int> get _order => _shuffling && _shuffleOrder.length == _playlist.length
      ? _shuffleOrder
      : List.generate(_playlist.length, (i) => i);

  /// Where [_current] is in [_order], or null if it is not in the queue.
  int? get _place {
    final current = _current;
    if (current == null) return null;
    final index = _playlist.indexOf(current);
    if (index < 0) return null;
    final place = _order.indexOf(index);
    return place < 0 ? null : place;
  }

  /// What plays after [_current], as far as the engine is told.
  List<_Entry> _after() => _following(1, _lookAhead);

  /// The [count] entries that play from [first] places after [_current].
  List<_Entry> _following(int first, int count) {
    final current = _current;
    final place = _place;
    if (current == null || place == null) return [];
    if (_loopMode == LoopModeMessage.one) {
      return first > _lookAhead ? [] : List.filled(count, current);
    }
    final order = _order;
    final after = <_Entry>[];
    for (var step = first; step < first + count && step <= order.length; step++) {
      var next = place + step;
      if (_loopMode == LoopModeMessage.all) {
        next %= order.length;
      } else if (next >= order.length) {
        break;
      }
      after.add(_playlist[order[next]]);
    }
    return after;
  }

  /// What the engine is told of [entry], with what is known of its
  /// loudness.
  Map<String, dynamic> _describe(_Entry entry) {
    final described = _describeSource(entry);
    final tag = entry.source is UriAudioSourceMessage ? (entry.source as UriAudioSourceMessage).tag : null;
    final level = _levelOf(entry);
    if (level != null) described["level"] = level;
    _levels[described["id"] as int] = jsonEncode(level);
    // The rate the track is stored at, for an output that follows it.
    final rate = tag is FinampQueueItem ? _rateOf(tag.item.extras?["itemJson"]) : null;
    if (rate != null) described["rate"] = rate;
    if (tag != null && (RustyAmpJustAudio.isSpeech?.call(tag) ?? false)) described["speech"] = true;
    return described;
  }

  /// What the engine was last told of the loudness of each id.
  final Map<int, String> _levels = {};

  static dynamic _tagOf(_Entry? entry) {
    final source = entry?.source;
    return source is UriAudioSourceMessage ? source.tag : null;
  }

  /// The loudness of [entry] where it stands in the queue.
  Map<String, double>? _levelOf(_Entry entry) {
    final tag = _tagOf(entry);
    if (tag == null) return null;
    final order = _order;
    final place = order.indexOf(_playlist.indexOf(entry));
    final before = place > 0 ? _playlist[order[place - 1]] : null;
    final after = place >= 0 && place + 1 < order.length ? _playlist[order[place + 1]] : null;
    final level = RustyAmpJustAudio.levelOf?.call(tag, _tagOf(before), _tagOf(after));
    return level == null || level.values.any((gain) => !gain.isFinite) ? null : level;
  }

  /// Tells the engine what has changed in the loudness of the tracks it
  /// has: by their neighbours, a setting, or a gain that has come in.
  void _syncLevels() {
    if (_released) return;
    _levels.removeWhere((id, _) => !_handedOver.containsKey(id));
    for (final MapEntry(key: id, value: entry) in _handedOver.entries) {
      if (id < _firstLiveId || (entry != _current && !_upcoming.contains(entry))) continue;
      final level = _levelOf(entry);
      final text = jsonEncode(level);
      if (_levels[id] == text) continue;
      _levels[id] = text;
      _engine.command({"op": "level", "id": id, "level": level ?? <String, double>{}});
    }
  }

  /// The sample rate of a track's audio as the server describes it.
  static int? _rateOf(dynamic item) {
    if (item is! Map) return null;
    final sources = item["MediaSources"];
    final file = sources is List && sources.isNotEmpty && sources.first is Map ? sources.first as Map : null;
    for (final streams in [file?["MediaStreams"], item["MediaStreams"]]) {
      if (streams is! List) continue;
      for (final stream in streams) {
        if (stream is Map && stream["Type"] == "Audio" && stream["SampleRate"] is int) {
          return stream["SampleRate"] as int;
        }
      }
    }
    return null;
  }

  Map<String, dynamic> _describeSource(_Entry entry) {
    final id = _nextId++;
    _handedOver[id] = entry;
    _handedOver.removeWhere((old, _) => old < id - 64);
    final source = entry.source;
    if (source is! UriAudioSourceMessage) {
      return {"id": id, "path": ""};
    }
    final uri = Uri.parse(source.uri);
    if (uri.isScheme("file")) {
      return {"id": id, "path": uri.toFilePath()};
    }
    final tag = source.tag;
    if (tag is FinampQueueItem && _serverSent != null && _serverSent!.contains('"jellyfin"')) {
      final item = tag.item.extras?["itemJson"];
      if (item is Map && item["Id"] is String) {
        final sources = item["MediaSources"];
        final file = sources is List && sources.isNotEmpty && sources.first is Map ? sources.first as Map : null;
        final ticks = item["RunTimeTicks"];
        return {
          "id": id,
          "jellyfin": {
            "id": item["Id"],
            "seconds": ticks is num ? ticks / 10000000 : tag.item.duration?.inMicroseconds.let((us) => us / 1000000),
            "bits_per_second": file?["Bitrate"],
            "container": file?["Container"] ?? item["Container"],
            "revision": item["Etag"] ?? file?["ETag"],
          },
        };
      }
    }
    return {"id": id, "url": source.uri, "headers": source.headers ?? <String, String>{}};
  }

  bool _saidOutput = false;

  /// Tells the engine which server the tracks come from, if that changed.
  void _sendServer() {
    final server = _server();
    final text = jsonEncode(server);
    if (text == _serverSent) return;
    _engine.command({"op": "configure", ...server});
    _engine.command({"op": "ceiling", "bits": server["ceiling"]});
    _engine.command({"op": "fades", "mode": server["fades"] ?? "off"});
    for (final budget in (server["budgets"] as List? ?? const [])) {
      _engine.command({"op": "budget", ...(budget as Map).cast<String, dynamic>()});
    }
    for (final op in const [
      "leveling",
      "equalizer",
      "headroom",
      "limiter",
      "rate_matching",
      "speech",
      "pause_fades",
      "sparkle",
    ]) {
      final settings = server[op];
      if (settings is Map) _engine.command({"op": op, ...settings.cast<String, dynamic>()});
    }
    final output = server["output"];
    if (output is Map) {
      try {
        _engine.command({"op": "output", ...output.cast<String, dynamic>()});
      } on RustyAmpException catch (e) {
        // An engine that plays to nowhere, as in tests, has no output to choose.
        _logger.fine("RustyAmp has no output to choose: ${e.message}");
      }
    }
    _serverSent = text;
  }

  /// Whether the whole queue is albums played in order, which stay
  /// without fades. The engine has only the next few tracks, so it is
  /// told. The rules are the engine's own (its `is_consecutive_albums`):
  /// the first album may begin anywhere, every other at its first track,
  /// and within an album each track follows the one before.
  static bool isAlbumsInOrder(Iterable<({String? album, int? disc, int? track})> queue) {
    bool first(int? track) => track != null && track % 100 == 1;
    bool follows(int? a, int? b) => a != null && b != null && a + 1 == b;
    ({String? album, int? disc, int? track})? last;
    var together = false;
    for (final item in queue) {
      final before = last;
      last = item;
      if (item.album == null) return false;
      if (before == null) continue;
      if (item.album != before.album) {
        if (!first(item.track)) return false;
        continue;
      }
      final inOrder =
          before.track == null ||
          (follows(before.track, item.track) && (before.disc == item.disc || follows(before.disc, item.disc))) ||
          (first(item.track) && follows(before.disc, item.disc)) ||
          (first(item.track) && item.track! > 100 && before.disc == item.disc);
      if (!inOrder) return false;
      together = together || (before.track != null && before.track != 0);
    }
    return together;
  }

  bool? _albumsSent;

  void _sendAlbums() {
    final albums = isAlbumsInOrder(_order.map((index) => _playlist[index].place));
    if (albums == _albumsSent) return;
    _albumsSent = albums;
    _engine.command({"op": "albums", "on": albums});
  }

  /// Plays [entry] from [position], dropping whatever was playing.
  void _start(_Entry entry, Duration position) {
    _sendServer();
    _sendAlbums();
    _current = entry;
    _upcoming = _after();
    _firstLiveId = _nextId;
    _awaitingNewQueue = true;
    if (!_saidOutput) {
      // There is an engine to ask now: let whoever follows the output look.
      _saidOutput = true;
      scheduleMicrotask(() => RustyAmpJustAudio.outputChanged.value++);
    }
    _engine.command({
      "op": "set_queue",
      "items": [_describe(entry), ..._upcoming.map(_describe)],
      "index": 0,
      "position_ms": position.inMilliseconds,
    });
    _state = ProcessingStateMessage.ready;
    _errorCode = null;
    _errorMessage = null;
    _jump(position);
    _syncCacheAhead();
  }

  /// Has the engine fetch the tracks that come after the ones it is told
  /// of, so that they are there, and their fades planned, in good time.
  void _syncCacheAhead() {
    final ahead = _following(_lookAhead + 1, _cacheAhead).where((entry) {
      final source = entry.source;
      return source is UriAudioSourceMessage && !source.uri.startsWith("file:");
    }).toList();
    if (ahead.length == _cachedAhead.length &&
        Iterable<int>.generate(ahead.length, (i) => i).every((i) => ahead[i] == _cachedAhead[i])) {
      return;
    }
    _cachedAhead = ahead;
    try {
      _engine.command({"op": "precache", "items": ahead.map(_describe).toList()});
    } on RustyAmpException catch (e) {
      _logger.warning("RustyAmp could not fetch ahead: ${e.message}");
    }
  }

  /// Brings what the engine has lined up into step with the queue, after
  /// the queue, its order or a mode has changed.
  void _syncUpcoming() {
    _syncCacheAhead();
    _sendAlbums();
    if (_current != null && _place == null) {
      // What was playing is no longer in the queue.
      return;
    }
    final after = _after();
    if (after.length == _upcoming.length &&
        Iterable<int>.generate(after.length, (i) => i).every((i) => after[i] == _upcoming[i])) {
      _syncLevels();
      return;
    }
    _sendServer();
    _upcoming = after;
    _engine.command({"op": "set_upcoming", "items": after.map(_describe).toList()});
    _syncLevels();
  }

  // ---- What the engine says ----

  void _onEvent(Map<String, dynamic> event) {
    if (_released) return;
    if (event["event"] == "output_moved" || event["event"] == "output_restored") {
      RustyAmpJustAudio.outputChanged.value++;
    }
    final id = event["id"];
    if (id is int) {
      if (id < _firstLiveId) return;
      // Word of a track of the new queue being played, not of one that
      // is only being fetched.
      if (const {"now_playing", "started", "error"}.contains(event["event"])) {
        _awaitingNewQueue = false;
      }
    } else if (_awaitingNewQueue) {
      return;
    }
    switch (event["event"]) {
      case "now_playing":
        final entry = _handedOver[event["id"]];
        if (entry == null) return;
        _current = entry;
        // What the engine has left lined up is what followed this one.
        final at = _upcoming.indexOf(entry);
        _upcoming = at < 0 ? [] : _upcoming.sublist(at + 1);
        _jumpedTo = null;
        if (_state != ProcessingStateMessage.buffering) _state = ProcessingStateMessage.ready;
        _syncUpcoming();
        _emit();
      case "started":
        _jumpedTo = null;
        _emit();
      case "buffering":
        if (_state == ProcessingStateMessage.ready || _state == ProcessingStateMessage.buffering) {
          _state = event["waiting"] == true ? ProcessingStateMessage.buffering : ProcessingStateMessage.ready;
          _emit();
        }
      case "queue_ended":
        _upcoming = [];
        _state = ProcessingStateMessage.completed;
        _emit();
      case "error":
        _logger.warning("RustyAmp could not play a track: ${event["kind"]}: ${event["message"]}");
        _errorCode = 1;
        _errorMessage = "${event["message"]}";
        _emit();
        _errorCode = null;
        _errorMessage = null;
      case "quality":
        _logger.info(
          "RustyAmp plays ${event["name"]} from ${event["seconds"]} s (${event["why"]}${event["cached"] == true ? ", cached" : ""})",
        );
      case "output_lost":
        _logger.warning("RustyAmp lost its audio output: ${event["message"]}");
      case "output_restored":
        _logger.info("RustyAmp has an audio output again");
    }
  }

  void _jump(Duration position) {
    _jumpedTo = position;
    _jumpedAt = DateTime.now();
    _lastPosition = position;
  }

  Duration get _position {
    final jumped = _jumpedTo;
    if (jumped != null) {
      final since = DateTime.now().difference(_jumpedAt);
      // The engine takes a moment to get to where it was sent.
      if (since < const Duration(seconds: 2)) {
        return jumped;
      }
      _jumpedTo = null;
    }
    final position = _engine.position;
    if (position != null && _handedOver[position.id] == _current) {
      _lastPosition = position.position;
    }
    return _lastPosition;
  }

  Duration? get _duration {
    final source = _current?.source;
    if (source is! IndexedAudioSourceMessage) return null;
    final tag = source.tag;
    return tag is FinampQueueItem ? tag.item.duration : null;
  }

  void _emit() {
    if (_released) return;
    final current = _current;
    final index = current == null ? -1 : _playlist.indexOf(current);
    final duration = _duration;
    var position = _state == ProcessingStateMessage.completed && duration != null ? duration : _position;
    if (duration != null && position > duration) position = duration;
    _eventController.add(
      PlaybackEventMessage(
        processingState: _state,
        updateTime: DateTime.now(),
        updatePosition: position,
        bufferedPosition: position,
        duration: duration,
        icyMetadata: null,
        currentIndex: max(index, 0),
        androidAudioSessionId: null,
        errorCode: _errorCode,
        errorMessage: _errorMessage,
      ),
    );
  }

  // ---- What just_audio asks for ----

  @override
  Future<LoadResponse> load(LoadRequest request) async {
    final message = request.audioSourceMessage;
    if (message is ConcatenatingAudioSourceMessage) {
      _playlist = message.children.map(_Entry.new).toList();
      _shuffleOrder = message.shuffleOrder;
    } else {
      _playlist = [_Entry(message)];
      _shuffleOrder = [0];
    }
    _current = null;
    _upcoming = [];
    if (_playlist.isEmpty) {
      _engine.command({"op": "stop"});
      _state = ProcessingStateMessage.ready;
      _emit();
      return LoadResponse(duration: null);
    }
    final index = (request.initialIndex ?? (_shuffling ? _order.first : 0)).clamp(0, _playlist.length - 1);
    _engine.command({"op": _playing ? "resume" : "pause"});
    _start(_playlist[index], request.initialPosition ?? Duration.zero);
    _emit();
    return LoadResponse(duration: _duration);
  }

  @override
  Future<PlayResponse> play(PlayRequest request) async {
    _playing = true;
    _engine.command({"op": "resume"});
    _emit();
    return PlayResponse();
  }

  @override
  Future<PauseResponse> pause(PauseRequest request) async {
    // Read before pausing, so that the position reported is where it stopped.
    final position = _position;
    _playing = false;
    _engine.command({"op": "pause"});
    _lastPosition = position;
    _emit();
    return PauseResponse();
  }

  @override
  Future<SeekResponse> seek(SeekRequest request) async {
    final index = request.index;
    final position = request.position ?? Duration.zero;
    final target = index != null && index >= 0 && index < _playlist.length ? _playlist[index] : _current;
    if (target == null) return SeekResponse();
    if (target != _current || _state == ProcessingStateMessage.completed || _place == null) {
      _start(target, position);
    } else {
      _engine.command({"op": "seek", "position_ms": position.inMilliseconds});
      _jump(position);
    }
    _emit();
    return SeekResponse();
  }

  @override
  Future<SetVolumeResponse> setVolume(SetVolumeRequest request) async {
    // The backend this one stands in for on desktop (mpv) takes the cube
    // of the volume it is given, and Finamp's volumes are worked out for
    // that. The same is done here so that everything sounds as before.
    final volume = request.volume.clamp(0.0, 1.0);
    _engine.volume = volume * volume * volume;
    _dataController.add(PlayerDataMessage(volume: request.volume));
    return SetVolumeResponse();
  }

  @override
  Future<SetSpeedResponse> setSpeed(SetSpeedRequest request) async {
    // The engine keeps the pitch, and goes from half to twice the speed.
    final speed = request.speed.clamp(0.5, 2.0);
    _engine.command({"op": "speed", "speed": speed});
    _dataController.add(PlayerDataMessage(speed: speed));
    // The position runs at another pace from here: said anew.
    _emit();
    return SetSpeedResponse();
  }

  @override
  Future<SetPitchResponse> setPitch(SetPitchRequest request) async {
    if (request.pitch != 1.0) {
      _logger.warning("RustyAmp does not change the pitch");
    }
    return SetPitchResponse();
  }

  // Android's effects act on Android's own player; the engine has its own leveling and equalizer.
  @override
  Future<AudioEffectSetEnabledResponse> audioEffectSetEnabled(AudioEffectSetEnabledRequest request) async =>
      AudioEffectSetEnabledResponse();

  @override
  Future<AndroidLoudnessEnhancerSetTargetGainResponse> androidLoudnessEnhancerSetTargetGain(
    AndroidLoudnessEnhancerSetTargetGainRequest request,
  ) async => AndroidLoudnessEnhancerSetTargetGainResponse();

  @override
  Future<SetSkipSilenceResponse> setSkipSilence(SetSkipSilenceRequest request) async => SetSkipSilenceResponse();

  @override
  Future<SetLoopModeResponse> setLoopMode(SetLoopModeRequest request) async {
    _loopMode = request.loopMode;
    _dataController.add(PlayerDataMessage(loopMode: _loopMode));
    _syncUpcoming();
    return SetLoopModeResponse();
  }

  @override
  Future<SetShuffleModeResponse> setShuffleMode(SetShuffleModeRequest request) async {
    _shuffling = request.shuffleMode != ShuffleModeMessage.none;
    _dataController.add(PlayerDataMessage(shuffleMode: request.shuffleMode));
    _syncUpcoming();
    return SetShuffleModeResponse();
  }

  @override
  Future<SetShuffleOrderResponse> setShuffleOrder(SetShuffleOrderRequest request) async {
    final message = request.audioSourceMessage;
    if (message is ConcatenatingAudioSourceMessage) {
      _shuffleOrder = message.shuffleOrder;
    }
    _syncUpcoming();
    return SetShuffleOrderResponse();
  }

  @override
  Future<ConcatenatingInsertAllResponse> concatenatingInsertAll(ConcatenatingInsertAllRequest request) async {
    _playlist.insertAll(request.index, request.children.map(_Entry.new));
    _shuffleOrder = request.shuffleOrder;
    _syncUpcoming();
    _emit();
    return ConcatenatingInsertAllResponse();
  }

  @override
  Future<ConcatenatingRemoveRangeResponse> concatenatingRemoveRange(ConcatenatingRemoveRangeRequest request) async {
    final place = _place;
    _playlist.removeRange(request.startIndex, request.endIndex);
    _shuffleOrder = request.shuffleOrder;
    if (_current != null && _place == null) {
      // The playing track was taken out: the one that took its place
      // plays, or the last one if there is none after it.
      if (_playlist.isEmpty) {
        _current = null;
        _upcoming = [];
        _engine.command({"op": "stop"});
      } else {
        final order = _order;
        _start(_playlist[order[min(place ?? 0, order.length - 1)]], Duration.zero);
      }
    } else {
      _syncUpcoming();
    }
    _emit();
    return ConcatenatingRemoveRangeResponse();
  }

  @override
  Future<ConcatenatingMoveResponse> concatenatingMove(ConcatenatingMoveRequest request) async {
    final moved = _playlist.removeAt(request.currentIndex);
    _playlist.insert(request.newIndex, moved);
    _shuffleOrder = request.shuffleOrder;
    _syncUpcoming();
    _emit();
    return ConcatenatingMoveResponse();
  }

  @override
  Future<SetAndroidAudioAttributesResponse> setAndroidAudioAttributes(SetAndroidAudioAttributesRequest request) async =>
      SetAndroidAudioAttributesResponse();

  @override
  Future<SetAutomaticallyWaitsToMinimizeStallingResponse> setAutomaticallyWaitsToMinimizeStalling(
    SetAutomaticallyWaitsToMinimizeStallingRequest request,
  ) async => SetAutomaticallyWaitsToMinimizeStallingResponse();

  @override
  Future<SetCanUseNetworkResourcesForLiveStreamingWhilePausedResponse>
  setCanUseNetworkResourcesForLiveStreamingWhilePaused(
    SetCanUseNetworkResourcesForLiveStreamingWhilePausedRequest request,
  ) async => SetCanUseNetworkResourcesForLiveStreamingWhilePausedResponse();

  @override
  Future<SetPreferredPeakBitRateResponse> setPreferredPeakBitRate(SetPreferredPeakBitRateRequest request) async =>
      SetPreferredPeakBitRateResponse();

  @override
  Future<SetAllowsExternalPlaybackResponse> setAllowsExternalPlayback(SetAllowsExternalPlaybackRequest request) async =>
      SetAllowsExternalPlaybackResponse();

  @override
  Future<DisposeResponse> dispose(DisposeRequest request) async {
    release();
    return DisposeResponse();
  }

  void release() {
    if (_released) return;
    _released = true;
    _engine.dispose();
    _eventController.close();
    _dataController.close();
  }
}

extension<T> on T {
  R let<R>(R Function(T) use) => use(this);
}
