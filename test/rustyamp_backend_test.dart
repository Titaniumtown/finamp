@TestOn("linux")
library;

import 'dart:io';
import 'dart:math';
import 'dart:typed_data';

import 'package:audio_service/audio_service.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/models/jellyfin_models.dart';
import 'package:finamp/services/rustyamp/equalizer_band.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:just_audio_platform_interface/just_audio_platform_interface.dart';

/// Drives the RustyAmp backend the way just_audio does, with the engine
/// playing to nowhere at the pace of time. Needs the engine's library:
/// set RUSTYAMP_LIBRARY to where librustyamp.so is.
void main() {
  final available = RustyAmpJustAudio.isAvailable;
  late Directory folder;
  late List<String> tracks;
  late AudioPlayerPlatform player;
  final events = <PlaybackEventMessage>[];
  var players = 0;
  var fades = "off";

  /// A short tone as a WAV file: something for the engine to play.
  String tone(int number, {double seconds = 2.0}) {
    const rate = 48000;
    final frames = (rate * seconds).round();
    final data = ByteData(44 + frames * 4);
    void text(int at, String value) {
      for (var i = 0; i < value.length; i++) {
        data.setUint8(at + i, value.codeUnitAt(i));
      }
    }

    text(0, "RIFF");
    data.setUint32(4, 36 + frames * 4, Endian.little);
    text(8, "WAVEfmt ");
    data.setUint32(16, 16, Endian.little);
    data.setUint16(20, 1, Endian.little);
    data.setUint16(22, 2, Endian.little);
    data.setUint32(24, rate, Endian.little);
    data.setUint32(28, rate * 4, Endian.little);
    data.setUint16(32, 4, Endian.little);
    data.setUint16(34, 16, Endian.little);
    text(36, "data");
    data.setUint32(40, frames * 4, Endian.little);
    for (var i = 0; i < frames; i++) {
      final sample = (sin(2 * pi * (220.0 * (number + 1)) * i / rate) * 8000).round();
      data.setInt16(44 + i * 4, sample, Endian.little);
      data.setInt16(46 + i * 4, sample, Endian.little);
    }
    final file = File("${folder.path}/tone$number.wav");
    file.writeAsBytesSync(data.buffer.asUint8List());
    return file.path;
  }

  AudioSourceMessage source(int number) =>
      ProgressiveAudioSourceMessage(id: "source$number", uri: Uri.file(tracks[number]).toString());

  ConcatenatingAudioSourceMessage queue(List<int> numbers, {List<int>? shuffleOrder}) =>
      ConcatenatingAudioSourceMessage(
        id: "queue",
        children: numbers.map(source).toList(),
        useLazyPreparation: true,
        shuffleOrder: shuffleOrder ?? List.generate(numbers.length, (i) => i),
      );

  /// Waits until an event that [test] accepts has come, counting those
  /// already here from [from] on.
  Future<PlaybackEventMessage> event(
    bool Function(PlaybackEventMessage) test, {
    int from = 0,
    Duration within = const Duration(seconds: 8),
  }) async {
    final deadline = DateTime.now().add(within);
    while (true) {
      for (final event in events.skip(from)) {
        if (test(event)) return event;
      }
      if (DateTime.now().isAfter(deadline)) {
        fail(
          "no such event within $within; last: ${events.isEmpty ? null : "index ${events.last.currentIndex}, ${events.last.processingState}, ${events.last.updatePosition}"}",
        );
      }
      await Future<void>.delayed(const Duration(milliseconds: 20));
    }
  }

  setUpAll(() {
    folder = Directory.systemTemp.createTempSync("rustyamp-backend-test");
    tracks = List.generate(5, tone);
    RustyAmpJustAudio.registerWith(
      config: {"output": "null", "cache_dir": "${folder.path}/cache"},
      // The settings a program hands over, an output to choose among them: an engine that plays to nowhere has
      // none to choose, and carries on.
      server: () => <String, dynamic>{
        "fades": fades,
        "rate_matching": {"mode": "track"},
        "output": {"device": null, "period_ms": 100},
        "sparkle": {"on": true, "shimmer": 51, "room": 17, "stage": 26, "depth": 68, "energy": 0},
        "speech": {"smart_speed": true, "voice_boost": true},
        "pause_fades": {"out_ms": 300, "in_ms": 200},
        "equalizer": {
          "enabled": true,
          "preamp_db": -3.0,
          "bands": [EqualizerBand(hz: 105, gain: 4.5).forEngine()],
        },
      },
    );
  });

  tearDownAll(() => folder.deleteSync(recursive: true));

  setUp(() async {
    events.clear();
    player = await JustAudioPlatform.instance.init(InitRequest(id: "player${players++}"));
    player.playbackEventMessageStream.listen(events.add);
  });

  tearDown(() => JustAudioPlatform.instance.disposeAllPlayers(DisposeAllPlayersRequest()));

  group("the RustyAmp backend", skip: available ? false : "the RustyAmp library is not here", () {
    test("plays a queue through, one track after another, and says when it is over", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1, 2]), initialIndex: 1));
      expect(events.last.currentIndex, 1);
      expect(events.last.processingState, ProcessingStateMessage.ready);
      await player.play(PlayRequest());
      await event((e) => e.currentIndex == 2);
      final done = await event((e) => e.processingState == ProcessingStateMessage.completed);
      expect(done.currentIndex, 2);
    });

    test("says what is done to the audio on its way, and fades it when told", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1])));
      await player.play(PlayRequest());
      await event((e) => e.processingState == ProcessingStateMessage.ready);
      Map<String, dynamic>? signal;
      final deadline = DateTime.now().add(const Duration(seconds: 5));
      while (signal == null && DateTime.now().isBefore(deadline)) {
        await Future<void>.delayed(const Duration(milliseconds: 20));
        signal = RustyAmpJustAudio.signal();
      }
      expect(signal, isNotNull);
      expect(signal!["sparkle"], isTrue);
      expect(signal["untouched"], isFalse);
      expect(signal["equalizer"], {"bands": 1, "preamp_db": -3.0});
      expect((signal["source"] as Map)["rate"], isPositive);
      RustyAmpJustAudio.fade(0.0, const Duration(milliseconds: 50));
      RustyAmpJustAudio.fade(1.0, Duration.zero);
    });

    test("says what there is to play through", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0])));
      await player.play(PlayRequest());
      await event((e) => e.processingState == ProcessingStateMessage.ready);
      // At once: what is in use. Nothing here, playing to nowhere.
      final output = RustyAmpJustAudio.output();
      expect(output, isNotNull);
      expect(output!["engine_rate"], 48000);
      expect(output.containsKey("outputs"), isFalse);
      // After a look: the outputs of this machine, however many it has.
      final outputs = RustyAmpJustAudio.outputs();
      expect(outputs!["outputs"], isA<List<dynamic>>());
      for (final found in outputs["outputs"] as List) {
        expect((found as Map)["id"], isA<String>());
        expect(found["rate"], isA<int>());
      }
    });

    test("asks for each track's loudness by its own neighbours, and again when they change", () async {
      final asked = <String>[];
      RustyAmpJustAudio.levelOf = (tag, before, after) {
        asked.add("$before<$tag>$after");
        return {"track_gain_db": -3.0};
      };
      addTearDown(() => RustyAmpJustAudio.levelOf = null);
      AudioSourceMessage tagged(int number) =>
          ProgressiveAudioSourceMessage(id: "source$number", uri: Uri.file(tracks[number]).toString(), tag: "t$number");
      await player.load(
        LoadRequest(
          audioSourceMessage: ConcatenatingAudioSourceMessage(
            id: "queue",
            children: [0, 1, 2, 3].map(tagged).toList(),
            useLazyPreparation: true,
            shuffleOrder: [0, 1, 2, 3],
          ),
          initialIndex: 1,
        ),
      );
      expect(asked, containsAll(["t0<t1>t2", "t1<t2>t3", "t2<t3>null"]));
      asked.clear();
      RustyAmpJustAudio.syncLevels();
      expect(asked, containsAll(["t0<t1>t2", "t1<t2>t3", "t2<t3>null"]));
      // The track before the one playing taken out: its loudness is asked for again.
      asked.clear();
      await player.concatenatingRemoveRange(
        ConcatenatingRemoveRangeRequest(id: "queue", startIndex: 0, endIndex: 1, shuffleOrder: [0, 1, 2]),
      );
      expect(asked, contains("null<t1>t2"));
    });

    test("fades from song to song, but not between tracks that follow on an album", () async {
      fades = "crossfade";
      addTearDown(() => fades = "off");
      AudioSourceMessage onAlbum(int number, String album, int track) {
        final item = BaseItemDto(
          id: BaseItemId("t$number"),
          name: "t$number",
          albumId: BaseItemId(album),
          indexNumber: track,
        );
        return ProgressiveAudioSourceMessage(
          id: "source$number",
          uri: Uri.file(tracks[number]).toString(),
          tag: FinampQueueItem(
            item: MediaItem(id: "t$number", title: "t$number", extras: {"itemJson": item.toJson()}),
            source: QueueItemSource.fromBaseItem(item),
          ),
        );
      }

      await player.load(
        LoadRequest(
          audioSourceMessage: ConcatenatingAudioSourceMessage(
            id: "queue",
            children: [onAlbum(0, "other", 7), onAlbum(1, "album", 3), onAlbum(2, "album", 4)],
            useLazyPreparation: true,
            shuffleOrder: [0, 1, 2],
          ),
        ),
      );
      await player.play(PlayRequest());
      await player.pause(PauseRequest());

      /// The fade planned from the track that is on into the next, once there is one.
      Future<String?> fade({required Duration within}) async {
        final deadline = DateTime.now().add(within);
        while (DateTime.now().isBefore(deadline)) {
          final join = RustyAmpJustAudio.signal()?["join"] as Map?;
          if (join != null) return join["kind"] as String;
          await Future<void>.delayed(const Duration(milliseconds: 20));
        }
        return null;
      }

      final looking = Stopwatch()..start();
      expect(await fade(within: const Duration(seconds: 30)), "crossfade", reason: "from another song into the album");
      await player.seek(SeekRequest(position: Duration.zero, index: 1));
      // A fade would be planned by then: it takes as long as the one before did.
      expect(await fade(within: looking.elapsed * 2 + const Duration(seconds: 1)), isNull, reason: "within the album");
    });

    test("does not start until told to, and stays where it is when paused", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1])));
      await Future<void>.delayed(const Duration(milliseconds: 2600));
      expect(events.every((e) => e.currentIndex == 0), isTrue, reason: "a player that was not started moved on");
      await player.play(PlayRequest());
      await Future<void>.delayed(const Duration(milliseconds: 700));
      await player.pause(PauseRequest());
      final at = events.last.updatePosition;
      expect(at, greaterThan(const Duration(milliseconds: 300)));
      expect(at, lessThan(const Duration(milliseconds: 1200)));
      final seen = events.length;
      await Future<void>.delayed(const Duration(milliseconds: 2000));
      expect(events.skip(seen).every((e) => e.currentIndex == 0), isTrue, reason: "a paused player moved on");
    });

    test("plays faster when told to", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1])));
      await player.setSpeed(SetSpeedRequest(speed: 2.0));
      final started = DateTime.now();
      await player.play(PlayRequest());
      // Two seconds of track, at twice the speed.
      await event((e) => e.currentIndex == 1, within: const Duration(milliseconds: 1700));
      expect(DateTime.now().difference(started), greaterThan(const Duration(milliseconds: 700)));
      await player.setSpeed(SetSpeedRequest(speed: 1.0));
    });

    test("seeks within a track and to another one", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1, 2, 3])));
      await player.play(PlayRequest());
      await player.seek(SeekRequest(position: const Duration(milliseconds: 1500), index: 3));
      expect(events.last.currentIndex, 3);
      expect(events.last.updatePosition, const Duration(milliseconds: 1500));
      // Half a second of the last track is left.
      await event((e) => e.processingState == ProcessingStateMessage.completed, within: const Duration(seconds: 3));
      // From the end, going back to the start plays again.
      await player.seek(SeekRequest(position: Duration.zero, index: 0));
      expect(events.last.currentIndex, 0);
      expect(events.last.processingState, ProcessingStateMessage.ready);
      await event((e) => e.currentIndex == 1);
    });

    test("follows the queue as tracks are put in, moved and taken out", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1, 2])));
      await player.play(PlayRequest());
      // [0, 4, 1, 2]: the new one is next.
      await player.concatenatingInsertAll(
        ConcatenatingInsertAllRequest(id: "queue", index: 1, children: [source(4)], shuffleOrder: [0, 1, 2, 3]),
      );
      expect(events.last.currentIndex, 0);
      // [0, 2, 4, 1]: now the one moved up is.
      await player.concatenatingMove(
        ConcatenatingMoveRequest(id: "queue", currentIndex: 3, newIndex: 1, shuffleOrder: [0, 1, 2, 3]),
      );
      var seen = events.length;
      await event((e) => e.currentIndex == 1, from: seen);
      // Taking out the one before the playing track leaves it playing, one place up.
      await player.concatenatingRemoveRange(
        ConcatenatingRemoveRangeRequest(id: "queue", startIndex: 0, endIndex: 1, shuffleOrder: [0, 1, 2]),
      );
      expect(events.last.currentIndex, 0);
      expect(events.last.updatePosition, greaterThan(Duration.zero));
      // Taking out the playing track itself starts the one that takes its place.
      await player.concatenatingRemoveRange(
        ConcatenatingRemoveRangeRequest(id: "queue", startIndex: 0, endIndex: 1, shuffleOrder: [0, 1]),
      );
      expect(events.last.currentIndex, 0);
      expect(events.last.updatePosition, Duration.zero);
      seen = events.length;
      await event((e) => e.currentIndex == 1, from: seen);
      await event((e) => e.processingState == ProcessingStateMessage.completed, from: seen);
    });

    test("goes through a long queue by itself, and is told of more in good time", () async {
      final long = List.generate(120, (i) => i % 5);
      await player.load(LoadRequest(audioSourceMessage: queue(long)));
      await player.play(PlayRequest());
      final from = events.length;
      // Far beyond what it was told of first.
      for (final target in [40, 80, 118]) {
        await player.seek(SeekRequest(index: target));
        await event((e) => e.currentIndex == target + 1, from: from);
      }
    });

    test("repeats one track, and the whole queue", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1])));
      await player.setLoopMode(SetLoopModeRequest(loopMode: LoopModeMessage.one));
      await player.play(PlayRequest());
      await Future<void>.delayed(const Duration(milliseconds: 4600));
      expect(events.every((e) => e.currentIndex == 0), isTrue, reason: "repeating one track moved on");
      expect(events.every((e) => e.processingState != ProcessingStateMessage.completed), isTrue);
      await player.setLoopMode(SetLoopModeRequest(loopMode: LoopModeMessage.all));
      var seen = events.length;
      await event((e) => e.currentIndex == 1, from: seen);
      seen = events.length;
      await event((e) => e.currentIndex == 0, from: seen);
    }, timeout: const Timeout(Duration(seconds: 40)));

    test("plays in the shuffled order when shuffling", () async {
      await player.load(LoadRequest(audioSourceMessage: queue([0, 1, 2], shuffleOrder: [2, 0, 1]), initialIndex: 2));
      await player.setShuffleMode(SetShuffleModeRequest(shuffleMode: ShuffleModeMessage.all));
      await player.play(PlayRequest());
      await event((e) => e.currentIndex == 0);
      await event((e) => e.currentIndex == 1);
      final done = await event((e) => e.processingState == ProcessingStateMessage.completed);
      expect(done.currentIndex, 1);
      expect(events.map((e) => e.currentIndex).toSet(), {2, 0, 1});
    });

    test("passes over a track that is not there", () async {
      final missing = ProgressiveAudioSourceMessage(
        id: "missing",
        uri: Uri.file("${folder.path}/missing.flac").toString(),
      );
      await player.load(
        LoadRequest(
          audioSourceMessage: ConcatenatingAudioSourceMessage(
            id: "queue",
            children: [source(0), missing, source(1)],
            useLazyPreparation: true,
            shuffleOrder: [0, 1, 2],
          ),
        ),
      );
      await player.play(PlayRequest());
      await event((e) => e.errorCode != null);
      await event((e) => e.currentIndex == 2);
    });
  });
}
