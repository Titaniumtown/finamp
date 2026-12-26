// ignore_for_file: avoid_print, invalid_use_of_protected_member

import 'dart:async';
import 'dart:io';

import 'package:finamp/components/global_snackbar.dart';
import 'package:finamp/main.dart' as app;
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/screens/player_screen.dart';
import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/finamp_user_helper.dart';
import 'package:finamp/services/jellyfin_api_helper.dart';
import 'package:finamp/services/music_player_background_task.dart';
import 'package:finamp/services/queue_service.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:get_it/get_it.dart';

/// Measures what the app costs in the situations a phone spends its day in: processor time, how often its threads
/// wake up, and frames drawn; and out of sight, which of the app's own timers went off. Started by run.sh, which gives
/// it a display and a server of its own. Plays to nowhere.
Future<void> main() => runZoned(
  _main,
  zoneSpecification: ZoneSpecification(
    createTimer: (self, parent, zone, duration, call) {
      final trace = StackTrace.current;
      return parent.createTimer(zone, duration, () {
        _wentOff(trace);
        call();
      });
    },
    createPeriodicTimer: (self, parent, zone, period, call) {
      final trace = StackTrace.current;
      return parent.createPeriodicTimer(zone, period, (timer) {
        _wentOff(trace);
        call(timer);
      });
    },
  ),
)!;

/// How often timers went off, by where in the app they were made.
final _timers = <String, int>{};

void _wentOff(StackTrace trace) {
  final from = "$trace"
      .split("\n")
      .where((line) => line.contains("package:") && !line.contains("tool/battery") && !line.contains("main.dart"))
      .take(3)
      .map((line) => line.replaceFirst(RegExp(r"^#\d+\s+"), ""))
      .join(" < ");
  _timers[from] = (_timers[from] ?? 0) + 1;
}

Future<void> _main() async {
  await app.main([], integrationTesting: true, loginTesting: true);
  final api = GetIt.instance<JellyfinApiHelper>();
  final environment = Platform.environment;
  api.baseUrlTemp = Uri.parse(environment["BATTERY_SERVER"]!);
  await api.authenticateViaName(username: environment["BATTERY_USER"]!, password: environment["BATTERY_PASSWORD"]);
  final views = await api.getViews();
  GetIt.instance<FinampUserHelper>().setCurrentUserViews(views);
  FinampSetters.setRustyAmpSweetFades(true);
  runApp(const app.Finamp());

  final seconds = int.parse(environment["BATTERY_SECONDS"] ?? "8");
  var frames = 0;
  WidgetsBinding.instance.addPersistentFrameCallback((_) => frames++);

  Future<void> wait(num seconds) => Future<void>.delayed(Duration(milliseconds: (seconds * 1000).round()));

  /// Measures one situation, once it has settled.
  Future<void> measure(String name, {num settle = 4}) async {
    await wait(settle);
    final before = _Usage.now();
    final framesBefore = frames;
    _timers.clear();
    await wait(seconds);
    final used = _Usage.now().since(before);
    print(
      "${name.padRight(38)}${used.summary(seconds)}  ${((frames - framesBefore) / seconds).toStringAsFixed(1).padLeft(6)} frames/s",
    );
    for (final line in used.threads(seconds)) {
      print("      $line");
    }
    if (name.contains("out of sight")) {
      for (final MapEntry(key: from, value: times) in _timers.entries) {
        print("      timer $times× $from");
      }
    }
  }

  /// Has Flutter believe the app has gone out of sight, or come back.
  Future<void> show(bool visible) async {
    final states = visible ? ["hidden", "inactive", "resumed"] : ["inactive", "hidden", "paused"];
    for (final state in states) {
      await ServicesBinding.instance.defaultBinaryMessenger.handlePlatformMessage(
        "flutter/lifecycle",
        const StringCodec().encodeMessage("AppLifecycleState.$state"),
        (_) {},
      );
    }
  }

  final player = GetIt.instance<MusicPlayerBackgroundTask>();
  await measure("nothing played, in sight", settle: 10);
  await show(false);
  await measure("nothing played, out of sight", settle: 8);
  await show(true);

  final tracks = await api.getItems(includeItemTypes: "Audio", recursive: true);
  await GetIt.instance<QueueService>().startPlayback(
    items: tracks!,
    source: QueueItemSource.fromBaseItem(tracks.first),
  );
  await measure("playing, small player in sight", settle: 6);
  unawaited(GlobalSnackbar.navigatorState!.pushNamed(PlayerScreen.routeName));
  await measure("playing, player in sight");
  await show(false);
  await measure("playing, out of sight");
  player.startSleepTimer(SleepTimer(3600, 0));
  await measure("playing, out of sight, sleep timer");
  player.clearSleepTimer();
  await player.pause();
  await measure("paused, out of sight", settle: 9);
  await show(true);
  await measure("paused, player in sight");
  print(
    "still where it was: ${player.playbackState.value.position.inSeconds} s, playing ${player.playbackState.value.playing}",
  );
  exit(0);
}

/// What each thread of this process has used so far.
class _Usage {
  _Usage(this._threads);

  final Map<String, ({String name, double cpu, int wakes})> _threads;

  static _Usage now() {
    final threads = <String, ({String name, double cpu, int wakes})>{};
    for (final task in Directory("/proc/self/task").listSync()) {
      try {
        // In nanoseconds, and exact, unlike the ticks in "stat".
        final cpu = int.parse(File("${task.path}/schedstat").readAsStringSync().split(" ").first) / 1e9;
        final wakes = RegExp(
          r"^voluntary_ctxt_switches:\s*(\d+)",
          multiLine: true,
        ).firstMatch(File("${task.path}/status").readAsStringSync())!.group(1)!;
        threads[task.path] = (
          name: File("${task.path}/comm").readAsStringSync().trim(),
          cpu: cpu,
          wakes: int.parse(wakes),
        );
      } on FileSystemException {
        // A thread that ended meanwhile.
      }
    }
    return _Usage(threads);
  }

  _Usage since(_Usage before) => _Usage({
    for (final MapEntry(:key, :value) in _threads.entries)
      key: (
        name: value.name,
        cpu: value.cpu - (before._threads[key]?.cpu ?? 0),
        wakes: value.wakes - (before._threads[key]?.wakes ?? 0),
      ),
  });

  String summary(int seconds) {
    final cpu = _threads.values.fold(0.0, (sum, t) => sum + t.cpu) / seconds * 100;
    final wakes = _threads.values.fold(0, (sum, t) => sum + t.wakes) / seconds;
    return "${cpu.toStringAsFixed(2).padLeft(7)} % of a core  ${wakes.toStringAsFixed(1).padLeft(7)} wakes/s";
  }

  Iterable<String> threads(int seconds) {
    final sorted = _threads.values.where((t) => t.wakes / seconds >= 0.5 || t.cpu / seconds > 0.001).toList()
      ..sort((a, b) => b.wakes.compareTo(a.wakes));
    return sorted
        .take(6)
        .map(
          (t) =>
              "${t.name.padRight(18)}${(t.cpu / seconds * 100).toStringAsFixed(2).padLeft(7)} %  ${(t.wakes / seconds).toStringAsFixed(1).padLeft(7)} wakes/s",
        );
  }
}
