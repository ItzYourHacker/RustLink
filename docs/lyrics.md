# Lyrics

`GET /v4/loadlyrics?encodedTrack=...` finds the lyrics of a track. Add `&lang=en` to ask for a language.

```json
{
  "loadType": "lyrics",
  "data": {
    "name": "Song name",
    "synced": true,
    "provider": "lrclib",
    "lines": [
      { "text": "First line", "time": 18920, "duration": 3670 },
      { "text": "Second line", "time": 22590, "duration": 4340 }
    ]
  }
}
```

`time` and `duration` are in milliseconds. When `synced` is `false`, the lines have no useful times.

## Follow a song

Your bot can get each line at the moment it is sung:

```http
POST /v4/sessions/{session}/players/{guild}/lyrics/subscribe
```

RustLink then sends these [events](events.md#lyrics) on the websocket: `LyricsFoundEvent` once, and `LyricsLineEvent` for every line. It sends `LyricsNotFoundEvent` when there are none. Stop with `DELETE` on the same address.

Add `?skipTrackSource=true` to skip the lyrics of the service the song came from.

## Providers

| Name in the config | Provider |
| --- | --- |
| `musixmatch` | Musixmatch |
| `lrclib` | LRCLIB |
| `unison` | Unison |
| `lrcRed` | lrc.red, off by default |
| `deezer` | Deezer |
| `genius` | Genius |
| `youtube` | YouTube captions |
| `yandexmusic` | Yandex Music |
| `letrasmus` | Letras |
| `bilibili` | Bilibili |
| `monochrome` | Monochrome |

Turn one on or off with `lyrics.<name>.enabled`. List the ones to ask first in `lyrics.preferredSources`.
