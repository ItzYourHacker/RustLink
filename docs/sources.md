# Sources and search

Ask `GET /v4/loadtracks?identifier=...` for songs. The identifier can be:

| Identifier | What happens |
| --- | --- |
| A link | RustLink loads that song, album or playlist |
| `prefix:words`, such as `ytmsearch:song name` | Searches one source |
| `search:words` | Searches the sources in `search.unifiedSources` together |
| `isrc:code` | Looks up the recording code on the first source in `search.defaultSource` |
| Just words | Searches the first source in `search.defaultSource` |

URL-encode the identifier when you call the route yourself. Your bot's client does it for you.

Some sources can also search for something other than songs. Put the kind after the prefix: `spsearch:album:name`. The kinds are `track`, `album`, `artist`, `playlist` and `channel`.

## Search prefixes

| Source | Prefixes |
| --- | --- |
| YouTube | `ytsearch` |
| YouTube Music | `ytmsearch` |
| Spotify | `spsearch` |
| Apple Music | `amsearch` |
| Deezer | `dzsearch`, `dzisrc` for a recording code |
| Tidal | `tdsearch` |
| Amazon Music | `azsearch` |
| SoundCloud | `scsearch` |
| Qobuz | `qbsearch`, `qbisrc` for a recording code |
| Pandora | `pdsearch` |
| JioSaavn | `jssearch` |
| Gaana | `gnsearch`, `gaanasearch` |
| Yandex Music | `ymsearch` |
| VK Music | `vksearch` |
| NetEase | `ntsearch` |
| Anghami | `agsearch` |
| Audiomack | `admsearch` |
| Audius | `ausearch` |
| Bandcamp | `bcsearch` |
| Mixcloud | `mcsearch` |
| Last.fm | `lfsearch` |
| Shazam | `shsearch`, `szsearch` |
| Songlink | `slsearch` |
| Letras | `lmsearch` |
| Eternal Box | `ebox`, `jukebox` |
| Bilibili | `bilisearch` |
| Nico Nico | `ncsearch` |
| Bluesky | `bksearch` |
| iHeartRadio | `ihsearch` |
| Google Drive | `gdsearch` |
| Flowery (speech) | `ftts` |
| Google (speech) | `gtts`, `speak`, `tts` |
| Lazypy (speech) | `lazytts` |
| Piper (speech) | `pipertts` |

Every other source in the [README](https://github.com/ItzYourHacker/RustLink#sources) works with links.

- Anghami, Piper and Monochrome are off by default. Turn them on with `sources.<name>.enabled`.
- Services that don't give out audio, such as Spotify and Apple Music, play a matching song from another source.
- Some sources need your own login. See [Logins](configuration.md#logins).

## Local files

Put them in the folder set by `sources.local.basePath`, which is `./local-music/` by default. Then search for the path, such as `local:album/song.flac`.

## Answers

Every answer has a `loadType`:

| `loadType` | `data` |
| --- | --- |
| `search` | A list of tracks |
| `track` | One track |
| `playlist` | `{ "info": { "name": "..." }, "tracks": [...] }` |
| `empty` | Nothing was found |
| `error` | `{ "message": "...", ... }` |
