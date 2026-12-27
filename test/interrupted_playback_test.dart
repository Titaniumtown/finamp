import 'package:audio_session/audio_session.dart';
import 'package:finamp/services/interrupted_playback.dart';
import 'package:flutter/services.dart';
import 'package:flutter_test/flutter_test.dart';

/// What becomes of the music when a call or another app interrupts it, and which pauses Android's playback service is
/// told to stay in the foreground for: from the background it could not come back there, and Android 17 plays nothing of
/// an app that is not.
void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  const service = MethodChannel("com.unicornsonlsd.finamp/interrupted_playback");
  final told = <Object?>[];
  late InterruptedPlayback interrupted;
  late bool playing;
  late bool fadesOut;

  // As the player does it: whoever pauses or plays says so first, and a pause takes a while when it fades.
  void pause() {
    interrupted.pausedByRequest();
    if (!fadesOut) playing = false;
  }

  void play() {
    interrupted.playedByRequest();
    playing = true;
  }

  setUp(() {
    told.clear();
    playing = true;
    fadesOut = false;
    interrupted = InterruptedPlayback(isPlaying: () => playing, pause: pause, play: play, onAndroid: true);
    TestDefaultBinaryMessengerBinding.instance.defaultBinaryMessenger.setMockMethodCallHandler(service, (call) async {
      expect(call.method, "setResumesByItself");
      told.add(call.arguments);
      return null;
    });
  });

  void begins(AudioInterruptionType type) => interrupted.onInterruption(AudioInterruptionEvent(true, type));
  void ends(AudioInterruptionType type) => interrupted.onInterruption(AudioInterruptionEvent(false, type));

  test("music paused for a call goes on after it", () {
    begins(AudioInterruptionType.pause);
    expect(playing, isFalse);
    expect(told, [true]);
    ends(AudioInterruptionType.pause);
    expect(playing, isTrue);
    // The service forgets it when playback begins. Told now, it would leave the foreground just before that.
    expect(told, [true]);
  });

  test("a second call during the first changes nothing", () {
    begins(AudioInterruptionType.pause);
    begins(AudioInterruptionType.pause);
    expect(told, [true]);
    ends(AudioInterruptionType.pause);
    expect(playing, isTrue);
  });

  test("nor does one while the music fades out for the first", () {
    fadesOut = true;
    begins(AudioInterruptionType.pause);
    interrupted.onInterruption(AudioInterruptionEvent(true, AudioInterruptionType.pause), goesOn: false);
    playing = false;
    ends(AudioInterruptionType.pause);
    expect(playing, isTrue);
  });

  test("a pause asked for during the call, by the sleep timer say, outlasts it", () {
    begins(AudioInterruptionType.pause);
    pause();
    expect(told, [true, false]);
    ends(AudioInterruptionType.pause);
    expect(playing, isFalse);
  });

  test("a call while the music fades out already is the end of it", () {
    interrupted.onInterruption(AudioInterruptionEvent(true, AudioInterruptionType.pause), goesOn: false);
    expect(playing, isFalse);
    ends(AudioInterruptionType.pause);
    expect(playing, isFalse);
    expect(told, isEmpty);
  });

  test("music that is played during the call is left alone after it", () {
    begins(AudioInterruptionType.pause);
    play();
    pause();
    ends(AudioInterruptionType.pause);
    expect(playing, isFalse);
  });

  test("an interruption shorter than the fade before the pause leaves nothing behind", () {
    fadesOut = true;
    begins(AudioInterruptionType.pause);
    expect(playing, isTrue);
    ends(AudioInterruptionType.pause);
    expect(playing, isTrue);
    // It never paused, so the service has nothing to forget it by.
    expect(told, [true, false]);
  });

  test("another player taking over is not waited for, also during a call", () {
    begins(AudioInterruptionType.unknown);
    expect(playing, isFalse);
    expect(told, isEmpty);
    play();
    begins(AudioInterruptionType.pause);
    begins(AudioInterruptionType.unknown);
    expect(told, [true, false]);
    ends(AudioInterruptionType.pause);
    expect(playing, isFalse);
  });

  test("on an iPhone, only the end of an interruption says whether the music goes on", () {
    interrupted = InterruptedPlayback(isPlaying: () => playing, pause: pause, play: play, onAndroid: false);
    begins(AudioInterruptionType.unknown);
    expect(playing, isFalse);
    ends(AudioInterruptionType.pause);
    expect(playing, isTrue);
    begins(AudioInterruptionType.unknown);
    ends(AudioInterruptionType.unknown);
    expect(playing, isFalse);
    // That was the end of it.
    ends(AudioInterruptionType.pause);
    expect(playing, isFalse);
    expect(told, isEmpty);
  });

  test("music that was paused before the call stays paused", () {
    playing = false;
    begins(AudioInterruptionType.pause);
    ends(AudioInterruptionType.pause);
    expect(playing, isFalse);
    expect(told, isEmpty);
  });

  test("music that only gets quieter plays on", () {
    begins(AudioInterruptionType.duck);
    ends(AudioInterruptionType.duck);
    expect(playing, isTrue);
    expect(told, isEmpty);
  });
}
