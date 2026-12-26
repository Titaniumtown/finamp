import 'package:finamp/services/rustyamp/equalizer_band.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  group("an equalizer file", () {
    test("of AutoEq is read whole", () {
      final file = EqualizerFile.parse(
        "Preamp: -6.2 dB\r\n"
        "Filter 1: ON LSC Fc 105 Hz Gain 5.5 dB Q 0.70\r\n"
        "Filter 2: ON PK Fc 2,5 kHz Gain -3.1 dB Q 1.41\r\n"
        "Filter 3: ON HSC Fc 10000 Hz Gain 2 dB\r\n"
        "Filter 4: OFF PK Fc 50 Hz Gain 9 dB Q 1\r\n"
        "Filter 5: ON LP Fc 18000 Hz\r\n",
      )!;
      expect(file.preamp, -6.2);
      expect(file.skipped, 1);
      expect(file.bands.map((b) => (b.kind, b.hz, b.gain, b.q)), [
        (EqualizerBandKind.lowShelf, 105.0, 5.5, 0.70),
        (EqualizerBandKind.peak, 2500.0, -3.1, 1.41),
        (EqualizerBandKind.highShelf, 10000.0, 2.0, 0.71),
      ]);
    });

    test("without filters is none", () {
      expect(EqualizerFile.parse("Preamp: -3 dB\nhello"), isNull);
      expect(EqualizerFile.parse("GraphicEQ: 20 -1; 30 2"), isNull);
    });
  });

  test("bands are kept as they were, and nonsense is left out", () {
    final bands = [EqualizerBand(hz: 60, gain: -4.5, q: 2), EqualizerBand(kind: EqualizerBandKind.highShelf, gain: 3)];
    final again = EqualizerBand.decode(EqualizerBand.encode(bands));
    expect(again.map((b) => b.forEngine()), bands.map((b) => b.forEngine()));
    expect(EqualizerBand.decode("no list"), isEmpty);
    expect(EqualizerBand.decode('{"hz": 1}'), isEmpty);
    expect(EqualizerBand.decode('[3, {"hz": "x"}, {"hz": 1e9}]').single.hz, EqualizerBand.highestHz);
  });

  test("the curve goes through each band's gain", () {
    expect(EqualizerBand(hz: 1000, gain: 6, q: 1.41).gainAt(1000), closeTo(6, 1e-6));
    final low = EqualizerBand(kind: EqualizerBandKind.lowShelf, hz: 200, gain: 5, q: 0.7);
    expect(low.gainAt(20), closeTo(5, 0.1));
    expect(low.gainAt(10000), closeTo(0, 0.01));
    expect(EqualizerBand(kind: EqualizerBandKind.highShelf, hz: 2000, gain: -4, q: 0.7).gainAt(18000), closeTo(-4, 0.1));
  });

  group("a queue", () {
    ({String? album, int? disc, int? track}) at(String? album, int? track, [int? disc = 1]) =>
        (album: album, disc: disc, track: track);
    bool albums(List<({String? album, int? disc, int? track})> queue) => RustyAmpPlayer.isAlbumsInOrder(queue);

    test("of albums in order is known as such", () {
      expect(albums([at("a", 3), at("a", 4), at("b", 1), at("b", 2)]), isTrue);
      expect(albums([at("a", 1), at("a", 2), at("a", 1, 2)]), isTrue);
      expect(albums([at("a", 101), at("a", 102), at("a", 201)]), isTrue);
    });

    test("of anything else is not", () {
      expect(albums([]), isFalse);
      expect(albums([at("a", 1)]), isFalse);
      expect(albums([at("a", 1), at("b", 1), at("c", 1)]), isFalse);
      expect(albums([at("a", 2), at("a", 1)]), isFalse);
      expect(albums([at("a", 1), at("a", 2), at("b", 5)]), isFalse);
      expect(albums([at(null, 1), at(null, 2)]), isFalse);
    });
  });
}
