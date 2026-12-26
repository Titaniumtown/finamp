import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

extension ScreenRequestsRef on Ref {
  /// Runs [fetch], whose requests are for what this provider's watchers show. With RustyAmp in use, the last answer is
  /// there at once while the server is asked again, and if that says something else the provider is built anew
  /// ([onChanged] says how, where that is not simply done). Not to [remember] is for searches, and whatever is different
  /// every time.
  ///
  /// With [breakOff], what is still being asked when nobody watches any more is broken off. Only for what nobody reads
  /// just once, to play it for instance: Riverpod lets go of a provider that is read without being watched at once, and
  /// whoever read it still waits for the answer.
  Future<T> forScreen<T>(
    Future<T> Function() fetch, {
    bool remember = true,
    bool breakOff = false,
    void Function()? onChanged,
  }) {
    // There is nothing to be had from it then.
    if (!remember && !breakOff) return fetch();
    if (RustyAmpLink.main == null) return fetch();
    final (answer, stop) = ScreenRequests.run(
      fetch,
      remember: remember,
      onChanged: remember ? (onChanged ?? invalidateSelf) : null,
    );
    onDispose(() => stop(breakOff: breakOff));
    return answer;
  }
}

/// Has the server asked for everything again, instead of showing what is remembered: for when the listener wants to see
/// what is new.
void forgetAnswers() => RustyAmpLink.main?.command({"op": "forget"});
