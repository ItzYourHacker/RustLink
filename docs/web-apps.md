# Use it in a web app

You don't need Discord. Any backend that can make HTTP requests can search for songs and get their audio.

!!! warning "Call RustLink from your backend only"

    The password must never reach a browser or a mobile app.

## Turn on the audio routes

They are off by default. Set these and restart RustLink:

```sh
RUSTLINK_API_ENABLETRACKSTREAMENDPOINT=true
RUSTLINK_API_ENABLELOADSTREAMENDPOINT=true
```

With the Docker example, add them under `environment` in `compose.yaml`.

## 1. Search

```sh
curl -H "Authorization: change-me" "http://localhost:2333/v4/loadtracks?identifier=ytmsearch:never%20gonna%20give%20you%20up"
```

```json
{
  "loadType": "search",
  "data": [
    {
      "encoded": "QAABAAMA...",
      "info": {
        "identifier": "lYBUbBu4W08",
        "title": "Never Gonna Give You Up",
        "author": "Rick Astley",
        "length": 214000,
        "isSeekable": true,
        "isStream": false,
        "position": 0,
        "uri": "https://music.youtube.com/watch?v=lYBUbBu4W08",
        "artworkUrl": "https://...",
        "isrc": null,
        "sourceName": "ytmusic"
      },
      "pluginInfo": {},
      "userData": {}
    }
  ]
}
```

`length` is in milliseconds. Keep `encoded` as it is: the next step needs it. [Sources and search](sources.md#answers) explains the other values of `loadType`.

## 2. Get the audio

URL-encode the `encoded` value, then use one of two ways.

### A direct link

`GET /v4/trackstream?encodedTrack=...`

```json
{
  "url": "https://...",
  "protocol": "http",
  "format": "webm/opus"
}
```

The answer can hold more fields, depending on the source. Fetch `url` in your backend and pass the bytes on. Forward the browser's `Range` header, and return the same status, `Content-Range`, `Content-Length` and `Content-Type`, so seeking works. A normal `<audio>` element can then play from your own route.

- Fetch it from the same machine as RustLink. Many links work only from the address that asked for them.
- Links expire. On `403` or `410`, ask again with `&refresh=true`, once.
- Use the link only when `protocol` is `http` or `https`. For anything else, such as `hls`, use raw audio.
- Deezer files behind the link are encrypted. Use raw audio for them.

### Raw audio

`GET /v4/loadstream?encodedTrack=...` sends the sound itself as 16-bit, 48 kHz stereo PCM.

| Parameter | Meaning | Default |
| --- | --- | --- |
| `position` | Where to start, in milliseconds | `0` |
| `volume` | 0 to 1000 | `100` |
| `filters` | [Filters](filters.md) as JSON text | none |

`POST` takes the same values as a JSON body, which is easier with filters:

```sh
curl -X POST http://localhost:2333/v4/loadstream \
  -H "Authorization: change-me" -H "Content-Type: application/json" \
  -d '{"encodedTrack": "QAABAAMA...", "position": 2000, "filters": {"lowPass": {"smoothing": 20}}}' \
  --output song.pcm
```

A browser can't play PCM. Encode it first, for example with ffmpeg:

```sh
ffmpeg -f s16le -ar 48000 -ac 2 -i song.pcm song.mp3
```

## Allow more requests

All your visitors reach RustLink from one address: your backend's. By default, one address that sends more than 50 requests in 10 seconds is blocked for 5 minutes. Exempt your backend:

```sh
RUSTLINK_DOSPROTECTION_IGNORE_IPS=10.0.0.5
RUSTLINK_RATELIMIT_IGNORE_IPS=10.0.0.5
```

Then protect your own routes with a login or a rate limit, so strangers can't use the server through them.
