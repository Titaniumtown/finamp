import 'dart:async';

import 'package:finamp/services/screen_requests.dart';
import 'package:collection/collection.dart';
import 'package:finamp/extensions/list.dart';
import 'package:finamp/models/music_models.dart';
import 'package:finamp/services/artist_content_provider.dart';
import 'package:finamp/services/finamp_user_helper.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:get_it/get_it.dart';
import 'package:infinite_scroll_pagination/infinite_scroll_pagination.dart';
import 'package:riverpod_annotation/riverpod_annotation.dart';

import '../models/finamp_models.dart';
import '../models/jellyfin_models.dart';
import 'downloads_service.dart';
import 'finamp_settings_helper.dart';
import 'item_by_id_provider.dart';
import 'jellyfin_api_helper.dart';
import 'music_providers.dart';

part 'music_screen_provider.g.dart';

const musicScreenPageSize = 100;
const homeScreenSectionItemLimit = 25;

@riverpod
class PagedContent extends _$PagedContent {
  List<int> _pageSizes = [];
  List<ProviderBase<AsyncValue<Object?>>> _dependencies = [];

  @override
  PagingState<int, FinampDisplayableOrPlayable> build(FinampDisplayable<FinampDisplayableOrPlayable> request) {
    switch (request) {
      case FinampUnpagedDisplayable():
        return _buildUnpaged(request);
      case FinampPagedPlayable<FinampPlayableDto>():
        return _buildPaged(request);
      case UnavailableHomeSectionPlayable():
        return PagingState(pages: [], keys: [], isLoading: false, hasNextPage: false, error: null);
    }
  }

  PagingState<int, FinampDisplayableOrPlayable> _buildUnpaged(FinampUnpagedDisplayable request) {
    if (_pageSizes.isEmpty) {
      return PagingState(pages: null, keys: null, isLoading: false, hasNextPage: true, error: null);
    }
    final provider = getChildrenProvider(item: request);
    final page = ref.watch(provider).unwrapPrevious();

    List<FinampDisplayableOrPlayable>? output;
    bool isLoading = false;
    bool hasNextPage = true;
    Object? error;

    if (page is AsyncData) {
      if (page.value != null) {
        output = page.value!;
        hasNextPage = false;
      }
    } else if (page is AsyncLoading) {
      /*if (page.value != null) {
          pages.add(page.value!);
          keys.add(offset);
          if (page.value!.length < pageSize) {
            hasNextPage = false;
          }
        }*/
      isLoading = true;
    } else if (page is AsyncError) {
      error = page.error;
    }

    _dependencies = [provider];

    return PagingState<int, FinampDisplayableOrPlayable>(
      pages: output == null ? null : [output],
      keys: output == null ? null : [0],
      isLoading: isLoading,
      hasNextPage: hasNextPage,
      error: error,
    );
  }

  PagingState<int, FinampDisplayableOrPlayable> _buildPaged(FinampPagedPlayable<FinampPlayableDto> request) {
    final List<List<FinampDisplayableOrPlayable>> pages = [];
    final List<int> keys = [];
    final List<LoadHomeSectionItemsProvider> providers = [];
    bool isLoading = false;
    bool hasNextPage = true;
    Object? error;

    final MusicScreenPlayable musicRequest;
    switch (request) {
      case Genre<FinampPlayableDto>():
        musicRequest = request.getMusicScreenRequest();
      case MusicScreenPlayable<FinampPlayableDto>():
        musicRequest = request;
    }

    int offset = 0;
    for (int i = 0; i < _pageSizes.length; i++) {
      final provider = loadHomeSectionItemsProvider(request: musicRequest, startIndex: offset, limit: _pageSizes[i]);
      providers.add(provider);

      final watched = ref.watch(provider);
      final page = watched.hasValue && _pagesPutRight.contains((musicRequest, offset, _pageSizes[i]))
          ? AsyncData(watched.requireValue)
          : watched.unwrapPrevious();

      if (page is AsyncData) {
        if (page.value != null) {
          pages.add(page.value!.map((x) => FinampPlayableDto.fromItem(x)).toList());
          keys.add(offset);
          if (page.value!.length < _pageSizes[i]) {
            hasNextPage = false;
          }
        }
      } else if (page is AsyncLoading) {
        /*if (page.value != null) {
          pages.add(page.value!);
          keys.add(offset);
          if (page.value!.length < pageSize) {
            hasNextPage = false;
          }
        }*/
        isLoading = true;
      } else if (page is AsyncError) {
        error = page.error;
      }
      offset += _pageSizes[i];
    }

    _dependencies = providers;

    return PagingState<int, FinampDisplayableOrPlayable>(
      pages: pages.isEmpty ? null : pages,
      keys: keys.isEmpty ? null : keys,
      isLoading: isLoading,
      hasNextPage: hasNextPage,
      error: error,
    );
  }

  void newPage({int pageSize = musicScreenPageSize}) {
    if (!state.isLoading) {
      _pageSizes.add(pageSize);
      ref.invalidateSelf();
    }
  }

  void fetchHomeScreenItems() {
    // The pagination tends to generate multiple requests at once, so block all but the initial one.  The exception is
    // while loading the first, undersized page, we allow a second request through immediately to potentially finish
    // loading a proper page's worth faster.
    Future<void>.microtask(() {
      if (_pageSizes.isEmpty) {
        _pageSizes.add(homeScreenSectionItemLimit);
        ref.invalidateSelf();
      }
    });
  }

  /// Refetches the loaded pages without changing how many are loaded.
  void reload() {
    _forgetOffline();
    for (final provider in _dependencies) {
      ref.invalidate(provider);
    }
  }

  void refresh() {
    _pageSizes = [];
    ref.invalidateSelf();
    // Delay invalidation of page providers until after we stop depending on them
    // to avoid immediate rebuild of all.
    final oldProviders = _dependencies;
    _dependencies = [];
    listenSelf((_, _) {
      _forgetOffline();
      for (var provider in oldProviders) {
        ref.invalidate(provider);
      }
      switch (request) {
        case FinampPlayableDto item:
          ref.invalidate(itemByIdProvider(item.item.id));
        case MusicScreenPlayable<FinampPlayableDto> library:
          final libraryId = library.library.resolve(ref);
          if (libraryId != null && ref.exists(itemByIdProvider(libraryId))) {
            try {
              ref.read(itemByIdProvider(libraryId));
            } catch (_) {
              ref.invalidate(itemByIdProvider(libraryId));
            }
          }
        case LatestQueues():
        case PrecalculatedPlayable():
        case UnavailableHomeSectionPlayable():
          break;
      }
    });
  }

  /// The offline list the pages are cut from, which is not one of [_dependencies].
  void _forgetOffline() {
    final musicRequest = switch (request) {
      Genre<FinampPlayableDto> genre => genre.getMusicScreenRequest(),
      MusicScreenPlayable<FinampPlayableDto> library => library,
      _ => null,
    };
    if (musicRequest != null) ref.invalidate(offlineSectionItemsProvider(musicRequest));
  }

  void retry() {
    if (state.error != null) _forgetOffline();
    for (var provider in _dependencies) {
      if (ref.read(provider).hasError) {
        ref.invalidate(provider);
      }
    }
    switch (request) {
      case FinampPlayableDto item:
        ref.invalidate(itemByIdProvider(item.item.id));
      case MusicScreenPlayable<FinampPlayableDto> library:
        final libraryId = library.library.resolve(ref);
        if (libraryId != null && ref.exists(itemByIdProvider(libraryId))) {
          try {
            ref.read(itemByIdProvider(libraryId));
          } catch (_) {
            ref.invalidate(itemByIdProvider(libraryId));
          }
        }
      case LatestQueues():
      case PrecalculatedPlayable():
      case UnavailableHomeSectionPlayable():
        break;
    }
  }

  (List<FinampDisplayableOrPlayable>, Future<List<FinampDisplayableOrPlayable>>?) loadSlice(
    int startingIndex,
    int limit,
  ) {
    // capture local request for type casting
    final request = this.request;
    // TODO wait for current active loads to complete.  Do error response?
    final preCached = state.items ?? [];
    // hasNextPage should always be false if we have any items from a non-pagable, but lets make extra sure.
    final doLoads = state.hasNextPage && (request is! FinampUnpagedDisplayable || preCached.isEmpty);

    final queueEndTarget = startingIndex + limit;
    if (preCached.length >= queueEndTarget) {
      return (preCached.slice(startingIndex, queueEndTarget), null);
    }
    List<FinampDisplayableOrPlayable> items = [];
    if (startingIndex < preCached.length) {
      items = preCached.slice(startingIndex);
    }

    if (!doLoads) {
      return (items, null);
    }

    final loadStartOffset = startingIndex + items.length;
    final loadSize = queueEndTarget - loadStartOffset;

    // TODO break request up into pages?
    newPage(pageSize: loadSize);

    ProviderSubscription? sub;
    Completer<List<FinampDisplayableOrPlayable>?> waitForPage = Completer();
    sub = GetIt.instance<ProviderContainer>().listen<PagingState<int, FinampDisplayableOrPlayable>>(
      pagedContentProvider(request),
      (_, value) {
        if (!value.isLoading) {
          waitForPage.complete(value.items);
          sub?.close();
        }
      },
    );
    return (
      items,
      Future.sync(() async {
        final fullPage = await waitForPage.future ?? [];
        return fullPage.safeSliceByLength(startingIndex + items.length, limit);
      }),
    );
  }
}

/// Pages whose remembered answer turned out not to hold: until the new one is there, which is at once, the old one stays
/// on the screen.
final Set<(MusicScreenPlayable, int, int)> _pagesPutRight = {};

@riverpod
Future<List<BaseItemDto>?> loadHomeSectionItems(
  Ref ref, {
  required MusicScreenPlayable request,
  required int startIndex,
  required int limit,
}) async {
  // If the fully downloaded filter is active, just use the offline items.
  if (ref.watch(finampSettingsProvider.isOffline) ||
      request.sortConfig.filters.where((x) => x.type == ItemFilterType.isFullyDownloaded).isNotEmpty) {
    final items = await ref.watch(offlineSectionItemsProvider(request).future);
    return items.skip(startIndex).take(limit).toList();
  }

  final page = (request, startIndex, limit);
  try {
    final result = await _fetchMusicScreenPageOnline(
      ref,
      request: request,
      startIndex: startIndex,
      limit: limit,
      onChanged: () {
        _pagesPutRight.add(page);
        ref.invalidateSelf();
      },
    );
    return result.items;
  } finally {
    _pagesPutRight.remove(page);
  }
}

/// Total item count for [request], ignoring pagination. CarPlay uses this to
/// decide whether a view needs the letter picker.
@riverpod
Future<int> musicScreenItemCount(Ref ref, MusicScreenPlayable request) async {
  // Fully-downloaded-filtered requests serve offline items, so count those
  if (ref.watch(finampSettingsProvider.isOffline) ||
      request.sortConfig.filters.where((x) => x.type == ItemFilterType.isFullyDownloaded).isNotEmpty) {
    return (await ref.watch(offlineSectionItemsProvider(request).future)).length;
  }

  final result = await _fetchMusicScreenPageOnline(ref, request: request, startIndex: 0, limit: 1);
  return result.totalRecordCount;
}

/// Shared online fetch backing both [loadHomeSectionItems] and
/// [musicScreenItemCount] - same request, same behaviour as the main UI.
Future<QueryResult_BaseItemDto> _fetchMusicScreenPageOnline(
  Ref ref, {
  required MusicScreenPlayable request,
  required int startIndex,
  required int limit,
  void Function()? onChanged,
}) async {
  final jellyfinApiHelper = GetIt.instance<JellyfinApiHelper>();

  final BaseItemId? libraryId;
  if (request.tab == ContentType.playlists) {
    libraryId = null;
  } else if (request.library == allLibraryPlaceholder) {
    libraryId = null;
  } else if (request.library == currentLibraryPlaceholder) {
    final nullableLibraryId = ref.watch<BaseItemId?>(
      FinampUserHelper.finampCurrentUserProvider.select((value) => value?.currentView?.id),
    );
    if (nullableLibraryId == null) {
      return QueryResult_BaseItemDto(totalRecordCount: 0, startIndex: 0, items: []);
    } else {
      libraryId = nullableLibraryId;
    }
  } else {
    libraryId = request.library as BaseItemId;
  }

  // TODO refactor so we only need to provide the id?
  BaseItemDto? library;
  if (libraryId != null) {
    library = await ref.watch(itemByIdProvider(libraryId).future);
    if (library == null) {
      return QueryResult_BaseItemDto(totalRecordCount: 0, startIndex: 0, items: []);
    }
  }

  final genreFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.genreFilter);
  final artistFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.artistFilter);
  final searchFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.searchTerm);

  final tabArtistType = switch (request.tab) {
    ContentType.albumArtists => ArtistType.albumArtist,
    ContentType.performingArtists => ArtistType.artist,
    _ => null,
  };

  final artistType = artistFilter != null ? ref.watch(finampSettingsProvider.defaultArtistType) : tabArtistType;

  final letterFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.startsWithCharacter);
  final letter = letterFilter?.extraString;
  return ref.forScreen(
    // A search is made anew with every letter, and a random order is another each time.
    remember: searchFilter == null && request.sortConfig.sortBy != SortBy.random,
    // Pages of a list are watched by it for as long as anybody waits for them; a count is read just once.
    breakOff: onChanged != null,
    onChanged: onChanged,
    () => jellyfinApiHelper.getItemsWithTotalRecordCount(
      libraryFilter: library?.id,
      parentItem: request.tab == ContentType.playlists ? null : (artistFilter?.extraBaseItem ?? library),
      includeItemTypes: [request.tab.itemType?.jellyfinName].join(","),
      sortBy: request.sortConfig.sortBy.jellyfinName(request.tab),
      sortOrder: request.sortConfig.sortOrder.toString(),
      searchTerm: searchFilter?.extraString.trim(),
      filters: request.sortConfig.filters
          .map(
            (filter) => switch (filter.type) {
              ItemFilterType.isFavorite => "IsFavorite",
              ItemFilterType.isFullyDownloaded => null, // only applicable for offline mode
              ItemFilterType.startsWithCharacter => null, // handled via nameStartsWith/nameLessThan below
              ItemFilterType.genreFilter => null,
              ItemFilterType.artistFilter => null,
              ItemFilterType.searchTerm => null,
              ItemFilterType.isUnplayed => "IsUnplayed",
            },
          )
          .nonNulls
          .join(","),
      startIndex: request.sortConfig.sortBy == SortBy.random ? 0 : startIndex,
      limit: limit,
      isFavorite: JellyfinApiHelper.getIsFavoriteFilter(request.tab, request.sortConfig.filters),
      //(widget.tabContentType.itemType == BaseItemDtoType.genre &&
      //    sortAndFilterConfig.filters.any((filter) => filter.type == ItemFilterType.isFavorite))
      //     ? true
      //    : null,
      artistType: artistType,
      genreFilter: genreFilter?.extraBaseItem.id,
      // "#" follows jellyfin-web and maps to NameLessThan=A, so names sorting after "z" are missed.
      nameStartsWith: letter == null || letter == "#" ? null : letter,
      nameLessThan: letter == "#" ? "A" : null,
    ),
  );
}

/// The full (unpaginated) offline item list for [request], including in-memory letter filtering. The pages of a list and
/// its count all come from here, so that it is put together and sorted once, and a random order is the same on each page.
@riverpod
Future<List<BaseItemDto>> offlineSectionItems(Ref ref, MusicScreenPlayable request) async {
  final downloadsService = GetIt.instance<DownloadsService>();

  List<DownloadStub> offlineItems;
  List<BaseItemDto> items;

  final searchFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.searchTerm);
  final genreFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.genreFilter);
  final artistFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.artistFilter);

  BaseItemId? libraryId;
  if (request.tab == ContentType.playlists) {
    libraryId = null;
  } else if (request.library == allLibraryPlaceholder) {
    libraryId = null;
  } else if (request.library == currentLibraryPlaceholder) {
    libraryId = ref.watch<BaseItemId?>(
      FinampUserHelper.finampCurrentUserProvider.select((value) => value?.currentView?.id),
    );
    if (libraryId == null) {
      return [];
    }
  } else {
    libraryId = request.library as BaseItemId;
  }

  //FIXME this seems to also return metadata-only albums which don't have any downloaded children
  if (request.tab == ContentType.tracks && artistFilter != null) {
    final artistType = ref.watch(finampSettingsProvider.defaultArtistType);
    items = await ref.watch(
      getArtistTracksProvider(
        artist: artistFilter.extraBaseItem,
        libraryFilter: libraryId,
        genreFilter: genreFilter?.extraBaseItem.id,
        filterOfflineArtistType: artistType,
      ).future,
    );
  } else {
    if (request.tab == ContentType.tracks) {
      // tracks are not stored as collections, so we need to get them differently
      offlineItems = await downloadsService.getAllTracks(
        nameFilter: searchFilter?.extraString.trim(),
        viewFilter: libraryId,
        nullableViewFilters: ref.watch(finampSettingsProvider.showDownloadsWithUnknownLibrary),
        onlyFavorites: request.sortConfig.filters.any((filter) => filter.type == ItemFilterType.isFavorite),
        genreFilter: genreFilter?.extraBaseItem.id,
      );
    } else {
      offlineItems = await downloadsService.getAllCollections(
        nameFilter: searchFilter?.extraString.trim(),
        includeItemTypes: [request.tab.itemType ?? BaseItemDtoType.album], //FIXME support allowing multiple types
        // TODO use the filter config for this instead of global(several places)?
        // Might need to refactor sortconfig into some preexising providers to eliminate direct global setting usage
        fullyDownloaded: ref.watch(finampSettingsProvider.onlyShowFullyDownloaded),
        viewFilter: libraryId,
        childViewFilter: [ContentType.albums, ContentType.playlists].contains(request.tab) ? null : libraryId,
        nullableViewFilters: ref.watch(finampSettingsProvider.showDownloadsWithUnknownLibrary),
        onlyFavorites: request.sortConfig.filters.any((filter) => filter.type == ItemFilterType.isFavorite),
        infoForType: switch (request.tab) {
          ContentType.albumArtists => BaseItemDtoType.album,
          ContentType.performingArtists => BaseItemDtoType.track,
          _ => null,
        },
        genreFilter: request.tab == ContentType.playlists ? null : genreFilter?.extraBaseItem.id,
      );
    }

    items = offlineItems.map((e) => e.baseItem).nonNulls.toList();
  }

  final letterFilter = request.sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.startsWithCharacter);
  if (letterFilter != null) {
    items = items.where((item) => letterBucketOf(item) == letterFilter.extraString).toList();
  }

  var sortBy = request.sortConfig.sortBy;
  // PlayCount and Last Played are not representative in Offline Mode
  // so we disable it and overwrite it with the Sort Name if it was selected
  if (sortBy == SortBy.playCount || sortBy == SortBy.datePlayed) {
    sortBy = SortBy.sortName;
  }
  items = sortItems(items, sortBy, request.sortConfig.sortOrder);

  // Playlists use different genreIds due to their cross-library functionality.
  // In Online Mode, the api still returns correct data, but in Offline Mode,
  // we only have genres with their "libraryId" but playlists with their
  // "cross-library-genreIds", so we won't get any results. Therefore,
  // we have to load all playlists and manually filter by genreName.

  if (items.isNotEmpty && genreFilter != null && request.tab == ContentType.playlists) {
    items = filterItemsByGenreName(items, genreFilter.extraBaseItem);
  }

  return items;
}

/// Buckets [item] to "A".."Z" or "#" by the first character of its
/// [BaseItemDto.nameForSorting]. The letters CarPlay shows come from
/// `_groupItemsIntoSections`, so the two must agree on every item.
String letterBucketOf(BaseItemDto item) {
  final name = item.nameForSorting ?? item.name ?? "";
  final letter = name.isNotEmpty ? name[0].toUpperCase() : "#";
  return RegExp(r'[A-Z]').hasMatch(letter) ? letter : "#";
}

/// [itemsToSort] in the order asked for. The list itself is left as it is: it may be what a provider holds.
List<BaseItemDto> sortItems(List<BaseItemDto> itemsToSort, SortBy? sortBy, SortOrder? sortOrder) {
  // What an item is sorted by is worked out once, not for each comparison.
  List<BaseItemDto> sorted<K extends Object>(K? Function(BaseItemDto) keyOf, int Function(K?, K?) compare) {
    final keyed = [for (final item in itemsToSort) (keyOf(item), item)];
    keyed.sort((a, b) => compare(a.$1, b.$1));
    return [for (final (_, item) in sortOrder == SortOrder.descending ? keyed.reversed : keyed) item];
  }

  // Those that do not say are taken to be the same as any other.
  List<BaseItemDto> by<K extends Comparable<Object>>(K? Function(BaseItemDto) keyOf) =>
      sorted<K>(keyOf, (a, b) => a == null || b == null ? 0 : a.compareTo(b));
  // Those that do not say come first.
  List<BaseItemDto> byKnown<K extends Comparable<Object>>(K? Function(BaseItemDto) keyOf) =>
      sorted<K>(keyOf, (a, b) => a == null ? (b == null ? 0 : -1) : (b == null ? 1 : a.compareTo(b)));
  DateTime? date(String? written) => written == null ? null : DateTime.tryParse(written.trim());

  switch (sortBy ?? SortBy.sortName) {
    case SortBy.sortName:
      return by<String>((item) => item.nameForSorting);
    case SortBy.album:
      return by<String>((item) => item.album);
    case SortBy.albumArtist:
      return by<String>((item) => item.albumArtist);
    case SortBy.artist:
      return by<String>((item) => item.artists?.sortedBy((e) => e).join(", "));
    case SortBy.communityRating:
      return by<num>((item) => item.communityRating);
    case SortBy.criticRating:
      return by<num>((item) => item.criticRating);
    case SortBy.datePlayed:
      return byKnown<DateTime>((item) => date(item.userData?.lastPlayedDate));
    case SortBy.dateCreated:
      return byKnown<DateTime>((item) => date(item.dateCreated));
    case SortBy.premiereDate:
      return byKnown<DateTime>((item) => date(item.premiereDate));
    case SortBy.playCount:
      return by<num>((item) => item.userData?.playCount);
    case SortBy.runtime:
      return by<num>((item) => item.runTimeTicks);
    case SortBy.productionYear:
      return byKnown<num>((item) => item.productionYear);
    case SortBy.inAlbumOrPlaylist:
      // sort by ParentIndexNumber, then IndexNumber, then SortName
      return sorted<(int, int, String)>(
        (item) => (item.parentIndexNumber ?? 0, item.indexNumber ?? 0, item.sortName ?? ""),
        (a, b) {
          final parentIndexCompare = a!.$1.compareTo(b!.$1);
          if (parentIndexCompare != 0) return parentIndexCompare;
          final indexCompare = a.$2.compareTo(b.$2);
          return indexCompare != 0 ? indexCompare : a.$3.compareTo(b.$3);
        },
      );
    case SortBy.budget:
    case SortBy.revenue:
    case SortBy.defaultOrder:
      return sorted<String>((_) => null, (_, _) => 0);
    case SortBy.random:
      return [...itemsToSort]..shuffle();
  }
}

// TODO / NOTE: Legacy Way of sorting artist tracks. New function is sortTracksLikeAlbums (see below)
// Left in for comparison because we did not finally decide yet how we should sort the Play Artist tracks.
//
// This function helps to sort artist tracks in order they appear in the album list
// There are scenarios where cached provider-data might return a shuffled resultset, I guess,
// so this function should definitely sort all artist tracks always the same
List<BaseItemDto> sortArtistTracks(List<BaseItemDto> items) {
  int compareNullable<T extends Comparable<dynamic>>(T? a, T? b, {bool nullsFirst = false}) {
    if (a == null && b == null) return 0;
    if (a == null) return nullsFirst ? -1 : 1;
    if (b == null) return nullsFirst ? 1 : -1;
    return a.compareTo(b);
  }

  int compareAlbum(String? a, String? b) {
    if (a == null && b == null) return 0;
    if (a == null) return 1;
    if (b == null) return -1;

    final numRegex = RegExp(r'^(\d+)');
    final matchA = numRegex.firstMatch(a);
    final matchB = numRegex.firstMatch(b);

    if (matchA != null && matchB != null) {
      final numA = int.tryParse(matchA.group(1)!);
      final numB = int.tryParse(matchB.group(1)!);
      if (numA != null && numB != null) {
        final cmp = numA.compareTo(numB);
        if (cmp != 0) return cmp;
      }
    }
    // fallback to normal string comparison
    return a.compareTo(b);
  }

  items.sort((a, b) {
    // 1. PremiereDate
    final dateA = a.premiereDate == null ? null : DateTime.tryParse(a.premiereDate!.trim());
    final dateB = b.premiereDate == null ? null : DateTime.tryParse(b.premiereDate!.trim());
    final dateCompare = compareNullable<DateTime>(dateA, dateB, nullsFirst: true);
    if (dateCompare != 0) return dateCompare;
    // 2. Album (numbers first)
    final albumCompare = compareAlbum(a.album, b.album);
    if (albumCompare != 0) return albumCompare;
    // 3. ParentIndexNumber
    final parentIndexCompare = compareNullable<int>(a.parentIndexNumber, b.parentIndexNumber);
    if (parentIndexCompare != 0) return parentIndexCompare;
    // 4. IndexNumber
    final indexCompare = compareNullable<int>(a.indexNumber, b.indexNumber);
    if (indexCompare != 0) return indexCompare;
    // 5. SortName
    return compareNullable<String>(a.sortName, b.sortName);
  });

  return items;
}

// This function applies an album-targeted SortAndFilterConfiguration to tracks.
// It keeps albums as a whole in tact so that the internal album order is preserved.
List<BaseItemDto> sortTracksLikeAlbums(List<BaseItemDto> tracks, SortAndFilterConfiguration config) {
  int compareNullable<T extends Comparable<dynamic>>(T? a, T? b, {bool nullsFirst = false}) {
    if (a == null && b == null) return 0;
    if (a == null) return nullsFirst ? -1 : 1;
    if (b == null) return nullsFirst ? 1 : -1;
    return a.compareTo(b);
  }

  int compareAlbumName(String? a, String? b) {
    if (a == null && b == null) return 0;
    if (a == null) return 1;
    if (b == null) return -1;

    final numRegex = RegExp(r'^(\d+)');
    final matchA = numRegex.firstMatch(a);
    final matchB = numRegex.firstMatch(b);

    if (matchA != null && matchB != null) {
      final numA = int.tryParse(matchA.group(1)!);
      final numB = int.tryParse(matchB.group(1)!);

      if (numA != null && numB != null) {
        final cmp = numA.compareTo(numB);
        if (cmp != 0) return cmp;
      }
    }

    return a.compareTo(b);
  }

  int albumRuntime(List<BaseItemDto> album) => album.fold(0, (sum, track) => sum + (track.runTimeTicks ?? 0));

  final modifier = config.sortOrder == SortOrder.descending ? -1 : 1;

  // 1. Group tracks by AlbumId
  final Map<String, List<BaseItemDto>> albumGroups = {};

  for (final track in tracks) {
    final key = track.albumId?.raw ?? track.id.raw;
    albumGroups.putIfAbsent(key, () => []).add(track);
  }

  // 2. Sort tracks inside every album (always ascending)
  for (final albumTracks in albumGroups.values) {
    albumTracks.sort((a, b) {
      final disc = compareNullable<int>(a.parentIndexNumber, b.parentIndexNumber);

      if (disc != 0) return disc;

      final track = compareNullable<int>(a.indexNumber, b.indexNumber);

      if (track != 0) return track;

      return compareNullable<String>(a.sortName ?? a.name, b.sortName ?? b.name);
    });
  }

  // 3. Sort the albums
  final albums = albumGroups.values.toList();

  if (config.sortBy == SortBy.random) {
    albums.shuffle();
  } else {
    albums.sort((albumA, albumB) {
      final a = albumA.first;
      final b = albumB.first;

      switch (config.sortBy) {
        case SortBy.sortName:
          return compareAlbumName(a.album ?? a.name, b.album ?? b.name) * modifier;

        case SortBy.albumArtist:
          return compareNullable<String>(a.albumArtist, b.albumArtist) * modifier;

        case SortBy.premiereDate:
        case SortBy.productionYear:
          final dateA = a.premiereDate == null ? null : DateTime.tryParse(a.premiereDate!.trim());
          final dateB = b.premiereDate == null ? null : DateTime.tryParse(b.premiereDate!.trim());

          final cmp = compareNullable<DateTime>(dateA, dateB, nullsFirst: true);
          if (cmp != 0) return cmp * modifier;

          return compareAlbumName(a.album, b.album) * modifier;

        case SortBy.dateCreated:
          final dateA = a.dateCreated == null ? null : DateTime.tryParse(a.dateCreated!.trim());
          final dateB = b.dateCreated == null ? null : DateTime.tryParse(b.dateCreated!.trim());

          final cmp = compareNullable<DateTime>(dateA, dateB);
          if (cmp != 0) return cmp * modifier;

          return compareAlbumName(a.album, b.album) * modifier;

        case SortBy.runtime:
          final cmp = compareNullable<int>(albumRuntime(albumA), albumRuntime(albumB));
          if (cmp != 0) return cmp * modifier;

          return compareAlbumName(a.album, b.album) * modifier;

        default:
          return compareAlbumName(a.album ?? a.name, b.album ?? b.name) * modifier;
      }
    });
  }

  // 4. Flatten back into a track list
  return albums.expand((album) => album).toList();
}

List<BaseItemDto> filterItemsByGenreName(List<BaseItemDto> items, BaseItemDto genreFilter) {
  if (genreFilter.name == null) return [];

  return items.where((item) {
    final assignedGenres = item.genreItems;
    if (assignedGenres == null) return false;

    return assignedGenres.any((genre) => genre.name == genreFilter.name);
  }).toList();
}

@riverpod
Future<List<BaseItemDto>?> getJellyfinCollection(
  Ref ref,
  BaseItemDto collection,
  SortAndFilterConfiguration sortConfig,
) async {
  if (ref.watch(finampSettingsProvider.isOffline)) {
    // TODO I don't think the downloads system can actually handle collections?
    final stubs = await GetIt.instance<DownloadsService>().getAllCollections(
      relatedTo: collection,
      fullyDownloaded: sortConfig.filters.any((filter) => filter.type == ItemFilterType.isFullyDownloaded),
      //TODO collections are cross-library - should we really filter by library here?
      //viewFilter: libraryId,
      childViewFilter: null,
      nullableViewFilters: ref.watch(finampSettingsProvider.showDownloadsWithUnknownLibrary),
      onlyFavorites:
          sortConfig.filters.any((filter) => filter.type == ItemFilterType.isFavorite) &&
          ref.watch(finampSettingsProvider.trackOfflineFavorites),
    );
    var items = stubs.map((x) => x.baseItem).nonNulls.toList();
    final letterFilter = sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.startsWithCharacter);
    if (letterFilter != null) {
      items = items.where((item) => letterBucketOf(item) == letterFilter.extraString).toList();
    }
    return items;
  } else {
    final letterFilter = sortConfig.filters.firstWhereOrNull((x) => x.type == ItemFilterType.startsWithCharacter);
    final letter = letterFilter?.extraString;
    return GetIt.instance<JellyfinApiHelper>().getItems(
      parentItem: collection,
      recursive: false, //!!! prevent loading tracks and albums from inside the collection items
      sortBy: sortConfig.sortBy.jellyfinName(null),
      sortOrder: sortConfig.sortOrder.toString(),
      filters: sortConfig.filters
          .map(
            (filter) => switch (filter.type) {
              ItemFilterType.isFavorite => "IsFavorite",
              ItemFilterType.isFullyDownloaded => null, // only applicable for offline mode
              ItemFilterType.startsWithCharacter => null, // handled via nameStartsWith/nameLessThan below
              ItemFilterType.genreFilter => throw UnimplementedError(),
              ItemFilterType.artistFilter => throw UnimplementedError(),
              ItemFilterType.searchTerm => throw UnimplementedError(),
              ItemFilterType.isUnplayed => "IsUnplayed",
            },
          )
          .nonNulls
          .join(","),
      isFavorite: JellyfinApiHelper.getIsFavoriteFilter(ContentType.mixed, sortConfig.filters),
      // TODO allow filtering collection child types?
      //includeItemTypes: sectionInfo.contentType.itemType?.jellyfinName,
      // "#" follows jellyfin-web and maps to NameLessThan=A.
      nameStartsWith: letter == null || letter == "#" ? null : letter,
      nameLessThan: letter == "#" ? "A" : null,
    );
  }
}
