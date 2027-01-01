# Troubleshooting

| What you see | What to do |
| --- | --- |
| `401` | The password is wrong or missing. It goes in the `Authorization` header, as it is. |
| `403` with `Forbidden` | Too many requests came from your address, and it is blocked for 5 minutes. [Exempt it](configuration.md#limits). |
| `429` | Too many requests. [Exempt the address](configuration.md#limits), or raise the limits under `rateLimit`. |
| The client can't connect | Check the address and port, and that SSL is off. In Docker, `localhost` inside your bot's container is the bot itself: put both in one network and use `rustlink:2333`. |
| `400` on the websocket | The client must send your bot's real user id. Connect after the bot is ready. |
| `404` on `/v4/trackstream` or `/v4/loadstream` | [Turn the route on](web-apps.md#turn-on-the-audio-routes). |
| RustLink stops with `Configuration validation failed` | `config.ts` is missing a setting. [Start from the full file](configuration.md#configts). |
| A YouTube song doesn't play | YouTube blocks many server addresses. [Sign in](youtube.md), or play from another source. |
| The bot joins but there is no sound | Check the bot's Speak permission, and that the server can send UDP. |
| The sound stops after the bot is moved to another channel | Update your client library. RustLink needs the new `channelId` in the voice update for Discord's voice encryption, and some versions keep sending the old one. |

## Get more detail

Set `RUSTLINK_LOGGING_LEVEL=debug` and restart. The log then shows every request and what each player does.

Still stuck? [Open an issue](https://github.com/ItzYourHacker/RustLink/issues) with the log lines around the problem. Remove passwords and tokens first.

Found a security problem? Don't open an issue. Follow [SECURITY.md](https://github.com/ItzYourHacker/RustLink/blob/main/SECURITY.md).
