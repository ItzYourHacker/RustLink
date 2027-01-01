# Events

RustLink sends the [Lavalink events](https://lavalink.dev/api/websocket.html#event-op) on the websocket: `TrackStartEvent`, `TrackEndEvent`, `TrackExceptionEvent`, `TrackStuckEvent` and `WebSocketClosedEvent`. It also sends the ones below. A client that doesn't know them can ignore them.

Each is a message with `"op": "event"`, a `type` and a `guildId`.

## Player

| Type | Extra fields |
| --- | --- |
| `PlayerCreatedEvent` | `player` |
| `PlayerConnectedEvent` | `voice` |
| `PlayerReconnectingEvent` | `voice` |
| `PlayerDestroyedEvent` | none |
| `PauseEvent` | `paused` |
| `SeekEvent` | `position`, `duration` |
| `VolumeChangedEvent` | `volume` |
| `FiltersChangedEvent` | `filters` |
| `ConnectionStatusEvent` | `status`, `metrics` |

## Lyrics

Only after you [subscribe](lyrics.md#follow-a-song).

| Type | Extra fields |
| --- | --- |
| `LyricsFoundEvent` | `lyrics` |
| `LyricsLineEvent` | `lineIndex`, `line`, `skipped` |
| `LyricsNotFoundEvent` | none |

A `line` looks like this:

```json
{ "timestamp": 18920, "duration": 3670, "line": "First line", "words": [] }
```

## Mixes

| Type | Extra fields |
| --- | --- |
| `MixStartedEvent` | `mixId`, `track`, `volume` |
| `MixEndedEvent` | `mixId`, `reason` |

## SponsorBlock

| Type | Extra fields |
| --- | --- |
| `SponsorBlockSegmentsLoadedEvent` | `segments` |
| `SponsorBlockSegmentSkippedEvent` | `track`, `segment` |
