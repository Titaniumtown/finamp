import 'dart:convert';
import 'dart:math';

import 'package:file_picker/file_picker.dart';
import 'package:finamp/components/global_snackbar.dart';
import 'package:finamp/l10n/app_localizations.dart';
import 'package:finamp/services/finamp_settings_helper.dart';
import 'package:finamp/services/rustyamp/equalizer_band.dart';
import 'package:flutter/material.dart';
import 'package:flutter/services.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

/// The parametric equalizer: as many bands as wanted, each with its own kind, frequency, gain and width.
class ParametricEqualizer extends ConsumerWidget {
  const ParametricEqualizer({super.key, required this.enabled});

  final bool enabled;

  @override
  Widget build(BuildContext context, WidgetRef ref) {
    final l10n = AppLocalizations.of(context)!;
    final bands = EqualizerBand.decode(ref.watch(finampSettingsProvider.rustyAmpEqualizerBands));
    void save(List<EqualizerBand> changed) =>
        FinampSetters.setRustyAmpEqualizerBands(EqualizerBand.encode(changed));

    Future<void> edit(int index) async {
      final changed = await showDialog<EqualizerBand>(
        context: context,
        builder: (context) => _BandDialog(band: index < bands.length ? bands[index] : EqualizerBand()),
      );
      if (changed == null) return;
      save([...bands.take(index), changed, ...bands.skip(index + 1)]);
    }

    return Column(
      children: [
        Padding(
          padding: const EdgeInsets.symmetric(horizontal: 16.0, vertical: 8.0),
          child: SizedBox(
            height: 160,
            width: double.infinity,
            child: CustomPaint(
              painter: _CurvePainter(
                bands,
                line: ColorScheme.of(context).primary.withValues(alpha: enabled ? 1.0 : 0.4),
                grid: ColorScheme.of(context).onSurface.withValues(alpha: 0.15),
                label: Theme.of(context).textTheme.labelSmall!,
              ),
            ),
          ),
        ),
        for (final (index, band) in bands.indexed)
          ListTile(
            enabled: enabled,
            title: Text(l10n.equalizerBandKind(band.kind.name)),
            subtitle: Text(
              l10n.equalizerBandSummary(_hertz(band.hz), band.gain.toStringAsFixed(1), band.q.toStringAsFixed(2)),
            ),
            onTap: () => edit(index),
            trailing: IconButton(
              icon: const Icon(Icons.delete_outline),
              tooltip: l10n.equalizerBandRemove,
              onPressed: () => save([...bands.take(index), ...bands.skip(index + 1)]),
            ),
          ),
        if (bands.isEmpty) ListTile(title: Text(l10n.equalizerBandsNone)),
        ListTile(
          leading: const Icon(Icons.add),
          title: Text(l10n.equalizerBandAdd),
          enabled: enabled && bands.length < EqualizerBand.most,
          onTap: () => edit(bands.length),
        ),
        ListTile(
          leading: const Icon(Icons.file_open_outlined),
          title: Text(l10n.equalizerImportTitle),
          subtitle: Text(l10n.equalizerImportSubtitle),
          onTap: () async {
            final text = await showDialog<String>(context: context, builder: (context) => const _ImportDialog());
            if (text == null) return;
            final file = EqualizerFile.parse(text);
            if (file == null) {
              GlobalSnackbar.message((context) => AppLocalizations.of(context)!.equalizerImportNothing);
              return;
            }
            save(file.bands);
            FinampSetters.setRustyAmpEqualizerPreamp(file.preamp.clamp(-15.0, 10.0));
            FinampSetters.setRustyAmpEqualizerEnabled(true);
            GlobalSnackbar.message(
              (context) => AppLocalizations.of(context)!.equalizerImported(file.bands.length, file.skipped),
            );
          },
        ),
      ],
    );
  }
}

String _hertz(double hz) => hz >= 1000 ? "${(hz / 1000).toStringAsFixed(hz % 1000 == 0 ? 0 : 2)} kHz" : "${hz.round()} Hz";

/// Draws what the bands come to, from 20 Hz to 20 kHz.
class _CurvePainter extends CustomPainter {
  _CurvePainter(this.bands, {required this.line, required this.grid, required this.label});

  final List<EqualizerBand> bands;
  final Color line;
  final Color grid;
  final TextStyle label;

  @override
  void paint(Canvas canvas, Size size) {
    double hzAt(double x) => 20.0 * pow(1000, x / size.width);
    double xAt(double hz) => log(hz / 20.0) / log(1000) * size.width;
    final points = [
      for (var x = 0.0; x <= size.width; x += 2)
        (x, bands.fold(0.0, (sum, band) => sum + band.gainAt(hzAt(x)))),
    ];
    // At least 12 dB either way, and more when the curve goes further.
    final most = points.fold(12.0, (most, point) => max(most, point.$2.abs() * 1.05));
    double yAt(double gain) => size.height / 2 * (1 - gain / most);

    final thin = Paint()..color = grid;
    void write(String text, Offset at) =>
        (TextPainter(text: TextSpan(text: text, style: label.copyWith(color: grid.withValues(alpha: 0.6))), textDirection: TextDirection.ltr)
              ..layout())
            .paint(canvas, at);
    for (final gain in const [-12.0, -6.0, 0.0, 6.0, 12.0]) {
      canvas.drawLine(Offset(0, yAt(gain)), Offset(size.width, yAt(gain)), thin);
      if (gain.abs() == 6) write(gain > 0 ? "+6" : "-6", Offset(2, yAt(gain)));
    }
    for (final (hz, name) in const [(100.0, "100"), (1000.0, "1k"), (10000.0, "10k")]) {
      canvas.drawLine(Offset(xAt(hz), 0), Offset(xAt(hz), size.height), thin);
      write(name, Offset(xAt(hz) + 2, size.height - 14));
    }
    final path = Path()..moveTo(0, yAt(points.first.$2));
    for (final (x, gain) in points.skip(1)) {
      path.lineTo(x, yAt(gain));
    }
    canvas.drawPath(
      path,
      Paint()
        ..color = line
        ..style = PaintingStyle.stroke
        ..strokeWidth = 2.5,
    );
  }

  @override
  bool shouldRepaint(_CurvePainter old) => old.line != line || EqualizerBand.encode(old.bands) != EqualizerBand.encode(bands);
}

class _BandDialog extends StatefulWidget {
  const _BandDialog({required this.band});

  final EqualizerBand band;

  @override
  State<_BandDialog> createState() => _BandDialogState();
}

class _BandDialogState extends State<_BandDialog> {
  late EqualizerBandKind _kind = widget.band.kind;
  late final _hz = TextEditingController(text: _plain(widget.band.hz));
  late final _gain = TextEditingController(text: _plain(widget.band.gain));
  late final _q = TextEditingController(text: _plain(widget.band.q));

  static String _plain(double value) => value == value.roundToDouble() ? value.round().toString() : value.toString();

  static double? _read(TextEditingController field) => double.tryParse(field.text.trim().replaceAll(",", "."));

  @override
  void dispose() {
    _hz.dispose();
    _gain.dispose();
    _q.dispose();
    super.dispose();
  }

  Widget _field(TextEditingController controller, String name, double lowest, double highest) {
    final value = _read(controller);
    return TextField(
      controller: controller,
      keyboardType: const TextInputType.numberWithOptions(decimal: true, signed: true),
      onChanged: (_) => setState(() {}),
      decoration: InputDecoration(
        labelText: name,
        errorText: value == null || value < lowest || value > highest
            ? AppLocalizations.of(context)!.equalizerBandRange(_plain(lowest), _plain(highest))
            : null,
      ),
    );
  }

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context)!;
    final (hz, gain, q) = (_read(_hz), _read(_gain), _read(_q));
    final fine =
        hz != null &&
        hz >= EqualizerBand.lowestHz &&
        hz <= EqualizerBand.highestHz &&
        gain != null &&
        gain.abs() <= EqualizerBand.mostGain &&
        q != null &&
        q >= EqualizerBand.lowestQ &&
        q <= EqualizerBand.highestQ;
    return AlertDialog(
      title: Text(l10n.equalizerBandTitle),
      content: SingleChildScrollView(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            DropdownButtonFormField<EqualizerBandKind>(
              initialValue: _kind,
              items: [
                for (final kind in EqualizerBandKind.values)
                  DropdownMenuItem(value: kind, child: Text(l10n.equalizerBandKind(kind.name))),
              ],
              onChanged: (kind) => setState(() => _kind = kind ?? _kind),
            ),
            _field(_hz, l10n.equalizerBandFrequency, EqualizerBand.lowestHz, EqualizerBand.highestHz),
            _field(_gain, l10n.equalizerBandGain, -EqualizerBand.mostGain, EqualizerBand.mostGain),
            _field(_q, l10n.equalizerBandWidth, EqualizerBand.lowestQ, EqualizerBand.highestQ),
          ],
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: Text(MaterialLocalizations.of(context).cancelButtonLabel),
        ),
        TextButton(
          onPressed: fine
              ? () => Navigator.of(context).pop(EqualizerBand(kind: _kind, hz: hz, gain: gain, q: q))
              : null,
          child: Text(MaterialLocalizations.of(context).okButtonLabel),
        ),
      ],
    );
  }
}

/// Takes an equalizer file's text, pasted or read from the file.
class _ImportDialog extends StatefulWidget {
  const _ImportDialog();

  @override
  State<_ImportDialog> createState() => _ImportDialogState();
}

class _ImportDialogState extends State<_ImportDialog> {
  final _text = TextEditingController();

  @override
  void dispose() {
    _text.dispose();
    super.dispose();
  }

  Future<void> _pick() async {
    final result = await FilePicker.pickFiles(type: FileType.any, withData: true);
    final bytes = result?.files.firstOrNull?.bytes;
    // Such a file is a few lines long.
    if (bytes == null || bytes.length > 100000 || !mounted) return;
    setState(() => _text.text = utf8.decode(bytes, allowMalformed: true));
  }

  @override
  Widget build(BuildContext context) {
    final l10n = AppLocalizations.of(context)!;
    return AlertDialog(
      title: Text(l10n.equalizerImportTitle),
      content: SingleChildScrollView(
        child: Column(
          mainAxisSize: MainAxisSize.min,
          children: [
            TextField(
              controller: _text,
              minLines: 5,
              maxLines: 10,
              autocorrect: false,
              onChanged: (_) => setState(() {}),
              decoration: const InputDecoration(
                hintText: "Preamp: -6.2 dB\nFilter 1: ON PK Fc 105 Hz Gain 5.5 dB Q 0.70",
                hintMaxLines: 5,
              ),
            ),
            Row(
              children: [
                TextButton(onPressed: _pick, child: Text(l10n.equalizerImportFile)),
                TextButton(
                  onPressed: () async {
                    final pasted = await Clipboard.getData(Clipboard.kTextPlain);
                    if (mounted) setState(() => _text.text = pasted?.text ?? _text.text);
                  },
                  child: Text(MaterialLocalizations.of(context).pasteButtonLabel),
                ),
              ],
            ),
          ],
        ),
      ),
      actions: [
        TextButton(
          onPressed: () => Navigator.of(context).pop(),
          child: Text(MaterialLocalizations.of(context).cancelButtonLabel),
        ),
        TextButton(
          onPressed: _text.text.trim().isEmpty ? null : () => Navigator.of(context).pop(_text.text),
          child: Text(l10n.equalizerImportUse),
        ),
      ],
    );
  }
}
