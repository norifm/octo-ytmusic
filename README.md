# octo-ytmusic

YouTube Music as a provider for [octo-fiesta](https://github.com/V1ck3s/octo-fiesta), with no
changes to octo-fiesta. It needs no account and no fork.

The server speaks the API of a SquidWTF Tidal instance (a hifi-api server). octo-fiesta's SquidWTF
provider can be pointed at any such instance by URL, so a stock octo-fiesta image asks this server
and gets YouTube Music back. It can search songs, albums, artists and playlists, open album, artist
and playlist pages, and download songs into the library like any provider's. Music comes from
[innertube-music](https://github.com/filipton/innertube-music), the crate nori's YouTube Music plugin
uses. On a private bridge, [sign in with Google](#sign-in-with-google) to get picks based on your likes.

## Plug it in

Add it next to octo-fiesta in the same Compose file:

```yaml
services:
  octo-ytmusic:
    image: ghcr.io/norifm/octo-ytmusic:latest   # amd64 and arm64
    restart: unless-stopped
    environment:
      YTMUSIC_COUNTRY: "${YTMUSIC_COUNTRY:-auto}"
    volumes:
      - ./octo-ytmusic-data:/data   # ids.tsv and the covers' certificate authority
    networks:
      default:
        aliases: [resources.tidal.com]   # covers while browsing, see "Covers"

  octo-fiesta:
    # ... as it is, plus:
    depends_on:
      octo-ytmusic: {condition: service_healthy}
    environment:
      - SSL_CERT_FILE=/octo-ytmusic/ca-bundle.crt
    volumes:
      - ./octo-ytmusic-data:/octo-ytmusic:ro
```

Then set these in octo-fiesta's `.env` (its `docker-compose.yml` maps the names):

```sh
MUSIC_SERVICE=SquidWTF
SQUIDWTF_SOURCE=Tidal
SQUIDWTF_INSTANCE=http://octo-ytmusic:8090
SQUIDWTF_QUALITY=HIGH
SQUIDWTF_INSTANCE_TIMEOUT=25
```

Without octo-fiesta's Compose file, the same settings are `Subsonic__MusicService=SquidWTF`,
`SquidWTF__Source=Tidal`, `SquidWTF__Instances__0=http://octo-ytmusic:8090`,
`SquidWTF__Quality=HIGH` and `SquidWTF__InstanceTimeoutSeconds=25`.

The default timeout is 5 seconds. A large playlist can take longer because YouTube sends only
100 songs per page. The example gives octo-ytmusic 25 seconds to answer.

`SQUIDWTF_QUALITY=HIGH` matches what the server delivers (AAC). octo-fiesta then never takes a
downloaded song for one below the configured quality, so `AUTO_UPGRADE_QUALITY` never downloads it
again.

At startup octo-fiesta logs `SquidWTF Provider: DEPRECATED`. The public servers have stopped
serving full tracks. The provider still accepts a self-hosted instance, but upstream may remove
the provider. Pin a working octo-fiesta image if you depend on it.

Each push to `main` publishes `ghcr.io/norifm/octo-ytmusic:latest` (and a `sha-…` tag); a `v*` tag
also publishes that version and makes a GitHub release.

### Without Docker

```sh
cargo run --release
```

| Variable | Default | What |
|---|---|---|
| `BIND_ADDRESS` | `0.0.0.0` | Address to listen on |
| `PORT` | `8090` | Port to listen on |
| `IDS_FILE` | `ids.tsv` (`/data/ids.tsv` in the image) | Where the numeric ids it gives out are kept |
| `YTMUSIC_COUNTRY` | `auto` | Country for Home, searches and suggestions. Use a two-letter code such as `JP` or `PL`. |
| `YTMUSIC_OAUTH_CLIENT_FILE` | unset | Path to Google's Web application client JSON. Enables the login page when set. |
| `YTMUSIC_ACCOUNT_DIR` | `.octo-ytmusic` | Private directory for the saved login, separate from the shared covers folder |
| `YTMUSIC_LOGIN_BIND` | `127.0.0.1` | Address for the login page on port 8091. The Compose file publishes it on the host's loopback interface. |
| `DEEZER_LOOKUP` | `true` | `false` to look nothing up on Deezer (see "Song details") |
| `COUNT_WAIT_MS` | `0` | How long a search waits for album and playlist track counts. Missing counts appear as zero until the pages arrive. Song lengths have a separate three-second limit. |
| `COVERS_PORT` | unset (`443` in the image) | Port to answer `resources.tidal.com` on over TLS; unset, not at all |
| `SYSTEM_CA_FILE` | `/etc/ssl/certs/ca-certificates.crt` | The system's authorities, copied into `ca-bundle.crt` |
| `FAIL_VIDEOS` | empty | YouTube video ids, comma-separated, whose download it refuses (502), to test a provider failure |

## Get recommendations for a country

Search for `ytmusic:home` in your music app. The bridge returns YouTube Music's Home recommendations
as songs, albums, artists and playlists. Each item appears once per category, in the order YouTube
suggested it. The bridge shares one feed across the four searches for ten minutes.

By default, YouTube chooses the country. For example, to get picks from Japan, set
`YTMUSIC_COUNTRY=JP` in the Compose project's `.env` with the configuration above, then run
`docker compose up -d octo-ytmusic`. Set it back to `auto` and repeat the command to reset it.

The setting applies to everyone using this bridge. It also goes with searches and suggestions.
YouTube can still include local picks. It leaves audio quality and playback requests unchanged.

## Sign in with Google

Use this on a **private bridge**. Octo-Fiesta sends searches without a user identity, so everyone
using the same bridge can see the same likes and picks. Use separate instances and account volumes
for separate accounts. Keep the login port private and use a trusted container network.

1. In [Google Cloud](https://console.cloud.google.com/apis/library/youtube.googleapis.com), enable
   **YouTube Data API v3**. Configure Google Auth Platform with the read-only YouTube scope
   (`youtube.readonly`). If the app is in testing, add yourself as a test user.
2. [Create an OAuth client](https://console.cloud.google.com/auth/clients) of type **Web application**.
   Add exactly `http://127.0.0.1:8091/callback` under **Authorized redirect URIs**. Download the JSON
   as `google-client.json` beside your Compose file. Keep this file private.
3. Save [compose.login.yaml](compose.login.yaml) in the same folder. Use both files when starting
   or updating the service. Replace `docker-compose.yml` below with your base file's name.

   ```sh
   docker compose -f docker-compose.yml -f compose.login.yaml up -d --pull always octo-ytmusic
   ```

4. Open [the account page](http://127.0.0.1:8091/) on the Docker host. For a remote server, run
   `ssh -L 8091:127.0.0.1:8091 user@server` on your computer, keep it open and visit the same address.
   Choose **Sign in with Google** and approve read-only access. You can close the page when it says
   **Google account connected**.

Without Docker, set `YTMUSIC_OAUTH_CLIENT_FILE` to the downloaded file's path and start the bridge.
The same account page opens on port 8091.

Search for **`ytmusic:likes`** to see playable music among your 50 most recent YouTube likes.
**`ytmusic:home`** adds up to eight related songs from YouTube Music radio to your country's
recommendations. It uses up to two liked songs as starting points. Google's public API does
[not expose the personalized Home feed](https://developers.google.com/youtube/v3/docs/activities/list).
If there are no music likes, the regional recommendations still work. Playback stays signed out.

The account page also lets you **Disconnect Google account**. This clears the bridge's saved login
and personal results and asks Google to revoke access. Other clients and Octo-Fiesta can keep
previous results until their caches expire. Already downloaded files stay in the library.
The bridge stores a refresh token in the private account volume. Keep that volume out of the
shared `/data` folder. If Google expires access, disconnect and sign in again.

## What octo-fiesta gets

| octo-fiesta asks | This server answers from |
|---|---|
| `/search/?s=`, `?al=`, `?a=`, `?p=` | One YouTube Music search, kept for ten minutes; the first ten albums' and playlists' pages, opened side by side for their song counts |
| `/info/?id=` | The song from its listing or a single-song lookup, with Deezer's details |
| `/album/?id=` | The album page, with track numbers, and Deezer's details |
| `/artist/?id=`, `/artist/?f=` | The artist page and its albums |
| `/playlist/?id=` | The playlist page with all its songs |
| `/track/?id=` | A manifest naming `/audio/<id>` on this server |
| `/audio/<id>` | YouTube's AAC (128 kbps in MP4) with the cover embedded |
| `https://resources.tidal.com/images/<cover>/<size>.jpg` | The YouTube cover at that size |

The audio is AAC in MP4, as YouTube serves it, so nothing is transcoded and no ffmpeg is needed.
octo-fiesta saves it as `.m4a`, tags it and writes its lyrics (from LRCLIB). Navidrome indexes the
file and serves it unchanged.

octo-fiesta lists a playlist search's results as albums, as it does for every provider.

## Early search matches in Nori

On a Nori build with preview support, open the server profile's advanced settings and add
`X-Nori-Search: octo-ytmusic` to the extra headers. Use this only for an octo-fiesta server
configured with this bridge. Leave it out for a direct Navidrome connection.

Nori sends two searches together. Stock octo-fiesta forwards the query starting with
`nori-preview:` to this server, which strips the prefix and returns up to five matches from
YouTube Music suggestions. The ordinary search includes Navidrome and replaces the preview
as soon as it finishes. If suggestions have no usable matches, Nori waits for that search.
If the preview shows one artist whose name matches the query exactly, the bridge starts
loading that artist and their releases. Other Subsonic clients can keep sending one ordinary search.

Once you type three characters, the bridge checks whether YouTube Music's first suggestion
extends your query. If it does, the bridge starts that full search. The preview and the
ordinary search share the same suggestions. Pasting a complete query skips that head start.

## Song details

YouTube Music gives a visitor a song's explicit badge, but no ISRC, BPM, disc or full release date.
The bridge looks up these details on Deezer's public API. You don't need a Deezer account.
It matches songs by artist, title and length (within 7 seconds) and prefers the same album.
It matches albums by artist, title and track count.

The bridge looks up credits for the first album in a search. It looks up the others when
you open them or ask for a song's details. During playback, octo-fiesta requests song details
and then album credits. The bridge starts both lookups together and waits for an audio
request before it fetches any music.

When you open an album from an artist page, the bridge asks Deezer and YouTube Music at the same time.
It checks the artist and title against the album page before it uses the Deezer results.
If the card names a different edition, the bridge searches again with the album page's details.

The ISRC is what octo-fiesta's `MUSICBRAINZ_LOOKUP` starts from, so with it
downloads get their MusicBrainz ids too. A song Deezer doesn't have, or a slow answer (over 3
seconds), leaves it as YouTube gave it.

## Ids

The imitated API names everything by 64-bit integers; YouTube uses strings. Each YouTube id gets a
number derived from it, and the pairs are kept in `IDS_FILE`. octo-fiesta stores the numbers in its
mappings, so keep the file. Without it, the server answers 404 for the numbers it gave out before.
The numbers are a hash of the YouTube id, so a new server hands out the same numbers again.

Errors use hifi-api's statuses: 404 for an unknown id, 403 for a song YouTube will not play, 502 when
YouTube cannot be asked. octo-fiesta takes a 404 as an answer and any other error as a broken
instance.

## Covers

octo-fiesta builds every album and song cover address itself, on
`https://resources.tidal.com/images/<cover>/<size>.jpg`. With the Compose setup above, that name
reaches this server on octo-fiesta's network (the alias), and the server answers it over TLS with the
YouTube cover. octo-fiesta trusts it through `ca-bundle.crt`: the system's authorities plus one the
server made on its first start and keeps in `/data`. The service is healthy once that file is written,
so octo-fiesta waits for it. Only octo-fiesta's own requests see the alias; nothing else on the
machine is touched. octo-fiesta also proxies covers to its clients, so clients get them too.

The server starts with the first six distinct song covers at 640 pixels while search finishes.
It requests the 1280 pixel cover when the player asks for a track. It keeps the latest 64 MB in memory.
Six workers fetch covers with room for eight more requests in the queue.
You can still fetch any cover directly. The server asks Google for JPEG quality 80, about 40% lighter than quality 90.

The server reads through the MP4 movie header (up to 64 KiB), embeds the large cover
(1280 px) and streams the rest from the same response.
Files over 10 MiB need additional requests.
For two minutes, you can replay the last complete file up to 10 MiB from memory.
The server keeps no playback URL.

Without the alias and the bundle, octo-fiesta still keeps the embedded cover when its own fetch fails.
Artist pictures also work. Covers for songs outside the library stay blank while browsing.

## What it does not do

- Genres: octo-fiesta reads none from a SquidWTF Tidal instance.
- Age-restricted videos: YouTube refuses them to a visitor (403).
- Live streams: they never end, so they are left out of every listing.
- Track numbers for a song found by a search: 0, unless octo-fiesta read its album page first (it
  does before a download).
- Quality settings: every song is YouTube's AAC 128 kbps. octo-fiesta names the quality of a
  `HIGH` download `AAC_320` itself; the file is what it is, and Navidrome shows its real bitrate.

## Tested with

Upstream octo-fiesta `dev` at `1e0104d` (2026-12-10) and Navidrome 0.64.0, with the Compose setup
above: search with song counts, album, artist and playlist pages, covers while browsing, and downloads
with their cover, ISRC and lyrics.

## Tests

```sh
cargo test
```

The tests use recorded YouTube answers, written Deezer answers and a local stand-in for Google's
authorization and likes endpoints. They need no account or internet access.
