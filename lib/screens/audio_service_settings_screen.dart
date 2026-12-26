import 'dart:io';
import 'package:file_sizes/file_sizes.dart';

import 'package:finamp/components/AudioServiceSettingsScreen/buffer_duration_list_tile.dart';
import 'package:finamp/components/AudioServiceSettingsScreen/load_queue_on_startup_selector.dart';
import 'package:finamp/components/AudioServiceSettingsScreen/stop_foreground_selector.dart';
import 'package:finamp/components/AudioServiceSettingsScreen/track_shuffle_item_count_editor.dart';
import 'package:finamp/components/finamp_app_bar_back_button.dart';
import 'package:finamp/l10n/app_localizations.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/music_player_background_task.dart';
import 'package:finamp/screens/equalizer_settings_screen.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:flutter/material.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

class AudioServiceSettingsScreen extends StatefulWidget {
  const AudioServiceSettingsScreen({super.key});
  static const routeName = "/settings/audioservice";
  @override
  State<AudioServiceSettingsScreen> createState() => _AudioServiceSettingsScreenState();
}

class _AudioServiceSettingsScreenState extends State<AudioServiceSettingsScreen> {
  @override
  Widget build(BuildContext context) {
    return Scaffold(
      appBar: AppBar(
        title: Text(AppLocalizations.of(context)!.audioService),
        leading: FinampAppBarBackButton(),
        actions: [
          FinampSettingsHelper.makeSettingsResetButtonWithDialog(context, () {
            setState(() {
              FinampSettingsHelper.resetAudioServiceSettings();
            });
          }),
        ],
      ),
      body: ListView(
        padding: const EdgeInsets.only(bottom: 200.0),
        children: [
          if (RustyAmpJustAudio.isAvailable) const UseRustyAmpToggle(),
          if (RustyAmpJustAudio.isAvailable)
            Consumer(
              builder: (context, ref, child) => ref.watch(finampSettingsProvider.useRustyAmp)
                  ? const Column(
                      children: [
                        RustyAmpSweetFadesToggle(),
                        RustyAmpEqualizerListTile(),
                        RustyAmpHeadroomListTile(),
                        RustyAmpLimiterToggle(),
                        RustyAmpSparkleTile(),
                        RustyAmpSmartSpeedToggle(),
                        RustyAmpVoiceBoostToggle(),
                        RustyAmpSoftPauseToggle(),
                        RustyAmpSleepFadeListTile(),
                        RustyAmpRateMatchingListTile(),
                        RustyAmpOutputPeriodListTile(),
                        RustyAmpMobileDataBudgetListTile(),
                        RustyAmpCacheListTile(),
                        RustyAmpDataUseListTile(),
                      ],
                    )
                  : const SizedBox.shrink(),
            ),
          if (Platform.isAndroid) const StopForegroundSelector(),
          if (Platform.isAndroid) const EnableDuckingOnInterruptionsToggle(),
          if (Platform.isAndroid) const ForceAudioOffloadingOnAndroidToggle(),
          const TrackShuffleItemCountEditor(),
          const AudioFadeInDurationListTile(),
          const AudioFadeOutDurationListTile(),
          if (Platform.isAndroid) const BufferSizeListTile(),
          const BufferDurationListTile(),
          const BufferDisableSizeConstraintsSelector(),
          const LoadQueueOnStartupSelector(),
          const AutoplayRestoredQueueToggle(),
          const AutoReloadQueueToggle(),
          Consumer(
            builder: (context, ref, child) => ref.watch(finampSettingsProvider.autoReloadQueue)
                ? const AutoReloadQueueMaxDroppedTracksPercentageSelector()
                : const SizedBox.shrink(),
          ),
          const ClearQueueOnStopToggle(),
          const MaxQueueSizeListTile(),
        ],
      ),
    );
  }
}

class BufferDisableSizeConstraintsSelector extends ConsumerWidget {
  const BufferDisableSizeConstraintsSelector({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.bufferDisableSizeConstraintsTitle),
      subtitle: Text(AppLocalizations.of(context)!.bufferDisableSizeConstraintsSubtitle),
      value: ref.watch(finampSettingsProvider.bufferDisableSizeConstraints),
      onChanged: FinampSetters.setBufferDisableSizeConstraints,
    );
  }
}

class BufferSizeListTile extends ConsumerStatefulWidget {
  const BufferSizeListTile({super.key});

  @override
  ConsumerState<BufferSizeListTile> createState() => _BufferSizeListTileState();
}

class _BufferSizeListTileState extends ConsumerState<BufferSizeListTile> {
  final _controller = TextEditingController();

  @override
  void initState() {
    ref.listenManual(finampSettingsProvider.bufferSizeMegabytes, (_, value) {
      var newText = value.toString();
      if (_controller.text != newText) {
        _controller.text = newText;
      }
    }, fireImmediately: true);
    super.initState();
  }

  @override
  Widget build(BuildContext context) {
    return ListTile(
      title: Text(AppLocalizations.of(context)!.bufferSizeTitle),
      subtitle: Text(AppLocalizations.of(context)!.bufferSizeSubtitle),
      trailing: SizedBox(
        width: MediaQuery.textScalerOf(context).scale(50),
        child: TextField(
          controller: _controller,
          textAlign: TextAlign.center,
          keyboardType: TextInputType.number,
          onChanged: (value) {
            var valueInt = int.tryParse(value);

            if (valueInt != null && !valueInt.isNegative) {
              // minimum buffer size is 60, if we go below that, the player will crash
              if (valueInt < 60) {
                _controller.text = "60";
                valueInt = 60;
              }
              FinampSetters.setBufferSizeMegabytes(valueInt);
            }
          },
        ),
      ),
    );
  }
}

class AudioFadeInDurationListTile extends ConsumerStatefulWidget {
  const AudioFadeInDurationListTile({super.key});

  @override
  ConsumerState<AudioFadeInDurationListTile> createState() => _AudioFadeInDurationListTileState();
}

class _AudioFadeInDurationListTileState extends ConsumerState<AudioFadeInDurationListTile> {
  final _controller = TextEditingController();

  @override
  void initState() {
    ref.listenManual(finampSettingsProvider.audioFadeInDuration, (_, value) {
      var newText = value.inMilliseconds.toString();
      if (_controller.text != newText) _controller.text = newText;
    }, fireImmediately: true);
    super.initState();
  }

  @override
  Widget build(BuildContext context) {
    return ListTile(
      title: Text(AppLocalizations.of(context)!.audioFadeInDurationSettingTitle),
      subtitle: Text(AppLocalizations.of(context)!.audioFadeInDurationSettingSubtitle),
      trailing: SizedBox(
        width: MediaQuery.textScalerOf(context).scale(50),
        child: TextField(
          controller: _controller,
          textAlign: TextAlign.center,
          keyboardType: TextInputType.number,
          onChanged: (value) {
            final valueInt = int.tryParse(value);

            if (valueInt != null && !valueInt.isNegative) {
              FinampSetters.setAudioFadeInDuration(Duration(milliseconds: valueInt));
            }
          },
        ),
      ),
    );
  }
}

class AudioFadeOutDurationListTile extends ConsumerStatefulWidget {
  const AudioFadeOutDurationListTile({super.key});

  @override
  ConsumerState<AudioFadeOutDurationListTile> createState() => _AudioFadeOutDurationListTileState();
}

class _AudioFadeOutDurationListTileState extends ConsumerState<AudioFadeOutDurationListTile> {
  final _controller = TextEditingController();

  @override
  void initState() {
    ref.listenManual(finampSettingsProvider.audioFadeOutDuration, (_, value) {
      var newText = value.inMilliseconds.toString();
      if (_controller.text != newText) _controller.text = newText;
    }, fireImmediately: true);
    super.initState();
  }

  @override
  Widget build(BuildContext context) {
    return ListTile(
      title: Text(AppLocalizations.of(context)!.audioFadeOutDurationSettingTitle),
      subtitle: Text(AppLocalizations.of(context)!.audioFadeOutDurationSettingSubtitle),
      trailing: SizedBox(
        width: MediaQuery.textScalerOf(context).scale(50),
        child: TextField(
          controller: _controller,
          textAlign: TextAlign.center,
          keyboardType: TextInputType.number,
          onChanged: (value) {
            final valueInt = int.tryParse(value);

            if (valueInt != null && !valueInt.isNegative) {
              FinampSetters.setAudioFadeOutDuration(Duration(milliseconds: valueInt));
            }
          },
        ),
      ),
    );
  }
}

class AutoReloadQueueToggle extends ConsumerWidget {
  const AutoReloadQueueToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.autoReloadQueueTitle),
      subtitle: Text(AppLocalizations.of(context)!.autoReloadQueueSubtitle),
      value: ref.watch(finampSettingsProvider.autoReloadQueue),
      onChanged: FinampSetters.setAutoReloadQueue,
    );
  }
}

class AutoReloadQueueMaxDroppedTracksPercentageSelector extends ConsumerWidget {
  const AutoReloadQueueMaxDroppedTracksPercentageSelector({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final maximum = ref.watch(finampSettingsProvider.autoReloadQueueMaxDroppedTracksPercentage).clamp(0, 100).toInt();
    final l10n = AppLocalizations.of(context)!;
    return Column(
      children: [
        ListTile(
          title: Text(l10n.autoReloadQueueMaxDroppedTracksPercentageTitle),
          subtitle: Text(l10n.autoReloadQueueMaxDroppedTracksPercentageSubtitle),
        ),
        Slider(
          min: 0,
          max: 100,
          divisions: 100,
          value: maximum.toDouble(),
          label: l10n.autoReloadQueueMaxDroppedTracksPercentageLabel(maximum),
          onChanged: (value) => FinampSetters.setAutoReloadQueueMaxDroppedTracksPercentage(value.round()),
        ),
        Text(
          l10n.autoReloadQueueMaxDroppedTracksPercentageLabel(maximum),
          style: Theme.of(context).textTheme.titleMedium,
        ),
        SizedBox(height: 12),
      ],
    );
  }
}

class UseRustyAmpToggle extends ConsumerWidget {
  const UseRustyAmpToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.useRustyAmpTitle),
      subtitle: Text(AppLocalizations.of(context)!.useRustyAmpSubtitle),
      value: ref.watch(finampSettingsProvider.useRustyAmp),
      onChanged: FinampSetters.setUseRustyAmp,
    );
  }
}

class RustyAmpEqualizerListTile extends ConsumerWidget {
  const RustyAmpEqualizerListTile({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    return ListTile(
      title: Text(l10n.equalizerSettingsTitle),
      subtitle: Text(
        ref.watch(finampSettingsProvider.rustyAmpEqualizerEnabled) ? l10n.equalizerStateOn : l10n.equalizerStateOff,
      ),
      trailing: const Icon(Icons.chevron_right),
      onTap: () => Navigator.of(context).pushNamed(EqualizerSettingsScreen.routeName),
    );
  }
}

class RustyAmpHeadroomListTile extends ConsumerWidget {
  const RustyAmpHeadroomListTile({super.key});

  /// As far as everything can be turned down, in dB.
  static const choices = [0.0, -1.0, -2.0, -3.0, -6.0];

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    final headroom = ref.watch(finampSettingsProvider.rustyAmpHeadroom);
    // Normalization already makes room: with it on, this does nothing.
    final leveling = ref.watch(finampSettingsProvider.volumeNormalizationActive);
    return ListTile(
      title: Text(l10n.rustyAmpHeadroomTitle),
      subtitle: Text(leveling ? l10n.rustyAmpHeadroomSubtitleNormalizing : l10n.rustyAmpHeadroomSubtitle),
      enabled: !leveling,
      trailing: DropdownButton<double>(
        value: choices.contains(headroom) ? headroom : 0.0,
        onChanged: leveling ? null : (value) => FinampSetters.setRustyAmpHeadroom(value ?? 0.0),
        items: [
          for (final choice in choices)
            DropdownMenuItem(value: choice, child: Text(l10n.decibels(choice.toStringAsFixed(0)))),
        ],
      ),
    );
  }
}

class RustyAmpRateMatchingListTile extends ConsumerWidget {
  const RustyAmpRateMatchingListTile({super.key});

  static const choices = ["off", "start", "track"];

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    // On Android the system converts whatever it is given by itself, so asking gains nothing there.
    if (Platform.isAndroid) return const SizedBox.shrink();
    final l10n = AppLocalizations.of(context)!;
    final mode = ref.watch(finampSettingsProvider.rustyAmpRateMatching);
    return ListTile(
      title: Text(l10n.rustyAmpRateMatchingTitle),
      subtitle: Text(l10n.rustyAmpRateMatchingSubtitle),
      trailing: DropdownButton<String>(
        value: choices.contains(mode) ? mode : "off",
        onChanged: (value) => FinampSetters.setRustyAmpRateMatching(value ?? "off"),
        items: [
          for (final choice in choices)
            DropdownMenuItem(value: choice, child: Text(l10n.rustyAmpRateMatchingMode(choice))),
        ],
      ),
    );
  }
}

class RustyAmpOutputPeriodListTile extends ConsumerWidget {
  const RustyAmpOutputPeriodListTile({super.key});

  /// How much audio the output takes at a time, in milliseconds; 0 for what the system gives.
  static const choices = [0, 20, 50, 100, 200];

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    final period = ref.watch(finampSettingsProvider.rustyAmpOutputPeriodMilliseconds);
    return ListTile(
      title: Text(l10n.rustyAmpOutputPeriodTitle),
      subtitle: Text(l10n.rustyAmpOutputPeriodSubtitle),
      trailing: DropdownButton<int>(
        value: choices.contains(period) ? period : 0,
        onChanged: (value) => FinampSetters.setRustyAmpOutputPeriodMilliseconds(value ?? 0),
        items: [
          for (final choice in choices)
            DropdownMenuItem(
              value: choice,
              child: Text(
                choice == 0 ? l10n.rustyAmpOutputPeriodSystem : l10n.rustyAmpOutputPeriodMilliseconds(choice),
              ),
            ),
        ],
      ),
    );
  }
}

class RustyAmpLimiterToggle extends ConsumerWidget {
  const RustyAmpLimiterToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.rustyAmpLimiterTitle),
      subtitle: Text(AppLocalizations.of(context)!.rustyAmpLimiterSubtitle),
      value: ref.watch(finampSettingsProvider.rustyAmpLimiter),
      onChanged: FinampSetters.setRustyAmpLimiter,
    );
  }
}

class RustyAmpSmartSpeedToggle extends ConsumerWidget {
  const RustyAmpSmartSpeedToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.rustyAmpSmartSpeedTitle),
      subtitle: Text(AppLocalizations.of(context)!.rustyAmpSmartSpeedSubtitle),
      value: ref.watch(finampSettingsProvider.rustyAmpSmartSpeed),
      onChanged: FinampSetters.setRustyAmpSmartSpeed,
    );
  }
}

class RustyAmpVoiceBoostToggle extends ConsumerWidget {
  const RustyAmpVoiceBoostToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.rustyAmpVoiceBoostTitle),
      subtitle: Text(AppLocalizations.of(context)!.rustyAmpVoiceBoostSubtitle),
      value: ref.watch(finampSettingsProvider.rustyAmpVoiceBoost),
      onChanged: FinampSetters.setRustyAmpVoiceBoost,
    );
  }
}

class RustyAmpSoftPauseToggle extends ConsumerWidget {
  const RustyAmpSoftPauseToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.rustyAmpSoftPauseTitle),
      subtitle: Text(AppLocalizations.of(context)!.rustyAmpSoftPauseSubtitle),
      value: ref.watch(finampSettingsProvider.rustyAmpSoftPause),
      onChanged: FinampSetters.setRustyAmpSoftPause,
    );
  }
}

class RustyAmpSleepFadeListTile extends ConsumerWidget {
  const RustyAmpSleepFadeListTile({super.key});

  /// In seconds; 0 pauses as usual.
  static const choices = [0, 5, 10, 30, 60];

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    final seconds = ref.watch(finampSettingsProvider.rustyAmpSleepFadeSeconds);
    return ListTile(
      title: Text(l10n.rustyAmpSleepFadeTitle),
      subtitle: Text(l10n.rustyAmpSleepFadeSubtitle),
      trailing: DropdownButton<int>(
        value: choices.contains(seconds) ? seconds : DefaultSettings.rustyAmpSleepFadeSeconds,
        onChanged: (value) => FinampSetters.setRustyAmpSleepFadeSeconds(value ?? 0),
        items: [
          for (final choice in choices)
            DropdownMenuItem(
              value: choice,
              child: Text(choice == 0 ? l10n.equalizerStateOff : l10n.rustyAmpSeconds(choice)),
            ),
        ],
      ),
    );
  }
}

/// The Sonic Sparkle enhancer: a switch, and how much of each of its parts while it is on.
class RustyAmpSparkleTile extends ConsumerWidget {
  const RustyAmpSparkleTile({super.key});

  static const parts = ["shimmer", "room", "stage", "depth", "energy"];

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    final on = ref.watch(finampSettingsProvider.rustyAmpSparkle);
    final amounts = ref.watch(finampSettingsProvider.rustyAmpSparkleAmounts);
    int amount(int part) => (part < amounts.length ? amounts[part] : 0).clamp(0, 127);
    return Column(
      children: [
        SwitchListTile.adaptive(
          title: Text(l10n.rustyAmpSparkleTitle),
          subtitle: Text(l10n.rustyAmpSparkleSubtitle),
          value: on,
          onChanged: FinampSetters.setRustyAmpSparkle,
        ),
        if (on)
          for (final (index, part) in parts.indexed)
            ListTile(
              dense: true,
              title: Text(l10n.rustyAmpSparklePart(part)),
              subtitle: Slider(
                max: 127,
                divisions: 127,
                value: amount(index).toDouble(),
                label: amount(index) == 0 ? l10n.equalizerStateOff : "${amount(index)}",
                onChanged: (value) => FinampSetters.setRustyAmpSparkleAmounts([
                  for (var i = 0; i < parts.length; i++) i == index ? value.round() : amount(i),
                ]),
              ),
              trailing: Text(amount(index) == 0 ? l10n.equalizerStateOff : "${amount(index)}"),
            ),
      ],
    );
  }
}

class RustyAmpCacheListTile extends ConsumerWidget {
  const RustyAmpCacheListTile({super.key});

  /// How much is kept, in megabytes; 0 for what suits the device.
  static const choices = [0, 500, 1000, 2000, 5000, 10000, 20000, 50000];

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    final megabytes = ref.watch(finampSettingsProvider.rustyAmpCacheMegabytes);
    return ListTile(
      title: Text(l10n.rustyAmpCacheTitle),
      subtitle: Text(l10n.rustyAmpCacheSubtitle),
      trailing: DropdownButton<int>(
        value: choices.contains(megabytes) ? megabytes : 0,
        onChanged: (value) => FinampSetters.setRustyAmpCacheMegabytes(value ?? 0),
        items: [
          for (final choice in choices)
            DropdownMenuItem(
              value: choice,
              child: Text(
                choice == 0 ? l10n.rustyAmpCacheAutomatic : (choice < 1000 ? "$choice MB" : "${choice ~/ 1000} GB"),
              ),
            ),
        ],
      ),
    );
  }
}

class RustyAmpMobileDataBudgetListTile extends ConsumerStatefulWidget {
  const RustyAmpMobileDataBudgetListTile({super.key});

  @override
  ConsumerState<RustyAmpMobileDataBudgetListTile> createState() => _RustyAmpMobileDataBudgetListTileState();
}

class _RustyAmpMobileDataBudgetListTileState extends ConsumerState<RustyAmpMobileDataBudgetListTile> {
  final _controller = TextEditingController();

  @override
  void initState() {
    ref.listenManual(finampSettingsProvider.rustyAmpMobileDataBudgetMegabytes, (_, value) {
      final newText = value.toString();
      if (_controller.text != newText) {
        _controller.text = newText;
      }
    }, fireImmediately: true);
    super.initState();
  }

  @override
  void dispose() {
    _controller.dispose();
    super.dispose();
  }

  @override
  Widget build(BuildContext context) {
    return ListTile(
      title: Text(AppLocalizations.of(context)!.rustyAmpMobileDataBudgetTitle),
      subtitle: Text(AppLocalizations.of(context)!.rustyAmpMobileDataBudgetSubtitle),
      trailing: SizedBox(
        width: MediaQuery.textScalerOf(context).scale(70),
        child: TextField(
          controller: _controller,
          textAlign: TextAlign.center,
          keyboardType: TextInputType.number,
          onChanged: (value) {
            final megabytes = value.isEmpty ? 0 : int.tryParse(value);
            if (megabytes != null && !megabytes.isNegative) {
              FinampSetters.setRustyAmpMobileDataBudgetMegabytes(megabytes);
            }
          },
        ),
      ),
    );
  }
}

/// What the RustyAmp engine has fetched over each kind of connection. Read when shown, and again when tapped.
class RustyAmpDataUseListTile extends StatefulWidget {
  const RustyAmpDataUseListTile({super.key});

  @override
  State<RustyAmpDataUseListTile> createState() => _RustyAmpDataUseListTileState();
}

class _RustyAmpDataUseListTileState extends State<RustyAmpDataUseListTile> {
  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context)!;
    final usage = RustyAmpJustAudio.usage();
    final lines = <String>[];
    for (final network in (usage?["networks"] as List? ?? const [])) {
      final id = network["id"] as String?;
      final bytes = (network["bytes"] as num?)?.toInt() ?? 0;
      final name = id == "cellular" ? l10n.rustyAmpDataUseMobile : l10n.rustyAmpDataUseOther;
      final budget = (network["budget_bytes"] as num?)?.toInt();
      final period = (network["period_bytes"] as num?)?.toInt() ?? 0;
      lines.add(
        budget == null
            ? l10n.rustyAmpDataUseLine(name, FileSize.getSize(bytes))
            : l10n.rustyAmpDataUseLineWithBudget(
                name,
                FileSize.getSize(bytes),
                FileSize.getSize(period),
                FileSize.getSize(budget),
              ),
      );
    }
    final kept = (usage?["cache_bytes"] as num?)?.toInt();
    if (kept != null) lines.add(l10n.rustyAmpDataUseKept(FileSize.getSize(kept)));
    return ListTile(
      title: Text(l10n.rustyAmpDataUseTitle),
      subtitle: Text(lines.isEmpty ? l10n.rustyAmpDataUseNothing : lines.join("\n")),
      trailing: const Icon(Icons.refresh),
      onTap: () => setState(() {}),
    );
  }
}

class RustyAmpSweetFadesToggle extends ConsumerWidget {
  const RustyAmpSweetFadesToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.rustyAmpSweetFadesTitle),
      subtitle: Text(AppLocalizations.of(context)!.rustyAmpSweetFadesSubtitle),
      value: ref.watch(finampSettingsProvider.rustyAmpSweetFades),
      onChanged: FinampSetters.setRustyAmpSweetFades,
    );
  }
}

class AutoplayRestoredQueueToggle extends ConsumerWidget {
  const AutoplayRestoredQueueToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.autoplayRestoredQueueTitle),
      subtitle: Text(AppLocalizations.of(context)!.autoplayRestoredQueueSubtitle),
      value: ref.watch(finampSettingsProvider.autoplayRestoredQueue),
      onChanged: FinampSetters.setAutoplayRestoredQueue,
    );
  }
}

class ClearQueueOnStopToggle extends ConsumerWidget {
  const ClearQueueOnStopToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.clearQueueOnStopEventTitle),
      subtitle: Text(AppLocalizations.of(context)!.clearQueueOnStopEventSubtitle),
      value: ref.watch(finampSettingsProvider.clearQueueOnStopEvent),
      onChanged: FinampSetters.setClearQueueOnStopEvent,
    );
  }
}

class EnableDuckingOnInterruptionsToggle extends ConsumerWidget {
  const EnableDuckingOnInterruptionsToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.duckOnAudioInterruptionTitle),
      subtitle: Text(AppLocalizations.of(context)!.duckOnAudioInterruptionSubtitle),
      value: ref.watch(finampSettingsProvider.duckOnAudioInterruption),
      onChanged: (newValue) async {
        FinampSetters.setDuckOnAudioInterruption(newValue);
        await MusicPlayerBackgroundTask.configureAudioSession();
      },
    );
  }
}

class ForceAudioOffloadingOnAndroidToggle extends ConsumerWidget {
  const ForceAudioOffloadingOnAndroidToggle({super.key});

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    return SwitchListTile.adaptive(
      title: Text(AppLocalizations.of(context)!.forceAudioOffloadingOnAndroidTitle),
      subtitle: Text(
        RustyAmpJustAudio.isActive
            ? AppLocalizations.of(context)!.rustyAmpOffloadSubtitle
            : AppLocalizations.of(context)!.forceAudioOffloadingOnAndroidSubtitle,
      ),
      value: ref.watch(finampSettingsProvider.forceAudioOffloadingOnAndroid),
      onChanged: (newValue) async {
        FinampSetters.setForceAudioOffloadingOnAndroid(newValue);
      },
    );
  }
}

class MaxQueueSizeListTile extends ConsumerStatefulWidget {
  const MaxQueueSizeListTile({super.key});

  @override
  ConsumerState<MaxQueueSizeListTile> createState() => _MaxQueueSizeListTileState();
}

class _MaxQueueSizeListTileState extends ConsumerState<MaxQueueSizeListTile> {
  final _controller = TextEditingController();

  @override
  void initState() {
    ref.listenManual(finampSettingsProvider.playerQueueLimit, (_, value) {
      var newText = (value ?? DefaultSettings.playerQueueLimit).toString();
      if (_controller.text != newText) {
        _controller.text = newText;
      }
    }, fireImmediately: true);
    super.initState();
  }

  @override
  Widget build(BuildContext context) {
    return ListTile(
      title: Text(AppLocalizations.of(context)!.queueSizeLimitTitle),
      subtitle: Text(AppLocalizations.of(context)!.queueSizeLimitSubtitle),
      trailing: SizedBox(
        width: 50 * MediaQuery.textScaleFactorOf(context),
        child: TextField(
          controller: _controller,
          textAlign: TextAlign.center,
          keyboardType: TextInputType.number,
          onChanged: (value) {
            var valueInt = int.tryParse(value);

            if (valueInt != null && valueInt > 0) {
              FinampSetters.setPlayerQueueLimit(valueInt);
            }
          },
        ),
      ),
    );
  }
}
