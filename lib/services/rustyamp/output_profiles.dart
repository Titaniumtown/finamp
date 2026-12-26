import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:audio_session/audio_session.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/music_player_background_task.dart';
import 'package:flutter/foundation.dart';
import 'package:get_it/get_it.dart';
import 'package:logging/logging.dart';

import 'rustyamp_just_audio.dart';

/// An output as the equalizer tells them apart.
typedef RustyAmpOutputKey = ({String key, String label});

/// Keeps the equalizer's settings apart for each output that is played
/// through: the speakers, each pair of headphones.
///
/// While the setting for it is on, the settings in force are written
/// down under the name of the output in use whenever they are changed,
/// and when playback moves to another output that one's are put in
/// force. An output that has not been played through before starts with
/// the equalizer off, so that the correction for one pair of headphones
/// is not heard on the next.
class RustyAmpOutputProfiles {
  static final _logger = Logger("RustyAmpOutputProfiles");

  /// The output whose settings are in force, once it is known.
  static final ValueNotifier<RustyAmpOutputKey?> current = ValueNotifier(null);

  static bool _started = false;
  static bool _applying = false;
  static bool _looking = false;

  static bool get _enabled => FinampSettingsHelper.finampSettings.rustyAmpEqualizerPerOutput;

  /// Starts following the output. Does nothing the second time.
  static void start() {
    if (_started) return;
    _started = true;
    RustyAmpJustAudio.outputChanged.addListener(refresh);
    FinampSettingsHelper.finampSettingsListener.addListener(_settingsChanged);
    if (Platform.isAndroid) {
      unawaited(
        AudioSession.instance.then((session) => session.devicesChangedEventStream.listen((_) => refresh())),
      );
    }
    refresh();
  }

  /// What the equalizer's settings of [settings] come to, written down.
  static String encode(FinampSettings settings, String label) => jsonEncode({
    "enabled": settings.rustyAmpEqualizerEnabled,
    "preamp": settings.rustyAmpEqualizerPreamp,
    "gains": settings.rustyAmpEqualizerGains,
    "parametric": settings.rustyAmpEqualizerParametric,
    "bands": settings.rustyAmpEqualizerBands,
    "label": label,
  });

  /// The output in use: on Android the route the system has chosen,
  /// elsewhere what the engine says it plays through.
  static Future<RustyAmpOutputKey?> _find() async {
    if (Platform.isAndroid) {
      final routes = await GetIt.instance<MusicPlayerBackgroundTask>().getRoutes();
      for (final route in routes) {
        if (route.isSelected) return (key: "android:${route.name}", label: route.name);
      }
      return null;
    }
    final output = RustyAmpJustAudio.output()?["current"];
    if (output is! Map) return null;
    // Following the system's choice, it is the output behind it that
    // counts: the speakers and the headphones are both "the default".
    final through = output["through"];
    final real = through is Map ? through : output;
    final id = real["id"];
    if (id is! String) return null;
    final name = real["name"];
    return (key: id, label: name is String && name.isNotEmpty ? name : id);
  }

  /// Looks which output is in use, and puts its settings in force if it
  /// is another than before.
  static Future<void> refresh() async {
    if (_looking || !RustyAmpJustAudio.isActive) return;
    _looking = true;
    try {
      final found = await _find();
      if (found == null || found.key == current.value?.key) return;
      current.value = found;
      if (_enabled) _apply(found);
    } catch (e) {
      _logger.warning("Could not tell which output is in use: $e");
    } finally {
      _looking = false;
    }
  }

  static void _apply(RustyAmpOutputKey output) {
    final settings = FinampSettingsHelper.finampSettings;
    final kept = settings.rustyAmpEqualizerByOutput[output.key];
    _applying = true;
    try {
      if (kept == null) {
        // Not played through before.
        FinampSetters.setRustyAmpEqualizerEnabled(false);
        FinampSetters.setRustyAmpEqualizerByOutput(
          output.key,
          encode(FinampSettingsHelper.finampSettings, output.label),
        );
        return;
      }
      final profile = jsonDecode(kept);
      if (profile is! Map) return;
      final gains = profile["gains"];
      if (gains is List) {
        FinampSetters.setRustyAmpEqualizerGains([for (final gain in gains) (gain as num).toDouble()]);
      }
      // Profiles from before there were such bands do not have them.
      final bands = profile["bands"];
      if (bands is String) FinampSetters.setRustyAmpEqualizerBands(bands);
      FinampSetters.setRustyAmpEqualizerParametric(profile["parametric"] == true);
      final preamp = profile["preamp"];
      if (preamp is num) FinampSetters.setRustyAmpEqualizerPreamp(preamp.toDouble());
      FinampSetters.setRustyAmpEqualizerEnabled(profile["enabled"] == true);
      _logger.info("The equalizer is as it was left for ${output.label}");
    } catch (e) {
      _logger.warning("The equalizer's settings for ${output.label} could not be read: $e");
    } finally {
      _applying = false;
    }
  }

  static void _settingsChanged() {
    if (_applying || !_enabled) return;
    final output = current.value;
    if (output == null) {
      // Nothing was playing when this started.
      unawaited(refresh());
      return;
    }
    final settings = FinampSettingsHelper.finampSettings;
    final now = encode(settings, output.label);
    if (settings.rustyAmpEqualizerByOutput[output.key] != now) {
      FinampSetters.setRustyAmpEqualizerByOutput(output.key, now);
    }
  }
}
