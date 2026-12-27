import 'package:background_downloader/background_downloader.dart';

import 'rustyamp_bindings.dart';
import 'rustyamp_link.dart';

/// Downloads that RustyAmp fetches, over the connection the music comes
/// over and after that. What has been streamed already is not fetched
/// again. Each ends with a [TaskStatusUpdate] as `background_downloader`
/// gives it.
///
/// They go on only while the application does: see [takeBack].
class RustyAmpDownloads {
  RustyAmpDownloads(this._onUpdate);

  final void Function(TaskStatusUpdate update) _onUpdate;
  final Map<String, DownloadTask> _going = {};

  bool has(String taskId) => _going.containsKey(taskId);

  bool get isEmpty => _going.isEmpty;

  /// Has [link] fetch [task] into the file [to]. [track] is the ID and
  /// revision of the track if it is that itself, and not made from it;
  /// [isFile] is for that as well: any part of it can be asked for. Returns
  /// false if it cannot be done this way.
  bool start(
    RustyAmpLink link,
    DownloadTask task, {
    required String to,
    bool isFile = false,
    (String id, String? revision)? track,
    int leaveFree = 0,
  }) {
    _going[task.taskId] = task;
    try {
      link.command({
        "op": "download",
        "id": task.taskId,
        "url": task.url,
        "headers": task.headers,
        "to": to,
        "ranged": isFile,
        "leave_free": leaveFree,
        if (track case (final id, final revision?)) "jellyfin": {"id": id, "revision": revision},
      });
    } on RustyAmpException {
      _going.remove(task.taskId);
      return false;
    }
    _onUpdate(TaskStatusUpdate(task, TaskStatus.running));
    return true;
  }

  /// Stops one that is not wanted any more.
  void cancel(String taskId) {
    if (_going.remove(taskId) == null) return;
    RustyAmpLink.main?.command({"op": "download_stop", "id": taskId, "forget": true});
  }

  /// Stops all of them, for someone else to fetch.
  List<DownloadTask> takeBack() {
    final tasks = _going.values.toList();
    for (final task in tasks) {
      cancel(task.taskId);
    }
    return tasks;
  }

  /// For the event "downloaded".
  void downloaded(Map<String, dynamic> event) {
    final task = _going.remove(event["id"]);
    if (task == null) return;
    _onUpdate(TaskStatusUpdate(task, TaskStatus.complete, null, null, null, null, event["mime"] as String?));
  }

  /// For the event "download_failed".
  void failed(Map<String, dynamic> event) {
    final task = _going.remove(event["id"]);
    if (task == null) return;
    final message = event["message"] as String;
    _onUpdate(switch (event["kind"]) {
      "notfound" => TaskStatusUpdate(task, TaskStatus.notFound),
      "disk" => TaskStatusUpdate(task, TaskStatus.failed, TaskFileSystemException(message)),
      "io" => TaskStatusUpdate(task, TaskStatus.failed, TaskConnectionException(message)),
      _ => TaskStatusUpdate(task, TaskStatus.failed, TaskException(message)),
    });
  }
}
