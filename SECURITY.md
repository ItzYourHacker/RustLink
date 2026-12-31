# Security

## Report a problem

Please don't open a public issue. Use [private vulnerability reporting](https://github.com/ItzYourHacker/RustLink/security/advisories/new), which only the maintainer can see.

Say what happens, how to reproduce it, and which version you used. Leave out real passwords and tokens.

## Supported versions

Only the latest version on `main` gets fixes.

## Run it safely

- Change the default password. Anyone who has it controls your players and can make the server open links.
- Don't put the port on the internet. Listen on `127.0.0.1`, or let only your bot's address through the firewall.
- RustLink speaks plain HTTP. Between machines, use a VPN or a proxy with TLS.
- Keep logins out of `config.ts`. Use environment variables, in a file only the service can read.
- The local file source is on and reads `./local-music/`. Turn it off if you don't use it.
- Run it as its own user, not root. The [systemd unit](examples/systemd/rustlink.service) and the Docker image do.
- Plugins can do anything the server can. Read them before you install them.

## Worth reporting

- Reaching a route or socket without the password.
- Reading files, or reaching private addresses, in ways the config should prevent.
- Logins or tokens showing up in logs or answers.
- A request or audio file that crashes the server or uses unlimited memory.
