import 'dart:convert';
import 'dart:io';

import 'package:finamp/screens/equalizer_settings_screen.dart';
import 'package:flutter_test/flutter_test.dart';

/// The headphone presets as they are shipped: every one fits the equalizer, and they can be searched.
void main() {
  final decoded = jsonDecode(File("assets/equalizer/autoeq_presets.json").readAsStringSync()) as Map;
  final rows = decoded["presets"] as List;
  final presets = [
    for (final row in rows)
      HeadphonePreset(row[0] as String, row[1] as String, row[2] as String, (row[3] as num).toDouble(), [
        for (final gain in (row as List).skip(4)) (gain as num).toDouble(),
      ]),
  ];

  test("every preset has the equalizer's ten bands, within its range", () {
    expect(presets.length, greaterThan(5000));
    expect(decoded["bands"], hasLength(EqualizerSettingsScreen.bandLabels.length));
    for (final preset in presets) {
      expect(preset.gains, hasLength(EqualizerSettingsScreen.bandLabels.length), reason: preset.name);
      expect(preset.gains.every((gain) => gain.abs() <= EqualizerSettingsScreen.range), isTrue, reason: preset.name);
      expect(preset.preamp, inInclusiveRange(EqualizerSettingsScreen.preampLowest, 0.0), reason: preset.name);
    }
  });

  test("a search finds headphones by the words of their name, in any order", () {
    final found = HeadphonePreset.search(presets, "pro  dt 990");
    expect(found, isNotEmpty);
    expect(found.any((preset) => preset.name == "Beyerdynamic DT 990 Pro"), isTrue);
    for (final preset in found) {
      final name = preset.name.toLowerCase();
      expect(name.contains("pro") && name.contains("dt") && name.contains("990"), isTrue, reason: preset.name);
    }
    expect(HeadphonePreset.search(presets, ""), hasLength(presets.length));
    expect(HeadphonePreset.search(presets, "no such headphone at all"), isEmpty);
  });
}
