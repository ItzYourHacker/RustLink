# Add RustLink to an application

Instructions for an AI coding agent working in a user's project. Follow them from top to bottom.

RustLink is a standalone audio server that speaks the Lavalink v4 protocol. It runs as its own process. The application talks to it over HTTP and, for Discord voice, a websocket. Never copy RustLink's source into the application.

## 1. Look before you write

Find out, from the project itself:

- the language, framework and package manager
- whether it is a Discord bot, a web app or something else
- whether it already uses a Lavalink client. If so, go straight to [Already on Lavalink](#already-on-lavalink)
- how it stores settings and secrets, and how it is started and deployed

Follow the project's existing style. Ask the user only when the project can't answer: for example, where the server will run.

## 2. Rules

- Read the address and password from the environment: `RUSTLINK_ADDRESS` (such as `localhost:2333`) and `RUSTLINK_PASSWORD`. Never write a real password into code, a commit or a log.
- Add both names, without values, to the project's example environment file. Make sure the real one is ignored by git.
- Only backend code may call RustLink. The password must never reach a browser or a mobile app.
- Use a maintained Lavalink v4 client for Discord. Don't write your own voice or websocket code.
- Use the client's current documentation for its API. Don't guess method names.
- Make the smallest change that works. Don't restructure the project.

## 3. Start a server

If the user has no server yet, offer Docker first:

```sh
git clone https://github.com/ItzYourHacker/RustLink.git
cd RustLink/examples/docker
cp .env.example .env
```

The user sets `RUSTLINK_PASSWORD` in `.env`, then:

```sh
docker compose up -d
```

The first start builds the server and takes several minutes. It then listens on `127.0.0.1:2333`. For other ways to run it, see [README.md](README.md#quick-start).

Check it before you go on. This must return JSON:

```sh
curl -H "Authorization: $RUSTLINK_PASSWORD" "http://$RUSTLINK_ADDRESS/v4/info"
```

If the application runs in Docker too, put both in one network and use the service name, such as `rustlink:2333`. Inside a container, `localhost` is the container itself.

## 4. Discord bot

Pick the client for the project's language. If it has several options, use the first that fits:

| Project | Client | Complete example |
| --- | --- | --- |
| discord.js | Shoukaku | [examples/shoukaku](examples/shoukaku) |
| discord.js, with a built-in queue | lavalink-client | [examples/lavalink-client](examples/lavalink-client) |
| discord.py | lavalink.py | [examples/lavalink-py](examples/lavalink-py) |
| discord.py, with a built-in queue | Wavelink | [examples/wavelink](examples/wavelink) |
| Anything else | See [Client libraries](README.md#client-libraries) | |

Read the matching example first, then fit it into the project.

- Connection: the address, the password as the client's `auth`, `password` or `authorization`, and SSL (`secure`) off.
- The bot needs the `Guilds` and `GuildVoiceStates` intents, and the Connect and Speak permissions.
- Create the client's connection once the bot's own user id is known. RustLink refuses the websocket with `400` if the id isn't 18 or 19 digits.
- Search with a prefix (`ytmsearch:song name`), or pass a link as it is.
- Handle these cases: the user isn't in a voice channel, nothing was found, the server is offline, and a song fails.

### Already on Lavalink

Change only the address, password and SSL setting of the existing node. Keep the rest of the code. It must be a Lavalink **v4** client; upgrade an older one first.

## 5. Web app or other backend

Two routes are off by default. The user turns them on in the server's environment and restarts it:

```sh
RUSTLINK_API_ENABLETRACKSTREAMENDPOINT=true
RUSTLINK_API_ENABLELOADSTREAMENDPOINT=true
```

With the Docker example, add them under `environment` in `compose.yaml`.

Every request needs the header `Authorization: <password>`, without `Bearer`. URL-encode every query value.

| Request | Answer |
| --- | --- |
| `GET /v4/loadtracks?identifier=ytmsearch:song name` | `{ "loadType": "search", "data": [track, ...] }` |
| `GET /v4/trackstream?encodedTrack=...` | `{ "url", "protocol", "format", ... }` |
| `GET /v4/loadstream?encodedTrack=...` | Raw 16-bit, 48 kHz stereo PCM. Also takes `position` in milliseconds and `volume`. |
| `GET /v4/loadlyrics?encodedTrack=...` | `{ "loadType": "lyrics", "data": { "synced", "lines": [{ "text", "time", "duration" }] } }` |

A track is `{ "encoded", "info": { "title", "author", "length", "uri", "artworkUrl", "isrc", "sourceName", ... } }`. `length` is in milliseconds. Pass `encoded` on unchanged.

Handle every `loadType` of `/v4/loadtracks`:

| `loadType` | `data` |
| --- | --- |
| `search` | A list of tracks |
| `track` | One track |
| `playlist` | `{ "info": { "name" }, "tracks": [...] }` |
| `empty` | Nothing was found |
| `error` | `{ "message", ... }` |

Build it like this:

1. A search route in the application's backend that calls `/v4/loadtracks` and returns only the fields the page needs.
2. An audio route in the backend that calls `/v4/trackstream`, fetches `url` and passes the bytes on. Forward the browser's `Range` header and return the same status, `Content-Range`, `Content-Length` and `Content-Type`, so seeking works.
3. A normal `<audio>` element that points at the audio route.

- Fetch `url` from the same machine as RustLink where you can. Many links work only from the address that asked for them, and they expire. On `403` or `410`, ask `/v4/trackstream` again with `&refresh=true`, once.
- Pass `url` on only when `protocol` is `http` or `https`. For anything else, such as `hls` or `sabr`, use `/v4/loadstream`.
- Deezer files behind `url` are encrypted. Use `/v4/loadstream` for them.
- `<audio>` can't play raw PCM. Encode what `/v4/loadstream` sends first, for example to MP3 or Opus with ffmpeg: `-f s16le -ar 48000 -ac 2 -i pipe:0`.
- Protect both routes with the application's own login or rate limits, so strangers can't use the server.

## 6. Prove it works

Run these, and show the user the results:

1. `/v4/info` answers with the application's own settings.
2. A search through the application returns songs.
3. **Bot:** it joins a voice channel and a song can be heard. Only the user can confirm the sound, so ask them to.
   **Web app:** the audio route returns `200` or `206` with bytes, and the page plays and seeks.
4. A wrong password and a stopped server give a clear message, not a crash.
5. The project's own tests and linter still pass.

Then tell the user which files changed, which settings they must fill in, and what you couldn't test.

## When something fails

| What you see | Cause |
| --- | --- |
| `401` | Wrong or missing password |
| `400` on the websocket | The bot's user id or the client's name is missing. Connect after the bot is ready. |
| `404` on `trackstream` or `loadstream` | The route is off. See step 5. |
| `429` | Too many requests. Raise `rateLimit` or `dosProtection` in the server's config. |
| Joins, but no sound | The Speak permission is missing, or the server can't send UDP |
