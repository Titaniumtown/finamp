import 'dart:async';

import 'package:audio_service/audio_service.dart';
import 'package:finamp/services/app_visibility.dart';
import 'package:finamp/services/music_player_background_task.dart';
import 'package:get_it/get_it.dart';

/// The playback position, for showing it. Takes the place of AudioService.position, which wakes the processor several
/// times a second for as long as anything listens: paused, in the background, and with the screen off.
///
/// This one is silent whenever nothing plays or nothing can be seen. It comes when the position passes whole steps of
/// [step], so a clock turns over exactly on the second however long the steps are. Without a [step] one is chosen by
/// the length of the track, so that a progress bar moves by about a pixel.
Stream<Duration> playbackPositionStream({Duration? step}) => (_positions[step] ??= _Position(step)).stream;

final Map<Duration?, _Position> _positions = {};

/// The step for a track of this length. Each divides a second evenly.
Duration positionStepFor(Duration? length) {
  final fits = (length ?? Duration.zero) ~/ 400;
  return const [1000, 500, 250, 200]
      .map((ms) => Duration(milliseconds: ms))
      .firstWhere((step) => step <= fits, orElse: () => const Duration(milliseconds: 100));
}

/// How long until the position next passes a whole [step], at [speed].
Duration untilNextStep(Duration position, Duration step, double speed) {
  final left = step.inMicroseconds - position.inMicroseconds % step.inMicroseconds;
  // A little late rather than a little early, which would show the step before and wake again at once.
  return Duration(microseconds: (left / (speed > 0 ? speed : 1.0)).ceil() + 2000);
}

class _Position {
  _Position(this._step);

  final Duration? _step;
  final _player = GetIt.instance<MusicPlayerBackgroundTask>();
  final List<StreamSubscription<void>> _subscriptions = [];
  Timer? _timer;
  Duration? _last;

  late final _controller = StreamController<Duration>.broadcast(sync: true, onListen: _start, onCancel: _stop);

  Stream<Duration> get stream => _controller.stream;

  void _start() {
    AppVisibility.instance.addListener(_update);
    _subscriptions.add(_player.playbackState.listen((_) => _update()));
    // The step follows the track's length.
    _subscriptions.add(_player.mediaItem.listen((_) => _update()));
  }

  void _stop() {
    AppVisibility.instance.removeListener(_update);
    for (final subscription in _subscriptions) {
      unawaited(subscription.cancel());
    }
    _subscriptions.clear();
    _timer?.cancel();
    _last = null;
  }

  void _update() {
    _timer?.cancel();
    if (!AppVisibility.instance.value) return;
    final state = _player.playbackState.value;
    final position = state.position;
    if (position != _last) _controller.add(_last = position);
    if (state.playing && state.processingState == AudioProcessingState.ready) {
      final step = _step ?? positionStepFor(_player.mediaItem.value?.duration);
      _timer = Timer(untilNextStep(position, step, state.speed), _update);
    }
  }
}
