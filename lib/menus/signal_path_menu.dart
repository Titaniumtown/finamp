import 'dart:async';

import 'package:finamp/services/app_visibility.dart';
import 'package:finamp/components/themed_bottom_sheet.dart';
import 'package:finamp/l10n/app_localizations.dart';
import 'package:finamp/services/queue_service.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:flutter/material.dart';
import 'package:get_it/get_it.dart';

const signalPathMenuRouteName = "/signal-path-menu";

/// Shows what is done to the audio between the file and the output. Only the RustyAmp engine can say.
Future<void> showSignalPathMenu({required BuildContext context}) => showThemedBottomSheet<void>(
  context: context,
  item: GetIt.instance<QueueService>().getCurrentTrack()?.baseItem,
  routeName: signalPathMenuRouteName,
  minDraggableHeight: 0.4,
  buildSlivers: (context) => (560.0, const [SliverToBoxAdapter(child: SignalPath())]),
);

/// One step on the way.
typedef SignalStep = ({IconData icon, String title, String detail});

/// The steps the engine's answer [signal] comes to, in the order the audio takes them.
List<SignalStep> signalSteps(Map<String, dynamic> signal, AppLocalizations l10n) {
  double number(Object? value) => value is num ? value.toDouble() : 0.0;
  String decibels(Object? value) {
    final db = number(value);
    return l10n.decibels("${db > 0 ? "+" : ""}${db.toStringAsFixed(1)}");
  }

  String kilohertz(Object? rate) {
    final khz = number(rate) / 1000;
    return l10n.signalPathKilohertz(khz == khz.roundToDouble() ? khz.round().toString() : khz.toStringAsFixed(1));
  }

  final (source, stream, output) = (signal["source"], signal["stream"], signal["output"]);
  final (equalizer, sparkle, join) = (signal["equalizer"], signal["sparkle"], signal["join"]);
  final speed = number(signal["speed"]);
  final steps = <SignalStep>[];
  void step(IconData icon, String title, Iterable<String?> details) =>
      steps.add((icon: icon, title: title, detail: details.nonNulls.join(" · ")));

  if (source is Map) {
    final channels = number(source["channels"]).round();
    step(Icons.audio_file_outlined, l10n.signalPathSource, [
      "${source["codec"]}".toUpperCase(),
      if (source["bits"] is int) l10n.numberAsBit(source["bits"] as int),
      kilohertz(source["rate"]),
      if (channels > 2) l10n.signalPathChannels(channels),
      source["lossless"] == true ? l10n.signalPathLossless : l10n.signalPathLossy,
    ]);
  }
  if (stream is Map) {
    final original = stream["name"] == "original" || stream["name"] == "file";
    step(Icons.cloud_download_outlined, l10n.signalPathStream, [
      original ? l10n.signalPathStreamOriginal : "${stream["name"]}",
      if (stream["cached"] == true) l10n.signalPathStreamCached,
    ]);
  }
  if (signal["mixed_down"] == true) step(Icons.call_merge, l10n.signalPathMixedDown, [l10n.signalPathStereo]);
  if (signal["converted"] == true && source is Map) {
    step(Icons.swap_horiz, l10n.signalPathConverted, [
      "${kilohertz(source["rate"])} → ${kilohertz(signal["engine_rate"])}",
    ]);
  }
  if (signal["smart_speed"] == true || signal["voice_boost"] == true) {
    step(Icons.record_voice_over_outlined, l10n.signalPathSpeech, [
      if (signal["smart_speed"] == true) l10n.rustyAmpSmartSpeedTitle,
      if (signal["voice_boost"] == true) l10n.rustyAmpVoiceBoostTitle,
    ]);
  }
  if (speed != 1.0 && speed > 0) step(Icons.speed, l10n.signalPathSpeed, ["${speed.toStringAsFixed(2)}×"]);
  if (number(signal["gain_db"]).abs() >= 0.05) {
    step(Icons.graphic_eq, l10n.signalPathNormalization, [decibels(signal["gain_db"])]);
  }
  if (number(signal["headroom_db"]) != 0) {
    step(Icons.vertical_align_bottom, l10n.rustyAmpHeadroomTitle, [decibels(signal["headroom_db"])]);
  }
  if (equalizer is Map) {
    step(Icons.equalizer, l10n.equalizerSettingsTitle, [
      l10n.signalPathBands(number(equalizer["bands"]).round()),
      l10n.signalPathPreamp(decibels(equalizer["preamp_db"])),
    ]);
  }
  if (sparkle == true) step(Icons.auto_awesome_outlined, l10n.rustyAmpSparkleTitle, [l10n.equalizerStateOn]);
  if (signal["limiter"] == true) {
    final limited = number(signal["limited_db"]);
    step(Icons.compress, l10n.rustyAmpLimiterTitle, [
      limited < -0.05 ? l10n.signalPathLimiterActing(decibels(limited)) : l10n.signalPathLimiterIdle,
    ]);
  }
  final volume = number(signal["volume"]);
  if (volume < 0.9995) {
    step(Icons.volume_down, l10n.signalPathVolume, [l10n.signalPathPercent((volume * 100).round())]);
  }
  if (output is Map) {
    final through = output["through"];
    final real = through is Map ? through : output;
    step(Icons.speaker_outlined, "${real["name"] ?? l10n.signalPathOutput}", [
      "${output["system"]}",
      kilohertz(signal["engine_rate"]),
      if (output["exclusive"] == true) l10n.signalPathExclusive,
      // How Android really plays it, which need not be how it was asked to.
      switch (signal["plays"]) {
        "offload" => l10n.signalPathOffload,
        "power_saving" => l10n.signalPathPowerSaving,
        "low_latency" => l10n.signalPathLowLatency,
        "normal" => l10n.signalPathNormalMixer,
        _ => null,
      },
    ]);
  }
  if (join is Map) {
    step(Icons.merge_type, l10n.signalPathNext, [l10n.signalPathFade(number(join["seconds"]).toStringAsFixed(1))]);
  }
  return steps;
}

class SignalPath extends StatefulWidget {
  const SignalPath({super.key});

  @override
  State<SignalPath> createState() => _SignalPathState();
}

class _SignalPathState extends State<SignalPath> {
  Map<String, dynamic>? _signal = RustyAmpJustAudio.signal();
  late final Timer _look = Timer.periodic(const Duration(seconds: 1), (_) {
    if (AppVisibility.instance.value) setState(() => _signal = RustyAmpJustAudio.signal());
  });

  @override
  void initState() {
    super.initState();
    _look;
  }

  @override
  void dispose() {
    _look.cancel();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context)!;
    final signal = _signal;
    if (signal == null) {
      return Padding(padding: const EdgeInsets.all(24.0), child: Text(l10n.signalPathNothing));
    }
    final source = signal["source"];
    final output = signal["output"];
    final untouched = signal["untouched"] == true;
    final lossless = source is Map && source["lossless"] == true;
    final exclusive = output is Map && output["exclusive"] == true;
    final (headline, explanation) = switch ((untouched, lossless, exclusive)) {
      (true, true, true) => (l10n.signalPathBitPerfect, l10n.signalPathBitPerfectDetail),
      (true, _, _) => (l10n.signalPathUntouched, l10n.signalPathUntouchedDetail),
      _ => (l10n.signalPathProcessed, l10n.signalPathProcessedDetail),
    };
    return Column(
      crossAxisAlignment: CrossAxisAlignment.start,
      children: [
        ListTile(
          leading: Icon(untouched ? Icons.verified_outlined : Icons.tune),
          title: Text(headline, style: Theme.of(context).textTheme.titleMedium),
          subtitle: Text(explanation),
        ),
        const Divider(),
        for (final step in signalSteps(signal, l10n))
          ListTile(dense: true, leading: Icon(step.icon), title: Text(step.title), subtitle: Text(step.detail)),
      ],
    );
  }
}
