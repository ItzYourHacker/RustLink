<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="branding/banner-dark.svg">
    <img src="branding/banner-light.svg" alt="RustLink: an audio server for Discord bots and web apps" width="100%">
  </picture>
</p>

# RustLink

<p>
  <a href="https://github.com/ItzYourHacker/RustLink/stargazers"><img src="https://img.shields.io/github/stars/ItzYourHacker/RustLink?style=flat-square&color=D9531E" alt="GitHub stars"></a>
  <a href="https://github.com/ItzYourHacker/RustLink/forks"><img src="https://img.shields.io/github/forks/ItzYourHacker/RustLink?style=flat-square&color=D9531E" alt="GitHub forks"></a>
  <a href="https://github.com/ItzYourHacker/RustLink/actions/workflows/tests.yml"><img src="https://img.shields.io/github/actions/workflow/status/ItzYourHacker/RustLink/tests.yml?branch=main&style=flat-square&label=tests" alt="Tests"></a>
  <a href="https://github.com/ItzYourHacker/RustLink/commits/main"><img src="https://img.shields.io/github/last-commit/ItzYourHacker/RustLink?style=flat-square&color=1A1310" alt="Last commit"></a>
  <a href="https://github.com/ItzYourHacker/RustLink/issues"><img src="https://img.shields.io/github/issues/ItzYourHacker/RustLink?style=flat-square&color=1A1310" alt="Open issues"></a>
  <a href="LICENSE"><img src="https://img.shields.io/badge/license-GPL--3.0-1A1310?style=flat-square" alt="License: GPL-3.0"></a>
  <a href="https://lavalink.dev/api/"><img src="https://img.shields.io/badge/API-Lavalink%20v4-1A1310?style=flat-square" alt="API: Lavalink v4"></a>
  <a href="https://manas.page"><img src="https://img.shields.io/badge/made%20by-Kumar%20Manas-1A1310?style=flat-square" alt="Made by Kumar Manas"></a>
</p>

RustLink is a standalone audio server. It finds songs on more than 40 services and plays them in Discord voice, or hands the audio to your website or app over HTTP.

It speaks the Lavalink v4 protocol. If your bot already uses a Lavalink v4 client, you only change the address and the password.

**[Read the documentation](https://rustlink.readthedocs.io)**

- **Light.** About 25 MB of memory when idle and 100 MB with 50 songs playing. In our test, NodeLink used 11 times as much when idle. [See the benchmarks](#benchmarks)
- **Best sound by default.** Audio is converted at the highest of its five quality settings. You can trade some of it for less CPU.
- **One file, one process.** No Java or Node.js to install. It starts in under a tenth of a second.
- **Many sources.** YouTube, Spotify, Apple Music, Deezer, SoundCloud and [more than 40 others](#sources).
- **Keeps playing.** When a stream drops in the middle of a song, RustLink picks it up where it stopped.
- **Every language.** Songs are matched by title in any script, such as Hindi, Tamil, Japanese or Cyrillic.
- **More than playback.** [Timed lyrics](#lyrics), crossfade, audio mixing, 19 filters, Prometheus metrics and JavaScript plugins.

**Contents:** [Quick start](#quick-start) · [Connect your bot](#connect-your-bot) · [AI agents](#let-your-ai-agent-do-it) · [Web apps](#use-it-in-a-web-app) · [Client libraries](#client-libraries) · [Configuration](#configuration) · [Sources](#sources) · [Lyrics](#lyrics) · [API](#api) · [Benchmarks](#benchmarks) · [Troubleshooting](#troubleshooting) · [Hire the developer](#hire-the-developer)

## Quick start

You need one of these: Docker, or Rust to build it yourself.

### Docker

1. Get the code and create the settings file:

   ```sh
   git clone https://github.com/ItzYourHacker/RustLink.git
   cd RustLink/examples/docker
   cp .env.example .env
   ```

2. Open `.env` and set `RUSTLINK_PASSWORD` to a long random text.
3. Start it. The first start builds the server and takes several minutes:

   ```sh
   docker compose up -d
   ```

The server listens on `127.0.0.1:2333`, so only programs on the same machine can reach it.

### From source

You need [Rust](https://rustup.rs), CMake and a C compiler.

```sh
cargo build --release
RUSTLINK_SERVER_PASSWORD=change-me ./target/release/rustlink
```

To run it as a Linux service, use the unit in [examples/systemd](examples/systemd).

### Check that it works

Ask for the server's details, then search for a song. Use your own password:

```sh
curl -H "Authorization: change-me" http://localhost:2333/v4/info
curl -H "Authorization: change-me" "http://localhost:2333/v4/loadtracks?identifier=ytmsearch:never%20gonna%20give%20you%20up"
```

The second one answers with a list of songs. Now [connect your bot](#connect-your-bot) or [your app](#use-it-in-a-web-app).

## Connect your bot

Give any Lavalink v4 client these three values:

| Setting | Value |
| --- | --- |
| Address | `localhost:2333` |
| Password | The one you set |
| Secure / SSL | Off |

With Shoukaku and discord.js, that is:

```js
const shoukaku = new Shoukaku(new Connectors.DiscordJS(client), [
  { name: 'rustlink', url: 'localhost:2333', auth: process.env.RUSTLINK_PASSWORD }
])
```

Complete projects to start from:

| Example | Language | Library |
| --- | --- | --- |
| [shoukaku](examples/shoukaku) | JavaScript | discord.js, Shoukaku |
| [lavalink-client](examples/lavalink-client) | JavaScript | discord.js, lavalink-client |
| [lavalink-py](examples/lavalink-py) | Python | discord.py, lavalink.py |
| [wavelink](examples/wavelink) | Python | discord.py, Wavelink |
| [rest](examples/rest) | Shell | curl |

The four bots have `/play` and `/stop`. [The examples guide](examples) explains how to run them.

## Let your AI agent do it

Using Claude Code, Codex, Cursor, Antigravity, Copilot or another coding agent? Open your project in it and paste this:

```text
Add RustLink to this project. First read https://raw.githubusercontent.com/ItzYourHacker/RustLink/main/AGENT.md and follow it step by step.
```

[AGENT.md](AGENT.md) tells the agent how to connect a bot or web app, keep the password safe, and check that it works.

## Use it in a web app

You don't need Discord. Any app that can make HTTP requests can search for songs and get their audio.

Turn on the two audio routes, which are off by default:

```sh
RUSTLINK_API_ENABLETRACKSTREAMENDPOINT=true
RUSTLINK_API_ENABLELOADSTREAMENDPOINT=true
```

1. **Search:** `GET /v4/loadtracks?identifier=ytmsearch:song name`. Each result has an `encoded` value.
2. **Get the audio,** with that value URL-encoded, in one of two ways:
   - `GET /v4/trackstream?encodedTrack=...` returns a direct link and its format. Deezer files behind the link are encrypted, so use the second way for those.
   - `GET /v4/loadstream?encodedTrack=...` sends the sound itself as raw 16-bit, 48 kHz stereo PCM. It also takes `position`, `volume` and `filters`.

Call RustLink from your backend, not from the browser. The password must never reach your visitors, and a direct link often works only from the address that asked for it.

## Client libraries

These libraries support Lavalink v4. The first four have an example above.

| Library | Language |
| --- | --- |
| [lavalink.py](https://github.com/devoxin/lavalink.py) | Python |
| [Shoukaku](https://github.com/Deivu/Shoukaku) | JavaScript |
| [lavalink-client](https://github.com/tomato6966/Lavalink-Client) | JavaScript |
| [Wavelink](https://github.com/PythonistaGuild/Wavelink) | Python |
| [Mafic](https://github.com/ooliver1/mafic) | Python |
| [Pomice](https://github.com/cloudwithax/pomice) | Python |
| [SonoLink](https://github.com/sonolink/sonolink) | Python |
| [hikari-ongaku](https://github.com/MPlatypus/hikari-ongaku) | Python |
| [lavaplay.py](https://github.com/HazemMeqdad/lavaplay.py) | Python |
| [Moonlink.js](https://github.com/1Lucas1apk/moonlink.js) | JavaScript |
| [Magmastream](https://gitryx.com/MagmaStream/magmastream) | JavaScript |
| [FastLink](https://github.com/PerformanC/FastLink) | JavaScript |
| [Riffy](https://github.com/riffy-team/riffy) | JavaScript |
| [lavaclient](https://github.com/lavaclient/lavaclient) | JavaScript |
| [Rainlink](https://github.com/RainyXeon/Rainlink) | JavaScript |
| [Lavalink-Client](https://github.com/lavalink-devs/Lavalink-Client) | Java, Kotlin |
| [Lavalink.kt](https://github.com/DRSchlaubi/Lavalink.kt) | Kotlin |
| [DisGoLink](https://github.com/disgoorg/disgolink) | Go |
| [DisCatSharp](https://github.com/Aiko-IT-Systems/DisCatSharp) | .NET |
| [Lavalink4NET](https://github.com/angelobreuer/Lavalink4NET) | .NET |
| [Coglink](https://github.com/PerformanC/Coglink) | C |
| [Anchorage](https://github.com/Deivu/Anchorage) | Rust |
| [lavalink-rs](https://gitlab.com/vicky5124/lavalink-rs) | Rust, Python |
| [nyxx_lavalink](https://github.com/nyxx-discord/nyxx_lavalink) | Dart |
| [lavalink.lua](https://github.com/filispeen/lavalink.lua) | Lua |

The list follows [Lavalink's own](https://lavalink.dev/clients). If you try one, please [open an issue](https://github.com/ItzYourHacker/RustLink/issues) and say how it went.

## Configuration

RustLink runs without a config file. There are two ways to change a setting, and you can use both:

- **Environment.** The name is the setting's path in capitals: `server.password` is `RUSTLINK_SERVER_PASSWORD`. Best for passwords and logins.
- **`config.ts`** in the folder you start RustLink from. Copy [assets/config.default.ts](assets/config.default.ts), which holds every setting and its default, and change what you need.

The settings most people change:

| Setting | Default | What it does |
| --- | --- | --- |
| `server.host` | `0.0.0.0` | Address to listen on. Use `127.0.0.1` when your bot runs on the same machine. |
| `server.port` | `2333` | Port. |
| `server.password` | `youshallnotpass` | **Change it.** |
| `logging.level` | `info` | `debug` shows much more, for finding a problem. |
| `playback.maxPlaylistLength` | `100` | Songs loaded from one playlist. |
| `playback.audio.resamplingQuality` | `best` | `best`, `medium`, `fastest`, `linear` or `zero order holder`. Lower settings use less CPU. |
| `sources.<name>.enabled` | `true` | Turns a source on or off. |
| `api.enableTrackStreamEndpoint` | `false` | Direct audio links for web apps. |
| `api.enableLoadStreamEndpoint` | `false` | Audio over HTTP for web apps. |

### Logins

Most sources work without one. These unlock more:

| Service | Settings |
| --- | --- |
| Spotify | `sources.spotify.clientId`, `sources.spotify.clientSecret` |
| Deezer | `sources.deezer.arl`, `sources.deezer.decryptionKey` |
| Apple Music | `sources.applemusic.mediaApiToken` |
| Tidal | `sources.tidal.token` |
| Yandex Music | `sources.yandexmusic.accessToken` |
| YouTube | [Sign in once](#sign-in-to-youtube) |

Use an account you can afford to lose. A service can limit or close an account that is used this way.

### Sign in to YouTube

YouTube blocks many servers until they are signed in. You do this once:

1. Start RustLink with `RUSTLINK_SOURCES_YOUTUBE_GETOAUTHTOKEN=true`. For Docker, add it under `environment` in `compose.yaml`.
2. The log shows a link and a code. Open the link in any browser, enter the code, and sign in with a spare Google account.
3. Done. RustLink uses the login right away, saves it, and renews it by itself. No restart, and nothing to copy.

You can leave the setting on: RustLink asks again only if the login stops working.

- The login is saved encrypted in `.cache`, in the folder RustLink runs in. Keep that folder. The Docker example keeps it in a volume.
- If you change `server.password`, RustLink can't read the saved login any more, and you sign in again.
- Already have a refresh token? Set `sources.youtube.clients.settings.TV.refreshToken`. While it works, RustLink uses it and doesn't ask you to sign in.
- YouTube can limit a busy login for a while. Give `refreshToken` a list of several, and RustLink rests the limited one for 30 minutes and uses the next.

### YouTube cipher

Some YouTube links are scrambled, and a cipher service unscrambles them. It works without any setup: RustLink uses the public service in `sources.youtube.cipher.url`.

To depend on nobody else, run your own [yt-cipher](https://github.com/kikkia/yt-cipher) and set its address:

```sh
RUSTLINK_CIPHER_URL=http://localhost:8001
```

RustLink then asks yours first and uses the public one as a backup. It sends your service no password, so run it without `API_TOKEN` and where only RustLink can reach it. The cipher and the login are separate, and one doesn't replace the other.

## Sources

| Kind | Names |
| --- | --- |
| Music | YouTube, YouTube Music, Spotify, Apple Music, Deezer, Tidal, Amazon Music, SoundCloud, Qobuz, Pandora, JioSaavn, Gaana, Yandex Music, VK Music, NetEase, Anghami, Audiomack, Audius, Bandcamp, Mixcloud, Newgrounds, Last.fm, Shazam, Monochrome, Songlink, Eternal Box |
| Video and social | Twitch, Vimeo, Bilibili, Nico Nico, TikTok, Kwai, Instagram, Twitter, Reddit, Tumblr, Pinterest, Bluesky, Telegram |
| Speech | Flowery, Google, Lazypy, Piper |
| Other | HTTP links, local files, RSS and podcasts, iHeartRadio, Google Drive, Genius, Letras |

- Services that don't give out audio, such as Spotify and Apple Music, play a matching song from another source.
- Some sources need your own login or token, and some only work in certain countries. Set them in the config.
- Services change often. A source that worked yesterday can stop.

You are responsible for following each service's terms and the law where you live.

## Lyrics

`GET /v4/loadlyrics` asks these providers, and returns timed lines when one has them:

Musixmatch, LRCLIB, Unison, lrc.red, Deezer, Genius, YouTube captions, Yandex Music, Letras, Bilibili and Monochrome.

All are on except lrc.red. Turn one on or off with `lyrics.<name>.enabled`, for example `lyrics.lrcRed.enabled`.

## Filters

Equalizer, karaoke, timescale, tremolo, vibrato, distortion, rotation, channel mix, low pass, high pass, echo, chorus, compressor, flanger, phaser, phonograph, reverb, spatial and tesseract.

## API

The [Lavalink v4 API](https://lavalink.dev/api/) applies. These routes are extra:

| Route | What it does |
| --- | --- |
| `GET /v4/loadlyrics` | Lyrics, timed when the provider has them |
| `GET /v4/loadchapters` | Chapters of a video |
| `GET /v4/meaning` | What a song is about |
| `GET /v4/trackstream` | Direct audio link of a track |
| `GET`, `POST /v4/loadstream` | Audio of a track over HTTP, with filters |
| `GET /v4/connection` | Quality of the server's own connection |
| `GET /v4/metrics` | Prometheus metrics |
| `/v4/sessions/{id}/players/{guild}/mix` | Play a second sound over a song |
| `/v4/sessions/{id}/players/{guild}/sponsorblock` | Skip parts of a video |
| `/v4/sessions/{id}/groups` | Control several players at once |

Some of these are off until you turn them on in the config.

## Plugins

Plugins are JavaScript or TypeScript modules. They can add routes, sources and filters, and change what players do. List them under `plugins` in the config. They run inside RustLink, so Node.js isn't needed, but native Node.js modules don't work.

A plugin can do anything the server can. Only install ones you trust.

## Benchmarks

### RustLink and NodeLink

Both ran one after the other on the same server, with the same settings. The NodeLink here is a 3.10.0 development version from September 2026 with a few changes of our own. Newer versions may do better.

| | NodeLink | RustLink | |
| --- | ---: | ---: | --- |
| Start time | 0.8 to 1.2 s | 0.05 to 0.07 s | **about 15× faster** |
| Memory, idle | 281 to 291 MB | 25 to 26 MB | **11× less** |
| Memory, converting 8 songs at once | 424 to 447 MB | 45 to 46 MB | **9× less** |
| CPU, idle | 1.3 to 3.4% of a core | under 0.1% | **much less** |
| Track decode requests | about 600 per second | about 2,500 per second | **4× more** |
| Median wait for one | 11 to 12 ms | 2.3 to 2.5 ms | **5× faster** |
| CPU for a 3-minute Opus song | 8.1 s | 2.2 s | **3.7× less** |
| CPU for a 3-minute AAC song | 11.8 s | 15.3 s | 1.3× more |
| CPU for a 3-minute MP3 song | 6.3 s | 15.3 s | 2.4× more |

RustLink spends more on AAC and MP3 because it converts them to Discord's 48 kHz at the `best` setting. That is about 8% of one core for each song playing. With `playback.audio.resamplingQuality` set to `fastest`, the AAC song takes 3.9 s.

<details>
<summary>How this was measured</summary>

- 2027-01-01, on a virtual server with 6 cores.
- Three rounds each. Opus and AAC were run once.
- Memory is the proportional set size of all processes together.
- Requests: 3,000 calls to `/v4/decodetrack`, 8 at a time, with one client on the same machine. The client may have held RustLink back.
- Songs: 3 minutes of noise, turned into raw audio through `/v4/loadstream`. This doesn't include sending it to Discord.

</details>

### 50 songs at once

Measured on 2026-12-31 on one machine with 4 cores, two rounds. The music service and Discord were imitated on the same machine, so network delays are not included.

| RustLink | Result |
| --- | ---: |
| Idle memory | 24 to 27 MB |
| Memory with 50 songs playing | 99 to 100 MB |
| CPU with 50 songs playing | 97% of one core |
| First answer after start | 43 to 58 ms |
| First sound after a play request (median) | 10 to 14 ms |

## Troubleshooting

| What you see | What to do |
| --- | --- |
| `401` or `403` | The password is wrong or missing. It goes in the `Authorization` header, as it is. |
| The client can't connect | Check the address and port, and that SSL is off. In Docker, `localhost` inside your bot's container is the bot itself: put both in one network and use `rustlink:2333`. |
| `400` on the websocket | The client must send your bot's real user id. Connect after the bot is ready. |
| `404` on `/v4/trackstream` or `/v4/loadstream` | [Turn the route on](#use-it-in-a-web-app). |
| `429` | Too many requests from one address. Raise the limits under `rateLimit` and `dosProtection`. |
| A YouTube song doesn't play | YouTube blocks many server addresses. [Sign in to YouTube](#sign-in-to-youtube), or play from another source. |
| The bot joins but there is no sound | Check the bot's Speak permission, and that the server can send UDP. |

Still stuck? [Open an issue](https://github.com/ItzYourHacker/RustLink/issues) with the log lines around the problem. Remove passwords and tokens first.

## Contributing

Bug reports, tested clients and pull requests are welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) first, and the [code of conduct](CODE_OF_CONDUCT.md).

Found a security problem? Don't open an issue. See [SECURITY.md](SECURITY.md).

## Star history

If RustLink helps you, a star helps others find it.

<a href="https://star-history.com/#ItzYourHacker/RustLink&Date">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://api.star-history.com/svg?repos=ItzYourHacker/RustLink&type=Date&theme=dark">
    <img src="https://api.star-history.com/svg?repos=ItzYourHacker/RustLink&type=Date" alt="Star history of RustLink" width="600">
  </picture>
</a>

## Hire the developer

RustLink is made by **Kumar Manas**, a freelance full-stack developer in India. I build Discord bots, web apps, SaaS products and mobile apps, and I can set up or extend RustLink for you.

**[See my work](https://manas.page)** · **[Services](https://manas.page/services)** · **[Contact me](https://manas.page/contact)**

## License

[GPL-3.0](LICENSE) © 2026 Kumar Manas.

Inspired by [NodeLink](https://github.com/PerformanC/NodeLink) by PerformanC.

RustLink is not affiliated with Lavalink, Discord or any of the services above.
