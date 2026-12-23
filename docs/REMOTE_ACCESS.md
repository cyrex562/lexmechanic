# Remote access

Use the library from a phone, a laptop or another room, without putting anything on the internet.

The recommended setup is **Tailscale**: the server listens on this machine only, `tailscale serve` publishes it on your private tailnet over HTTPS, and every device still signs in with a user name and password. There are two ways to run it: from the desktop app (a settings switch) or as a headless service (for example next to a NAS). Both use the same server and the same flags.

## How it works

```
phone ──https──> tailscale (box.tailnet.ts.net:443) ──http, from 127.0.0.1──> lexmechanic_srv (127.0.0.1:8080)
```

- The server listens on `127.0.0.1` only. Nothing else can connect to it.
- `tailscale serve` terminates TLS with a certificate Tailscale issues for your machine's name, and forwards each request from loopback with `Host: box.tailnet.ts.net` and `X-Forwarded-For`/`X-Forwarded-Proto` set.
- `--trusted-host box.tailnet.ts.net` tells the server that name is its own, so its DNS-rebinding and cross-site checks accept it (with any port, or none). Any other name is still refused.
- Because every remote request arrives from loopback, **where the connection came from proves nothing**. What decides whether a request must log in is the name it was addressed to (see "Security model").

## Desktop app

Settings, **Remote access**:

1. **Add a user** (the list is below the switch). Remote access cannot be turned on with no user to sign in as.
2. Choose **Tailscale (recommended)**. The app reads this computer's name from `tailscale status --json` if the `tailscale` command is installed; otherwise type it, for example `box.tail1234.ts.net`.
3. Keep or change the **port** (default 8080). It is fixed, so the address does not change between launches.
4. Tick **Enable remote access** and press **Apply and restart server**. The app restarts its server with `--port <port> --trusted-host <name> --auth`, then returns you to Settings. If the server cannot start with remote access (the port is taken, say), it is started again without it and the reason is shown.
5. Run the command shown, **once**, in a terminal:

   ```
   tailscale serve --bg --https=443 http://127.0.0.1:8080
   ```

   The app never runs it for you: it changes your network configuration. Then open `https://<your-name>/` on any device signed in to your tailnet.

The status line under the switch says whether the server is listening and whether the trusted host is set. The users here are for remote devices only; the app's own window never asks you to sign in. They are stored in `remote-users.sqlite` in the app's config folder, so switching libraries does not change who can sign in.

**Local network** mode is the alternative when Tailscale is not an option: the server listens on every interface (`0.0.0.0`) and other devices open `http://<this computer's address>:<port>/`. This is **plain HTTP**: anyone on that network can read what is sent, passwords included. Use it only on a network you trust, and limit it with your firewall. (A single interface cannot be chosen: the app's own window talks to the server over `127.0.0.1`, which a server bound to one LAN address would not answer.)

## Headless

The same setup without the desktop app is a command line:

```
lexmechanic_srv /srv/books --port 8080 --trusted-host box.tail1234.ts.net --static-dir /opt/lexmechanic/web
```

- `--trusted-host NAME` (repeatable): the public name a proxy forwards under. Turns login on and keeps the default listen address at `127.0.0.1`.
- `--trusted-proxy IP` (repeatable): proxies whose `X-Forwarded-For` and `X-Forwarded-Proto` are believed. Default: loopback, when any `--trusted-host` is set (`tailscale serve` connects from `127.0.0.1`). Behind Caddy or nginx on another machine, name it here.
- `--listen-on ADDR`: listening beyond loopback also requires login.
- `--ban-for MINUTES`, `--ban-after N`: after 5 failed logins an address is banned for 10 minutes. This is the default whenever the server is reachable from elsewhere; `--ban-for 0` turns it off.
- `--userdb FILE`: where the logins are (default `<library>/server-users.sqlite`).
- `--auth`: require login even on a loopback-only server.

**The server refuses to start** in any of those modes if there is no user, and says how to add one. There is no configuration file: the flags above are the whole setup, which suits a service definition.

### Users

```
lexmechanic_srv users add alice --library /srv/books              # asks for the password
lexmechanic_srv users add reader --readonly --library /srv/books
lexmechanic_srv users passwd alice --library /srv/books
lexmechanic_srv users readonly alice set --library /srv/books     # set | reset | show
lexmechanic_srv users remove alice --library /srv/books
lexmechanic_srv users list --library /srv/books                   # --json for scripts
```

Use `--userdb FILE` instead of `--library DIR` if you pointed the server at a different file. **Passwords are never arguments**: on a terminal you are prompted (nothing is echoed); from a script pipe it in:

```
printf '%s\n' "$PASSWORD" | lexmechanic_srv users add alice --library /srv/books
```

Changing a password or removing a user signs them out everywhere. The older `--add-user NAME:PASSWORD` and `--change-password NAME:PASSWORD` flags are gone, because they put the password in the process list.

### As a service on Linux

`/etc/systemd/system/lexmechanic.service`:

```
[Unit]
Description=Lexmechanic server
After=network-online.target tailscaled.service
Wants=network-online.target

[Service]
User=lexmechanic
ExecStart=/usr/local/bin/lexmechanic_srv /srv/books --port 8080 --trusted-host box.tail1234.ts.net --static-dir /opt/lexmechanic/web
Restart=on-failure
# The server needs to write only to the library and its own state.
ProtectSystem=strict
ReadWritePaths=/srv/books

[Install]
WantedBy=multi-user.target
```

```
sudo systemctl enable --now lexmechanic
sudo tailscale serve --bg --https=443 http://127.0.0.1:8080
```

`tailscale serve --bg` is remembered across reboots.

### As a service on Windows

`lexmechanic_srv.exe` is an ordinary program, not a Windows service: `sc.exe create` on it alone starts it, but Windows stops it after about 30 seconds because it never answers the service controller (error 1053). Wrap it with [NSSM](https://nssm.cc/), which does:

```
nssm install Lexmechanic "C:\Lexmechanic\lexmechanic_srv.exe" "D:\Books --port 8080 --trusted-host box.tail1234.ts.net --static-dir C:\Lexmechanic\web"
nssm set Lexmechanic Start SERVICE_AUTO_START
nssm set Lexmechanic AppStdout C:\Lexmechanic\server.log
nssm set Lexmechanic AppStderr C:\Lexmechanic\server.log
nssm start Lexmechanic
tailscale serve --bg --https=443 http://127.0.0.1:8080
```

(`sc.exe` is still how you manage it afterwards: `sc.exe query Lexmechanic`, `sc.exe stop Lexmechanic`.) A Task Scheduler task "at startup" running the same command line also works.

## Security model

**What is protected**

- Passwords are stored as argon2id hashes (default parameters, a random salt each). A database from an older build is hashed in place the first time it is opened. Verifying a user that does not exist costs the same as a wrong password, so timing does not reveal which names exist.
- Browsers sign in at `/login` and get a random 256-bit token in an `HttpOnly`, `SameSite=Strict` cookie (`Secure` when the request arrived over HTTPS through a trusted proxy). The server keeps only the token's SHA-256. A session ends after 30 days without use, on Sign out, or when the password changes or the user is removed.
- HTTP Basic still works on every route, for OPDS e-readers and calibre-compatible tools. Basic carries the password on every request, so use it over HTTPS (Tailscale) or a network you trust.
- Failed logins (form or Basic) count towards a ban keyed on the client's address: the last `X-Forwarded-For` hop, but only when the TCP peer is a trusted proxy. A client on the LAN cannot choose the address it is banned under.
- Read-only users can look and cannot change anything: any request other than `GET`/`HEAD`/`OPTIONS` is refused with 403, except a short list of `POST`s that only read or save the user's own settings (`route_access.rs`). A test fails when a route is added without being classified.
- The Host and Origin checks still apply to every route: a page on another site cannot post to the server, and an unknown host name is refused.

**The rule for the desktop**

The app's own window must work without a login, even with remote access on. A request is treated as the machine's owner only when the server was started with `--local-owner` (the app does this; a headless server does not) **and** the request comes from a loopback address, names a loopback address in `Host`, and carries no `X-Forwarded-*`, `Forwarded` or `X-Real-IP` header. A request through `tailscale serve` comes from loopback too, but names the tailnet host, so it must log in.

**What is not protected**

- **Other programs on the server's machine.** Anything that can connect to `127.0.0.1:<port>` and name a loopback host is the owner, exactly as it is without remote access. On a shared computer, anyone with a shell can read the library anyway, but note it. Headless servers do not set `--local-owner`, so there everything logs in, local or not.
- **Per-user library restrictions** (calibre's `restriction` column) are not enforced: a user sees every library the server hosts.
- **A logged-in read-write user is trusted.** The server has routes that take a folder path on the server (import a folder, save to disk, move or reorganize a library). A remote user with write access can use them. Give people who should not have that a read-only account.
- **Local network mode is plain HTTP**, as described above.
- **No second factor, no password-strength rules** beyond "not empty, ASCII", and no limit on the number of sessions per user.
- **`--local-write`, `--trusted-ips`** (calibre's "unauthenticated for these addresses") are accepted and ignored; there is no such bypass.
