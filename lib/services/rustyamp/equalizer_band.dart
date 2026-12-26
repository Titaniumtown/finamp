import 'dart:convert';
import 'dart:math';

/// What a band of the parametric equalizer does around its frequency.
enum EqualizerBandKind {
  /// Turns up or down what is near the frequency.
  peak("peak", "PK"),

  /// Turns up or down everything below it.
  lowShelf("low_shelf", "LSC"),

  /// Turns up or down everything above it.
  highShelf("high_shelf", "HSC");

  const EqualizerBandKind(this.engineName, this.fileName);

  /// What the RustyAmp engine calls it.
  final String engineName;

  /// What it is called in the files of Equalizer APO and AutoEq.
  final String fileName;
}

/// One band of the parametric equalizer.
class EqualizerBand {
  EqualizerBand({this.kind = EqualizerBandKind.peak, double hz = 1000, double gain = 0, double q = 1.0})
    : hz = _within(hz, lowestHz, highestHz, 1000),
      gain = _within(gain, -mostGain, mostGain, 0),
      q = _within(q, lowestQ, highestQ, 1);

  static const lowestHz = 20.0;
  static const highestHz = 20000.0;
  static const mostGain = 20.0;
  static const lowestQ = 0.1;
  static const highestQ = 10.0;

  /// How many bands there can be.
  static const most = 32;

  final EqualizerBandKind kind;
  final double hz;
  final double gain;

  /// How narrow the band is: larger is narrower.
  final double q;

  static double _within(double value, double lowest, double highest, double otherwise) =>
      value.isFinite ? value.clamp(lowest, highest) : otherwise;

  EqualizerBand copyWith({EqualizerBandKind? kind, double? hz, double? gain, double? q}) =>
      EqualizerBand(kind: kind ?? this.kind, hz: hz ?? this.hz, gain: gain ?? this.gain, q: q ?? this.q);

  /// The band as the engine takes it, which is also how it is kept.
  Map<String, dynamic> forEngine() => {"kind": kind.engineName, "hz": hz, "gain_db": gain, "q": q};

  static String encode(List<EqualizerBand> bands) => jsonEncode([for (final band in bands) band.forEngine()]);

  /// The bands [encode] wrote down; what cannot be read is left out.
  static List<EqualizerBand> decode(String text) {
    final Object? list;
    try {
      list = jsonDecode(text);
    } on FormatException {
      return [];
    }
    if (list is! List) return [];
    double? number(Object? value) => value is num ? value.toDouble() : null;
    return [
      for (final band in list.take(most))
        if (band is Map && band["hz"] is num)
          EqualizerBand(
            kind: EqualizerBandKind.values.firstWhere(
              (kind) => kind.engineName == band["kind"],
              orElse: () => EqualizerBandKind.peak,
            ),
            hz: number(band["hz"])!,
            gain: number(band["gain_db"]) ?? 0,
            q: number(band["q"]) ?? 1,
          ),
    ];
  }

  /// How many dB the band adds at [at] hertz, for drawing the curve. The
  /// filters are the engine's, worked out at a rate of 48 kHz.
  double gainAt(double at) {
    const rate = 48000.0;
    final a = pow(10, gain / 40).toDouble();
    final w0 = 2 * pi * min(hz, rate * 0.49) / rate;
    final (cosW, alpha) = (cos(w0), sin(w0) / (2 * q));
    final root = 2 * sqrt(a) * alpha;
    final (b0, b1, b2, a0, a1, a2) = switch (kind) {
      EqualizerBandKind.peak => (1 + alpha * a, -2 * cosW, 1 - alpha * a, 1 + alpha / a, -2 * cosW, 1 - alpha / a),
      EqualizerBandKind.lowShelf => (
        a * ((a + 1) - (a - 1) * cosW + root),
        2 * a * ((a - 1) - (a + 1) * cosW),
        a * ((a + 1) - (a - 1) * cosW - root),
        (a + 1) + (a - 1) * cosW + root,
        -2 * ((a - 1) + (a + 1) * cosW),
        (a + 1) + (a - 1) * cosW - root,
      ),
      EqualizerBandKind.highShelf => (
        a * ((a + 1) + (a - 1) * cosW + root),
        -2 * a * ((a - 1) + (a + 1) * cosW),
        a * ((a + 1) + (a - 1) * cosW - root),
        (a + 1) - (a - 1) * cosW + root,
        2 * ((a - 1) - (a + 1) * cosW),
        (a + 1) - (a - 1) * cosW - root,
      ),
    };
    final w = 2 * pi * at / rate;
    double power(double c0, double c1, double c2) {
      final real = c0 + c1 * cos(w) + c2 * cos(2 * w);
      final imaginary = c1 * sin(w) + c2 * sin(2 * w);
      return real * real + imaginary * imaginary;
    }

    return 10 * log(power(b0, b1, b2) / power(a0, a1, a2)) / ln10;
  }
}

/// An equalizer setting as Equalizer APO and AutoEq write it in a text file.
class EqualizerFile {
  const EqualizerFile(this.preamp, this.bands, this.skipped);

  final double preamp;
  final List<EqualizerBand> bands;

  /// Filters in the file that are of a kind there is no band for.
  final int skipped;

  static final _preamp = RegExp(r"^\s*Preamp:\s*([-+]?[\d.,]+)\s*dB", caseSensitive: false);
  static final _filter = RegExp(r"^\s*Filter\s*\d*\s*:\s*(ON|OFF)\s+(\w+)(.*)$", caseSensitive: false);
  static final _hz = RegExp(r"Fc\s+([\d.,]+)\s*(k?)Hz", caseSensitive: false);
  static final _gain = RegExp(r"Gain\s+([-+]?[\d.,]+)\s*dB", caseSensitive: false);
  static final _q = RegExp(r"\bQ\s+([\d.,]+)", caseSensitive: false);

  static double? _number(String? text) => text == null ? null : double.tryParse(text.replaceAll(",", "."));

  /// Reads `Preamp: -6.2 dB` and lines such as `Filter 1: ON PK Fc 105 Hz
  /// Gain 5.5 dB Q 0.70`. Null when there is no filter in [text].
  static EqualizerFile? parse(String text) {
    var preamp = 0.0;
    var skipped = 0;
    final bands = <EqualizerBand>[];
    for (final line in const LineSplitter().convert(text)) {
      final stated = _number(_preamp.firstMatch(line)?.group(1));
      if (stated != null) preamp = stated;
      final filter = _filter.firstMatch(line);
      if (filter == null || filter.group(1)!.toUpperCase() == "OFF") continue;
      final kind = switch (filter.group(2)!.toUpperCase()) {
        "PK" || "PEQ" || "MODAL" => EqualizerBandKind.peak,
        "LS" || "LSC" || "LSQ" => EqualizerBandKind.lowShelf,
        "HS" || "HSC" || "HSQ" => EqualizerBandKind.highShelf,
        _ => null,
      };
      final rest = filter.group(3)!;
      final fc = _hz.firstMatch(rest);
      final (hz, gain) = (_number(fc?.group(1)), _number(_gain.firstMatch(rest)?.group(1)));
      if (kind == null || hz == null || gain == null || bands.length == EqualizerBand.most) {
        skipped++;
        continue;
      }
      bands.add(
        EqualizerBand(
          kind: kind,
          hz: fc!.group(2)!.isEmpty ? hz : hz * 1000,
          gain: gain,
          q: _number(_q.firstMatch(rest)?.group(1)) ?? (kind == EqualizerBandKind.peak ? 1.41 : 0.71),
        ),
      );
    }
    return bands.isEmpty ? null : EqualizerFile(preamp, bands, skipped);
  }
}
