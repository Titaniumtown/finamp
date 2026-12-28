import 'package:audio_service/audio_service.dart';
import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/models/jellyfin_models.dart';
import 'package:finamp/services/rustyamp/rustyamp_bindings.dart';
import 'package:finamp/services/rustyamp/rustyamp_just_audio.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:just_audio_platform_interface/just_audio_platform_interface.dart';

/// An engine that plays nothing, and notes what it is told.
class SilentEngine implements RustyAmp {
  final told = <Map<String, dynamic>>[];

  @override
  void Function(Map<String, dynamic> event)? onEvent;

  @override
  void command(Map<String, dynamic> command) => told.add(command);

  @override
  dynamic noSuchMethod(Invocation invocation) => super.noSuchMethod(invocation);
}

AudioSourceMessage track(String name, {String? album, int? disc, int? number}) {
  final item = BaseItemDto(
    id: BaseItemId(name),
    name: name,
    albumId: album == null ? null : BaseItemId(album),
    parentIndexNumber: disc,
    indexNumber: number,
  );
  return ProgressiveAudioSourceMessage(
    id: name,
    uri: "file:///$name",
    tag: FinampQueueItem(
      item: MediaItem(id: name, title: name, extras: {"itemJson": item.toJson()}),
      source: QueueItemSource.fromBaseItem(item),
    ),
  );
}

void main() {
  test("the engine is told where on its album each track is, whatever else is in the queue", () async {
    final engine = SilentEngine();
    final player = RustyAmpPlayer("player", engine, () => <String, dynamic>{});
    await player.load(
      LoadRequest(
        audioSourceMessage: ConcatenatingAudioSourceMessage(
          id: "queue",
          children: [
            track("a", album: "one", disc: 2, number: 3),
            track("b", album: "one", disc: 2, number: 4),
            track("c"),
          ],
          useLazyPreparation: true,
          shuffleOrder: [0, 1, 2],
        ),
      ),
    );
    final items = engine.told.lastWhere((command) => command["op"] == "set_queue")["items"] as List;
    expect(
      [for (final item in items.cast<Map<String, dynamic>>()) (item["album"], item["disc"], item["track"])],
      [("one", 2, 3), ("one", 2, 4), (null, null, null)],
    );
  });
}
