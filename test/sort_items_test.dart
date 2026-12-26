import 'package:finamp/models/jellyfin_models.dart';
import 'package:finamp/services/music_screen_provider.dart';
import 'package:flutter_test/flutter_test.dart';

void main() {
  BaseItemDto item(String id, {String? date, int? disc, int? number, List<String>? artists}) => BaseItemDto(
    id: BaseItemId(id),
    name: id,
    sortName: id,
    premiereDate: date,
    parentIndexNumber: disc,
    indexNumber: number,
    artists: artists,
  );
  List<String> ids(List<BaseItemDto> items) => [for (final item in items) item.id.raw];

  test("items are sorted, and the list given is left as it was", () {
    final items = [item("c"), item("a"), item("b")];
    expect(ids(sortItems(items, SortBy.sortName, SortOrder.ascending)), ["a", "b", "c"]);
    expect(ids(sortItems(items, null, SortOrder.descending)), ["c", "b", "a"]);
    expect(ids(sortItems(items, SortBy.random, SortOrder.ascending)), unorderedEquals(["a", "b", "c"]));
    expect(ids(items), ["c", "a", "b"]);
  });

  test("those without a date come first", () {
    final items = [item("new", date: "2024-05-01"), item("none"), item("old", date: " 1999-01-01 ")];
    expect(ids(sortItems(items, SortBy.premiereDate, SortOrder.ascending)), ["none", "old", "new"]);
    expect(ids(sortItems(items, SortBy.premiereDate, SortOrder.descending)), ["new", "old", "none"]);
  });

  test("tracks of an album go by disc, then number, then name", () {
    final items = [
      item("d", disc: 2, number: 1),
      item("c", disc: 1, number: 2),
      item("b", disc: 1, number: 1),
      item("a", disc: 1, number: 2),
    ];
    expect(ids(sortItems(items, SortBy.inAlbumOrPlaylist, SortOrder.ascending)), ["b", "a", "c", "d"]);
  });

  test("artists are compared whatever order they are given in", () {
    final items = [
      item("1", artists: ["Z", "B"]),
      item("2", artists: ["A", "Y"]),
    ];
    expect(ids(sortItems(items, SortBy.artist, SortOrder.ascending)), ["2", "1"]);
  });
}
