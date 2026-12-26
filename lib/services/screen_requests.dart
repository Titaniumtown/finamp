import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';

extension ScreenRequestsRef on Ref {
  /// Runs [fetch], whose requests are for what this provider's watchers show. With RustyAmp in use, the last answer is
  /// there at once while the server is asked again, and if that says something else the provider is built anew
  /// ([onChanged] says how, where that is not simply done). What is still being asked when nobody watches any more is
  /// broken off. Without [remember] that is all it does: for searches, and whatever is different every time.
  Future<T> forScreen<T>(Future<T> Function() fetch, {bool remember = true, void Function()? onChanged}) {
    if (RustyAmpLink.main == null) return fetch();
    final (answer, stop) = ScreenRequests.run(
      fetch,
      remember: remember,
      onChanged: remember ? (onChanged ?? invalidateSelf) : null,
    );
    onDispose(stop);
    return answer;
  }
}

/// Has the server asked for everything again, instead of showing what is remembered: for when the listener wants to see
/// what is new.
void forgetAnswers() => RustyAmpLink.main?.command({"op": "forget"});
