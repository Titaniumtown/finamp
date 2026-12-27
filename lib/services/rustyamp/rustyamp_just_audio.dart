import 'dart:async';
import 'dart:convert';
import 'dart:math';

import 'package:audio_service/audio_service.dart' show MediaItem;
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
    final network = {"id": id, "online": online, "metered": metered};
    if (mapEquals(network, _network)) return;
    _network = network;
    final platform = JustAudioPlatform.instance;
    if (platform is RustyAmpJustAudio) {
      for (final player in platform._players.values) {
        void tell() => player._engine.command({"op": "network", ..._network});
        player._ways.clear();
        // What is to be waited for, and what is passed over, depends on it. What is not to be fetched has to be off its
        // list by the time the engine can.
        if (!online) tell();
        if (player._current != null) player._syncUpcoming(queueChanged: false);
        if (online) tell();
        player._passOn();
      }
    }
  }

  /// Whether there is a connection, as last said by [setNetwork]: null if nothing was said yet.
  static bool? get online => _network["online"] as bool?;

  /// Whether what is fetched is paid for by the byte.
  static bool get metered => _network["metered"] == true;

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
        player._keepPace();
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

  /// Where a track is to be had, given what the app attached to it: the file it has been downloaded to, and whether it
  /// may be streamed otherwise. Asked when a track comes up, and again after [refresh] was told that this may have
  /// changed. Null for a track the app knows nothing of: that is played from the address in the queue.
  ///
  /// Tracks that are neither downloaded nor in the engine's cache nor to be streamed stay in the queue and are passed
  /// over until they can be had.
  static ({String? path, bool mayStream})? Function(dynamic tag)? placeOf;

  /// Called when what the listener asked for, or what comes next, cannot be had at the moment.
  static void Function()? onOutOfReach;

  /// Whether the engine has all of a track of the Jellyfin server in its cache.
  static bool isKept(MediaItem item) {
    final platform = JustAudioPlatform.instance;
    if (platform is! RustyAmpJustAudio || platform._players.isEmpty) return false;
    return platform._players.values.first._isKept(item);
  }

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
  /// started yet (their gains). With [places] it is looked at anew where
  /// the tracks to come are to be had ([placeOf]). What plays goes on.
  static void refresh({bool tracks = true, bool places = false}) {
    final platform = JustAudioPlatform.instance;
    if (platform is RustyAmpJustAudio) {
      for (final player in platform._players.values) {
        if (player._sent.isEmpty) continue;
        final elsewhere = player._sendServer();
        if (elsewhere) player._upcoming = [];
        if (places) player._ways.clear();
        if (tracks || elsewhere || places) {
          player._syncUpcoming();
          player._syncLevels();
        }
        if (places) player._passOn();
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
      engine = RustyAmp.start({..._config, "events": RustyAmpPlayer._heard});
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

/// How a track can be had: as a file, over the network, from what the engine keeps of earlier streams, or not at all
/// at the moment.
enum _Means { file, stream, kept, none }

typedef _Way = ({_Means means, String? path});

/// See [RustyAmpPlayer._inOrder].
typedef _InOrder = ({List<int> order, List<_Entry> entries, Map<_Entry, int> places});

class RustyAmpPlayer extends AudioPlayerPlatform {
  RustyAmpPlayer(super.id, this._engine, this._server) {
    _engine.onEvent = _onEvent;
  }

  /// How many tracks after the playing one the engine is told of. It
  /// fetches the next few ahead of time and goes from one to the next by
  /// itself, so the app may sleep meanwhile.
  static const _lookAhead = 50;

  /// It is told of more when fewer than this many are left.
  static const _enough = 25;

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

  /// The entry that plays, the id the engine has it under, and the ids of
  /// what the engine was last told comes after it.
  _Entry? _current;
  int? _currentId;
  List<int> _upcoming = [];

  /// Which entry each id handed to the engine stands for. An entry is given
  /// a fresh one each time it comes up, and keeps it as long as it is still
  /// what comes next: by that the engine tells a track that is coming in
  /// already from another one put in its place.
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

  /// The events that mean something here. The engine keeps the others to itself, so as not to wake the app.
  static const _heard = [
    "now_playing",
    "started",
    "buffering",
    "queue_ended",
    "error",
    "quality",
    "output_lost",
    "output_restored",
    "output_moved",
    "ahead",
  ];

  /// What the engine was last told of each kind of setting.
  final Map<String, String> _sent = {};
  bool _fromJellyfin = false;
  int? _errorCode;
  String? _errorMessage;
  bool _released = false;

  @override
  Stream<PlaybackEventMessage> get playbackEventMessageStream => _eventController.stream;

  @override
  Stream<PlayerDataMessage> get playerDataMessageStream => _dataController.stream;

  // ---- The queue as it will play ----

  /// The indexes of [_playlist] in the order they play.
  List<int> get _order => _inOrder.order;

  /// Where [_current] is in [_order], or null if it is not in the queue.
  int? get _place => _inOrder.places[_current];

  final Map<_Entry, _Way> _ways = {};

  /// The way each entry was last handed to the engine.
  final Map<_Entry, _Way> _handedAs = Map.identity();

  /// How [entry] can be had. Looked up once, and again when [RustyAmpJustAudio.refresh] says so.
  _Way _wayTo(_Entry entry) => _ways[entry] ??= () {
    final source = entry.source;
    if (source is! UriAudioSourceMessage) return (means: _Means.file, path: "");
    final place = RustyAmpJustAudio.placeOf?.call(source.tag);
    final uri = Uri.parse(source.uri);
    final path = place != null ? place.path : (uri.isScheme("file") ? uri.toFilePath() : null);
    if (path != null) return (means: _Means.file, path: path);
    if (place?.mayStream ?? true) return (means: _Means.stream, path: null);
    final tag = source.tag;
    return (means: tag is FinampQueueItem && _isKept(tag.item) ? _Means.kept : _Means.none, path: null);
  }();

  bool _isHere(_Entry entry) => _wayTo(entry).means != _Means.none;

  bool _isKept(MediaItem item) {
    final described = _jellyfin(item);
    if (described == null) return false;
    try {
      _sendServer();
      final answer = _engine.query({
        "q": "here",
        "items": [
          {"jellyfin": described},
        ],
      });
      return (answer["here"] as List).first as bool;
    } on RustyAmpException {
      return false;
    }
  }

  /// The first entry that can be had from [place] in the order of play on, or with [step] -1 back.
  _Entry? _nearest(int place, [int step = 1]) {
    final entries = _inOrder.entries;
    for (var i = place; i >= 0 && i < entries.length; i += step) {
      if (_isHere(entries[i])) return entries[i];
    }
    return null;
  }

  /// It is the turn of [_current], and it cannot be had.
  bool _parked = false;

  /// Stops at [entry], which is out of reach, as is all that follows it.
  void _park(_Entry entry) {
    final wasPlaying = _playing;
    _current = entry;
    _upcoming = [];
    _firstLiveId = _nextId;
    _awaitingNewQueue = true;
    _parked = true;
    _playing = false;
    _engine.command({"op": "pause"});
    _state = ProcessingStateMessage.ready;
    _jumpedTo = null;
    _lastPosition = Duration.zero;
    _dataController.add(PlayerDataMessage(playing: false));
    if (wasPlaying) RustyAmpJustAudio.onOutOfReach?.call();
  }

  /// Goes on to the next track that is here when the playing one has come to a halt for want of a connection, and is
  /// not to be waited for any longer.
  void _passOn() {
    final (current, place) = (_current, _place);
    if (current == null || place == null || _parked || !_playing) return;
    // It has run dry, or has not even begun.
    if (_state != ProcessingStateMessage.buffering && !_awaitingNewQueue) return;
    if (RustyAmpJustAudio._network["online"] == true) return;
    if (_isHere(current)) return;
    final next = _nearest(place + 1);
    if (next == null) return;
    _start(next, Duration.zero);
    _emit();
  }

  /// What plays after [_current], as far as the engine is told.
  List<_Entry> _after() {
    final current = _current;
    final place = _place;
    if (current == null || place == null) return [];
    if (_loopMode == LoopModeMessage.one) {
      return List.filled(_lookAhead, current);
    }
    final entries = _inOrder.entries;
    final after = <_Entry>[];
    final passedOver = <_Entry>[];
    for (var step = 1; after.length < _lookAhead && step <= entries.length; step++) {
      var next = place + step;
      if (_loopMode == LoopModeMessage.all) {
        next %= entries.length;
      } else if (next >= entries.length) {
        break;
      }
      final entry = entries[next];
      if (_isHere(entry)) {
        after.add(entry);
      } else if (passedOver.length < _lookAhead) {
        passedOver.add(entry);
      }
    }
    // With nothing else to play and no connection the engine waits for those: it goes on as soon as there is one.
    return after.isEmpty && RustyAmpJustAudio._network["online"] != true ? passedOver : after;
  }

  /// What the engine is told of [entries], with what is known of their
  /// loudness. As far as they are what it has under the ids [known], they
  /// keep those.
  List<Map<String, dynamic>> _describe(List<_Entry> entries, {List<int> known = const []}) {
    final order = _inOrder;
    var same = 0;
    while (same < min(known.length, entries.length) && _handedOver[known[same]] == entries[same]) {
      same++;
    }
    return [for (final (i, entry) in entries.indexed) _describeOne(entry, i < same ? known[i] : _nextId++, order)];
  }

  static List<int> _idsOf(Iterable<Map<String, dynamic>> described) => [
    for (final item in described) item["id"] as int,
  ];

  Map<String, dynamic> _describeOne(_Entry entry, int id, _InOrder order) {
    final described = _describeSource(entry, id);
    final tag = entry.source is UriAudioSourceMessage ? (entry.source as UriAudioSourceMessage).tag : null;
    final level = _levelOf(entry, order);
    if (level != null) described["level"] = level;
    _levels[id] = jsonEncode(level);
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

  /// The queue in the order it plays, and where each entry stands in that. Made once and kept until the queue changes:
  /// it is looked at whenever anything happens, and the queue may be long.
  _InOrder get _inOrder => _inOrderNow ??= () {
    final order = _shuffling && _shuffleOrder.length == _playlist.length
        ? _shuffleOrder
        : List.generate(_playlist.length, (i) => i);
    final entries = [for (final index in order) _playlist[index]];
    return (order: order, entries: entries, places: {for (final (place, entry) in entries.indexed) entry: place});
  }();
  _InOrder? _inOrderNow;

  /// The loudness of [entry] where it stands in the queue.
  Map<String, double>? _levelOf(_Entry entry, _InOrder order) {
    final tag = _tagOf(entry);
    if (tag == null) return null;
    final place = order.places[entry];
    final before = place == null || place == 0 ? null : order.entries[place - 1];
    final after = place == null ? null : order.entries.elementAtOrNull(place + 1);
    final level = RustyAmpJustAudio.levelOf?.call(tag, _tagOf(before), _tagOf(after));
    return level == null || level.values.any((gain) => !gain.isFinite) ? null : level;
  }

  /// Tells the engine what has changed in the loudness of the tracks it
  /// has: by their neighbours, a setting, or a gain that has come in.
  void _syncLevels() {
    if (_released) return;
    _levels.removeWhere((id, _) => !_handedOver.containsKey(id));
    final order = _inOrder;
    final live = {_current, for (final id in _upcoming) _handedOver[id]};
    for (final MapEntry(key: id, value: entry) in _handedOver.entries) {
      if (id < _firstLiveId || !live.contains(entry)) continue;
      final level = _levelOf(entry, order);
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

  Map<String, dynamic> _describeSource(_Entry entry, int id) {
    _handedOver[id] = entry;
    if (_handedOver.length > 1024) {
      _handedOver.removeWhere((old, entry) => old < _nextId - 512 && entry != _current && !_upcoming.contains(old));
    }
    final source = entry.source;
    if (source is! UriAudioSourceMessage) {
      return {"id": id, "path": ""};
    }
    final way = _handedAs[entry] = _wayTo(entry);
    if (way.path != null) {
      return {"id": id, "path": way.path};
    }
    final tag = source.tag;
    final jellyfin = tag is FinampQueueItem && _fromJellyfin ? _jellyfin(tag.item) : null;
    if (jellyfin != null) {
      return {"id": id, "jellyfin": jellyfin, if (way.means == _Means.kept) "kept_only": true};
    }
    return {"id": id, "url": source.uri, "headers": source.headers ?? <String, String>{}};
  }

  /// What the engine is told of a track of the Jellyfin server.
  static Map<String, dynamic>? _jellyfin(MediaItem media) {
    final item = media.extras?["itemJson"];
    if (item is! Map || item["Id"] is! String) return null;
    final sources = item["MediaSources"];
    final file = sources is List && sources.isNotEmpty && sources.first is Map ? sources.first as Map : null;
    final ticks = item["RunTimeTicks"];
    return {
      "id": item["Id"],
      "seconds": ticks is num ? ticks / 10000000 : media.duration?.inMicroseconds.let((us) => us / 1000000),
      "bits_per_second": file?["Bitrate"],
      "container": file?["Container"] ?? item["Container"],
      "revision": item["Etag"] ?? file?["ETag"],
    };
  }

  /// Whose tracks they are, wherever the server is.
  String? _account;

  bool _saidOutput = false;

  /// Tells the engine [settings], unless it has them already.
  bool _tell(String op, Map<String, dynamic> settings, {String? of}) {
    final text = jsonEncode(settings);
    final kind = "$op${of ?? ""}";
    if (_sent[kind] == text) return false;
    _sent[kind] = text;
    _engine.command({"op": op, ...settings});
    return true;
  }

  /// Tells the engine which server the tracks come from, and every setting, as far as they changed. Returns whether
  /// they come from elsewhere now: what it was handed before is of no use then.
  bool _sendServer() {
    final server = _server();
    final jellyfin = server["jellyfin"];
    _fromJellyfin = jellyfin is Map;
    // At another address it is still the same server: the engine carries on there with all it has.
    final account = jsonEncode([
      if (jellyfin is Map) {...jellyfin, "server": null},
      server["headers"],
    ]);
    final elsewhere = _tell("configure", {"jellyfin": jellyfin, "headers": server["headers"]}) && account != _account;
    _account = account;
    if (elsewhere) {
      // These are told to each server's connection.
      _sent.removeWhere((kind, _) => kind.startsWith("ceiling") || kind.startsWith("budget"));
    }
    _tell("ceiling", {"bits": server["ceiling"]});
    _tell("fades", {"mode": server["fades"] ?? "off"});
    for (final budget in (server["budgets"] as List? ?? const [])) {
      final settings = (budget as Map).cast<String, dynamic>();
      _tell("budget", settings, of: "${settings["id"]}");
    }
    for (final op in const [
      "cache",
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
      if (settings is Map) _tell(op, settings.cast<String, dynamic>());
    }
    final output = server["output"];
    if (output is Map) {
      try {
        _tell("output", output.cast<String, dynamic>());
      } on RustyAmpException catch (e) {
        // An engine that plays to nowhere, as in tests, has no output to choose.
        _logger.fine("RustyAmp has no output to choose: ${e.message}");
      }
    }
    return elsewhere;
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
    _parked = false;
    _handedAs.clear();
    _current = entry;
    _upcoming = [];
    _firstLiveId = _nextId;
    _awaitingNewQueue = true;
    if (!_saidOutput) {
      // There is an engine to ask now: let whoever follows the output look.
      _saidOutput = true;
      scheduleMicrotask(() => RustyAmpJustAudio.outputChanged.value++);
    }
    final items = _describe([entry, ..._after()]);
    final ids = _idsOf(items);
    _currentId = ids.first;
    _upcoming = ids.sublist(1);
    _engine.command({"op": "set_queue", "items": items, "index": 0, "position_ms": position.inMilliseconds});
    _state = ProcessingStateMessage.ready;
    _errorCode = null;
    _errorMessage = null;
    _jump(position);
  }

  /// Brings what the engine has lined up into step with the queue, after
  /// the queue, its order or a mode has changed.
  void _syncUpcoming({bool queueChanged = true}) {
    if (queueChanged) _sendAlbums();
    // What was playing is no longer in the queue, or nothing is.
    if (_parked || (_current != null && _place == null)) return;
    final after = _after();
    // What it has is still right, and all there is or enough for now.
    if ((_upcoming.length == after.length || (_upcoming.length >= _enough && _upcoming.length < after.length)) &&
        Iterable<int>.generate(
          _upcoming.length,
          (i) => i,
        ).every((i) => after[i] == _handedOver[_upcoming[i]] && _handedAs[after[i]] == _wayTo(after[i]))) {
      _syncLevels();
      return;
    }
    final elsewhere = _sendServer();
    final items = _describe(after, known: elsewhere ? const [] : _upcoming);
    _upcoming = _idsOf(items);
    _engine.command({"op": "set_upcoming", "after": _currentId, "items": items});
    _syncLevels();
  }

  // ---- What the engine says ----

  void _onEvent(Map<String, dynamic> event) {
    if (_released) return;
    if (event["event"] == "ahead") {
      _logger.info("Offload ${event["note"]}");
      return;
    }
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
        final at = _upcoming.indexOf(id as int);
        final next = _after().firstOrNull;
        if (at < 0 && id != _currentId && (next == null || _handedOver[id] != next)) {
          // The engine is up to a second ahead, and had begun with this one
          // when another was put in its place. That one plays now.
          if (next != null) {
            _start(next, Duration.zero);
          } else {
            _engine.command({"op": "stop"});
            _runOut();
          }
          _emit();
          return;
        }
        // What the engine has left lined up is what followed this one. If
        // that is lined up once more, it is told anew what follows.
        if (at >= 0 || id != _currentId) _upcoming = at < 0 ? [] : _upcoming.sublist(at + 1);
        _current = _handedOver[id];
        _currentId = id;
        _jumpedTo = null;
        if (_state != ProcessingStateMessage.buffering) _state = ProcessingStateMessage.ready;
        _syncUpcoming(queueChanged: false);
        _emit();
      case "started":
        _jumpedTo = null;
        _emit();
      case "buffering":
        if (_state == ProcessingStateMessage.ready || _state == ProcessingStateMessage.buffering) {
          _state = event["waiting"] == true ? ProcessingStateMessage.buffering : ProcessingStateMessage.ready;
          _emit();
          _passOn();
        }
      case "queue_ended":
        _runOut();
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

  /// Nothing is left to play after [_current]: the queue is over, or all that follows is out of reach.
  void _runOut() {
    _upcoming = [];
    final (place, entries) = (_place, _inOrder.entries);
    final next = place == null
        ? null
        : entries.elementAtOrNull(_loopMode == LoopModeMessage.all ? (place + 1) % entries.length : place + 1);
    if (next != null && !_isHere(next)) {
      _park(next);
    } else {
      _state = ProcessingStateMessage.completed;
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

  // What was last said of the position, from which listeners count on by themselves.
  Duration _emitted = Duration.zero;
  DateTime _emittedAt = DateTime.now();
  double _speed = 1;
  Timer? _pace;

  /// With pauses cut short, spoken tracks get ahead of what listeners count to. While one plays that is looked at now
  /// and then, less often when nobody is looking, and the position said anew when it is a second off.
  void _keepPace() {
    _pace?.cancel();
    _pace = null;
    final tag = _tagOf(_current);
    final speech = _sent["speech"]?.contains('"smart_speed":true') ?? false;
    if (_released || !_playing || !speech || tag == null || !(RustyAmpJustAudio.isSpeech?.call(tag) ?? false)) return;
    _pace = Timer(Duration(seconds: RustyAmpJustAudio._power["in_sight"] == true ? 1 : 15), () {
      final counted = _emitted + DateTime.now().difference(_emittedAt) * _speed;
      if (_state == ProcessingStateMessage.ready && (_position - counted).abs() > const Duration(seconds: 1)) {
        _emit();
      } else {
        _keepPace();
      }
    });
  }

  void _emit() {
    if (_released) return;
    final place = _place;
    final index = place == null ? -1 : _order[place];
    final duration = _duration;
    var position = _state == ProcessingStateMessage.completed && duration != null ? duration : _position;
    if (duration != null && position > duration) position = duration;
    _emitted = position;
    _emittedAt = DateTime.now();
    _keepPace();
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
    _inOrderNow = null;
    _ways.clear();
    _parked = false;
    _current = null;
    _upcoming = [];
    if (_playlist.isEmpty) {
      _engine.command({"op": "stop"});
      _state = ProcessingStateMessage.ready;
      _emit();
      return LoadResponse(duration: null);
    }
    final index = (request.initialIndex ?? (_shuffling ? _order.first : 0)).clamp(0, _playlist.length - 1);
    final wanted = _playlist[index];
    final place = _inOrder.places[wanted]!;
    final entry = _nearest(place) ?? _nearest(place, -1);
    if (entry == null) {
      _park(wanted);
    } else {
      _engine.command({"op": _playing ? "resume" : "pause"});
      _start(entry, entry == wanted ? request.initialPosition ?? Duration.zero : Duration.zero);
    }
    _emit();
    return LoadResponse(duration: _duration);
  }

  @override
  Future<PlayResponse> play(PlayRequest request) async {
    if (_parked) {
      final entry = _nearest(_place ?? 0);
      if (entry == null) {
        _dataController.add(PlayerDataMessage(playing: false));
        RustyAmpJustAudio.onOutOfReach?.call();
        _emit();
        return PlayResponse();
      }
      _start(entry, Duration.zero);
    }
    _playing = true;
    _engine.command({"op": "resume"});
    _emit();
    _passOn();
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
    var position = request.position ?? Duration.zero;
    final wanted = index != null && index >= 0 && index < _playlist.length ? _playlist[index] : _current;
    if (wanted == null) return SeekResponse();
    var target = wanted;
    if ((_parked || wanted != _current) && !_isHere(wanted)) {
      // The next one that is here, in the direction it went.
      final place = _inOrder.places[wanted]!;
      final near = _nearest(place, place < (_place ?? 0) ? -1 : 1);
      if (near == null) {
        RustyAmpJustAudio.onOutOfReach?.call();
        _emit();
        return SeekResponse();
      }
      target = near;
      position = Duration.zero;
    }
    if (_parked || target != _current || _state == ProcessingStateMessage.completed || _place == null) {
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
    _speed = speed;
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
    _inOrderNow = null;
    _dataController.add(PlayerDataMessage(shuffleMode: request.shuffleMode));
    _syncUpcoming();
    return SetShuffleModeResponse();
  }

  @override
  Future<SetShuffleOrderResponse> setShuffleOrder(SetShuffleOrderRequest request) async {
    final message = request.audioSourceMessage;
    if (message is ConcatenatingAudioSourceMessage) {
      _shuffleOrder = message.shuffleOrder;
      _inOrderNow = null;
    }
    _syncUpcoming();
    return SetShuffleOrderResponse();
  }

  @override
  Future<ConcatenatingInsertAllResponse> concatenatingInsertAll(ConcatenatingInsertAllRequest request) async {
    _playlist.insertAll(request.index, request.children.map(_Entry.new));
    _shuffleOrder = request.shuffleOrder;
    _inOrderNow = null;
    _syncUpcoming();
    _emit();
    return ConcatenatingInsertAllResponse();
  }

  @override
  Future<ConcatenatingRemoveRangeResponse> concatenatingRemoveRange(ConcatenatingRemoveRangeRequest request) async {
    final place = _place;
    _playlist.removeRange(request.startIndex, request.endIndex);
    _shuffleOrder = request.shuffleOrder;
    _inOrderNow = null;
    if (_current != null && _place == null) {
      // The playing track was taken out: the one that took its place
      // plays, or the last one if there is none after it.
      if (_playlist.isEmpty) {
        _current = null;
        _upcoming = [];
        _engine.command({"op": "stop"});
      } else {
        final to = min(place ?? 0, _playlist.length - 1);
        final entry = _nearest(to) ?? _nearest(to, -1);
        if (entry == null) {
          _park(_inOrder.entries[to]);
        } else {
          _start(entry, Duration.zero);
        }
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
    _inOrderNow = null;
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
    _pace?.cancel();
    _engine.dispose();
    _eventController.close();
    _dataController.close();
  }
}

extension<T> on T {
  R let<R>(R Function(T) use) => use(this);
}
