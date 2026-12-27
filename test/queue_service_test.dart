@TestOn("linux")
library;

import 'dart:async';
import 'dart:io';
import 'dart:typed_data';

import 'package:finamp/components/global_snackbar.dart';
import 'package:finamp/hive_registrar.g.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/models/jellyfin_models.dart';
import 'package:finamp/models/locale_adapter.dart';
import 'package:finamp/models/music_slices.dart';
import 'package:finamp/models/theme_mode_adapter.dart';
import 'package:finamp/services/server_line.dart';
import 'package:finamp/services/android_auto_helper.dart';
import 'package:finamp/services/data_source_service.dart';
import 'package:finamp/services/downloads_service.dart';
import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/finamp_user_helper.dart';
import 'package:finamp/services/jellyfin_api_helper.dart';
import 'package:finamp/services/music_player_background_task.dart';
import 'package:finamp/services/playback_history_service.dart';
import 'package:finamp/services/queue_service.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:get_it/get_it.dart';
import 'package:hive_ce_flutter/adapters.dart';

/// The queue as the app has it: the real service and the real player, with RustyAmp playing to nowhere. Only the
/// server and what is downloaded are made up. Needs the engine's library (RUSTYAMP_LIBRARY) and RUSTYAMP_OUTPUT=null.

class FixtureApi extends Fake implements JellyfinApiHelper {
  @override
  dynamic noSuchMethod(Invocation invocation) {
    if (invocation.memberName == #getItemById) {
      return Future<BaseItemDto>.value(track(int.parse((invocation.positionalArguments.first as BaseItemId).raw)));
    }
    if (invocation.memberName != #getItems) return super.noSuchMethod(invocation);
    final ids = invocation.namedArguments[#itemIds] as List<BaseItemId>?;
    return Future<List<BaseItemDto>?>.value([for (final id in ids ?? const <BaseItemId>[]) track(int.parse(id.raw))]);
  }
}

class FixtureDownload extends Fake implements DownloadItem {
  FixtureDownload(this.file, this.baseItem);
  @override
  final File file;
  @override
  final BaseItemDto baseItem;
}

class FixtureDownloads extends Fake implements DownloadsService {
  late File sound;

  /// Those that are not downloaded.
  final missing = <int>{};

  @override
  bool? isFavorite(BaseItemDto item) => null;

  @override
  DownloadItem? getTrackDownload({BaseItemDto? item, BaseItemId? id}) {
    final wanted = id ?? item!.id;
    return missing.contains(int.parse(wanted.raw)) ? null : FixtureDownload(sound, track(int.parse(wanted.raw)));
  }
}

class FixtureUsers extends Fake implements FinampUserHelper {
  @override
  FinampUser? currentUser = FinampUser(
    id: 'user',
    publicAddress: 'http://127.0.0.1:9',
    localAddress: 'http://127.0.0.1:9',
    preferLocalNetwork: false,
    isLocal: false,
    accessToken: 'token',
    serverId: 'server',
  );
  @override
  Map<String, String> authorizationHeaders = {'Authorization': 'token'};
}

class FixtureAuto extends Fake implements AndroidAutoHelper {}

class FixtureHistory extends Fake implements PlaybackHistoryService {
  @override
  Future<void> reportQueueStatus() async {}
  @override
  Future<void> reportRestoredSessionStatus() async {}
}

/// As the server's look: 32 digits.
BaseItemId idOf(int number) => BaseItemId('$number'.padLeft(32, '0'));

BaseItemDto track(int number) =>
    BaseItemDto(id: idOf(number), name: '$number', type: 'Audio', runTimeTicks: 60 * 10000000, container: 'wav');

/// A server with the sound of every track. Those in [holding] it begins to send, and gets no further.
class SoundServer {
  SoundServer._(this._server, this._sound) {
    _server.listen(_answer);
  }

  static Future<SoundServer> start(File sound) async =>
      SoundServer._(await HttpServer.bind(InternetAddress.loopbackIPv4, 0), sound.readAsBytesSync());

  final HttpServer _server;
  final Uint8List _sound;
  final holding = <int>{};

  /// The tracks that were asked for.
  final asked = <int>[];

  String get address => 'http://127.0.0.1:${_server.port}';

  Future<void> _answer(HttpRequest request) async {
    final parts = request.uri.pathSegments;
    final number = parts.length == 3 && parts.last == 'File' ? int.tryParse(parts[1]) : null;
    final response = request.response;
    try {
      if (number == null) {
        response.statusCode = HttpStatus.notFound;
        return await response.close();
      }
      asked.add(number);
      final range = RegExp(r'bytes=(\d+)-(\d*)').firstMatch(request.headers.value('range') ?? '');
      final from = int.parse(range?.group(1) ?? '0');
      final to = int.tryParse(range?.group(2) ?? '') ?? _sound.length - 1;
      response
        ..statusCode = range == null ? HttpStatus.ok : HttpStatus.partialContent
        ..headers.set('etag', '"$number"')
        ..headers.set('accept-ranges', 'bytes')
        ..contentLength = to + 1 - from;
      if (range != null) response.headers.set('content-range', 'bytes $from-$to/${_sound.length}');
      if (holding.contains(number)) {
        // Some seconds of it.
        if (from == 0) response.add(Uint8List.sublistView(_sound, 0, 100000));
        await response.flush();
        while (holding.contains(number)) {
          await Future<void>.delayed(const Duration(milliseconds: 20));
        }
        response.add(Uint8List.sublistView(_sound, from == 0 ? 100000 : from, to + 1));
      } else {
        response.add(Uint8List.sublistView(_sound, from, to + 1));
      }
      await response.close();
    } on Exception {
      // It was broken off.
    }
  }

  Future<void> stop() {
    holding.clear();
    return _server.close(force: true);
  }
}

List<BaseItemDto> tracks(int from, int to) => [for (var i = from; i < to; i++) track(i)];

const source = QueueItemSource.rawId(
  type: QueueItemSourceType.playlist,
  name: QueueItemSourceName(type: QueueItemSourceNameType.preTranslated, pretranslatedName: 'Fixture'),
  id: '00000000000000000000000000000000',
);
const added = QueueItemSource.rawId(
  type: QueueItemSourceType.nextUp,
  name: QueueItemSourceName(type: QueueItemSourceNameType.preTranslated, pretranslatedName: 'Added'),
  id: '00000000000000000000000000000000',
);

/// A minute of silence, small.
File silence(Directory folder) {
  const rate = 8000;
  const bytes = rate * 60 * 2;
  final data = ByteData(44 + bytes);
  void text(int at, String value) {
    for (var i = 0; i < value.length; i++) {
      data.setUint8(at + i, value.codeUnitAt(i));
    }
  }

  text(0, 'RIFF');
  data.setUint32(4, 36 + bytes, Endian.little);
  text(8, 'WAVEfmt ');
  data.setUint32(16, 16, Endian.little);
  data.setUint16(20, 1, Endian.little);
  data.setUint16(22, 1, Endian.little);
  data.setUint32(24, rate, Endian.little);
  data.setUint32(28, rate * 2, Endian.little);
  data.setUint16(32, 2, Endian.little);
  data.setUint16(34, 16, Endian.little);
  text(36, 'data');
  data.setUint32(40, bytes, Endian.little);
  return File('${folder.path}/silence.wav')..writeAsBytesSync(data.buffer.asUint8List());
}

void main() {
  final binding = TestWidgetsFlutterBinding.ensureInitialized();
  final available = RustyAmpJustAudio.isAvailable && Platform.environment['RUSTYAMP_OUTPUT'] == 'null';
  late Directory directory;
  late QueueService queue;
  late MusicPlayerBackgroundTask player;
  final users = FixtureUsers();
  final downloads = FixtureDownloads();

  setUpAll(() async {
    if (!available) return;
    directory = await Directory.systemTemp.createTemp('finamp-queue-test-');
    for (final channel in ['com.ryanheise.audio_session', 'plugins.flutter.io/path_provider']) {
      binding.defaultBinaryMessenger.setMockMethodCallHandler(
        MethodChannel(channel),
        (call) async => call.method.startsWith('get') && channel.contains('path') ? directory.path : null,
      );
    }
    Hive.init(directory.path);
    if (!Hive.isAdapterRegistered(28)) {
      Hive.registerAdapters();
      Hive.registerAdapter(ThemeModeAdapter());
      Hive.registerAdapter(ColorAdapter());
      Hive.registerAdapter(LocaleAdapter());
    }
    final box = await Hive.openBox<FinampSettings>('FinampSettings');
    await box.put(
      'FinampSettings',
      FinampSettings(
        downloadLocations: [],
        downloadLocationsMap: {},
        tabSortBy: {},
        tabSortOrder: {},
        homeScreenConfiguration: const FinampHomeScreenConfiguration(actions: [], sections: []),
        gridImageSize: 160,
        homeScreenImageSize: 160,
        deviceId: 'queue-fixture',
      ),
    );
    FinampSetters.setAutoExpandPlayerScreen(false);
    await Hive.openBox<FinampStorableQueueInfo>('Queues');
    await Hive.openBox<String>('QueuePlace');
    downloads.sound = silence(directory);
    final services = GetIt.instance
      ..registerSingleton<JellyfinApiHelper>(FixtureApi())
      ..registerSingleton<DownloadsService>(downloads)
      ..registerSingleton<FinampUserHelper>(users)
      ..registerSingleton<ProviderContainer>(ProviderContainer())
      ..registerSingleton<AndroidAutoHelper>(FixtureAuto())
      ..registerSingleton<PlaybackHistoryService>(FixtureHistory());
    await services<ProviderContainer>().read(finampSettingsProvider.future);
    // Not the cache that another run has filled.
    await ServerLine.start();
    player = services.registerSingleton(MusicPlayerBackgroundTask());
    queue = services.registerSingleton(QueueService());
    DataSourceService.create();
  });

  setUp(() async {
    if (!available) return;
    downloads.missing.clear();
    FinampSetters.setPlayerQueueLimit(30000);
    // As when the listener turns offline mode on.
    FinampSetters.setAutoOfflineListenerActive(false);
    FinampSetters.setIsOffline(false);
    await queue.setPlaybackOrder(FinampPlaybackOrder.linear);
  });

  tearDownAll(() async {
    if (!available) return;
    await player.dispose();
    await Hive.close();
    await directory.delete(recursive: true);
  });

  List<String> names(Iterable<FinampQueueItem> items) => [for (final item in items) item.item.title];
  String current() => queue.getQueue().currentTrack!.item.title;
  List<String> nextUp() => names(queue.getQueue().nextUp);
  List<String> upcoming() => names(queue.getQueue().queue);
  List<String> everything() => names(queue.getQueue().fullQueue);

  Future<void> until(bool Function() test, String what) async {
    final deadline = DateTime.now().add(const Duration(seconds: 8));
    while (!test()) {
      if (DateTime.now().isAfter(deadline)) fail('$what did not come about: ${everything()}');
      await Future<void>.delayed(const Duration(milliseconds: 10));
    }
  }

  PreCachedPlayableSlice slow(int from, int ready, int to, Future<void> when) => PreCachedPlayableSlice(
    source: source,
    shuffleState: SliceShuffleState.linear,
    cachedTracks: tracks(from, from + ready),
    fetchTracks: when.then((_) => tracks(from + ready, to)),
    combineTracks: true,
    startingOffset: 0,
  );

  group('tracks that take a while to load', () {
    test('join the queue they belong to', () async {
      final arrive = Completer<void>();
      final started = queue.startSlicePlayback(slow(0, 3, 8, arrive.future));
      await until(() => everything().length == 3, 'the first tracks');
      arrive.complete();
      await started;
      expect(everything(), numbers(0, 8));
      expect(current(), '0');
    });

    test('stay out of a queue started since', () async {
      final arrive = Completer<void>();
      final started = queue.startSlicePlayback(slow(0, 3, 8, arrive.future));
      await until(() => everything().length == 3, 'the first tracks');
      await queue.startPlayback(items: tracks(100, 105), source: source);
      arrive.complete();
      await started;
      expect(everything(), numbers(100, 105));
    });

    test('stay out once the queue has been cleared and another begun', () async {
      final arrive = Completer<void>();
      final started = queue.startSlicePlayback(slow(0, 3, 8, arrive.future));
      await until(() => everything().length == 3, 'the first tracks');
      await queue.stopAndClearQueue();
      await queue.addToQueue(PlayableSlice.simple(tracks(100, 102), source));
      arrive.complete();
      await started;
      expect(everything(), numbers(100, 102));
    });

    test('follow the tracks they continue when others were added or taken out', () async {
      final arrive = Completer<void>();
      final started = queue.startSlicePlayback(slow(0, 4, 8, arrive.future));
      await until(() => everything().length == 4, 'the first tracks');
      await queue.addToNextUp(PlayableSlice.simple(tracks(50, 52), added));
      await queue.addToQueue(PlayableSlice.simple(tracks(60, 61), source));
      await queue.removeAtOffset(3); // Track 1
      arrive.complete();
      await started;
      expect(nextUp(), ['50', '51']);
      expect(upcoming(), ['2', '3', '4', '5', '6', '7', '60']);
    });

    test('are shuffled in among those to come when shuffle was turned on', () async {
      final arrive = Completer<void>();
      final started = queue.startSlicePlayback(slow(0, 4, 40, arrive.future));
      await until(() => everything().length == 4, 'the first tracks');
      await queue.skipByOffset(1);
      await until(() => current() == '1', 'the next track');
      await queue.togglePlaybackOrder();
      await queue.addToNextUp(PlayableSlice.simple(tracks(50, 52), added));
      arrive.complete();
      await started;
      expect(current(), '1');
      expect(nextUp(), ['50', '51']);
      expect(upcoming().toSet(), {'0', ...numbers(2, 40)});
      expect(upcoming(), isNot(orderedEquals(['0', ...numbers(2, 40)])));
      await queue.togglePlaybackOrder();
      expect(everything(), ['0', '1', '50', '51', ...numbers(2, 40)]);
    });

    test('do not come back into a queue whose upcoming tracks were replaced', () async {
      final arrive = Completer<void>();
      final started = queue.startSlicePlayback(slow(0, 3, 8, arrive.future));
      await until(() => everything().length == 3, 'the first tracks');
      await queue.replaceUpcoming(PlayableSlice.simple(tracks(100, 102), source));
      arrive.complete();
      await started;
      expect(everything(), ['0', '100', '101']);
    });
  }, skip: !available);

  group('Next Up with shuffle on', () {
    setUp(() async {
      await queue.startPlayback(items: tracks(0, 10), source: source, order: FinampPlaybackOrder.shuffled);
      await queue.addToNextUp(PlayableSlice.simple(tracks(50, 54), added));
      expect(nextUp(), ['50', '51', '52', '53']);
      await queue.reorderByOffset(1, 3);
      expect(nextUp(), ['51', '52', '50', '53']);
    });

    test('is cleared, and only that, after it was rearranged and played into', () async {
      await queue.skipByOffset(1);
      await until(() => current() == '51', 'the first of Next Up');
      final rest = upcoming();
      expect(nextUp(), ['52', '50', '53']);
      await queue.clearNextUp();
      expect(nextUp(), isEmpty);
      expect(current(), '51');
      expect(upcoming(), rest);
      expect(rest, hasLength(9));
    });

    test('is added to at its end after it was rearranged', () async {
      await queue.reorderByOffset(4, 1);
      expect(nextUp(), ['53', '51', '52', '50']);
      await queue.skipByOffset(1);
      await until(() => current() == '53', 'the first of Next Up');
      final rest = upcoming();
      await queue.addToNextUp(PlayableSlice.simple(tracks(60, 62), added));
      expect(nextUp(), ['51', '52', '50', '60', '61']);
      await queue.addNext(PlayableSlice.simple(tracks(70, 71), added));
      expect(nextUp(), ['70', '51', '52', '50', '60', '61']);
      expect(upcoming(), rest);
    });

    test('is added to where the playing track is the last in the list of the player', () async {
      await queue.clearNextUp();
      final last = player.sequenceState.shuffleIndices.indexOf(9);
      await queue.skipByOffset(last);
      await until(() => current() == '9', 'the last track');
      final rest = upcoming();
      await queue.addToNextUp(PlayableSlice.simple(tracks(60, 62), added));
      await queue.addNext(PlayableSlice.simple(tracks(70, 71), added));
      expect(nextUp(), ['70', '60', '61']);
      expect(upcoming(), rest);
    });

    test('is left through dragging a track out of it', () async {
      final rest = upcoming();
      await queue.reorderByOffset(1, 6);
      expect(nextUp(), ['52', '50', '53']);
      expect(upcoming(), [...rest.take(2), '51', ...rest.skip(2)]);
      await queue.clearNextUp();
      expect(upcoming(), [...rest.take(2), '51', ...rest.skip(2)]);
    });

    test('keeps its order when everything is shuffled anew', () async {
      await queue.setPlaybackOrder(FinampPlaybackOrder.shuffled);
      expect(nextUp(), ['51', '52', '50', '53']);
      expect(everything().toSet(), hasLength(14));
    });

    test('keeps its order when shuffle is turned off and on again', () async {
      await queue.skipByOffset(1);
      await until(() => current() == '51', 'the first of Next Up');
      await queue.togglePlaybackOrder();
      expect(current(), '51');
      expect(nextUp(), ['52', '50', '53']);
      await queue.togglePlaybackOrder();
      expect(current(), '51');
      expect(nextUp(), ['52', '50', '53']);
      expect(everything().toSet(), {...numbers(0, 10), '50', '51', '52', '53'});
    });

    test('keeps its order when the queue is loaded again', () async {
      await queue.reloadQueue();
      expect(nextUp(), ['51', '52', '50', '53']);
      expect(everything(), hasLength(14));
    });
  }, skip: !available);

  group('playing on', () {
    late Box<FinampStorableQueueInfo> saved;
    setUp(() => saved = Hive.box<FinampStorableQueueInfo>('Queues'));

    test('writes down the place and not the whole queue again', () async {
      await queue.startPlayback(items: tracks(0, 10), source: source);
      await queue.addToNextUp(PlayableSlice.simple(tracks(50, 53), added));
      final whole = saved.get('latest');
      var told = 0;
      final telling = player.queue.skip(1).listen((_) => told++);
      await queue.skipByOffset(2);
      await until(() => current() == '51', 'the second of Next Up');
      await Future<void>.delayed(const Duration(milliseconds: 50));
      expect(saved.get('latest'), same(whole));
      expect(told, 0, reason: 'the system has the queue already');
      // And is found there again.
      await queue.reloadQueue();
      expect(current(), '51');
      expect(nextUp(), ['52']);
      expect(everything(), ['0', '50', '51', '52', ...numbers(1, 10)]);
      expect(queue.getQueue().previousTracks.last.source.type, QueueItemSourceType.formerNextUp);
      await telling.cancel();
    });

    test('goes for going back and for a shuffled queue too', () async {
      await queue.startPlayback(items: tracks(0, 10), source: source, order: FinampPlaybackOrder.shuffled);
      final all = everything();
      final whole = saved.get('latest');
      await queue.skipByOffset(4);
      await until(() => current() == all[4], 'the fifth track');
      await queue.skipByOffset(-2);
      await until(() => current() == all[2], 'the third track');
      await Future<void>.delayed(const Duration(milliseconds: 50));
      expect(saved.get('latest'), same(whole));
      await queue.reloadQueue();
      expect(current(), all[2]);
      expect(everything(), all);
      await queue.togglePlaybackOrder();
      expect(everything(), numbers(0, 10));
    });

    test('writes it all down when something in it has changed', () async {
      await queue.startPlayback(items: tracks(0, 5), source: source);
      final whole = saved.get('latest');
      await queue.removeAtOffset(2);
      expect(saved.get('latest'), isNot(same(whole)));
      await queue.reloadQueue();
      expect(everything(), ['0', '1', '3', '4']);
    });
  }, skip: !available);

  group('a queue longer than the player takes', () {
    setUp(() => FinampSetters.setPlayerQueueLimit(20));

    test('starts at the track that was tapped', () async {
      await queue.startPlayback(items: tracks(0, 100), source: source, startingIndex: 70);
      expect(current(), '70');
      expect(everything(), numbers(68, 88));
    });

    test('starts at the track that was tapped in a slice', () async {
      await queue.startSlicePlayback(
        BasePlayableSlice(
          items: tracks(0, 100),
          startingIndex: 95,
          source: source,
          shuffleState: SliceShuffleState.linear,
        ),
      );
      expect(current(), '95');
      expect(everything(), numbers(80, 100));
    });

    test('plays the tapped track first when shuffled', () async {
      await queue.startPlayback(
        items: tracks(0, 100),
        source: source,
        order: FinampPlaybackOrder.shuffled,
        startingIndex: 70,
      );
      expect(current(), '70');
      expect(everything().toSet(), hasLength(20));
    });

    test('keeps the tapped track when the rest takes a while to load', () async {
      final slice = PreCachedPlayableSlice(
        source: source,
        shuffleState: SliceShuffleState.linear,
        cachedTracks: tracks(0, 33),
        fetchTracks: Future.value(tracks(33, 100)),
        combineTracks: true,
        startingOffset: 30,
      );
      await queue.startSlicePlayback(slice);
      expect(current(), '30');
      expect(everything(), numbers(28, 48));
    });
  }, skip: !available);

  group('a queue that cannot be started', () {
    test('is said so, and leaves the one there is alone', () async {
      await queue.startPlayback(items: tracks(0, 5), source: source);
      FinampSetters.setIsOffline(true);
      downloads.missing.addAll([100, 101, 102, 103, 104]);
      final said = GlobalSnackbar.waiting;
      await queue.startPlayback(items: tracks(100, 105), source: source);
      expect(GlobalSnackbar.waiting, said + 1);
      expect(everything(), numbers(0, 5));
      expect(player.sequenceState.sequence, hasLength(5));
    });

    test('gives way to the one asked for right after it', () async {
      final said = GlobalSnackbar.waiting;
      final first = queue.startPlayback(items: tracks(0, 300), source: source, startingIndex: 200);
      final second = queue.startPlayback(items: tracks(400, 405), source: source, startingIndex: 2);
      await Future.wait([first, second]);
      expect(current(), '402');
      expect(everything(), numbers(400, 405));
      expect(player.sequenceState.sequence, hasLength(5));
      expect(GlobalSnackbar.waiting, said);
    });

    test('is said so when there is nothing in it', () async {
      final said = GlobalSnackbar.waiting;
      await queue.startPlayback(items: [], source: source);
      expect(GlobalSnackbar.waiting, said + 1);
    });

    test('plays what can be played, from the track that was tapped', () async {
      FinampSetters.setIsOffline(true);
      downloads.missing.addAll([0, 2, 4]);
      await queue.startPlayback(items: tracks(0, 6), source: source, startingIndex: 3);
      expect(current(), '3');
      expect(everything(), ['1', '3', '5']);
    });
  }, skip: !available);

  group('going offline and back', () {
    late SoundServer server;
    late int said;

    /// Other tracks in each test: the engine keeps those of the last.
    var base = 0;
    String at(int number) => '${base + number}';

    /// Lets what follows from a change of settings happen.
    Future<void> settle() => Future<void>.delayed(const Duration(milliseconds: 100));

    /// Whether the engine has all of it.
    bool kept(int number) => player.sequenceState.sequence.any(
      (entry) =>
          (entry.tag as FinampQueueItem).item.title == at(number) &&
          RustyAmpJustAudio.isKept((entry.tag as FinampQueueItem).item),
    );

    void moveTo(String address) {
      users.currentUser = FinampUser(
        id: 'user',
        publicAddress: address,
        localAddress: address,
        preferLocalNetwork: false,
        isLocal: false,
        accessToken: 'token',
        serverId: 'server',
      );
      GetIt.instance<ProviderContainer>().invalidate(FinampUserHelper.finampCurrentUserProvider);
      // Nobody watches it here, as the app does.
      GetIt.instance<ProviderContainer>().read(FinampUserHelper.finampCurrentUserProvider);
    }

    /// Ten tracks at the server: 0 and 1 come in, 4 and 7 are downloaded, the others do not get here.
    setUp(() async {
      server = await SoundServer.start(downloads.sound);
      base += 1000;
      server.holding.addAll([
        for (final n in [2, 3, 5, 6, 8, 9]) base + n,
      ]);
      downloads.missing.addAll([
        for (final n in [0, 1, 2, 3, 5, 6, 8, 9]) base + n,
      ]);
      RustyAmpJustAudio.setNetwork(online: true, id: 'home');
      moveTo(server.address);
      await settle();
      await queue.startPlayback(items: tracks(base, base + 10), source: source);
      await until(() => kept(0) && kept(1), 'the first two tracks here');
      said = GlobalSnackbar.waiting;
    });

    tearDown(() async {
      RustyAmpJustAudio.setNetwork(online: true, id: 'home');
      final since = DateTime.now();
      await queue.stopAndClearQueue();
      expect(DateTime.now().difference(since), lessThan(const Duration(seconds: 2)), reason: 'it stops at once');
      await server.stop();
    });

    test('leaves the queue and what plays alone, and asks nothing', () async {
      final before = queue.getQueue().currentTrack;
      await until(() => player.playbackPosition > const Duration(milliseconds: 300), 'some of it played');
      FinampSetters.setIsOffline(true);
      await settle();
      expect(GlobalSnackbar.waiting, said);
      expect(queue.getQueue().currentTrack, same(before));
      expect(player.playbackPosition, greaterThan(const Duration(milliseconds: 300)));
      expect(player.paused, isFalse);
      expect(everything(), numbers(base, base + 10));
      FinampSetters.setIsOffline(false);
      await settle();
      expect(GlobalSnackbar.waiting, said);
      expect(queue.getQueue().currentTrack, same(before));
      expect(everything(), numbers(base, base + 10));
    });

    test('plays what is here, and everything again once back', () async {
      FinampSetters.setIsOffline(true);
      await settle();
      final asked = server.asked.length;
      // Streamed before, and all here.
      await player.skipToNext();
      await until(() => current() == at(1), 'the one that is kept');
      // Of itself, at the end of the track.
      await player.seek(const Duration(milliseconds: 59500));
      await until(() => current() == at(4), 'the first that is downloaded');
      await player.skipToNext();
      await until(() => current() == at(7), 'the next that is downloaded');
      await player.skipToPrevious(forceSkip: true);
      await until(() => current() == at(4), 'back to it');
      expect(server.asked.length, asked, reason: 'the server is left alone');
      expect(everything(), numbers(base, base + 10));
      server.holding.clear();
      FinampSetters.setIsOffline(false);
      await settle();
      await player.seek(const Duration(milliseconds: 59500));
      await until(() => current() == at(5), 'the one after it');
      expect(GlobalSnackbar.waiting, said);
    });

    test('stops where nothing more is here, and goes on from there', () async {
      await queue.skipByOffset(7);
      await until(() => current() == at(7), 'the last that is downloaded');
      FinampSetters.setIsOffline(true);
      await settle();
      await player.seek(const Duration(milliseconds: 59500));
      await until(() => current() == at(8) && player.paused, 'a stop at the next track');
      expect(GlobalSnackbar.waiting, said + 1);
      await player.play();
      await settle();
      expect(current(), at(8));
      expect(player.paused, isTrue);
      server.holding.clear();
      FinampSetters.setIsOffline(false);
      await settle();
      expect(player.paused, isTrue, reason: 'it does not begin by itself');
      unawaited(player.play());
      await until(() => player.playbackPosition > const Duration(milliseconds: 300), 'it plays');
      expect(current(), at(8));
    });

    test('passes on when the connection is gone in the middle of a track', () async {
      await queue.skipByOffset(3);
      await until(() => current() == at(3), 'one that only begins to come');
      RustyAmpJustAudio.setNetwork(online: false);
      await player.seek(const Duration(milliseconds: 5000));
      await settle();
      expect(current(), at(3), reason: 'it may be back in a moment');
      FinampSetters.setIsOffline(true);
      await until(() => current() == at(4), 'the next that is here');
    });

    test('waits for the connection where nothing else is left', () async {
      // Offline mode comes and goes with the connection, but some seconds later.
      FinampSetters.setAutoOfflineListenerActive(true);
      await queue.skipByOffset(7);
      await until(() => current() == at(7), 'the last that is downloaded');
      RustyAmpJustAudio.setNetwork(online: false);
      FinampSetters.setIsOffline(true);
      await settle();
      await player.seek(const Duration(milliseconds: 59500));
      server.holding.clear();
      await Future<void>.delayed(const Duration(seconds: 2));
      RustyAmpJustAudio.setNetwork(online: true, id: 'home');
      await until(
        () => current() == at(8) && player.playbackPosition > const Duration(milliseconds: 300),
        'it goes on',
      );
    });

    test('fetches nothing new in offline mode when the connection comes back', () async {
      await queue.skipByOffset(7);
      await until(() => current() == at(7), 'the last that is downloaded');
      RustyAmpJustAudio.setNetwork(online: false);
      FinampSetters.setIsOffline(true);
      await settle();
      server.asked.clear();
      server.holding.clear();
      RustyAmpJustAudio.setNetwork(online: true, id: 'home');
      await settle();
      await player.seek(const Duration(milliseconds: 59500));
      await until(() => current() == at(8) && player.paused, 'a stop at the next track');
      // The one that was on its way before may still come.
      expect(server.asked, anyOf(isEmpty, [base + 8]));
    });

    test('takes no notice of another address of the server', () async {
      final elsewhere = await SoundServer.start(downloads.sound);
      addTearDown(elsewhere.stop);
      final before = queue.getQueue().currentTrack;
      RustyAmpJustAudio.setNetwork(online: true, id: 'cellular');
      moveTo(elsewhere.address);
      await until(() => kept(3) && kept(5), 'what did not come from the old one');
      expect(elsewhere.asked, containsAll([base + 3, base + 5]));
      expect(queue.getQueue().currentTrack, same(before));
      expect(player.paused, isFalse);
      expect(GlobalSnackbar.waiting, said);
    });

    test('starts what there is when a queue is begun away from the server', () async {
      FinampSetters.setIsOffline(true);
      await settle();
      await queue.startPlayback(items: tracks(base, base + 10), source: source, startingIndex: 2);
      expect(current(), at(4));
      expect(everything(), [
        for (final kept in [0, 1, 4, 7]) at(kept),
      ]);
    });
  }, skip: !available);
}

List<String> numbers(int from, int to) => [for (var i = from; i < to; i++) '$i'];
