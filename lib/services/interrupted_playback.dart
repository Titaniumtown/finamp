import 'package:audio_session/audio_session.dart';
import 'package:flutter/services.dart';

/// Pauses the music for a call or a voice message, and goes on with it afterwards, unless it was paused or stopped in the
/// meantime.
///
/// Android's playback service is told of such a pause. With "Enter Low-Priority State on Pause" it leaves the foreground
/// when playback pauses, and cannot come back there from the background; since Android 17 an app without it plays, but is
/// not heard. Other pauses end with a tap, which lets it back.
class InterruptedPlayback {
  InterruptedPlayback({required this.isPlaying, required this.pause, required this.play, required this.onAndroid});

  static const _service = MethodChannel("com.unicornsonlsd.finamp/interrupted_playback");

  final bool Function() isPlaying;
  final void Function() pause;
  final void Function() play;
  final bool onAndroid;

  /// Whether the music goes on by itself when the interruption is over.
  bool _goesOn = false;

  /// [goesOn]: whether what is playing would have gone on without the interruption.
  void onInterruption(AudioInterruptionEvent event, {bool goesOn = true}) {
    switch ((event.type, event.begin)) {
      case (AudioInterruptionType.unknown, true) when onAndroid:
        // Another player took over, for good. On iOS, every interruption begins like this.
        if (isPlaying()) pause();
        pausedByRequest();
      case (AudioInterruptionType.pause || AudioInterruptionType.unknown, true):
        if (_goesOn || !isPlaying()) return;
        // Before the pause itself, or the service has left the foreground by then.
        if (goesOn) _tell(true);
        pause();
        _goesOn = goesOn;
      case (AudioInterruptionType.pause, false):
        if (_goesOn) play();
      case (AudioInterruptionType.unknown, false):
        pausedByRequest();
      case (AudioInterruptionType.duck, _):
        break;
    }
  }

  /// To be called when playback is paused or stopped, whoever asked for it.
  void pausedByRequest() {
    if (!_goesOn) return;
    _goesOn = false;
    _tell(false);
  }

  /// To be called when playback is asked for. The service forgets the pause by itself when playback begins: told before,
  /// it would leave the foreground. If the music never got to pause, nothing begins, and it is told.
  void playedByRequest() {
    if (!_goesOn) return;
    _goesOn = false;
    if (isPlaying()) _tell(false);
  }

  void _tell(bool resumes) {
    if (onAndroid) _service.invokeMethod<void>("setResumesByItself", resumes);
  }
}
