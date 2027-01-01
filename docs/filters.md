# Filters

Set filters on a player with `PATCH /v4/sessions/{session}/players/{guild}`, or on raw audio with [`/v4/loadstream`](web-apps.md#raw-audio). Most Lavalink clients have a method for it.

```json
{
  "filters": {
    "timescale": { "speed": 1.1, "pitch": 1.1 },
    "echo": { "delay": 300, "feedback": 0.3, "mix": 0.4 }
  }
}
```

Names work in any case: `lowPass` and `lowpass` are the same. All 19 filters can be used, although `GET /v4/info` lists only 14.

## The Lavalink filters

These take the same values as in [Lavalink's documentation](https://lavalink.dev/api/rest.html#filters).

| Filter | Values |
| --- | --- |
| `equalizer` | A list of `{ "band": 0 to 14, "gain": -1 to 1 }` |
| `karaoke` | `level`, `monoLevel`, `filterBand`, `filterWidth` |
| `timescale` | `speed`, `pitch`, `rate` |
| `tremolo` | `frequency`, `depth` from 0 to 1 |
| `vibrato` | `frequency`, `depth` from 0 to 2 |
| `rotation` | `rotationHz` |
| `distortion` | `sinOffset`, `sinScale`, `cosOffset`, `cosScale`, `tanOffset`, `tanScale`, `offset`, `scale` |
| `channelMix` | `leftToLeft`, `leftToRight`, `rightToLeft`, `rightToRight` |
| `lowPass` | `smoothing` |

## The extra filters

Numbers without a range have no fixed limit.

| Filter | Values, with their default |
| --- | --- |
| `highpass` | `smoothing` 0 |
| `echo` | `delay` 0 to 2000 ms (0), `feedback` 0 to 1 (0), `mix` 0 to 1 (0) |
| `chorus` | `rate` (0), `depth` 0 to 1 (0), `delay` 1 to 45 ms (25), `mix` 0 to 1 (0.5), `feedback` 0 to 0.95 (0) |
| `flanger` | `rate` (0), `depth` 0 to 1 (0), `feedback` 0 to 0.95 (0) |
| `phaser` | `stages` 2 to 12 (4), `rate` (0), `depth` 0 to 1 (1), `feedback` 0 to 0.9 (0), `mix` 0 to 1 (0.5), `minFrequency` (100), `maxFrequency` (2500) |
| `compressor` | `threshold` dB (-24), `ratio` (4), `attack` seconds (0.01), `release` seconds (0.1), `makeupGain` dB (0) |
| `reverb` | `mix` 0 to 1 (0.5), `roomSize` 0 to 1 (0.5), `damping` 0 to 1 (0.5), `width` 0 to 1 (1) |
| `spatial` | `depth` 0 to 1 (0), `rate` (0) |
| `tesseract` | `rotationHz` (0) |
| `phonograph` | `depth` (0.25), `crackle` (0.18), `flutter` (0.18), `room` (0.22), `micAgc` (0.25), `drive` (0.25), all 0 to 1, and `frequency` (0.8) |

## Change a filter slowly

Most filters take a `transition`, so the change isn't sudden:

```json
{
  "filters": {
    "timescale": {
      "speed": 0.8,
      "transition": { "durationMs": 2000, "curve": "sinusoidal" }
    }
  }
}
```

`curve` is `linear`, `exponential` or `sinusoidal`. Reverb, flanger and a few others change at once.
