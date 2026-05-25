# discord-deb-updater

Small Rust CLI for installing and updating Discord's official Linux `.deb`
without Flatpak or Snap.

It checks Discord's official download endpoint, follows the redirect to the
latest `.deb`, compares that version with the local `discord` package via
`dpkg`, downloads the package, verifies it with `dpkg-deb`, then installs it
with `apt`.

## Build

```sh
cargo build --release
sudo install -Dm755 target/release/discord-deb /usr/local/bin/discord-deb
```

## Usage

```sh
discord-deb status
discord-deb install -y
discord-deb update -y
discord-deb download -o ./discord.deb
```

With no subcommand, `discord-deb` defaults to `status`.

Use `--dry-run` to see the install command without changing the system:

```sh
discord-deb --dry-run -y update
```

## Automatic Updates

Install a systemd timer that runs `discord-deb update -y` as root:

```sh
discord-deb timer install
```

The default schedule is `daily`. You can pass any systemd `OnCalendar`
expression:

```sh
discord-deb timer install --on-calendar 'Mon..Fri 09:00'
```

Remove it with:

```sh
discord-deb timer uninstall
```

## Notes

- This targets Debian/Ubuntu-style systems with `dpkg`, `dpkg-deb`, `apt`, and
  `sudo`.
- `install` and `update` both install Discord when missing, update it when
  outdated, and do nothing when the installed package is current.
- The source URL defaults to Discord's official endpoint:
  `https://discord.com/api/download?platform=linux&format=deb`.
