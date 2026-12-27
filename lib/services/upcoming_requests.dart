import 'package:finamp/models/finamp_models.dart';
import 'package:finamp/services/app_visibility.dart';
import 'package:finamp/services/music_player_background_task.dart';
import 'package:finamp/services/queue_service.dart';
import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:flutter/foundation.dart';
import 'package:get_it/get_it.dart';

/// By how much what belongs to a track is to be there before it starts.
const _before = Duration(minutes: 1);

const _longest = Duration(minutes: 10);

/// How long what belongs to an upcoming track can wait, if [untilItStarts] is still to be played before it. Null if it
/// is needed soon.
@visibleForTesting
Duration? patienceFor(Duration untilItStarts, {double speed = 1.0}) {
  final left = untilItStarts * (1 / speed) - _before;
  if (left < const Duration(seconds: 5)) return null;
  return left > _longest ? _longest : left;
}

bool _watching = false;

/// Has [fetch] called for the tracks around the current one. While nobody sees the app, what is for upcoming ones waits
/// to be fetched along with the music, instead of turning the radio on for itself.
void forTracksAround(void Function(FinampQueueItem track) fetch) {
  final queue = GetIt.instance<QueueService>();
  final tracks = queue.peekQueue(next: 3, previous: 1, current: true);
  final current = queue.getCurrentTrack();
  if (RustyAmpLink.main == null || AppVisibility.instance.value || current == null) {
    tracks.forEach(fetch);
    return;
  }
  if (!_watching) {
    _watching = true;
    // Whoever looks at the app wants to see what is there now.
    AppVisibility.instance.addListener(() {
      if (AppVisibility.instance.value) PatientRequests.hurry();
    });
  }
  final player = GetIt.instance<MusicPlayerBackgroundTask>();
  final speed = player.playbackState.valueOrNull?.speed ?? 1.0;
  Duration? untilItStarts;
  for (final track in tracks) {
    final patience = untilItStarts == null ? null : patienceFor(untilItStarts, speed: speed > 0 ? speed : 1.0);
    if (patience == null) {
      fetch(track);
    } else {
      PatientRequests.run(patience, () => fetch(track));
    }
    final length = track.item.duration ?? Duration.zero;
    if (untilItStarts != null) {
      untilItStarts += length;
    } else if (track.id == current.id) {
      // The player may not have got to this track yet, and tell where it was in the one before.
      final here = player.mediaItem.valueOrNull?.id == track.item.id ? player.playbackPosition : Duration.zero;
      untilItStarts = length > here ? length - here : Duration.zero;
    }
  }
}
