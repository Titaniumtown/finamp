import 'package:flutter/widgets.dart';

/// Whether any of the app can be seen. False while it is in the background or the screen is off, when keeping anything
/// on screen up to date only wakes the processor.
class AppVisibility extends ValueNotifier<bool> with WidgetsBindingObserver {
  AppVisibility._() : super(_isVisible(WidgetsBinding.instance.lifecycleState)) {
    WidgetsBinding.instance.addObserver(this);
  }

  static final instance = AppVisibility._();

  static bool _isVisible(AppLifecycleState? state) => switch (state) {
    null || AppLifecycleState.resumed || AppLifecycleState.inactive => true,
    AppLifecycleState.hidden || AppLifecycleState.paused || AppLifecycleState.detached => false,
  };

  @override
  void didChangeAppLifecycleState(AppLifecycleState state) => value = _isVisible(state);
}
