import 'dart:typed_data';
import 'dart:io';
import 'package:finamp/hive_registrar.g.dart';
import 'package:finamp/models/locale_adapter.dart';
import 'package:finamp/models/theme_mode_adapter.dart';
import 'package:hive_ce_flutter/adapters.dart';
import 'package:fake_async/fake_async.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/services/app_visibility.dart';
import 'package:finamp/services/playback_position.dart';
import 'package:flutter/widgets.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  TestWidgetsFlutterBinding.ensureInitialized();

  late Directory directory;
  setUpAll(() async {
    directory = await Directory.systemTemp.createTemp("finamp_battery_test");
    Hive.init(directory.path);
    Hive.registerAdapters();
    Hive.registerAdapter(ThemeModeAdapter());
    Hive.registerAdapter(ColorAdapter());
    Hive.registerAdapter(LocaleAdapter());
    await Hive.openBox<FinampSettings>("FinampSettings", bytes: Uint8List(0));
    await Hive.box<FinampSettings>("FinampSettings").put(
      "FinampSettings",
      FinampSettings(
        downloadLocations: [],
        downloadLocationsMap: {},
        tabSortBy: {},
        tabSortOrder: {},
        homeScreenConfiguration: const FinampHomeScreenConfiguration(actions: [], sections: []),
        gridImageSize: 160,
        homeScreenImageSize: 160,
        deviceId: "test-device",
        audioFadeOutDuration: Duration.zero,
      ),
    );
  });
  tearDownAll(() async {
    await Hive.close();
    await directory.delete(recursive: true);
  });

  void show(AppLifecycleState state) => AppVisibility.instance.didChangeAppLifecycleState(state);
  setUp(() => show(AppLifecycleState.resumed));

  test("the app counts as seen until it is hidden", () {
    for (final (state, seen) in [
      (AppLifecycleState.inactive, true),
      (AppLifecycleState.hidden, false),
      (AppLifecycleState.paused, false),
      (AppLifecycleState.resumed, true),
    ]) {
      show(state);
      expect(AppVisibility.instance.value, seen, reason: "$state");
    }
  });

  test("a progress bar moves in small steps that divide a second", () {
    expect(positionStepFor(null), const Duration(milliseconds: 100));
    expect(positionStepFor(const Duration(seconds: 30)), const Duration(milliseconds: 100));
    expect(positionStepFor(const Duration(minutes: 3)), const Duration(milliseconds: 250));
    expect(positionStepFor(const Duration(minutes: 4)), const Duration(milliseconds: 500));
    expect(positionStepFor(const Duration(hours: 2)), const Duration(seconds: 1));
    for (var s = 0; s < 1000; s += 7) {
      expect(1000 % positionStepFor(Duration(seconds: s)).inMilliseconds, 0);
    }
  });

  test("the next step is waited for exactly, at any speed", () {
    const second = Duration(seconds: 1);
    Duration wait(int ms, double speed) => untilNextStep(Duration(milliseconds: ms), second, speed);
    expect(wait(1250, 1), const Duration(milliseconds: 752));
    expect(wait(1000, 1), const Duration(milliseconds: 1002));
    expect(wait(1250, 1.5), const Duration(milliseconds: 502));
    expect(wait(1250, 0), const Duration(milliseconds: 752));
  });

  test("the sleep timer ends on time without counting while nobody looks", () {
    fakeAsync((async) {
      var ended = 0;
      final timer = SleepTimer(3600, 0);
      timer.start(() async => ended++);
      async.elapse(const Duration(seconds: 3));
      show(AppLifecycleState.hidden);
      async.flushMicrotasks();
      expect(async.pendingTimers.single.duration, greaterThan(const Duration(minutes: 59)));
      show(AppLifecycleState.resumed);
      expect(async.pendingTimers.single.duration, const Duration(seconds: 1));
      timer.cancel();
      expect(async.pendingTimers, isEmpty);
      show(AppLifecycleState.hidden);
      expect(async.pendingTimers, isEmpty, reason: "a cancelled timer stays so");
      expect(ended, 0);
    });
  });

  test("the sleep timer's end is reached while hidden", () async {
    var ended = 0;
    final timer = SleepTimer(1, 0)..start(() async => ended++);
    show(AppLifecycleState.hidden);
    await Future<void>.delayed(const Duration(milliseconds: 1500));
    expect(ended, 1);
    timer.cancel();

    final withTrack = SleepTimer(1, 1)..start(() async => ended++);
    await Future<void>.delayed(const Duration(milliseconds: 1500));
    expect(ended, 1, reason: "a track is still to be played out");
    expect(withTrack.remainingTracks, 1);
    withTrack.cancel();
  });
}
