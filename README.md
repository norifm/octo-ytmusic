# octo-ytmusic

YouTube Music behind the API of a SquidWTF Tidal instance (a hifi-api server), for testing
[octo-fiesta](https://github.com/V1ck3s/octo-fiesta) with a real provider and no account.

An unmodified octo-fiesta set to its SquidWTF provider with the Tidal source asks this server instead
of a Tidal instance. It then searches YouTube Music, shows its albums and artists, and downloads its
songs into the library like any provider song. The server signs in to nothing: YouTube Music is used
as a visitor, through [innertube-music](https://github.com/filipton/innertube-music) (the crate nori's
YouTube Music plugin uses).

This is a test fixture. Use it for a few searches and songs, not for filling a library.

## Run it

```sh
cargo run --release
```

| Variable | Default | What |
|---|---|---|
| `BIND_ADDRESS` | `0.0.0.0` | Address to listen on |
| `PORT` | `8090` | Port to listen on |
| `IDS_FILE` | `ids.tsv` | Where the numeric ids it gives out are kept (see below) |
| `FAIL_VIDEOS` | empty | YouTube video ids, comma-separated, whose download it refuses (502), to test a provider failure |

## Point octo-fiesta at it

In octo-fiesta's `.env` (its `docker-compose.yml` maps these names):

```sh
MUSIC_SERVICE=SquidWTF
SQUIDWTF_SOURCE=Tidal
SQUIDWTF_INSTANCE=http://host.docker.internal:8090
```

Without its compose file, the same settings are `Subsonic__MusicService=SquidWTF`,
`SquidWTF__Source=Tidal` and `SquidWTF__Instances__0=http://host.docker.internal:8090`. Use an
address that octo-fiesta's container can reach.

octo-fiesta marks SquidWTF as deprecated and may remove it in a later release. This was tested
with octo-fiesta `dev` at `fe01a58`.

## What octo-fiesta gets

| octo-fiesta asks | This server answers from |
|---|---|
| `/search/?s=`, `?al=`, `?a=` | One YouTube Music search, kept for ten minutes |
| `/search/?p=` | No playlists |
| `/info/?id=` | The song as a listing showed it, else its radio queue's first song |
| `/album/?id=` | The album page, with track numbers and year |
| `/artist/?id=`, `/artist/?f=` | The artist page and its albums |
| `/track/?id=` | A manifest naming `/audio/<id>` on this server |
| `/audio/<id>` | YouTube's AAC (128 kbps, in MP4), fetched in 10 MiB ranges |

The audio is AAC in MP4, as YouTube serves it. octo-fiesta saves it as `.m4a`, tags it, embeds the
cover and sets its duration; Navidrome indexes and serves it as it is. innertube-music picks Opus in
WebM to play, which octo-fiesta would save as `.mp3`, so the server takes the AAC from the same player
answer. Nothing is transcoded and no ffmpeg is needed.

The imitated API names everything by 64-bit integers, YouTube by strings. Each YouTube id gets a
number derived from it, and the pairs are kept in `IDS_FILE`. octo-fiesta stores the numbers in its
mappings, so keep the file: without it, the server answers 404 for the numbers it gave out before.

Errors use hifi-api's statuses: 404 for an unknown id, 403 for a song YouTube will not play, 502 when
YouTube cannot be asked. octo-fiesta takes a 404 as an answer and any other error as a broken
instance.

## Covers

octo-fiesta builds every album and song cover address itself, on
`https://resources.tidal.com/images/<cover>/<size>.jpg`. Only artist pictures come from this server's
answers. So, as it is, octo-fiesta shows no album covers and embeds none.

To have covers in a test, send that host to this server. The server answers
`/images/<cover>/<size>.jpg` with a redirect to the YouTube image. In Docker:

1. Run [Caddy](https://caddyserver.com/) on octo-fiesta's network with the network alias
   `resources.tidal.com` and this Caddyfile:

   ```
   {
   	skip_install_trust
   }
   resources.tidal.com {
   	tls internal
   	reverse_proxy host.docker.internal:8090
   }
   ```

2. Make octo-fiesta trust Caddy's certificate: append Caddy's
   `/data/caddy/pki/authorities/local/root.crt` to a copy of octo-fiesta's
   `/etc/ssl/certs/ca-certificates.crt`, mount the copy, and set `SSL_CERT_FILE` to it.

## What it does not do

- Playlists, lyrics, explicit flags, ISRCs and genres.
- Age-restricted videos: YouTube refuses them to a visitor (403).
- Track numbers for a song found by a search: 0, unless octo-fiesta read its album page first.
- Quality settings: every song is the same AAC, whatever `SQUIDWTF_QUALITY` says. octo-fiesta
  announces it as AAC 320 kbps until it is downloaded.

## Tests

```sh
cargo test
```

The tests answer every request with recorded YouTube answers from innertube-music's fixtures; none
uses the network.
