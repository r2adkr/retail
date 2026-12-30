# Running your own network

retail has no separate server program. One device acts as the network's server, and other devices join with an invite code. The server registers devices, hands out addresses and passes connection details around; the traffic itself goes straight between devices. Only pairs of devices that cannot reach each other directly relay through the server's port 443.

## On a home PC (one button)

1. Open the server window: the gear at the bottom right of the tray popup → **Manage server**.
2. Click **Open server**. This device becomes the server and the first device of the new network.
   - If this device was in another network, it moves to the new one. The window says so beforehand.
3. **Create invite** makes a **Multi-device** invite (named, reusable) or a **One-time** one, and shows its code and QR code. It asks which groups the devices that join go in: **My devices** for your own, which gives full access, **Guests** or a group you made for anyone else's (see [Groups](#groups-what-each-device-may-do)). Paste the code into the other device's Settings (click the device's name at the top, then **Change server** → **+ Add server**), or send an installer: the ⋯ menu of a multi-device invite saves one for Windows, Linux or macOS to your Downloads folder.
   - A one-time invite works once and expires after 24 hours. The code carries the server address, the fingerprint of the server certificate's key and an auth key, so there is no domain or certificate to set up.

The CLI does the same:

```sh
retail server start            # start the server (this device joins too)
retail server invite -g mine   # print an invite code for a device of your own (--reusable: many uses, --name: a named invite)
retail server invite -g guests # the same for someone else's device
retail server groups           # groups, who is in them and what they allow
retail server web              # open the web admin page
retail server status           # addresses, router state, devices, invites
retail server remove <device>  # remove a device (--revoke-invite: and the invite it joined with)
retail server admin <device>   # let that device manage this server (--off: no longer)
retail server range <CIDR>     # change the addresses devices get
retail server installer <invite> windows   # save an installer with a named invite inside
retail server programs         # the programs installers are made of (fetch, add)
retail server backup <file>    # save the server's data, encrypted with a passphrase
retail server stop             # stop (registrations stay and resume on the next start)
```

Other devices join with `retail up --invite retail1.…`.

## Web admin page and installers

**Manage on the web** in the server window (or `retail server web`) opens the admin page in the browser. It turns the server on and off and manages invites and devices. It follows the browser's language (English, Korean, Japanese, Simplified Chinese or Spanish).

- **Where it opens**: only on the server PC, and on devices given **Allow managing from this device** in the ⋯ menu of the device list (while connected to retail, at `http://<the server's VPN address>:41180`). It is never open to the internet. One of the device's groups must let it connect to the server PC. Such a device can manage everything but backups, letting in more devices to manage, and the program files for installers: those are done on the server PC.
  - On the server PC you get in with a sign-in link that works once, within 2 minutes (other programs on the same PC cannot get in without one).
  - Allowed devices need no sign-in, since retail (WireGuard) vouches for their address.
  - They can also manage the network in the main app: **Manage server** there shows it. A device that hosts a network of its own chooses between the two at the top left.
  - A server-only VPS (`--no-join`) is not a member of the network, so its page opens only on the VPS itself. Use SSH port forwarding to see it from elsewhere (`ssh -L 41180:127.0.0.1:41180 vps`).
- **Create invite**: one dialog for both kinds, **Multi-device** (a named, reusable invite) and **One-time** (24 hours, one device). Choose at least one group for the devices that join; none is chosen beforehand. All invites show in one list; a one-time invite's code is shown only when it is created.
- **Multi-device invites**: keep as many named, reusable invites as you like, such as "Family" and "Work". Expire one at any time; **New code** voids only that invite's old code (and the installers that carry it). Devices that already joined stay. An invite is for 100 devices at most, and a new code keeps counting them: remove some, or make an invite with another name. CLI: `retail server invite --name Family --group <group> [--hours N]`, `retail server code <id>`, `retail server revoke <id>`.
  - A new code keeps the invite's groups. **Change groups…** in its ⋯ menu (`retail server groups invite <id> <group>…`) changes them for devices that join from then on; those that joined already stay in theirs.
  - **Remove its devices…** in an invite's ⋯ menu expires the invite and removes every device that joined with it, those of its earlier codes included. It lists them first, and a device can be unticked to stay. A device that joins while the list is open is removed too. The server's own device and the one the page is open on always stay. CLI: `retail server remove-invited <id>` lists them, `--yes` removes them, `--keep <device>` leaves one out. An invite that was only expired no longer knows its devices, so use this instead of **Expire** when they should go too.
  - So that installers can be made again later, a named invite's code is kept in the server's data folder (readable by administrators only). One-time invites are kept as hashes only.
- **Installers**: every multi-device invite has a **Download ▾** menu with Windows, Linux and macOS. Hand the one file to the other person, who only has to run it. It asks for administrator rights once, installs the programs, registers the daemon to start at boot (Windows Task Scheduler, Linux systemd, macOS launchd), joins with the invite and opens the tray app. If a newer version of retail is out by then, it installs that one, so an installer can be kept and used later (as long as its invite works).
  - The server makes the file on the spot by appending the invite to a prebuilt client. Nothing is compiled. The first download after an update takes a little longer: the server compresses the programs and keeps the compressed copies in `clients/.packed/` for the next ones.
  - For the server's own system it uses the programs installed on the server (on Windows `wintun.dll` must sit in the same folder). For other systems the server downloads that system's official installer of its own version from [GitHub Releases](https://github.com/r2adkr/retail/releases) the first time, checks it against `SHA256SUMS` and keeps the programs from it until the server itself is updated, when it fetches the new version's (`RETAIL_RELEASES` changes the address; an empty value turns this off). A server that cannot reach GitHub can take the files through **upload files…** in the download menu: `retail-tray`, `retaild` and `retail` for that system (on Windows the `.exe` files and `wintun.dll`). The server checks that each is an executable for that system (PE, ELF, Mach-O). To place them by hand, put the same files in `clients/<os>-<arch>/` under retaild's state folder (`/var/lib/retail/clients/windows-x86_64/` on Linux, `C:\ProgramData\retail\clients\linux-x86_64\` on Windows, and so on), with a file named `.version` holding the server's version (`retail --version`); without it the server fetches the official ones instead, unless fetching is turned off.
  - An installer carries a reusable invite, so do not pass it around freely. If one leaks, use ⋯ → **New code** on that invite.
  - retail is not code-signed yet, so Windows SmartScreen or macOS Gatekeeper may warn.
  - On a device that already belongs to another network, the installer asks whether to switch. On yes the device leaves its current network cleanly, keeps it in its server list (Settings → the device's name → **Change server** switches back) and joins this one. To remove retail: run the installed `retail-tray --uninstall` (as administrator).

### VPN address range

Open **Connection → VPN address range** in the main app or on the web admin page (or use `retail server range`) to use the default `100.64.0.0/10` or a private IPv4 range such as `10.87.0.0/24`. Choose a range that does not overlap a local network, advertised subnet, or another VPN used by participating devices.

Update every device before changing an existing network. Updated devices reconnect with the selected range and keep their registrations, names, and invites. Update bookmarks and access rules outside retail that use the old IP addresses. If the web settings were open over the mesh, use the server device to reopen them during the change.

### Reaching the server from outside

When the server starts, retail **opens ports on the router automatically with PCP or NAT-PMP, falling back to UPnP** (TCP 443 and 80, UDP 3478, UDP 41641), and a second TCP port picked at random once per server (20000–31999), for providers that block 80 and 443 coming in and routers that keep 443 for themselves. Invites name the public address on both TCP ports and devices try them at once. The router ports row of the server window shows the result. A router that opens nothing still tells its public address, which invites then name too: forward the same port numbers by hand and devices on other networks can join. On Windows it also adds firewall rules that apply only to retaild, and removes them when the server stops.

- If the router does not support automatic port opening, the server window explains how to forward the ports by hand.
- If the router's external address is private (carrier-grade NAT, or two routers in a row), the window warns that the server cannot be reached from outside. Devices on the same network can still join, and devices outside can join through the **internet tunnel** or a **helper node** (below).
- If your public IP changes, give a dynamic DNS name with `retail server start --domain myhome.example.net`. Invite codes then carry that name instead of the IP.

## On a VPS or in Docker

On a server without a screen, everything works from the command line. One command installs retail from the newest release (checked against its `SHA256SUMS`), starts it at boot, starts a server that does not join its own network and prints the first invite, for your own first device (full access):

```sh
curl -fsSL https://raw.githubusercontent.com/r2adkr/retail/main/scripts/install.sh | sh -s -- --server
retail server invite --group mine           # more devices of your own; --group guests for others'
retail server groups                        # what each group allows; also retail server status, acl, tag, helper-device …
retail tui                                  # the same in a full-screen terminal view
sudo retaild uninstall                      # removes the service and programs (the server data stays)
```

On Debian and Ubuntu the script installs the release's `.deb` with apt (`sudo apt install ./retail-setup-linux-x86_64.deb` does the same by hand, and `sudo apt remove retail` removes it); elsewhere it takes the installer out of the package and runs it. Either way the programs go to `/usr/local/bin` and the daemon is registered with systemd. On macOS they go to `/Library/retail/bin`, which only root can change, with links in `/usr/local/bin`, and launchd runs the daemon. `retaild install --server` starts the server on an installed device; `--port` and `--domain` set the server's port and a name for invites.

On a machine with less than 1 GB of memory the daemon picks its smallest buffers by itself (about 9 MB); `retail set --memory-limit` overrides it. The web admin page is on the server's loopback: `ssh -L 41180:127.0.0.1:41180 server`, then open the link `retail server web --print` prints there.

Docker: every release publishes a server image for 64-bit Intel and ARM, `ghcr.io/r2adkr/retail` (tags `latest` and the version, such as `1.0.0`).

```sh
docker run -d --name retail-server --restart unless-stopped   -p 443:443/tcp -p 80:80/tcp -p 3478:3478/udp   -v retail-data:/data --cap-drop ALL --cap-add NET_BIND_SERVICE   ghcr.io/r2adkr/retail
docker exec retail-server retail server invite --group mine --yes
```

This invites a device of your own, with full access. Use `--group guests`, or a group you made, for anyone else's. `--yes` answers the question that `mine` asks in a terminal.

Or with Compose, which also takes settings from an `.env` file (domain, CDN, helper):

```sh
cp packaging/docker/example.env packaging/docker/.env
docker compose -f packaging/docker/compose.yml up -d
docker compose -f packaging/docker/compose.yml exec retail-server retail server invite --group mine
```

Ports to open: TCP 443 (registration, control, relay), TCP 80 (tunnels from networks that allow only web traffic), UDP 3478 (STUN). `packaging/docker/Dockerfile` builds the same image from source.

## REALITY for networks that block the server

For company, school or national firewalls that block TLS to the server by its name or by the shape of the handshake. With it on, devices connect over plain HTTPS as usual and, after two failures in a row, connect with **TLS that looks like a connection to another, allowed website**.

```sh
retail server start --reality www.example.com     # look like that website
retail server start --reality off                 # turn it off
```

- Invite codes made after turning it on carry the setting. Devices that already joined use it after joining again with a new invite.
- A connection to the server's address that is not one of our devices (a firewall's probe, say) is passed through to the real website, so the prober sees the real website.
- It does not help against a block of the server's IP itself.
- The clocks of the server and the devices must agree within 2 minutes.
- The chosen website must offer HTTPS (TLS 1.3) and be reachable from the server.
- Devices try plain HTTPS and REALITY 1.5 seconds apart, so even on a blocking network they connect within seconds.

## A server nobody outside can reach: internet tunnel

Behind carrier-grade NAT, or behind a router that says it opened the ports but lets nothing in, turn on the **internet tunnel**: the **Turn on** switch on the *Internet tunnel* row of the server window, the web admin page, or

```sh
retail server tunnel on              # off turns it off; retail server start --tunnel does it at start
```

retail then runs Cloudflare's `cloudflared` beside the server, which opens a free *quick tunnel* (an `https://….trycloudflare.com` address) from the inside out, so no router port is needed. Invite codes carry that address, and devices use it like a CDN address (below) when nothing else works: inside it they check the server's certificate again, so Cloudflare passes the traffic through without being able to read it. Device-to-device traffic still goes directly between the devices whenever their networks allow it; while the tunnel is up, devices learn their public addresses from Cloudflare's STUN server for that.

- **The first time** it downloads cloudflared (about 20 to 55 MB, by system) from Cloudflare's GitHub releases, checks it against the checksum built into retail, and keeps it in the state folder (`tunnel/`). It takes some tens of MB of memory while it runs.
- **The address changes** when the server's computer restarts or the tunnel is lost and started again. Devices that also reach the server another way (the same network, IPv6, a helper node) learn the new address by themselves. So do devices with a direct connection to the server's computer (shown as *direct* in the tray): they find the server through it, at that computer's retail address. Others lose it: make a new invite code and paste it on them (Settings, or `retail up --invite`). They stay the same devices, with their addresses and names. Invite codes made before carry the old address.
- **Updates** of retail usually keep the address: cloudflared keeps running and the next retaild takes it over. On Linux this needs the service settings of 1.0.1 or later, which installing the 1.0.1 package (or a later one) once puts in place; an installation updated only automatically from 1.0.0 gets a new address at each update.
- **Limits**: quick tunnels are Cloudflare's free service for testing, with no uptime promise and at most 200 requests in flight at once; this is plenty for the control connection of a household's devices, and relayed data (when two devices cannot connect directly) goes through it more slowly than over a direct connection. For a network you depend on, prefer a helper node, a VPS, or a CDN address on your own domain.
- It needs outgoing connections to Cloudflare (port 7844, UDP or TCP). Networks that block those show the error on the tunnel row.

## A server behind CGNAT: helper node

At a home behind carrier-grade NAT (the provider shares one public address among customers), opening router ports does not let anyone in from outside; the server window and web admin page say so. A **helper node** that other networks can reach solves this. It only passes connections through to the server: it cannot read them and stores no network data.

- **A member device**: if a device already in the network can be reached from the internet (one with a public address, or behind a router that opens ports automatically), open the device list in the main app or on the web admin page, then that device's ⋯ menu → **Use as helper node** (or `retail server helper-device <device>`). The server asks the device over its control connection; once its user allows it there, the device listens, opens its router's ports, and sends back its helper code. Invite codes made afterwards lead with its address. It stops when you turn it off or the device goes offline.
- **A VPS** (below), when no member can be reached.
- **IPv6**: if the server has a global IPv6 address, invites carry it ahead of the local addresses, so devices with IPv6 often connect directly. The router must let inbound IPv6 through to the server.

```sh
# On the VPS (with retaild installed)
retail helper start                  # prints a code (retailh1.…); comes back after a reboot
retail helper start --public vps.example.com   # when it cannot tell its own address

# On the home server device
retail server start --helper retailh1.…
retail server invite --group mine    # invite codes now carry the helper's address
```

Ports to open on the VPS: TCP 443 and 80, UDP 3478. In Docker, turn it on with `retaild --helper` (`RETAIL_HELPER=1`); `docker compose -f packaging/docker/compose.yml exec retail-server retail helper status` prints the code. retaild does not write it to its log.

## Networks that block the server's address: CDN

If the server's IP itself is blocked, or only web (HTTPS) traffic gets out, connect a domain to a CDN such as Cloudflare, have it forward to port 443 of the server (or of the helper node), and give that address to the server. The CDN must accept the server's self-signed certificate (Cloudflare's "Full (strict)" does not).

```sh
retail server start --front https://vpn.example.com     # repeat for several; --front off clears them
```

Devices use a tunnel through the CDN when nothing else works. Inside it they check the server certificate again, so the CDN cannot read the traffic either.

## Networks that go through a proxy (companies, schools)

Devices follow the system proxy settings on their own (on Windows the tray app passes the signed-in user's settings and PAC file to the daemon). When a proxy on Windows asks for a domain sign-in, the signed-in account authenticates automatically (Negotiate, NTLM). To set one yourself:

```sh
retail set --proxy http://user:password@proxy.corp:3128   # or socks5://…
retail set --proxy off                                     # use no proxy
retail set --proxy auto                                    # follow the system settings (default)
```

Proxies that open up TLS are no obstacle either. Such proxies usually refuse self-signed servers, so devices go in through a tunnel over plain HTTP and check the server certificate inside it. This can be slower.

## Names

Every device gets a name, `<device name>.retail.internal`, answered by every device's own daemon at 100.100.100.100. The system sends only that domain there (Windows: a name resolution policy rule, macOS: `/etc/resolver/retail.internal`, Linux: systemd-resolved), so other lookups are untouched. Two devices with the same name get `-2`, `-3`, and so on.

## If someone gets into the server

New devices join with an invite alone. But each device remembers those it knows, and asks its user, in a notice and in the main app under **Settings → Server changes**, when the server

- puts another device under a name or address you know. Allow it only if you set that device up anew, or gave a phone a new QR code;
- wants to lead traffic for a network through a device ([subnet routes](#reaching-a-whole-lan-subnet-routes));
- wants to make this device the helper node.

Nothing changes until you allow it. On a computer without a screen:

```sh
retail trust                        # what waits, and what you refused
retail trust allow laptop           # it is my laptop, set up anew
retail trust route nas 192.168.1.0/24
retail trust helper
retail trust open                   # nobody is ever at this one: believe the server
```

It cannot turn on terminals, and none opens without your **Allow** and the code. It can still cut connections and add a device under a new name, which then reaches what your devices offer to the network. So look at the device list now and then, and give shared folders and remote desktops a password. Get installers from GitHub while you are not sure of the server.

## Groups: what each device may do

Groups say what each device may do. A group allows its members to connect to some devices (all, those of certain groups, or single ones) and, with those devices, to send them files (the receiver still accepts each; between your own devices **Always accept files from my devices** in Settings saves them without asking, chosen on each receiving device and for this network only), to ask them for a terminal over SSH (the receiving device still decides), and to use the internet through them if they are exit nodes. Two groups always exist:

- **My devices** (`mine`) allows everything, always, and cannot be changed. Choose it only for devices you use yourself: whoever joins with such an invite reaches every device.
- **Guests** (`guests`) reaches no device until you say which, and may not ask those for a terminal unless you allow that, too.

Make others for friends, family or work: **New group** under **Groups** in the main app or on the web admin page, or

```sh
retail server groups add Games --reach nas --files on     # members reach nas and may send it files
retail server groups set guests --reach nas,printer       # what guests reach; all, none and group names work too
retail server groups set Games --ssh on                   # members may ask nas for a terminal
retail server groups device pc-kim games guests           # the groups pc-kim is in from now on (none: no group)
retail server groups device pc-kim                        # what it may do, and which group allows it
```

- A device can be in several groups. Permissions only add up: it may do what any of its groups allows, and no group takes anything away. In no group, a device can only answer others.
- An invite, or a new phone, needs at least one group. A device that joins again keeps the groups it has.
- Guests see the names and addresses of the devices that may connect to them, your own among them. They do not see each other, unless a group lets one reach the other.
- Whoever may connect to a device that routes a network (see [subnet routes](#reaching-a-whole-lan-subnet-routes)) reaches that network, too, except for phones on the WireGuard app.
- Who may connect is enforced on every version. The limits on files and exit nodes are applied by the device that would get the file or pass the traffic on, and one with a version older than 1.4 does not apply them until it is updated.
- In a network from before groups, every device and invite starts in **My devices**, so each reaches the others as before, and may also ask them for a terminal. Move the devices of other people to **Guests** before you turn on **Always accept files from my devices**: the switch lists the devices it covers. Moving a device out of a group does not stop it from joining again with a reusable invite that adds devices to that group, so change that invite's groups too, or expire it.
- Going back to a server version from before groups loses them: every device then reaches every other again, guests included, unless access rules say otherwise.

### Access rules

Access rules narrow what groups allow, by device, tag or port; they never add to it. Without rules, groups alone decide. To add some, tag devices (⋯ → **Edit tags…** in the main app or on the web admin page, or `retail server tag <device> <tags>`), then **Turn on access rules** under **Security** there (or `retail server acl allow --from … --to … [--ports …]`). A rule lets its sources start traffic to its destinations, optionally only to some ports (`tcp:443`, `udp:5000-5100`, `icmp`), where a group allows the connection too. Sending files needs `tcp:41618`, asking for a terminal `tcp:41619`. Replies always return. Devices that may not connect to each other in either direction are hidden from each other. **Turn on access rules** starts with one rule for everyone, so nothing breaks until you change it; `acl allow` starts with the rule you give, and nothing else gets through.

```sh
retail server tag nas server
retail server acl allow --from '*' --to tag:server --ports tcp:443 icmp
retail server acl                    # show the rules
retail server acl remove 1
retail server acl off                # no rules: groups alone decide again
```

Rules are enforced by each receiving device; the server only tells each device what to accept from whom. They do not filter internet traffic through an exit node, which is up to groups, but a device hidden from the exit node cannot use it. With rules like these, add one between them; any port will do: `retail server acl allow --from '*' --to <exit node> --ports icmp`.

## Terminals on other devices (SSH)

A computer can let your other devices open a terminal on it. There is no password to send and no key to copy.

**On the computer to reach**, once: turn on **Receive terminals (SSH)** in Settings, or run

```sh
retail ssh-access on
```

Terminals open in the account of whoever turned this on, never as root. Nothing of the system's own SSH is read or changed. It is off until someone turns it on at that computer: the network's server cannot turn it on, nor allow a device.

On Windows, whatever lets a device in without a question has to be confirmed as administrator on that computer: turning this on, **Always allow**, and **Always allow SSH from my devices**. A terminal there is PowerShell with your account's normal rights, not an administrator's, and opens only while you are signed in.

**On any other device**, Windows included: choose the computer and click **Open terminal**, or run

```sh
retail ssh nas                 # a shell
retail ssh nas -- df -h        # one command
```

The first time, the computer asks its user: in a notice, and in the main app under **Settings → SSH**. **Allow** opens this one terminal, and the next one is asked about again. **Always allow** lets that device in from then on without asking.

The request says where the device is, as far as this computer can tell by itself: on the **same network**, on **another network**, or **through a relay**, when it could be anywhere.

The first time a device asks, both screens show the same code of six letters and digits: the computer in its request, the device in the terminal that waits. Allow it only if they are the same. The names come from the network's server, so a familiar name alone does not prove which device it is; the code does. Once you have let a device in, also if only once, its next requests come without a code. On a computer without a screen, `retail ssh-access` shows who is asking and which devices may get in:

```sh
retail ssh-access allow laptop             # it asks now: this time only; the first time it asks you about the code
retail ssh-access allow laptop 7K3M9P      # the same, with the code that the laptop shows
retail ssh-access allow laptop --always    # from now on without asking (while it asks, or once it was let in)
retail ssh-access block laptop    # refuses it, and closes its terminals at once
retail ssh-access forget laptop   # asks again the next time, with a code
retail ssh-access off             # refuses everyone, and closes all terminals
```

- Who may ask is up to [groups](#groups-what-each-device-may-do): your own devices may, guests may not. The computer decides after that, and what it blocks stays out whatever the groups say.
- A device that was never let in needs retail 1.7 or newer to show its code, so update it first. Devices you had chosen **Always allow** for go on as before.
- **Always allow SSH from my devices** (`retail ssh-access always`) asks about each device in **My devices** only once: **Allow** then holds from then on. Which devices are yours is what the network's server says, and that alone lets none in, so check that a request comes when you are the one connecting. Devices that got in through this setting before 1.7 without a question are asked about once more.
- A device that is allowed can do all that your account can, also if only this once. If you lose it, block it here, which closes its terminals at once, and remove it on the server together with its invite: `retail server remove laptop --revoke-invite`. A block alone does not stop whoever has the invite from joining again as a new device.
- If a name belongs to another device than last time, opening a terminal stops and says so, in the app and in `retail ssh`. That is expected after setting a device up anew.
- A terminal closes when retail restarts, so automatic updates wait while one is open. If you install retail from inside such a terminal, it restarts about 15 seconds later, once the installation is done, and you can connect again after that. Retail cannot be removed from inside one.
- When a terminal closes or its connection is lost, what runs in it ends. On Windows everything started in it ends. On a Mac, `nohup` and `tmux` keep a program running, as usual; what `tmux` runs goes on even after you block the device, so end it yourself then. On Linux everything started in the terminal ends with it, `tmux` included, except what was started as root (`sudo`, `su`): that can go on, also after a block. If you stop `retail ssh` itself with Ctrl+Z, the other device gives it up after about a minute.
- Only the account that terminals open in, and root, can turn this on or allow a device. Another account is chosen as root: `sudo retail ssh-access on --account NAME`. Anyone who may use retail on that computer can turn it off or block a device.
- On Linux, someone just added to the `retail` group has to sign in to the computer again before using terminals. An account that has expired opens none, where retail can tell: on Fedora and RHEL its service may not read that date.
- Port forwarding, `scp`, `git` and editors that work over SSH are not supported yet.
- Linux needs systemd and the package `openssh-server`. If retail was installed before 1.4 and has updated itself since, run `sudo retaild service register` once.

## Reaching a whole LAN: subnet routes

A device can route its LAN for the others, so printers, NAS boxes and other things that cannot run retail are reachable from anywhere. On a device in that LAN (Linux, Windows or macOS):

```sh
retail set --advertise-routes 192.168.1.0/24      # several: 192.168.1.0/24,10.0.0.0/24; none stops
```

Nothing changes until the server's administrator approves it, since a route sends other devices' traffic through that device: in the main app and on the web admin page the device shows the networks it offers, and ⋯ → **Approve routes** turns them on (or `retail server routes <device>`; `--off` stops them). Each of the other devices then asks its user once, and sends traffic for those networks through it. The router masquerades it, so hosts on the LAN need no route back.

- A device on the routed LAN itself keeps using its own LAN directly.
- Groups and access rules: a device reaches routed networks only if it may connect to the router device, on all ports.
- `0.0.0.0/0` is what an exit node is for.
- The router device turns on IP forwarding and NAT for the approved networks: iptables on Linux, `New-NetNat` on Windows, pf (anchor `com.apple/retail`) on macOS. Windows Home has no `New-NetNat` (WinNAT comes with Hyper-V), so there retail forwards through its own connections instead and adds a Windows Firewall rule for itself; a third-party firewall may still need to allow `retaild.exe`. A Mac that is also an exit node forwards both through retail itself, without pf.

## Phones

### Android: the retail app

1. Download `retail-android.apk` from [Releases](https://github.com/r2adkr/retail/releases) on the phone (Android 10 or later) and open it. Android asks to allow installing from the browser, as the app is not in Google Play.
2. Create an invite on the server and send its code to the phone. Paste it in retail, or share the message to retail from the app it arrived in.
3. Tap **Join** and allow the VPN.

The phone is then a device like the others: it connects directly or through the relay, sends and receives files (share a file to retail from any app; received files are in Downloads) and can use an exit node. Android runs one VPN at a time, so another VPN app stops while retail is on.

- Reach devices by their addresses (`100.64.…`), which the app shows. Names such as `nas.retail.internal` do not work on phones.
- The app does not scan QR codes, host a network, or offer itself as an exit node.
- It says when a new version is out. Install it over the old one.

### iPhone, or without the retail app: WireGuard

Phones can also join with the official WireGuard app (free, in the App Store and Google Play).

1. On the hosting device, open the main app → manage the network → **Devices** → **Add phone**, give it a name and choose its groups, or run `retail server phone my-iphone --group mine` (`--group guests` for someone else's).
2. On the phone, install WireGuard, tap **+** → **Create from QR code**, scan the code and turn the tunnel on.
3. Reach your devices by their addresses (`100.64.…`), as `retail status` lists them. Names such as `nas.retail.internal`, sending files, exit nodes and networks behind your devices do not work with this app.

The phone connects through the hosting device, so that must be on and reachable from outside over UDP. If retail cannot open the router's port by itself, it says which UDP port to forward. Behind CGNAT the phone connects only on the same Wi-Fi.

The QR code is shown once and holds the phone's key: use it for one phone and keep it private. **New QR** (or `retail server phone my-iphone --renew`) replaces it and keeps the phone's groups. It is also needed after the server's public address changed, unless the server has a domain. A lost phone is removed like any device. Update retail on the other devices too, since older versions cannot talk to phones.

## Lost devices and old devices

- **Remove a device** (⋯ → **Remove device**, or `retail server remove <device>`) cuts it off at once: every other device drops it and it cannot reconnect. A device that is out of touch with the server at that moment hears of it when it is back; until then it may still talk to the removed one directly, and the device list names it. To remove everyone who came with one invite, see **Remove its devices…** above. If it joined with a multi-device invite that still works, the page offers to expire that invite too (`--revoke-invite`), so whoever has the device cannot join again with it.
- **Key expiry** (the **Device keys** card, or `retail server expiry --keys 180`): device keys then last that many days from joining. When one expires, the device is cut off from the others until it is renewed (⋯ → **Renew key**, `retail server renew <device>`) or joins again with an invite; its tray says so. Turning expiry on, or changing it, starts the clock for every device on that day; devices whose key already expired stay cut off until renewed. The server's own device and the helper node never expire, and ⋯ → **Key never expires** (`--never`) exempts others, such as a router at home.
- **Removing inactive devices** (`retail server expiry --inactive 90`): devices not seen for that many days of the server running are removed. Devices that are online, or exempt from expiry, stay.

## Backups and moving the server

A backup holds everything the server has: devices, invites, groups, access rules, settings, and the certificate and REALITY keys that devices trust. Make one in the main app or on the web admin page (under **Backup**, on the server's own device only) or with:

```sh
retail server backup retail-server.retail-backup
```

It asks for a passphrase (or reads `RETAIL_BACKUP_PASSPHRASE`) and encrypts the backup with it. Keep the file and the passphrase safe: together they let anyone pose as your server.

To restore it, on the same or another device, with its server stopped:

```sh
retail server restore retail-server.retail-backup
retail server start
```

In the main app (**Manage server**) or on the web admin page: **Restore from a backup…** while the server is off. The data the device had is kept in `server.bak` next to it.

- Devices keep their addresses, names, groups and rules. If the server's address stayed the same (same router, or a domain name pointed at the new machine), they reconnect on their own.
- If the address changed, give each device a new invite from the restored server. Since it has the same key, the device recognises it as the same network: it keeps its address and name instead of joining as a new device.
- The server is back as it was when the backup was made. A device that joined, or joined again with an invite, after that needs a new invite once more, even at the same address. One the backup has keeps its address and name; one it does not have joins as a new device. Keeping them takes version 1.5 or later on both the server and the device: with an older one the server answers that the key is registered already, and the device has to log out (`retail logout`) and join as a new device.
- **Devices removed and invites expired after the backup was made are back too**, and such a device connects without asking. Look through **Devices** and **Invites** after restoring, and remove or expire them again.
- The device that runs the server joins its own network again by itself when the server starts, unless it was started with `--no-join`.
- Phones that use the WireGuard app connect to the device that hosts the network. On another one, give each a new code: **New QR** in the phone's ⋯ menu.
- Devices also learn the server's current addresses while connected, so a change of the server's public address alone does not strand them.
- Do not run the old server again after moving: two servers with the same key confuse the devices.
- A backup made by version 1.4 or later can only be restored by version 1.4 or later.

## Updates

The daemon looks for a new official release every 6 hours (`retail update --check` or **Check now** in Settings asks at once). The tray tells you once per release, and **Update now** (or `retail update`) installs it: this system's installer is downloaded and checked against the release's `SHA256SUMS`, and the programs from it are put in place of the running ones, and the daemon restarts through its service manager; the tray app restarts itself. With **Install updates automatically** (`retail set --auto-update`) this happens on its own, once the network has been quiet for five minutes, so that it does not cut a remote desktop or a transfer in use (after three days it no longer waits).

- Settings shows how far the update is (downloading, checking, putting the programs in place) and then how long the restart is taking.
- If retaild does not come back within a minute or so, the tray shows **Start retaild**, which starts it with administrator rights (and repairs its boot registration). On Windows, devices updated from 1.0.0 or 1.0.1 can stay off after the update; press that button, run the installer once more, or restart the computer.
- On Linux the systemd unit lets the daemon write only its own program folder (`ReadWritePaths=`), to replace the programs.
- `RETAIL_RELEASES` points at another release mirror (an empty value turns checks off); `RETAIL_CA_FILE` adds the mirror's certificate authority (PEM).

## Tips

- A game stream or remote desktop that stutters: turn on **Smoother streaming** in Settings on both devices, or `retail set --steady-wifi` (`--steady-wifi false` turns it off again). While a stream runs, files and downloads that the device sends are slowed as soon as they make it wait, and get their speed back bit by bit. On a Mac, streams also go first on Wi-Fi, and AirDrop and AirPlay, which interrupt it about twice a second, are off while a stream comes in over Wi-Fi and back about half a minute after it ends. What other devices in the house download, and what the provider's network does, stays as it is. Off by default.
- Logs: `RUST_LOG=retaild=debug,retail_control=debug`. The service writes them to `C:\ProgramData\retail\retaild.log` on Windows, `/Library/Application Support/retail/retaild.log` on macOS, and the journal on Linux (`journalctl -u retaild`)
- Turn off automatic router port opening: `RETAIL_NO_PORTMAP=1` (for a VPS with a public IP, say)
