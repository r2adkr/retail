# retail

[![ci](https://github.com/r2adkr/retail/actions/workflows/ci.yml/badge.svg)](https://github.com/r2adkr/retail/actions/workflows/ci.yml)
[![license](https://img.shields.io/badge/license-Apache--2.0-blue)](LICENSE)

A self-hosted mesh VPN. Your devices reach each other directly over WireGuard, from any network, through a server you run yourself: on one of your own devices or on a small VPS.

| Tray | Server window | Saved servers |
|---|---|---|
| ![Tray popup](docs/img/tray-connected-dark.png) | ![Server window](docs/img/server-running-light.png) | ![Saved servers](docs/img/settings-servers-light.png) |

## Features

- **Direct connections** through NATs (STUN and hole punching, IPv4 and IPv6), with an automatic relay over HTTPS when no direct path exists.
- **Gets through restrictive networks**: blocked UDP, TLS-inspecting firewalls, company proxies (with Windows sign-in), CDNs, NAT64, and REALITY camouflage.
- **No separate server to install**: any device hosts the network from the tray app. Invite others with a code, a QR code, or an installer that joins on its own.
- **Works behind CGNAT** with a helper node (any member device that other networks can reach, or a VPS), or with no other machine at all through an opt-in Cloudflare quick tunnel.
- **MagicDNS**: reach devices by name, such as `nas.retail.internal`.
- **Android app** with the same connections as on a computer: direct paths, the relay, files and exit nodes.
- **iPhone** (and any other phone) through the official WireGuard app: scan a QR code from the main app or `retail server phone NAME --group mine`. The hosting device must be reachable over UDP.
- **Groups** say what each device may do: your own reach everything, a friend's only what you allow. Access rules, by device, tag or port, narrow that further.
- **Terminals over SSH** without passwords or keys to set up: turn them on for a device once, and its user is asked the first time another one wants in.
- **Subnet routes**: reach a whole LAN (printers, NAS, cameras) through one device in it.
- **Lost devices** are cut off with one click; device keys can expire, and devices gone for long are cleaned up.
- **Encrypted server backups** to restore or move the server; devices keep their addresses and names.
- **Exit nodes**, several saved networks per device, and automatic updates.
- **Small and fast**: about 12 MB of memory, faster than wireguard-go in our [measurements](docs/DESIGN.md), and builds for Raspberry Pi and other ARM machines.
- Desktop app for Windows, macOS (Apple silicon and Intel) and Linux in English, Korean, Japanese, Chinese and Spanish, plus a CLI and a terminal UI.

## Install

Download the installer for your system from [Releases](https://github.com/r2adkr/retail/releases). It is one file that installs everything: the daemon `retaild` (runs as administrator/root, and is the server when the device hosts), the tray / menu bar app, and the `retail` CLI with `retail tui`.

| System | Installer |
|---|---|
| Windows | `retail-setup-windows-x86_64.exe` |
| macOS (Apple silicon and Intel) | Open `retail-setup-macos.dmg`, then open **Install retail** |
| Ubuntu, Debian (PC) | `retail-setup-linux-x86_64.deb` |
| Ubuntu, Debian on 64-bit ARM (Raspberry Pi 3/4/5) | `retail-setup-linux-aarch64.deb` |
| 32-bit ARM (Raspberry Pi OS 32-bit) | `retail-setup-linux-arm.deb` |
| Android 10 or later | `retail-android.apk` |

The larger files without `setup` in their names hold the same programs uncompressed. Versions before 1.3.2 update themselves from those; you don't need them.

**Windows and macOS**: run it (on macOS, drag retail onto Applications in the disk image and open it there, or open it right in the image). A short setup in retail's own look installs everything (Windows asks for administrator rights as it opens, macOS for your password) and offers to join a network with an invite code, or skip and join later from the tray icon. It ends by showing where retail's icon lives. retail then appears with your other apps (the Start menu, Applications, the app menu on Linux): opening it shows retail's main window with your devices, while a click on its icon shows the small popup. On Windows, Settings → Installed apps removes it. The installers are not code-signed yet, so Windows asks to confirm (**More info → Run anyway**) and macOS wants **right-click → Open** the first time.

**Ubuntu and Debian**: open the `.deb` (App Center installs it), then open **retail** from the app menu and paste an invite code. Administrators of the computer (the `sudo` group) may control retail from the tray app.

**Android**: open `retail-android.apk` on the phone and allow installing from that source, since it is not in Google Play. Then paste or share an invite code to retail and allow the VPN. See [Phones](docs/SELF-HOSTING.md#phones).

**Any Linux, or from a terminal** (also macOS):

```sh
curl -fsSL https://raw.githubusercontent.com/r2adkr/retail/main/scripts/install.sh | sh                       # install
curl -fsSL https://raw.githubusercontent.com/r2adkr/retail/main/scripts/install.sh | sh -s -- --invite <code>  # and join a network
```

Running a newer installer over an installed retail updates it, though installed devices also update themselves. An older installer (since 1.4) installs the newest version where the computer is online, and never puts an older one over a newer one; `--no-update` has it install its own version.

**Joining later**: paste an invite code in the tray app (or `retail up --invite <code>`). Or use an installer from your network's server, which also joins: on the server, create an invite and save the installer for the other person's system from its ⋯ menu (in the server window or the web admin page).

**Server without a screen** (Linux VPS, Raspberry Pi), one command:

```sh
curl -fsSL https://raw.githubusercontent.com/r2adkr/retail/main/scripts/install.sh | sh -s -- --server
```

It installs retail, starts it at boot, starts a server that does not join its own network and prints the first invite. Or run the server image:

```sh
docker run -d -p 443:443 -p 80:80 -p 3478:3478/udp -v retail-data:/data ghcr.io/r2adkr/retail
```

See [Self-hosting](docs/SELF-HOSTING.md) for both.

## Quick start

On the device that will be the server, in the app: **Manage server → Open server** (in the tray popup, under ⚙), then **Create invite**, where you choose the groups of the device that joins: **My devices** for your own (full access), **Guests** or a group you made for anyone else's. Or:

```sh
retail server start
retail server invite --group mine     # for a device of your own; --group guests for a friend's
```

On the other devices, paste the code in **⚙ → Settings** and click **Connect**. Or:

```sh
retail up --invite retail1.…
retail status            # devices, paths and names
retail tui               # the same in a terminal UI
```

Then, for example:

```sh
retail set --advertise-exit-node                                      # offer this device as the way to the internet
retail set --exit-node <device>                                       # send internet traffic through another device
retail send <device> photo.jpg                                        # send files or folders; its user is asked first
retail files accept                                                   # take what others want to send this device
retail ssh <device>                                                   # a terminal there, once it has `retail ssh-access on`
retail server groups set guests --reach nas --files on                # what guests may do
retail server acl allow --from '*' --to tag:server --ports tcp:443    # access rules, which narrow what groups allow
retail server helper-device <device>                                  # helper node behind CGNAT
retail server tunnel on                                               # or a Cloudflare tunnel, no other machine
retail set --advertise-routes 192.168.1.0/24                          # route this LAN (then: retail server routes <device>)
retail server backup retail-server.retail-backup                      # encrypted backup of the server
retail server installer Family windows                                # an installer with that invite inside
retail server web                                                     # open the web admin page
```

`retail --help` lists every command. Commands that change things need the local API token: on Windows any signed-in user, on Linux root or the `retail` group, on macOS administrators.

**AI agents** such as Claude Code or Codex can use retail too: `retail agent` prints a short guide for them, and `retail --help` and error messages point to it. Mention retail once ("build this on my PC with retail"). They act with your permissions.

## Documentation

- [Self-hosting](docs/SELF-HOSTING.md): servers, helper nodes, CDN and REALITY, groups and access rules, subnet routes, backups, updates
- [Design](docs/DESIGN.md): how it works, security model, performance, known limitations
- [Development](docs/DEVELOPMENT.md): building, tests, releases

## Notes

- retail defaults to `100.64.0.0/10`. If another VPN uses that range, choose an unused private IPv4 range in the server's web settings. Update all devices before changing an existing network's range.
- The programs are not code-signed yet, so Windows SmartScreen and macOS Gatekeeper may warn on first launch. There is no iPhone app; iPhones use the WireGuard app.

## Contributing

Contributions are welcome, big or small: bug reports, testing on networks and devices we haven't tried, translations, docs and code. Open an [issue](https://github.com/r2adkr/retail/issues) to report a problem or discuss an idea, or send a pull request. [Development](docs/DEVELOPMENT.md) explains how to build and test.

## License

[Apache-2.0](LICENSE). The vendored [boringtun](vendor/boringtun) is BSD-3-Clause.
