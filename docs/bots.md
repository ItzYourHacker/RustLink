# Connect your bot

Any Lavalink v4 client works. Give it these three values:

| Setting | Value |
| --- | --- |
| Address | `localhost:2333` |
| Password | The one you set |
| Secure / SSL | Off |

Already on Lavalink v4? Change only these three. Keep the rest of your code.

## Examples

These are the complete bots from [examples](https://github.com/ItzYourHacker/RustLink/tree/main/examples). Each has `/play` and `/stop`.

=== "Shoukaku"

    ```js
    --8<-- "examples/shoukaku/index.js"
    ```

=== "lavalink-client"

    ```js
    --8<-- "examples/lavalink-client/index.js"
    ```

=== "lavalink.py"

    ```python
    --8<-- "examples/lavalink-py/main.py"
    ```

=== "Wavelink"

    ```python
    --8<-- "examples/wavelink/main.py"
    ```

## What your bot needs

- The `Guilds` and `GuildVoiceStates` intents.
- The Connect and Speak permissions in the voice channel.
- To connect to RustLink after the bot is ready. The client sends the bot's user id, and RustLink refuses the connection with `400` without it.

## Other libraries

The [README](https://github.com/ItzYourHacker/RustLink#client-libraries) lists clients for Python, JavaScript, Java, Kotlin, Go, .NET, C, Rust, Dart and Lua.
