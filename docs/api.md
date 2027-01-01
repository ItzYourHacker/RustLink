# API

RustLink follows the [Lavalink v4 API](https://lavalink.dev/api/), so your client already knows most of it. This page covers what RustLink adds.

Every request needs the password in the `Authorization` header, as it is. Errors are JSON:

```json
{
  "timestamp": 1798783007301,
  "status": 400,
  "error": "missing identifier parameter",
  "message": "identifier parameter is required.",
  "path": "/v4/loadtracks"
}
```

In the addresses below, `{session}` is the `sessionId` from the websocket's `ready` message and `{guild}` is the Discord server's id. URL-encode `encodedTrack`.

## Songs

| Route | What it does |
| --- | --- |
| `GET /v4/loadtracks` | [Find songs](sources.md) |
| `GET /v4/trackstream` | [Direct audio link of a track](web-apps.md#a-direct-link) |
| `GET`, `POST /v4/loadstream` | [Audio of a track over HTTP](web-apps.md#raw-audio) |
| `GET /v4/loadlyrics` | [Lyrics of a track](lyrics.md) |
| `GET /v4/loadchapters?encodedTrack=...` | Chapters of a YouTube video, as a list. Empty when it has none. |
| `GET /v4/meaning?encodedTrack=...&lang=en` | What a song is about, from Wikipedia or Letras |

`/v4/meaning` answers with a title, a description and paragraphs:

```json
{
  "loadType": "meaning",
  "data": {
    "title": "Never Gonna Give You Up",
    "description": "1987 single by Rick Astley",
    "paragraphs": ["..."],
    "url": "https://en.wikipedia.org/wiki/Never_Gonna_Give_You_Up",
    "type": "track",
    "provider": "wikipedia"
  }
}
```

## Players

`PATCH /v4/sessions/{session}/players/{guild}` takes everything Lavalink does, and also:

| Field | Type | What it does |
| --- | --- | --- |
| `nextTrack` | `{ "encoded": "..." }` | Loads the next song early, for a shorter gap |
| `crossfade` | object | Blends the end of a song into the next one |
| `fading` | object | Fades on start, end, stop, seek, pause and resume |
| `loudnessNormalizer` | `true` or `false` | Evens out loud and quiet songs |

`crossfade` and `fading` take the same values as `playback.audio.crossfade` and `playback.audio.fading` in [the settings](settings.md):

```json
{
  "crossfade": { "enabled": true, "duration": 5000 },
  "fading": { "enabled": true, "pause": { "duration": 300, "curve": "sinusoidal", "type": "volume" } }
}
```

## Mixes

Play a second sound over the song, such as a voice message. Something must be playing first.

| Request | Body | Answer |
| --- | --- | --- |
| `GET /v4/sessions/{session}/players/{guild}/mix` | | `{ "mixes": [...] }` |
| `POST` to the same address | `{ "track": { "encoded": "..." }, "volume": 0.5 }` | The new mix, with its `id` |
| `PATCH .../mix/{id}` | `{ "volume": 0.3 }` | `204` |
| `DELETE .../mix/{id}` | | `204` |

`volume` is from 0 to 1. Up to five mixes can play at once, set by `playback.mix.maxLayersMix`.

## SponsorBlock

Skip parts of a YouTube video, such as sponsors and intros.

| Request | Body | What it does |
| --- | --- | --- |
| `GET /v4/sessions/{session}/players/{guild}/sponsorblock` | | Shows the state |
| `PATCH` | `{ "enabled": true, "categories": ["sponsor", "intro"] }` | Changes it for this player |
| `POST` | `{ "segments": [...] }` | Sets the parts to skip yourself |
| `DELETE` | | Forgets the parts to skip |

Turn it on for every player with `playback.sponsorblock.enabled`.

## Groups

Control several players with one request.

| Request | Body | What it does |
| --- | --- | --- |
| `GET /v4/sessions/{session}/groups` | | Lists the groups |
| `POST` to the same address | `{ "id": "party", "guildIds": ["..."] }` | Creates one |
| `GET .../groups/{id}` | | Shows one |
| `PATCH .../groups/{id}` | See below | Changes its members and all their players |
| `DELETE .../groups/{id}` | | Deletes the group. The players stay. |

```json
{
  "players": { "add": ["234567890123456780"], "remove": [] },
  "track": { "encoded": "QAABAAMA..." },
  "volume": 70,
  "paused": false
}
```

## Server

| Route | What it does |
| --- | --- |
| `GET /v4/info` | Version, sources, filters and plugins |
| `GET /v4/stats` | Players, memory and CPU |
| `GET /v4/connection` | Speed and quality of the server's own connection |
| `GET /v4/metrics` | Numbers for Prometheus |
| `GET /v4/youtube/config` | Whether a [YouTube login](youtube.md) is set. Add `?validate=true` to test it. |
| `PATCH /v4/youtube/config` | Sets a new one: `{ "refreshToken": "..." }`. It is tested first, and lost on restart. |

### Prometheus

`/v4/metrics` uses the server's password, unless you set its own in `api.metrics.authorization.password`:

```yaml
scrape_configs:
  - job_name: rustlink
    metrics_path: /v4/metrics
    authorization:
      credentials: change-me
    static_configs:
      - targets: ["localhost:2333"]
```
