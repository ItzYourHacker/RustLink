# Examples

Each folder is a complete, small project. Start RustLink first, then create a bot in the [Discord Developer Portal](https://discord.com/developers/applications) and invite it with the `bot` and `applications.commands` scopes, and the Connect and Speak permissions.

In the folder you want, copy `.env.example` to `.env` and fill it in:

| Name | Value |
| --- | --- |
| `DISCORD_TOKEN` | Your bot's token. Never share or commit it. |
| `RUSTLINK_ADDRESS` | Host and port, such as `localhost:2333` |
| `RUSTLINK_PASSWORD` | The server's password |

## shoukaku, lavalink-client

Needs Node.js 22 or newer.

```sh
npm install
npm start
```

## lavalink-py, wavelink

Needs Python 3.10 or newer.

```sh
python -m venv .venv
. .venv/bin/activate
pip install -r requirements.txt
set -a; . ./.env; set +a
python main.py
```

## rest

```sh
RUSTLINK_PASSWORD=change-me sh search.sh 'ytmsearch:song name'
```

## docker

Builds the server and starts it on `127.0.0.1:2333`. The first build takes several minutes.

```sh
docker compose up -d
```

## systemd

```sh
sudo install -m 755 target/release/rustlink /usr/local/bin/rustlink
sudo install -m 600 examples/systemd/rustlink.env.example /etc/rustlink.env
sudo install -m 644 examples/systemd/rustlink.service /etc/systemd/system/rustlink.service
```

Set the password in `/etc/rustlink.env`, then:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now rustlink
```

Run the first three commands from the root of this repository.
