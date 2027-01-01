# Configuration

RustLink runs without a config file. There are two ways to change a setting, and you can use both. The environment wins.

## Environment

The name is the setting's path in capitals, after `RUSTLINK_`:

| Setting | Environment variable |
| --- | --- |
| `server.password` | `RUSTLINK_SERVER_PASSWORD` |
| `logging.level` | `RUSTLINK_LOGGING_LEVEL` |
| `sources.spotify.clientId` | `RUSTLINK_SOURCES_SPOTIFY_CLIENTID` |

For a list, separate the values with commas: `RUSTLINK_LYRICS_PREFERREDSOURCES=lrclib,musixmatch`.

This is the best place for passwords and logins.

## config.ts

Copy [the full default file](settings.md) to `config.ts` in the folder you start RustLink from, and change what you need.

!!! warning "Keep the whole file"

    A section you write replaces the default section. If you write only `search: { maxResults: 5 }`, the rest of `search` is missing, and RustLink stops with a message that names the missing setting. Only `sources`, `lyrics`, `meanings` and `pluginConfig` keep the entries you leave out.

Restart RustLink after a change.

## The settings most people change

| Setting | Default | What it does |
| --- | --- | --- |
| `server.host` | `0.0.0.0` | Address to listen on. Use `127.0.0.1` when your bot runs on the same machine. |
| `server.port` | `2333` | Port. |
| `server.password` | `youshallnotpass` | **Change it.** |
| `logging.level` | `info` | `debug` shows much more, for finding a problem. |
| `playback.maxPlaylistLength` | `100` | Songs loaded from one playlist. |
| `playback.audio.resamplingQuality` | `best` | `best`, `medium`, `fastest`, `linear` or `zero order holder`. Lower settings use less CPU. |
| `sources.<name>.enabled` | `true` for most | Turns a source on or off. |
| `api.enableTrackStreamEndpoint` | `false` | [Direct audio links](web-apps.md#a-direct-link) for web apps. |
| `api.enableLoadStreamEndpoint` | `false` | [Audio over HTTP](web-apps.md#raw-audio) for web apps. |

## Logins

Most sources work without one. These unlock more:

| Service | Settings |
| --- | --- |
| Spotify | `sources.spotify.clientId`, `sources.spotify.clientSecret` |
| Deezer | `sources.deezer.arl`, `sources.deezer.decryptionKey` |
| Apple Music | `sources.applemusic.mediaApiToken` |
| Tidal | `sources.tidal.token` |
| Yandex Music | `sources.yandexmusic.accessToken` |
| YouTube | [Sign in once](youtube.md) |

Use an account you can afford to lose. A service can limit or close an account that is used this way.

## Limits

RustLink protects itself from too many requests from one address:

| Protection | Default | What the caller gets |
| --- | --- | --- |
| `dosProtection` | 50 requests in 10 seconds | `403`, for 5 minutes |
| `rateLimit.perIp` | 100 requests in 10 seconds | `429` |
| `rateLimit.perGuildId` | 20 requests in 5 seconds | `429` |

To exempt an address, add it to `dosProtection.ignore.ips` and `rateLimit.ignore.ips`. If RustLink is behind a reverse proxy, set `trustProxy` to `true` so it sees the real address. Don't set it otherwise, because a caller could then pretend to be any address.
