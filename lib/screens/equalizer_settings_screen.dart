import 'dart:convert';

import 'package:finamp/components/EqualizerSettingsScreen/parametric_equalizer.dart';
import 'package:finamp/components/finamp_app_bar_back_button.dart';
import 'package:finamp/l10n/app_localizations.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/rustyamp/output_profiles.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart' show rootBundle;
import 'package:flutter_riverpod/flutter_riverpod.dart';

/// The ten-band equalizer of the RustyAmp audio engine, with the gain applied ahead of it.
class EqualizerSettingsScreen extends ConsumerWidget {
  const EqualizerSettingsScreen({super.key});
  static const routeName = "/settings/equalizer";

  /// What each band is called: its centre, in hertz.
  static const bandLabels = ["31", "63", "125", "250", "500", "1k", "2k", "4k", "8k", "16k"];

  /// How far a band can be turned either way, in dB: as far as the headphone presets go.
  static const range = 12.0;

  /// How far the preamp can be turned down and up, in dB.
  static const preampLowest = -15.0;
  static const preampHighest = 10.0;

  static List<double> gainsOf(FinampSettings settings) {
    final gains = settings.rustyAmpEqualizerGains;
    return List<double>.generate(bandLabels.length, (i) => i < gains.length ? gains[i].clamp(-range, range) : 0.0);
  }

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    final enabled = ref.watch(finampSettingsProvider.rustyAmpEqualizerEnabled);
    final perOutput = ref.watch(finampSettingsProvider.rustyAmpEqualizerPerOutput);
    final preamp = ref.watch(finampSettingsProvider.rustyAmpEqualizerPreamp);
    final parametric = ref.watch(finampSettingsProvider.rustyAmpEqualizerParametric);
    ref.watch(finampSettingsProvider.rustyAmpEqualizerGains);
    final gains = gainsOf(FinampSettingsHelper.finampSettings);

    void setBand(int band, double gain) {
      final changed = List<double>.of(gains);
      changed[band] = (gain * 10).round() / 10;
      FinampSetters.setRustyAmpEqualizerGains(changed);
    }

    return Scaffold(
      appBar: AppBar(
        title: Text(l10n.equalizerSettingsTitle),
        leading: FinampAppBarBackButton(),
        actions: [
          FinampSettingsHelper.makeSettingsResetButtonWithDialog(context, () {
            FinampSetters.setRustyAmpEqualizerEnabled(DefaultSettings.rustyAmpEqualizerEnabled);
            FinampSetters.setRustyAmpEqualizerPreamp(DefaultSettings.rustyAmpEqualizerPreamp);
            FinampSetters.setRustyAmpEqualizerGains(List<double>.filled(bandLabels.length, 0.0));
            FinampSetters.setRustyAmpEqualizerBands(DefaultSettings.rustyAmpEqualizerBands);
            FinampSetters.setRustyAmpEqualizerParametric(DefaultSettings.rustyAmpEqualizerParametric);
          }),
        ],
      ),
      body: ListView(
        padding: const EdgeInsets.only(bottom: 200.0),
        children: [
          SwitchListTile.adaptive(
            title: Text(l10n.equalizerEnabledTitle),
            subtitle: Text(l10n.equalizerEnabledSubtitle),
            value: enabled,
            onChanged: FinampSetters.setRustyAmpEqualizerEnabled,
          ),
          ValueListenableBuilder(
            valueListenable: RustyAmpOutputProfiles.current,
            builder: (context, output, child) => SwitchListTile.adaptive(
              title: Text(l10n.equalizerPerOutputTitle),
              subtitle: Text(
                perOutput && output != null
                    ? l10n.equalizerPerOutputSubtitleFor(output.label)
                    : l10n.equalizerPerOutputSubtitle,
              ),
              value: perOutput,
              onChanged: FinampSetters.setRustyAmpEqualizerPerOutput,
            ),
          ),
          ListTile(
            leading: const Icon(Icons.headphones),
            title: Text(l10n.equalizerHeadphonePresetsTitle),
            subtitle: Text(l10n.equalizerHeadphonePresetsSubtitle),
            trailing: const Icon(Icons.chevron_right),
            onTap: () => Navigator.of(context).pushNamed(EqualizerPresetsScreen.routeName),
          ),
          Padding(
            padding: const EdgeInsets.symmetric(horizontal: 16.0, vertical: 8.0),
            child: SegmentedButton<bool>(
              segments: [
                ButtonSegment(value: false, label: Text(l10n.equalizerModeGraphic)),
                ButtonSegment(value: true, label: Text(l10n.equalizerModeParametric)),
              ],
              selected: {parametric},
              onSelectionChanged: (chosen) => FinampSetters.setRustyAmpEqualizerParametric(chosen.first),
            ),
          ),
          if (parametric)
            ParametricEqualizer(enabled: enabled)
          else
            Padding(
              padding: const EdgeInsets.symmetric(horizontal: 8.0, vertical: 16.0),
              child: SizedBox(
                height: 300,
                child: Row(
                  crossAxisAlignment: CrossAxisAlignment.stretch,
                  children: [
                    for (var band = 0; band < bandLabels.length; band++)
                      Expanded(
                        child: Column(
                          children: [
                            Text(
                              gains[band] == 0 ? "0" : gains[band].toStringAsFixed(1),
                              style: Theme.of(context).textTheme.labelSmall,
                            ),
                            Expanded(
                              child: RotatedBox(
                                quarterTurns: 3,
                                child: Slider(
                                  min: -range,
                                  max: range,
                                  value: gains[band],
                                  semanticFormatterCallback: (value) =>
                                      l10n.equalizerBandSemantics(bandLabels[band], value.toStringAsFixed(1)),
                                  onChanged: enabled ? (value) => setBand(band, value) : null,
                                ),
                              ),
                            ),
                            // Tapping a band's name puts it back to nothing.
                            InkWell(
                              onTap: enabled ? () => setBand(band, 0.0) : null,
                              child: Padding(
                                padding: const EdgeInsets.all(4.0),
                                child: Text(bandLabels[band], style: Theme.of(context).textTheme.labelMedium),
                              ),
                            ),
                          ],
                        ),
                      ),
                  ],
                ),
              ),
            ),
          ListTile(
            title: Text(l10n.equalizerPreampTitle),
            subtitle: Column(
              crossAxisAlignment: CrossAxisAlignment.start,
              children: [
                Text(l10n.equalizerPreampSubtitle),
                Slider(
                  min: preampLowest,
                  max: preampHighest,
                  divisions: 250,
                  value: preamp.clamp(preampLowest, preampHighest),
                  label: l10n.decibels(preamp.toStringAsFixed(1)),
                  onChanged: enabled ? (value) => FinampSetters.setRustyAmpEqualizerPreamp((value * 10).round() / 10) : null,
                ),
              ],
            ),
            trailing: Text(l10n.decibels(preamp.toStringAsFixed(1))),
          ),
        ],
      ),
    );
  }
}

/// One headphone's correction: what brings it to a neutral sound with the equalizer's ten bands.
class HeadphonePreset {
  const HeadphonePreset(this.name, this.measuredBy, this.kind, this.preamp, this.gains);

  final String name;

  /// Who measured the headphone.
  final String measuredBy;

  /// "over-ear", "in-ear" or "earbud".
  final String kind;
  final double preamp;
  final List<double> gains;

  static Future<List<HeadphonePreset>>? _all;

  /// Every preset, read from the app's assets the first time it is asked for.
  static Future<List<HeadphonePreset>> all() => _all ??= () async {
    final decoded = jsonDecode(await rootBundle.loadString("assets/equalizer/autoeq_presets.json")) as Map;
    return [
      for (final row in decoded["presets"] as List)
        HeadphonePreset(
          row[0] as String,
          row[1] as String,
          row[2] as String,
          (row[3] as num).toDouble(),
          [for (final gain in (row as List).skip(4)) (gain as num).toDouble()],
        ),
    ];
  }();

  /// Those whose name has every word of [query] in it, in any order.
  static List<HeadphonePreset> search(List<HeadphonePreset> presets, String query) {
    final words = query.toLowerCase().split(RegExp(r"\s+")).where((word) => word.isNotEmpty).toList();
    if (words.isEmpty) return presets;
    return [
      for (final preset in presets)
        if (words.every(preset.name.toLowerCase().contains)) preset,
    ];
  }
}

/// A list of headphones to search; choosing one sets the equalizer to its correction.
class EqualizerPresetsScreen extends StatefulWidget {
  const EqualizerPresetsScreen({super.key});
  static const routeName = "/settings/equalizer/presets";

  @override
  State<EqualizerPresetsScreen> createState() => _EqualizerPresetsScreenState();
}

class _EqualizerPresetsScreenState extends State<EqualizerPresetsScreen> {
  String _query = "";

  void _choose(HeadphonePreset preset) {
    FinampSetters.setRustyAmpEqualizerGains(List<double>.of(preset.gains));
    FinampSetters.setRustyAmpEqualizerPreamp(preset.preamp);
    FinampSetters.setRustyAmpEqualizerParametric(false);
    FinampSetters.setRustyAmpEqualizerEnabled(true);
    Navigator.of(context).pop();
  }

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context)!;
    return Scaffold(
      appBar: AppBar(title: Text(l10n.equalizerHeadphonePresetsTitle), leading: FinampAppBarBackButton()),
      body: Column(
        children: [
          Padding(
            padding: const EdgeInsets.all(12.0),
            child: TextField(
              autofocus: true,
              decoration: InputDecoration(
                prefixIcon: const Icon(Icons.search),
                hintText: l10n.equalizerHeadphonePresetsSearchHint,
              ),
              onChanged: (value) => setState(() => _query = value),
            ),
          ),
          Expanded(
            child: FutureBuilder<List<HeadphonePreset>>(
              future: HeadphonePreset.all(),
              builder: (context, snapshot) {
                if (snapshot.hasError) return Center(child: Text(snapshot.error.toString()));
                if (!snapshot.hasData) return const Center(child: CircularProgressIndicator.adaptive());
                final found = HeadphonePreset.search(snapshot.data!, _query);
                if (found.isEmpty) return Center(child: Text(l10n.equalizerHeadphonePresetsNoneFound));
                return ListView.builder(
                  itemCount: found.length + 1,
                  itemBuilder: (context, index) {
                    if (index == found.length) {
                      return Padding(
                        padding: const EdgeInsets.all(16.0),
                        child: Text(
                          l10n.equalizerHeadphonePresetsCredit,
                          style: Theme.of(context).textTheme.bodySmall,
                        ),
                      );
                    }
                    final preset = found[index];
                    return ListTile(
                      title: Text(preset.name),
                      subtitle: Text(l10n.equalizerHeadphonePresetSource(preset.measuredBy, preset.kind)),
                      onTap: () => _choose(preset),
                    );
                  },
                );
              },
            ),
          ),
        ],
      ),
    );
  }
}
