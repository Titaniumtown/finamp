import 'package:finamp/services/queue_service.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  List<int> remove(List<int> from, Iterable<int> indices) {
    final left = [...from];
    for (final (start, end) in QueueService.rangesFromBack(indices)) {
      left.removeRange(start, end);
    }
    return left;
  }

  test("exactly the tracks asked for are removed, whatever their order", () {
    final queue = List.generate(10, (index) => index);
    for (final indices in [
      <int>[],
      [9],
      [0],
      [3, 4, 5],
      [1, 2, 5, 8, 9],
      [8, 1, 5, 2, 9],
      [0, 2, 4, 6, 8],
      [9, 8, 7],
    ]) {
      expect(remove(queue, indices), [...queue]..removeWhere(indices.contains), reason: "$indices");
    }
  });

  test("neighbours are removed in one step", () {
    expect(QueueService.rangesFromBack([7, 3, 4, 9, 8]), [(7, 10), (3, 5)]);
  });
}
