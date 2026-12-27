import 'package:finamp/models/jellyfin_models.dart';
import 'package:finamp/services/queue_service.dart';
import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:finamp/services/upcoming_requests.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:get_it/get_it.dart';

import 'metadata_provider.dart';

/// Provider to handle pre-fetching metadata for upcoming tracks
final currentTrackMetadataProvider = AutoDisposeProvider<AsyncValue<MetadataProvider?>>((ref) {
  forTracksAround((itemToPrecache) {
    BaseItemDto? base = itemToPrecache.baseItem;
    ref.listen(metadataProvider(base), (_, _) {});
    ref.read(
      metadataProvider(base),
    ); // forces it even in background https://github.com/rrousselGit/riverpod/issues/2671
  });

  final currentTrack = ref.watch(currentTrackProvider).value;
  if (currentTrack?.baseItem != null) {
    final metadata = ref.watch(metadataProvider(currentTrack!.baseItem));
    // It was to come along with something, and is wanted now.
    if (metadata.isLoading) PatientRequests.hurry();
    return metadata;
  }
  return const AsyncValue.data(null);
});

final currentTrackProvider = StreamProvider((_) => GetIt.instance<QueueService>().getCurrentTrackStream());
