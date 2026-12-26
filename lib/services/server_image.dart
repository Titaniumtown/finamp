import 'dart:ui' as ui;

import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:flutter/foundation.dart';
import 'package:flutter/painting.dart';
import 'package:http/http.dart' as http;

/// An image from the server, fetched over RustyAmp's line. With [keep] it is kept on the device under that name: the next
/// time, also after a restart, nothing is fetched. For images that do not change under their name.
@immutable
class ServerImage extends ImageProvider<ServerImage> {
  const ServerImage(this.url, {this.keep, this.headers = const {}, this.scale = 1.0, this.onFetched});

  final Uri url;
  final String? keep;
  final Map<String, String> headers;
  final double scale;

  /// Called when it is there.
  final void Function()? onFetched;

  @override
  Future<ServerImage> obtainKey(ImageConfiguration configuration) => SynchronousFuture(this);

  @override
  ImageStreamCompleter loadImage(ServerImage key, ImageDecoderCallback decode) => MultiFrameImageStreamCompleter(
    codec: key._load(decode),
    scale: key.scale,
    debugLabel: key.url.toString(),
    informationCollector: () => [DiagnosticsProperty<ImageProvider>("Image provider", this)],
  );

  Future<ui.Codec> _load(ImageDecoderCallback decode) async {
    try {
      final link = RustyAmpLink.main;
      if (link == null) throw http.ClientException("RustyAmp's line is closed", url);
      final answer = await link.send("GET", url, headers: headers, follow: true, keep: keep);
      if (answer.status != 200 || answer.body.isEmpty) {
        throw NetworkImageLoadException(statusCode: answer.status, uri: url);
      }
      onFetched?.call();
      return await decode(await ui.ImmutableBuffer.fromUint8List(answer.body));
    } catch (_) {
      // Flutter keeps what failed as well: out with it, so that it is tried again the next time.
      Future<void>.microtask(() => PaintingBinding.instance.imageCache.evict(this)).ignore();
      rethrow;
    }
  }

  @override
  bool operator ==(Object other) =>
      other is ServerImage && other.keep == keep && (keep != null || other.url == url) && other.scale == scale;

  @override
  int get hashCode => Object.hash(keep ?? url, scale);
}
