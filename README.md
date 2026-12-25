# octo-ytmusic

YouTube Music as a provider for [octo-fiesta](https://github.com/V1ck3s/octo-fiesta). You can search
for songs, albums, artists and playlists, page through a search's results, and download songs to your
library. It needs no account unless you want your own Home and library.

octo-fiesta reaches it in one of two ways:

- **Bridge** (recommended): octo-fiesta's Bridge provider, a small HTTP API for self-hosted catalogs
  (`docs/bridge-provider.md` in octo-fiesta). Two settings, search paging, and covers without extra setup.
- **Tidal hifi-api**: for an octo-fiesta without the Bridge provider. This server answers as a
  self-hosted Tidal hifi-api instance; covers while browsing need a network alias and a certificate.

The server uses [innertube-music](https://github.com/filipton/innertube-music), the same crate as
nori's YouTube Music plugin. It browses YouTube Music as a visitor, so everyone on the server gets
the same regional picks, until you [sign in](#sign-in-to-youtube-music) on its account page.

## Plug it in

Add it next to octo-fiesta in the same Compose file, and point octo-fiesta's Bridge provider at it:

```yaml
services:
  octo-ytmusic:
    image: ghcr.io/norifm/octo-ytmusic:latest   # amd64 and arm64
    restart: unless-stopped
    environment:
      YTMUSIC_COUNTRY: "${YTMUSIC_COUNTRY:-auto}"
    ports:
      - "8091:8091"   # the account page; leave it out to stay signed out
    volumes:
      - ./octo-ytmusic-data:/data   # ids.tsv and the covers' certificate authority
      - ./octo-ytmusic-account:/account   # the signed-in session, apart from what octo-fiesta mounts

  octo-fiesta:
    # ... as it is, plus:
    depends_on:
      octo-ytmusic: {condition: service_healthy}
    environment:
      - Subsonic__MusicService=Bridge
      - Bridge__Url=http://octo-ytmusic:8090
```

At startup octo-fiesta's log shows `Bridge: REACHABLE` with `octo-ytmusic` as the bridge's name. A
search in your music app then lists YouTube Music songs, and scrolling past the first page loads more.

octo-fiesta announces every song as AAC (`audio/mp4`, 128 kbps) before it is downloaded, as this
server tells it, and saves it as `.m4a`.

### With the Tidal hifi-api provider

An octo-fiesta without the Bridge provider can use its Tidal provider with a hifi-api instance
instead. Add the covers alias and certificate (see [Covers](#covers-with-the-tidal-hifi-api-provider))
to the Compose file above, and give octo-fiesta these settings instead of the Bridge's:

```yaml
  octo-ytmusic:
    # ... as above, plus:
    networks:
      default:
        aliases: [resources.tidal.com]   # covers while browsing

  octo-fiesta:
    # ... as above, but:
    environment:
      - Subsonic__MusicService=Tidal
      - Tidal__HifiApiUrl=http://octo-ytmusic:8090
      - SSL_CERT_FILE=/octo-ytmusic/ca-bundle.crt
    volumes:
      - ./octo-ytmusic-data:/octo-ytmusic:ro
```

With octo-fiesta's own Compose file, set `MUSIC_SERVICE=Tidal` and `TIDAL_HIFI_API_URL` in its `.env`.
This way a search shows its first page only.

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
| `ACCOUNT_PORT` | unset (`8091` in the image) | Port of the account page; unset, no page |
| `ACCOUNT_FILE` | `account.json` (`/account/session.json` in the image) | Where the signed-in session is kept |
| `SIGN_IN_BROWSER` | `firefox-esr` | The Firefox the page signs in with; it runs on Xvnc (TigerVNC) |
| `NOVNC_DIR` | `/usr/share/novnc` | noVNC's `core` and `vendor` folders, which show the browser on the page |
| `DEEZER_LOOKUP` | `true` | `false` to look nothing up on Deezer (see "Song details") |
| `COUNT_WAIT_MS` | `0` | How long a search waits for album and playlist track counts. Missing counts appear as zero until the pages arrive. Song lengths have a separate three-second limit. |
| `COVERS_PORT` | unset (`443` in the image) | Port to answer `resources.tidal.com` on over TLS (the Tidal hifi-api provider's covers); unset, not at all |
| `SYSTEM_CA_FILE` | `/etc/ssl/certs/ca-certificates.crt` | The system's authorities, copied into `ca-bundle.crt` |
| `FAIL_VIDEOS` | empty | YouTube video ids, comma-separated, whose download it refuses (502), to test a provider failure |

## Get recommendations for a country

Search for `ytmusic:home` in your music app. The bridge returns YouTube Music's Home recommendations
as songs, albums, artists and playlists. Each item appears once per category, in the order YouTube
suggested it. The bridge keeps the feed for ten minutes.

By default, YouTube chooses the country. For example, to get picks from Japan, set
`YTMUSIC_COUNTRY=JP` in the Compose project's `.env` with the configuration above, then run
`docker compose up -d octo-ytmusic`. Set it back to `auto` and repeat the command to reset it.

The setting applies to everyone using this bridge. It also goes with searches and suggestions.
YouTube can still include local picks. It leaves audio quality and playback requests unchanged.

## Sign in to YouTube Music

Signed in, the bridge browses YouTube Music as your account, the way nori's YouTube Music plugin
does. Search for:

- **`ytmusic:home`**: your own Home instead of everyone's.
- **`ytmusic:library`**: your liked songs, saved albums and playlists, and the artists you follow.

Your private playlists open too. Songs are fetched signed out. When YouTube refuses one that way
("Sign in to confirm you're not a bot", or a video it calls not available), it comes through your
account, in the same AAC.

Open the account page, `http://<server>:8091`, and choose **Sign in with Google**. A Firefox
running in the container appears on the page. Sign in there as you would on YouTube Music. Once
YouTube Music has your account, the page goes back and names it. Firefox then stops and its profile
is deleted. It runs only while you sign in, and nothing drives it, so Google sees an ordinary
browser. If you don't finish within 15 minutes, the bridge closes Firefox.

You can also paste a session instead: open **Paste cookies instead** on the page and follow its
steps. They copy the Cookie header of a private window signed in to `music.youtube.com`.

The bridge keeps the session in `/account/session.json` and renews its cookies the way a browser
does, so it stays signed in across restarts. Nothing else needs to run. If YouTube ends the session, for example after you
change your password, the bridge goes back to browsing as a visitor. The page then asks you
to sign in again. **Sign out** on the page forgets the session. Your Google account stays signed in
everywhere else.

The bridge has one account. Everyone who uses it browses as that account, so only sign in on a
server of your own. The session gives access to the whole Google account. Keep `./octo-ytmusic-account`
private, and publish port 8091 only on a network you trust. The page sends the cookies to the
server over plain HTTP, and so does the sign-in browser's screen, your typing included. To keep
the page off the network, publish it as `"127.0.0.1:8091:8091"`. Then reach it through `ssh -L 8091:127.0.0.1:8091 <server>` at `http://127.0.0.1:8091`.

## What octo-fiesta gets

Through the Bridge provider:

| octo-fiesta asks | This server answers from |
|---|---|
| `/` | Its name, and the format of its audio |
| `/search?q=&songs=&songOffset=…` | One YouTube Music search, kept for ten minutes; the first ten albums' and playlists' pages, opened side by side for their song counts |
| `/songs/<id>` | The song from its listing or a single-song lookup, with Deezer's details |
| `/albums/<id>` | The album page, with track numbers, and Deezer's details |
| `/artists/<id>` | The artist page and its albums |
| `/playlists/<id>` | The playlist page with all its songs |
| `/songs/<id>/audio` | YouTube's AAC (128 kbps in MP4) with the cover embedded |
| `/songs/<id>/radio`, `/artists/<id>/similar` | YouTube Music's radio after a song, and the artist page's similar artists |
| `/images/<cover>/<size>.jpg` | The YouTube cover at that size, square |

Ids are YouTube's own: a video id for a song, `MPREb_…` for an album (`video:<video id>` for a
video's own one-song release), a channel id for an artist and a playlist id.

The request that opens a search gets one page of YouTube Music's results of each kind, about twenty,
read side by side, as fast as a search without paging, even when it asks for more. A later request goes
on from what the earlier ones listed and reads YouTube's next page of songs or albums only then, so
nothing is listed twice. Artists and playlists have one page.

Through the Tidal hifi-api provider:

| octo-fiesta asks | This server answers from |
|---|---|
| `/search/?s=`, `?al=`, `?a=`, `?p=` | The same search, one page of each kind |
| `/info/?id=` | The song, with Deezer's details |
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

Nori sends two searches together. octo-fiesta forwards the query starting with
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

The Bridge API names everything by YouTube's own ids. The Tidal hifi-api names everything by 64-bit
integers instead: each YouTube id gets a number derived from it, and the pairs are kept in `IDS_FILE`.
octo-fiesta stores the numbers in its mappings, so keep the file. Without it, the server answers 404
for the numbers it gave out before. The numbers are a hash of the YouTube id, so a new server hands
out the same numbers again.

Errors: 404 for an unknown id or route, 403 for a song YouTube will not play, 502 when YouTube cannot
be asked. octo-fiesta takes a 404 as an answer and any other error as a failure.

## Covers with the Tidal hifi-api provider

The Bridge API names covers on this server, which octo-fiesta fetches as they are. With the Tidal
hifi-api provider, octo-fiesta builds every album and song cover address itself, on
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

- Genres: YouTube Music gives none.
- Age-restricted videos while signed out: YouTube refuses them to a visitor (403).
- Live streams: they never end, so they are left out of every listing.
- Track numbers for a song found by a search: 0, unless octo-fiesta read its album page first (it
  does before a download).
- Quality settings: every song is YouTube's AAC 128 kbps. Navidrome shows its real bitrate.

## Tested with

Upstream octo-fiesta `dev` at `1e0104d` (2026-12-10) and Navidrome 0.64.0, with the Compose setup
above: search with song counts, album, artist and playlist pages, covers while browsing, and downloads
with their cover, ISRC and lyrics.

## Tests

```sh
cargo test
```

The tests run offline with recorded YouTube responses and mock Deezer responses.
