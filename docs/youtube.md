# YouTube login and cipher

## Sign in to YouTube

YouTube blocks many servers until they are signed in. You do this once:

1. Start RustLink with `RUSTLINK_SOURCES_YOUTUBE_GETOAUTHTOKEN=true`. For Docker, add it under `environment` in `compose.yaml`.
2. The log shows a link and a code. Open the link in any browser, enter the code, and sign in with a spare Google account.
3. Done. RustLink uses the login right away, saves it, and renews it by itself. No restart, and nothing to copy.

You can leave the setting on: RustLink asks again only if the login stops working.

- The login is saved encrypted in `.cache`, in the folder RustLink runs in. Keep that folder. The Docker example keeps it in a volume.
- If you change `server.password`, RustLink can't read the saved login any more, and you sign in again.

## Use a refresh token you already have

```sh
RUSTLINK_SOURCES_YOUTUBE_CLIENTS_SETTINGS_TV_REFRESHTOKEN=your-token
```

While it works, RustLink uses it and doesn't ask you to sign in.

YouTube can limit a busy login for a while. Give several tokens, separated by commas, and RustLink rests the limited one for 30 minutes and uses the next.

## Cipher

Some YouTube links are scrambled, and a cipher service unscrambles them. It works without any setup: RustLink uses the public service in `sources.youtube.cipher.url`.

To depend on nobody else, run your own [yt-cipher](https://github.com/kikkia/yt-cipher) and set its address:

```sh
RUSTLINK_CIPHER_URL=http://localhost:8001
```

RustLink then asks yours first and uses the public one as a backup. It sends your service no password, so run it without `API_TOKEN` and where only RustLink can reach it.

The cipher and the login are separate, and one doesn't replace the other.
