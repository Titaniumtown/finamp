@TestOn("linux")
library;

import 'dart:async';
import 'dart:convert';
import 'dart:io';

import 'package:finamp/services/album_image_provider.dart';
import 'package:finamp/services/rustyamp/rustyamp_bindings.dart';
import 'package:finamp/services/rustyamp/rustyamp_link.dart';
import 'package:finamp/services/screen_requests.dart';
import 'package:finamp/services/server_image.dart';
import 'package:flutter/painting.dart';
import 'package:flutter_riverpod/flutter_riverpod.dart';
import 'package:flutter_test/flutter_test.dart';
import 'package:http/http.dart' as http;

/// The application's line to its server, with the engine's library and a small server. Needs the library: set
/// RUSTYAMP_LIBRARY to where librustyamp.so is.
void main() {
  TestWidgetsFlutterBinding.ensureInitialized();
  // The binding puts a client in place that answers 400 to everything; the server and the line do not use it.
  final available = RustyAmp.findLibrary() != null;
  late Directory folder;
  late HttpServer server;
  late RustyAmpLink link;
  final asked = <(String, String, String)>[];
  Future<void> Function(HttpRequest)? answer;

  Uri url(String path) => Uri.parse("http://127.0.0.1:${server.port}$path");

  Future<void> until(bool Function() test) async {
    final deadline = DateTime.now().add(const Duration(seconds: 8));
    while (!test()) {
      if (DateTime.now().isAfter(deadline)) fail("it did not happen; asked: $asked");
      await Future<void>.delayed(const Duration(milliseconds: 10));
    }
  }

  setUp(() async {
    asked.clear();
    answer = null;
    folder = Directory.systemTemp.createTempSync("rustyamp-link-test");
    server = await HttpServer.bind("127.0.0.1", 0);
    server.listen((request) async {
      final body = await utf8.decodeStream(request);
      asked.add((request.method, request.uri.toString(), body));
      if (answer != null) return answer!(request);
      request.response.write("$body of ${request.uri}");
      await request.response.close();
    });
    if (available) {
      link = RustyAmpLink.main = RustyAmpLink.open({"cache_dir": folder.path, "reports": true})!;
    }
  });

  tearDown(() async {
    if (available) link.close();
    RustyAmpLink.main = null;
    await server.close(force: true);
    folder.deleteSync(recursive: true);
  });

  group("the line to the server", skip: available ? false : "the RustyAmp library is not here", () {
    test("is a client like any other", () async {
      final client = RustyAmpHttpClient(link);
      final said = await client.post(url("/a?b=c"), body: "über", headers: {"X-One": "1"});
      expect((said.statusCode, said.body), (200, "über of /a?b=c"));
      // Where it has moved to is for the caller to decide, if it says so.
      answer = (request) async {
        request.response.statusCode = 302;
        request.response.headers.set("location", "/there");
        await request.response.close();
      };
      final moved = await client.send(http.Request("GET", url("/x"))..followRedirects = false);
      expect((moved.statusCode, moved.isRedirect, moved.headers["location"]), (302, true, "/there"));
      await expectLater(
        client.get(Uri.parse("http://127.0.0.1:1/")),
        throwsA(allOf(isA<http.ClientException>(), isA<SocketException>())),
      );
    });

    test("breaks off a request when it is told to", () async {
      final never = Completer<void>();
      answer = (request) => never.future;
      final abort = Completer<void>();
      final client = RustyAmpHttpClient(link);
      final waiting = client.send(http.AbortableRequest("GET", url("/slow"), abortTrigger: abort.future));
      final ended = expectLater(waiting, throwsA(isA<http.RequestAbortedException>()));
      await until(() => asked.isNotEmpty);
      abort.complete();
      await ended;
    });

    test("gives a screen what is remembered, and breaks off what it no longer waits for", () async {
      var fetched = 0;
      final list = FutureProvider.autoDispose((ref) async {
        fetched++;
        return ref.forScreen(() async => utf8.decode((await link.send("GET", url("/list"))).body));
      });
      final container = ProviderContainer();
      container.listen(list, (_, _) {});
      expect(await container.read(list.future), " of /list");
      container.dispose();
      // The next time, and from a new start of the app, nothing need be asked.
      final again = ProviderContainer();
      again.listen(list, (_, _) {});
      expect(await again.read(list.future), " of /list");
      expect((asked.length, fetched), (1, 2));
      // When the listener wants to see what is new, it is asked for.
      forgetAnswers();
      again.invalidate(list);
      expect(await again.read(list.future), " of /list");
      expect(asked.length, 2);
      again.dispose();

      final never = Completer<void>();
      answer = (request) => never.future;
      Object? error;
      final slow = FutureProvider.autoDispose(
        (ref) => ref.forScreen(remember: false, breakOff: true, () async {
          try {
            return await link.send("GET", url("/slow"));
          } catch (e) {
            error = e;
            rethrow;
          }
        }),
      );
      final left = ProviderContainer();
      left.listen(slow, (_, _) {});
      await until(() => asked.length == 3);
      left.dispose();
      await until(() => error != null);
      expect(error.toString(), contains("broken off"));
    });

    test("answers who asks only once, with nothing on the screen", () async {
      answer = (request) async {
        await Future<void>.delayed(const Duration(milliseconds: 300));
        request.response.write("there");
        await request.response.close();
      };
      final list = FutureProvider.autoDispose(
        (ref) => ref.forScreen(() async => utf8.decode((await link.send("GET", url("/once"))).body)),
      );
      final container = ProviderContainer();
      addTearDown(container.dispose);
      expect(await container.read(list.future), "there");
    });

    test("tells the server how playback stands", () async {
      link.command({
        "op": "configure",
        "server": "${url("/base")}",
        "headers": {"X-Token": "t"},
        "account": "me",
      });
      link.report("/Sessions/Playing", {"ItemId": "a"}, counts: true);
      await until(() => asked.isNotEmpty);
      expect(asked.single, ("POST", "/base/Sessions/Playing", '{"ItemId":"a"}'));
    });

    test("brings a cover once, and it is there after a restart", () async {
      // A picture of one dot.
      final dot = base64Decode(
        "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==",
      );
      answer = (request) async {
        request.response.add(dot);
        await request.response.close();
      };
      Future<int> width(String path) {
        final done = Completer<int>();
        ServerImage(url(path), keep: "blur 100")
            .resolve(ImageConfiguration.empty)
            .addListener(
              ImageStreamListener(
                (image, _) => done.complete(image.image.width),
                onError: (e, _) => done.completeError(e),
              ),
            );
        return done.future;
      }

      expect(await width("/cover"), 1);
      PaintingBinding.instance.imageCache.clear();
      PaintingBinding.instance.imageCache.clearLiveImages();
      link.close();
      link = RustyAmpLink.main = RustyAmpLink.open({"cache_dir": folder.path})!;
      expect(await width("/the-same-cover-elsewhere"), 1);
      expect(asked.length, 1);
    });
  });

  test("a cover that is there does for a smaller one, within reason", () {
    expect(coverSizeToFetch(100, {}), 100);
    expect(coverSizeToFetch(100, {50}), 100);
    expect(coverSizeToFetch(100, {50, 300, 200}), 200);
    expect(coverSizeToFetch(100, {1000}), 100);
  });
}
