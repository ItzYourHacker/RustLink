# Install

You need Docker, or Rust to build RustLink yourself.

## Docker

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

If your bot runs in Docker too, put both in one network and use `rustlink:2333`. Inside a container, `localhost` is the container itself.

## From source

You need [Rust](https://rustup.rs), CMake and a C compiler.

```sh
git clone https://github.com/ItzYourHacker/RustLink.git
cd RustLink
cargo build --release
RUSTLINK_SERVER_PASSWORD=change-me ./target/release/rustlink
```

RustLink then listens on port 2333 on every address of the machine. To keep it private, also set `RUSTLINK_SERVER_HOST=127.0.0.1`.

## Linux service

Build it from source first. Then, from the root of the repository:

```sh
sudo install -m 755 target/release/rustlink /usr/local/bin/rustlink
sudo install -m 600 examples/systemd/rustlink.env.example /etc/rustlink.env
sudo install -m 644 examples/systemd/rustlink.service /etc/systemd/system/rustlink.service
```

Set the password in `/etc/rustlink.env`, then start it:

```sh
sudo systemctl daemon-reload
sudo systemctl enable --now rustlink
```

Read its log with `journalctl -u rustlink -f`.

## Check that it works

Use your own password:

```sh
curl -H "Authorization: change-me" http://localhost:2333/v4/info
curl -H "Authorization: change-me" "http://localhost:2333/v4/loadtracks?identifier=ytmsearch:never%20gonna%20give%20you%20up"
```

The first answers with the server's details, the second with a list of songs.
