import 'dart:io';
import 'dart:ui' as ui;

import 'package:finamp/components/EqualizerSettingsScreen/parametric_equalizer.dart';
import 'package:finamp/components/global_snackbar.dart';
import 'package:finamp/hive_registrar.g.dart';
import 'package:finamp/l10n/app_localizations.dart';
import 'package:finamp/l10n/app_localizations_en.dart';
import 'package:finamp/menus/signal_path_menu.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/models/locale_adapter.dart';
import 'package:finamp/models/theme_mode_adapter.dart';
import 'package:finamp/screens/audio_service_settings_screen.dart';
import 'package:finamp/screens/equalizer_settings_screen.dart';
import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/rustyamp/equalizer_band.dart';
import 'package:flutter/material.dart';
import 'package:flutter/rendering.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:hive_ce_flutter/adapters.dart';

/// The screens for what only the RustyAmp engine does.
void main() {
  late Directory directory;

  setUpAll(() async {
    directory = await Directory.systemTemp.createTemp("finamp-rustyamp-screens-");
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
      ),
    );
  });

  setUpAll(() async {
    // Only pictures need real letters.
    final fonts = Platform.environment["RUSTYAMP_SCREENS_FONTS"];
    if (fonts == null) return;
    for (final (family, file) in const [
      ("Roboto", "Roboto-Regular.ttf"),
      ("MaterialIcons", "MaterialIcons-Regular.otf"),
    ]) {
      final bytes = File("$fonts/$file").readAsBytesSync();
      await (FontLoader(family)..addFont(Future.value(ByteData.sublistView(bytes)))).load();
    }
  });

  tearDownAll(() async {
    await Hive.close();
    await directory.delete(recursive: true);
  });

  /// Shows a screen once the settings are read, as the app does.
  Future<void> show(WidgetTester tester, Widget child) async {
    tester.view.physicalSize = const Size(420, 1400);
    tester.view.devicePixelRatio = 1;
    addTearDown(tester.view.reset);
    final container = ProviderContainer();
    addTearDown(container.dispose);
    container.listen(finampSettingsProvider, (_, _) {});
    await tester.runAsync(() => container.read(finampSettingsProvider.future));
    await tester.pumpWidget(
      UncontrolledProviderScope(
        container: container,
        child: MaterialApp(
          // Where the app's messages are shown.
          // ignore: deprecated_member_use_from_same_package
          scaffoldMessengerKey: GlobalSnackbar.rawMaterialAppScaffoldKey,
          // ignore: deprecated_member_use_from_same_package
          navigatorKey: GlobalSnackbar.rawMaterialAppNavigatorKey,
          theme: ThemeData(fontFamily: "Roboto"),
          localizationsDelegates: AppLocalizations.localizationsDelegates,
          supportedLocales: AppLocalizations.supportedLocales,
          home: RepaintBoundary(
            child: child is EqualizerSettingsScreen ? child : Scaffold(body: SingleChildScrollView(child: child)),
          ),
        ),
      ),
    );
    await tester.pumpAndSettle();
  }

  /// Keeps a picture where RUSTYAMP_SCREENS says, to look at.
  Future<void> picture(WidgetTester tester, String name) async {
    final to = Platform.environment["RUSTYAMP_SCREENS"];
    if (to == null) return;
    await tester.runAsync(() async {
      final boundary = tester.firstRenderObject<RenderRepaintBoundary>(
        find.ancestor(of: find.byType(Scaffold), matching: find.byType(RepaintBoundary)).first,
      );
      final bytes = await (await boundary.toImage()).toByteData(format: ui.ImageByteFormat.png);
      File("$to/$name.png").writeAsBytesSync(bytes!.buffer.asUint8List());
    });
  }

  test("the signal path names each step once it does something", () {
    final l10n = AppLocalizationsEn();
    final plain = <String, dynamic>{
      "source": {"codec": "flac", "rate": 44100, "channels": 2, "bits": 16, "lossless": true},
      "stream": null,
      "engine_rate": 44100,
      "speed": 1.0,
      "gain_db": 0.0,
      "headroom_db": 0.0,
      "equalizer": null,
      "sparkle": false,
      "limiter": true,
      "limited_db": 0.0,
      "join": null,
      "volume": 1.0,
      "output": {"name": "Speakers", "system": "PipeWire", "exclusive": false},
    };
    expect(signalSteps(plain, l10n).map((step) => step.title), ["File", "Limiter", "Speakers"]);
    expect(signalSteps(plain, l10n).first.detail, "FLAC · 16 bit · 44.1 kHz · Lossless");

    final busy = {
      ...plain,
      "stream": {"name": "192k", "cached": true},
      "converted": true,
      "engine_rate": 48000,
      "smart_speed": true,
      "speed": 1.25,
      "gain_db": -6.2,
      "equalizer": {"bands": 3, "preamp_db": -2},
      "sparkle": true,
      "limited_db": -1.5,
      "volume": 0.5,
      "join": {"kind": "sweet", "seconds": 4.25},
    };
    expect(signalSteps(busy, l10n).map((step) => step.title), [
      "File",
      "Stream",
      "Sample Rate Conversion",
      "Speech",
      "Playback Speed",
      "Volume Normalization",
      "Equalizer",
      "Sonic Sparkle",
      "Limiter",
      "Volume in Finamp",
      "Speakers",
      "Into the Next Track",
    ]);
    // On Android, the way the system really plays it is said.
    expect(signalSteps({...plain, "plays": "offload"}, l10n).last.detail, endsWith("Offloaded to hardware"));
    expect(signalSteps({...plain, "plays": "normal"}, l10n).last.detail, endsWith("Normal mode"));
    expect(signalSteps(plain, l10n).last.detail, "PipeWire · 44.1 kHz");
    // Nothing the engine might leave out breaks it.
    expect(signalSteps({}, l10n), isNotEmpty);
  });

  testWidgets("bands are added, imported and removed", (tester) async {
    await show(tester, const ParametricEqualizer(enabled: true));
    List<EqualizerBand> bands() => EqualizerBand.decode(FinampSettingsHelper.finampSettings.rustyAmpEqualizerBands);

    await tester.tap(find.text("Add Band"));
    await tester.pumpAndSettle();
    await tester.enterText(find.widgetWithText(TextField, "Gain (dB)"), "99");
    await tester.pumpAndSettle();
    expect(tester.widget<TextButton>(find.widgetWithText(TextButton, "OK")).onPressed, isNull);
    await tester.enterText(find.widgetWithText(TextField, "Gain (dB)"), "4,5");
    await tester.pumpAndSettle();
    await tester.tap(find.text("OK"));
    await tester.pumpAndSettle();
    expect(bands().single.gain, 4.5);

    await tester.tap(find.text("Import Equalizer File"));
    await tester.pumpAndSettle();
    await tester.enterText(
      find.byType(TextField),
      "Preamp: -5.5 dB\nFilter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\nFilter 2: ON PK Fc 3000 Hz Gain -4 dB Q 2",
    );
    await tester.pumpAndSettle();
    await picture(tester, "import");
    await tester.tap(find.text("Import"));
    await tester.pumpAndSettle();
    expect(bands().map((band) => band.hz), [105, 3000]);
    expect(FinampSettingsHelper.finampSettings.rustyAmpEqualizerPreamp, -5.5);
    expect(FinampSettingsHelper.finampSettings.rustyAmpEqualizerEnabled, isTrue);
    await picture(tester, "parametric");

    await tester.tap(find.byTooltip("Remove Band").first);
    await tester.pumpAndSettle();
    expect(bands().single.hz, 3000);
  });

  testWidgets("the enhancer shows its parts once it is on", (tester) async {
    await show(
      tester,
      const Column(
        children: [
          RustyAmpSparkleTile(),
          RustyAmpSmartSpeedToggle(),
          RustyAmpVoiceBoostToggle(),
          RustyAmpSoftPauseToggle(),
          RustyAmpSleepFadeListTile(),
        ],
      ),
    );
    expect(find.byType(Slider), findsNothing);
    await tester.tap(find.text("Sonic Sparkle"));
    await tester.pumpAndSettle();
    expect(FinampSettingsHelper.finampSettings.rustyAmpSparkle, isTrue);
    expect(find.byType(Slider), findsNWidgets(5));
    await picture(tester, "settings");
    await tester.drag(find.byType(Slider).last, const Offset(100, 0));
    await tester.pumpAndSettle();
    expect(FinampSettingsHelper.finampSettings.rustyAmpSparkleAmounts.take(4), [51, 17, 26, 68]);
    expect(FinampSettingsHelper.finampSettings.rustyAmpSparkleAmounts.last, greaterThan(0));
  });

  testWidgets("the equalizer goes from ten bands to placed ones and back", (tester) async {
    FinampSetters.setRustyAmpEqualizerParametric(false);
    await show(tester, const EqualizerSettingsScreen());
    expect(find.byType(ParametricEqualizer), findsNothing);
    await tester.tap(find.text("Parametric"));
    await tester.pumpAndSettle();
    expect(find.byType(ParametricEqualizer), findsOneWidget);
    await picture(tester, "equalizer");
    await tester.tap(find.text("Ten Bands"));
    await tester.pumpAndSettle();
    expect(find.byType(ParametricEqualizer), findsNothing);
  });
}
