"""Sets up a fresh local Jellyfin for the streaming check: a user, a
music library, and a file saying how to reach it.

    setup.py <server address> <library folder> <where to write session.json>
"""
import json
import sys
import time
import urllib.error
import urllib.parse
import urllib.request

BASE, LIBRARY, OUT = sys.argv[1].rstrip("/"), sys.argv[2], sys.argv[3]
NAME, PASSWORD = "rustyamp", "rustyamp-local-check"
IDENT = 'MediaBrowser Client="RustyAmp check", Device="check", DeviceId="rustyamp-check", Version="0.1"'


def call(method, path, body=None, token=None):
    headers = {"Authorization": IDENT + (f', Token="{token}"' if token else "")}
    data = None
    if body is not None:
        data = json.dumps(body).encode()
        headers["Content-Type"] = "application/json"
    request = urllib.request.Request(BASE + path, data=data, method=method, headers=headers)
    with urllib.request.urlopen(request, timeout=30) as answer:
        raw = answer.read()
        return json.loads(raw) if raw.strip().startswith((b"{", b"[")) else None


def wait(what, ready, seconds=120):
    deadline = time.time() + seconds
    while True:
        try:
            got = ready()
            if got:
                return got
        except (urllib.error.URLError, ConnectionError, json.JSONDecodeError):
            pass
        if time.time() > deadline:
            sys.exit(f"gave up waiting for {what}")
        time.sleep(1)


info = wait("the server", lambda: call("GET", "/System/Info/Public"))
if not info.get("StartupWizardCompleted"):
    wait("the wizard", lambda: call("GET", "/Startup/Configuration"))
    call("POST", "/Startup/Configuration", {"UICulture": "en-US", "MetadataCountryCode": "US", "PreferredMetadataLanguage": "en"})
    call("GET", "/Startup/User")
    call("POST", "/Startup/User", {"Name": NAME, "Password": PASSWORD})
    call("POST", "/Startup/RemoteAccess", {"EnableRemoteAccess": False, "EnableAutomaticPortMapping": False})
    call("POST", "/Startup/Complete")
signed = call("POST", "/Users/AuthenticateByName", {"Username": NAME, "Pw": PASSWORD})
token, user = signed["AccessToken"], signed["User"]["Id"]
folders = call("GET", "/Library/VirtualFolders", token=token) or []
if not any(f.get("Name") == "Music" for f in folders):
    query = urllib.parse.urlencode({"name": "Music", "collectionType": "music", "refreshLibrary": "false"})
    # Nothing about the library is to be looked up anywhere.
    kinds = ["MusicArtist", "MusicAlbum", "Audio"]
    options = {
        "PathInfos": [{"Path": LIBRARY}],
        "EnableInternetProviders": False,
        "SaveLocalMetadata": False,
        "MetadataSavers": [],
        "TypeOptions": [{"Type": k, "MetadataFetchers": [], "ImageFetchers": []} for k in kinds],
    }
    call("POST", "/Library/VirtualFolders?" + query, {"LibraryOptions": options}, token=token)


def tracks():
    query = urllib.parse.urlencode({
        "userId": user, "includeItemTypes": "Audio", "recursive": "true",
        "fields": "MediaSources,Path", "sortBy": "Path",
    })
    items = call("GET", "/Items?" + query, token=token)["Items"]
    return items if len(items) >= 5 and all(i.get("RunTimeTicks") for i in items) else None


call("POST", "/Library/Refresh", token=token)
items = wait("the library scan", tracks, 300)
out = {
    "server": BASE,
    "version": info.get("Version"),
    "token": token,
    "user": user,
    "tracks": [
        {
            "id": i["Id"],
            "path": i.get("Path"),
            "seconds": i["RunTimeTicks"] / 1e7,
            "bits_per_second": (i.get("MediaSources") or [{}])[0].get("Bitrate"),
            "container": (i.get("MediaSources") or [{}])[0].get("Container"),
            "bytes": (i.get("MediaSources") or [{}])[0].get("Size"),
        }
        for i in items
    ],
}
with open(OUT, "w") as f:
    json.dump(out, f, indent=1)
print(f"Jellyfin {out['version']}: {len(items)} tracks")
