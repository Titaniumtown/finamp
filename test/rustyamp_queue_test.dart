import 'package:finamp/services/rustyamp/rustyamp_bindings.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:just_audio_platform_interface/just_audio_platform_interface.dart';

/// An engine that plays nothing, and notes what it is told.
class SilentEngine implements RustyAmp {
  final told = <Map<String, dynamic>>[];

  @override
  void Function(Map<String, dynamic> event)? onEvent;

  @override
  RustyAmpPosition? position;

  @override
  void command(Map<String, dynamic> command) => told.add(command);

  @override
  void dispose() {}

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);

  /// The ids it was last told to play next, or after the first of a new queue.
  List<int> get upcoming {
    final last = told.lastWhere((command) => const {"set_queue", "set_upcoming"}.contains(command["op"]));
    final ids = [for (final item in last["items"] as List) (item as Map)["id"] as int];
    return last["op"] == "set_queue" ? ids.sublist(1) : ids;
  }

  /// The file each id stands for.
  String pathOf(int id) => told
      .expand((command) => command["items"] as List? ?? const [])
      .cast<Map<String, dynamic>>()
      .firstWhere((item) => item["id"] == id)["path"]
      .toString();
}

/// What the engine is told of the queue. It goes on into the next track by itself, so by the time the queue is changed it
/// may have begun with that one: what it is told has to say whether that track is still the next.
void main() {
  late SilentEngine engine;
  late RustyAmpPlayer player;
  final shown = <int?>[];
  final states = <ProcessingStateMessage>[];
  final server = <String, dynamic>{};

  AudioSourceMessage source(String name) => ProgressiveAudioSourceMessage(id: name, uri: "file:///$name", tag: name);

  List<int> order(int length) => List.generate(length, (i) => i);

  Future<void> play(List<String> names) async {
    await player.load(
      LoadRequest(
        audioSourceMessage: ConcatenatingAudioSourceMessage(
          id: "queue",
          children: names.map(source).toList(),
          useLazyPreparation: false,
          shuffleOrder: order(names.length),
        ),
      ),
    );
    await player.play(PlayRequest());
  }

  Future<void> insert(int index, String name, {required int length}) => player.concatenatingInsertAll(
    ConcatenatingInsertAllRequest(id: "queue", index: index, children: [source(name)], shuffleOrder: order(length)),
  );

  Future<void> remove(int index, {required int length}) => player.concatenatingRemoveRange(
    ConcatenatingRemoveRangeRequest(id: "queue", startIndex: index, endIndex: index + 1, shuffleOrder: order(length)),
  );

  Future<void> move(int from, int to, {required int length}) => player.concatenatingMove(
    ConcatenatingMoveRequest(id: "queue", currentIndex: from, newIndex: to, shuffleOrder: order(length)),
  );

  Future<void> hear(int id) async {
    engine.position = RustyAmpPosition(id, const Duration(seconds: 1));
    engine.onEvent!({"event": "now_playing", "id": id});
    await pumpEventQueue();
  }

  setUp(() {
    engine = SilentEngine();
    server
      ..clear()
      ..["fades"] = "sweet";
    player = RustyAmpPlayer("player", engine, () => server);
    shown.clear();
    player.playbackEventMessageStream.listen((event) {
      shown.add(event.currentIndex);
      states.add(event.processingState);
    });
  });

  tearDown(() => player.release());

  List<String> upcoming() => [for (final id in engine.upcoming) engine.pathOf(id)];

  test("a track keeps its id while it is still the next one, and another in its place gets its own", () async {
    await play(["a", "b", "c"]);
    final next = engine.upcoming.first;
    await insert(2, "after b", length: 4);
    expect(upcoming(), ["/b", "/after b", "/c"]);
    expect(engine.upcoming.first, next);
    await insert(1, "before b", length: 5);
    expect(upcoming(), ["/before b", "/b", "/after b", "/c"]);
    expect(engine.upcoming, isNot(contains(next)));
  });

  test("a new queue is told once", () async {
    await play(["a", "b", "c"]);
    final said = engine.told.length;
    await hear(engine.upcoming.first - 1);
    expect(engine.told.skip(said), isEmpty);
    expect(shown.last, 0);
  });

  test("what comes next is said to follow the track that was reported last", () async {
    await play(["a", "b", "c"]);
    final next = engine.upcoming.first;
    await insert(3, "d", length: 4);
    expect(engine.told.last["after"], next - 1);
    await hear(next);
    await insert(4, "e", length: 5);
    expect(engine.told.last["after"], next);
  });

  // The engine is up to a second ahead, and had begun with b by the time the queue was changed.
  for (final (what, change, then, place) in <(String, Future<void> Function(), String, int)>[
    ("taken out", () => remove(1, length: 2), "/c", 1),
    ("put behind another", () => insert(1, "x", length: 4), "/x", 1),
    ("moved to the end", () => move(1, 2, length: 3), "/c", 1),
  ]) {
    test("a track that begins although it was $what gives way to the one in its place", () async {
      await play(["a", "b", "c"]);
      final next = engine.upcoming.first;
      await change();
      await hear(next);
      expect(engine.told.last["op"], "set_queue");
      expect(engine.pathOf(((engine.told.last["items"] as List).first as Map)["id"] as int), then);
      expect(shown.last, place);
    });
  }

  test("a last track that begins although it was taken out is the end of the queue", () async {
    await play(["a", "b"]);
    final next = engine.upcoming.first;
    await remove(1, length: 1);
    await hear(next);
    expect(engine.told.last["op"], "stop");
    expect(states.last, ProcessingStateMessage.completed);
    expect(shown.last, 0);
  });

  test("a track that has begun and is next again plays on", () async {
    await play(["a", "b", "c"]);
    final next = engine.upcoming.first;
    await insert(1, "x", length: 4);
    await remove(1, length: 3);
    final said = engine.told.length;
    await hear(next);
    expect([for (final command in engine.told.skip(said)) command["op"]], ["set_upcoming"]);
    expect(engine.told.last["after"], next);
    expect(shown.last, 1);
  });

  test("a track added as the queue ends is not started twice", () async {
    await play(["a"]);
    await insert(1, "b", length: 2);
    final [added] = engine.upcoming;
    engine.onEvent!({"event": "queue_ended"});
    final said = engine.told.length;
    await hear(added);
    expect(engine.told.skip(said), isEmpty);
    expect(shown.last, 1);
  });

  test("tracks keep their ids at another address of the server, and not with another account", () async {
    server["jellyfin"] = {"server": "https://home.example", "token": "one"};
    await play(["a", "b", "c"]);
    final before = engine.upcoming;
    server["jellyfin"] = {"server": "https://away.example", "token": "one"};
    await insert(3, "d", length: 4);
    expect(engine.told.where((command) => command["op"] == "configure"), hasLength(2));
    expect(engine.upcoming.take(2), before);
    server["jellyfin"] = {"server": "https://away.example", "token": "two"};
    await insert(4, "e", length: 5);
    expect(engine.upcoming.toSet().intersection(before.toSet()), isEmpty);
  });

  test("a track taken out gives way when it begins, however long ago it was told of", () async {
    await play([for (var i = 0; i < 60; i++) "$i"]);
    final next = engine.upcoming.first;
    await remove(1, length: 59);
    for (var i = 0; i < 30; i++) {
      await insert(2, "more $i", length: 60 + i);
    }
    await hear(next);
    expect(engine.told.last["op"], "set_queue");
    expect(shown.last, 1);
  });

  test("a queue changed over and over still goes on to the next track", () async {
    await play([for (var i = 0; i < 60; i++) "$i"]);
    final next = engine.upcoming.first;
    for (var i = 0; i < 40; i++) {
      await insert(2, "new $i", length: 61 + i);
    }
    expect(engine.upcoming.first, next);
    await hear(next);
    expect(shown.last, 1);
  });

  // Last here: what is said of the network stays.
  test("the last track within reach, taken out as it begins, is not the end of the queue", () async {
    addTearDown(() => RustyAmpJustAudio.placeOf = null);
    RustyAmpJustAudio.placeOf = (tag) => (path: tag == "a" || tag == "b" ? "/$tag" : null, mayStream: false);
    RustyAmpJustAudio.setNetwork(id: "wifi", online: true);
    await play(["a", "b", "c", "d"]);
    final next = engine.upcoming.single;
    await remove(1, length: 3);
    states.clear();
    await hear(next);
    // Its answer to being stopped.
    engine.onEvent!({"event": "queue_ended"});
    await pumpEventQueue();
    expect(states, isNot(contains(ProcessingStateMessage.completed)));
    // It stops at c, which cannot be had now.
    expect(shown.last, 1);
  });
}
