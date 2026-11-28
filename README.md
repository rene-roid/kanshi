<div align="center">

# kanshi

**A one-page, mobile-first glance at a machine: CPU, memory, a storage map, and every Docker container.**

One small program for Linux or Windows. No database, no agents, no alerting — open it, see
what's going on, close it. When nobody is looking it does nothing at all, unless you turn on history.

[![CI](https://github.com/rene-roid/kanshi/actions/workflows/ci.yml/badge.svg)](https://github.com/rene-roid/kanshi/actions/workflows/ci.yml)
[![Release](https://img.shields.io/github/v/release/rene-roid/kanshi?sort=semver)](https://github.com/rene-roid/kanshi/releases/latest)
[![Platforms](https://img.shields.io/badge/platforms-Linux%20%7C%20Windows%20%7C%20Docker-0b7285)](#install)
[![Image](https://img.shields.io/badge/image-ghcr.io%2Frene--roid%2Fkanshi-2496ed?logo=docker&logoColor=white)](https://github.com/rene-roid/kanshi/pkgs/container/kanshi)
[![License: AGPL-3.0](https://img.shields.io/badge/license-AGPL--3.0-blue)](LICENSE)

</div>

<table>
<tr>
<td width="60%">

**Vitals & storage** — live CPU/RAM meters and the storage map
<img src="docs/screenshots/dashboard-vitals.png" alt="Processor, memory and storage map cards" />

</td>
<td width="40%">

**Mobile** — the same cards, stacked for a phone
<img src="docs/screenshots/dashboard-mobile.png" alt="Dashboard on a mobile viewport" />

</td>
</tr>
</table>

## Features

- 📊 **Processor** — overall and per-core utilisation, load average, how long work has been waiting on the CPU, disk or memory (Linux), temperature, network and disk throughput
- 🧠 **Memory & volumes** — RAM, swap, and how full each drive is
- 🗺 **Storage map** — a treemap of what is using your disk. Tap to drill in; a table below lists every folder and, on request, the largest files. Pin any folder by path
- 🐳 **Containers** — CPU, memory, network and health for every Docker container, with each published port as a link. Restarts, out-of-memory kills and a failing health check show up as small badges, and only when there is something to say
- 🖥 **Linux and Windows** — one executable per platform, or a 10 MB Docker image
- 🔒 **Private by default** — only this computer can open it until you say otherwise; then pick your LAN, your Tailscale network, or both
- 😴 **Idles to zero** — with no browser open it stops reading stats, stops talking to Docker, and stops scanning disks
- 🕰 **History, if you want it** — off by default; turn it on from the dashboard to scroll back through CPU, memory and containers. Kanshi then keeps taking readings while nobody is looking
- 🪶 **Tiny** — ~8 MB of memory, no dependencies, nothing to install alongside it

## Install

Pick one. Every option ends with the dashboard at **<http://localhost:8100>**.

### Windows

1. Download `kanshi-windows-amd64.exe` from the [latest release](https://github.com/rene-roid/kanshi/releases/latest)
   (`kanshi-windows-arm64.exe` on an ARM laptop).
2. Double-click it. The dashboard opens in your browser.

Windows may say it *protected your PC* because the file is not code-signed: choose **More info → Run anyway**.
The storage map covers `C:\`, your user folder and every other fixed drive; run it as administrator to include
folders your account cannot open. Docker Desktop is picked up automatically if it is running.

### Linux

```sh
curl -fLo kanshi https://github.com/rene-roid/kanshi/releases/latest/download/kanshi-linux-amd64
chmod +x kanshi
./kanshi
```

Use `kanshi-linux-arm64` on a Raspberry Pi or other 64-bit ARM board. The storage map covers `/` and every
drive mounted under `/mnt`. To see container stats your user needs to be in the `docker` group.

To run it as a service, see [the installation guide](docs/installation.md#linux-as-a-service).

### Docker Compose (recommended on a Docker host)

```sh
curl -fLO https://raw.githubusercontent.com/rene-roid/kanshi/main/docker-compose.yml
docker compose up -d
```

The container reads the host's `/proc`, its Docker socket and its filesystem (all read-only), so what you see is
the host, not the container. The image is Linux-only by nature; on Windows use the `.exe`.

### npx

With Node.js 18+ and Docker installed, this runs the same Compose setup without a checkout:

```sh
npx @yuuki824/kanshi           # start
npx @yuuki824/kanshi@latest update    # pull the newest image and restart
npx @yuuki824/kanshi down      # stop
```

The [installation guide](docs/installation.md) has the details for each: services, permissions, updating,
uninstalling and troubleshooting.

## Who can open it

Kanshi has no login, so who can reach it is decided entirely by where it listens. **This computer can always
open it at `localhost`.** On top of that, choose any of:

| Access | Who else can open it |
|---|---|
| `local` *(default)* | nobody — only this computer |
| `lan` | phones and computers on the same local network, wired or Wi-Fi |
| `tailscale` | your devices on your [Tailscale](https://tailscale.com) network, from anywhere |
| `all` | anyone who can reach any of this machine's addresses, public ones included |

Combine them with commas: `lan,tailscale`. There are three ways to set it:

- **From the dashboard** — open it on this computer, click **Network** at the bottom, tick what you want, **Save**.
  The choice is kept in `kanshi.env` and applied immediately, no restart. (Opened from any other device, the
  panel is read-only: only the machine itself can widen access.)
- **A flag** — `kanshi --access lan,tailscale`
- **The environment or a settings file** — `KANSHI_ACCESS=tailscale` in `.env` (Compose) or `kanshi.env`

Kanshi notices network changes on its own: if Tailscale connects after it starts, or the laptop joins a new
Wi-Fi network, it starts listening there within 30 seconds. At startup it prints every address it can be opened at.

> **Prefer `tailscale` over `all`.** `all` puts your container list and disk layout in front of anyone who can
> reach the port. Only use it behind a firewall, or a reverse proxy that asks for a login. A proxy that
> forwards its own domain needs that domain in `KANSHI_ALLOWED_HOSTS`.

## Settings

Every setting is an environment variable, and can also go in a **`kanshi.env`** file using the same
`KEY=VALUE` lines ([`.env.example`](.env.example) lists them all). Kanshi reads `kanshi.env` from next to the
executable, or from your config folder (`%APPDATA%\kanshi\` on Windows, `~/.config/kanshi/` on Linux).
Precedence is: flag, then environment, then file, then the default.

| Variable | Flag | Default | What it does |
|---|---|---|---|
| `KANSHI_ACCESS` | `--access` | `local` | Who can open the dashboard ([above](#who-can-open-it)) |
| `KANSHI_PORT` | `--port` | `8100` | Port to listen on |
| `KANSHI_ALLOWED_HOSTS` | | *(none)* | Extra names the dashboard answers to, comma-separated, such as a reverse proxy's domain. IP addresses, `localhost`, this machine's name (also with `.local`, `.lan`, `.home.arpa`) and Tailscale `*.ts.net` names always work; any other name is refused, so a hostile web page cannot read the dashboard through DNS rebinding |
| `KANSHI_CONFIG` | `--config` | *(see above)* | Path of the settings file |
| | `--open` | on when double-clicked on Windows | Open the dashboard in the browser at startup |
| `KANSHI_STORAGE_ROOTS` | | `auto` | Folders in the storage map: `auto`, `path`, or `label=path`, comma-separated. `auto,/srv` adds to the defaults |
| `KANSHI_STORAGE_EXCLUDE` | | *(none)* | Folders to skip entirely, e.g. `/var/lib/docker,/var/lib/containerd` |
| `KANSHI_STORAGE_INTERVAL` | | `21600` | Seconds a folder's size is trusted before opening the folder above it measures it again |
| `KANSHI_STORAGE_MIN_RESCAN` | | `30` | Seconds within which **Rescan** leaves a just-measured folder alone |
| `KANSHI_STORAGE_CPU` | | `10` | Share of one core, in %, measuring folders may use. `100` = unthrottled |
| `KANSHI_STORAGE_REFRESH` | | `off` | `on` keeps the folders opened in the last 14 days measured while nobody is watching, at 2% of one core and the idle disk priority, so opening them later measures nothing. Like history, it reads the disk when nobody is looking |
| `KANSHI_TREE_DEPTH` | | `4` | Folder levels remembered from each measurement; deeper folders are measured when you open them |
| `KANSHI_STORAGE_CACHE` | | `~/.cache/kanshi/storage.cache`, `%LocalAppData%\kanshi\storage.cache`; `/data/storage.cache` in the image | Where folder sizes are cached, so a restart does not measure them again. On Linux the `storage.cache.idx` folder beside it remembers every directory measured, so measuring a folder again only reads the ones that changed |
| `KANSHI_HISTORY_DAYS` | | `0` (off) | Days of CPU, memory and container stats to keep, so the page can scroll back through them. Recording samples whether or not anyone is watching. The **History** button on the dashboard turns it on and off, from this computer only |
| `KANSHI_HISTORY_INTERVAL` | | `30` | Seconds between history records |
| `KANSHI_HISTORY_DIR` | | `~/.cache/kanshi/history`, `%LocalAppData%\kanshi\history`; `/data/history` in the image | Where history is kept |
| `KANSHI_POLL_INTERVAL` | | `5` | Seconds between live updates |
| `KANSHI_IDLE_TIMEOUT` | | `30` | Seconds with no browser before everything stops |
| `KANSHI_DOCKER_CONCURRENCY` | | `8` | Parallel container stat requests |
| `DOCKER_HOST` | | platform default | Docker endpoint: `unix://…`, `npipe://…` or `tcp://…` |
| `KANSHI_DOCKER_SOCKET` | | *(none)* | A bare socket path, used when `DOCKER_HOST` is not set |
| `KANSHI_HOST_ROOT` | | *(none; `/hostfs` in the image)* | Where the host's `/` is mounted when running in a container |
| `KANSHI_WEB_DIR` | | *(embedded)* | Serve the frontend from disk, for frontend development |

A number outside its range is ignored with a warning in the log, and the default is used instead: poll interval
1–3600 s, idle timeout 5 s to a day, history interval 5 s to a day, history days 0–366, Docker concurrency 1–64,
storage CPU 1–100, tree depth 1–32, storage interval a minute to 366 days, minimum rescan 1 s to 366 days.

`kanshi --help` lists the flags; `kanshi --version` prints the version.

### What the storage map covers

With `KANSHI_STORAGE_ROOTS=auto`:

- **Linux:** `/`, plus every real filesystem mounted at or under `/mnt` (`/mnt/data`, `/mnt/usb`, a NAS share…).
  Drives mounted later appear on their own.
- **Windows:** the system drive (`C:\`), your user folder, and every other fixed drive (`D:\`, `E:\`…).
  Your user folder is inside `C:\`, and both come out of a single pass over the drive.

Nothing is scanned up front. Opening a folder lists it on the spot, and each subfolder's size comes from a small
cache file; the ones it has never seen, or not for six hours, are measured in the background, at the lowest CPU
and disk priority and throttled to a tenth of one core. The first visit to `/` still measures most of the disk
once. After that, opening a folder is instant, restarts included, and only folders someone opens are measured
again, and only while someone is looking: re-measuring stops when the last browser leaves. With
`KANSHI_STORAGE_REFRESH=on` it works the other way round: the folders opened in the last two weeks are measured
again while nobody is looking, a little at a time, so opening the page costs nothing. **Rescan** re-measures
the folders on screen, reading every file again, which also catches a file that was written in place. Next to
each size the table shows what that folder grew or shrank by since the measurement before (at least an hour
earlier), when it is more than 1% of the folder or 100 MB.

## Updating

- **Windows / Linux binary:** download the new file from [Releases](https://github.com/rene-roid/kanshi/releases) and replace the old one.
- **Compose:** `docker compose pull && docker compose up -d`
- **npx:** `npx @yuuki824/kanshi@latest update`

## Building from source

Go 1.25 or newer is the only requirement: there are no third-party modules.

```sh
go build .            # the binary for this machine
go test ./...         # the tests
GOOS=windows go build -o kanshi.exe .   # cross-compile for Windows from anywhere
docker compose up -d --build            # build the image from this checkout
```

The frontend is plain HTML, CSS and JavaScript with no build step, embedded into the binary at compile time.
Set `KANSHI_WEB_DIR=./web` to serve it from disk while editing.

## Releasing

Releases are made by the **Release** workflow, run by hand: *Actions → Release → Run workflow*, enter a version
such as `v0.4.0`. It runs the full test suite on Linux and Windows, builds the Windows and Linux executables
(x64 and ARM64), pushes a multi-arch image to `ghcr.io/rene-roid/kanshi`, and publishes a GitHub release with
the executables, checksums and install notes. The npm launcher is published separately: bump `version` in
`package.json` to match, then `npm publish`. After the very first release, set the package's visibility to
**Public** under the repository's *Packages* settings so `docker pull` works without logging in.

## API

The page holds one Server-Sent Events connection, `/api/stream`, and the server pushes every update over it —
nothing polls. The stream is gzip-compressed for browsers that accept it: on a host with 30 containers each
update is ~16 KB of JSON but about 2 KB on the wire.

| Endpoint | What it returns |
|---|---|
| `GET /api/stream` | Live updates: vitals, containers and which folder is being measured |
| `GET /api/vitals` | CPU, memory, swap, network, disk and volume figures |
| `GET /api/containers` | Per-container stats, with restart count, out-of-memory flag and failing health-check streak where they apply |
| `GET /api/storage` | One summary line per storage root |
| `GET /api/storage/dir?root=0&path=home/you` | One folder, listed live; subfolders not measured yet come back `pending` and are queued |
| `POST /api/storage/rescan?root=0&path=home/you` | Re-measures that folder's subfolders; needs the `X-Kanshi: 1` header |
| `GET /api/access`, `POST /api/access` | The access mode; changing it only works from this computer |
| `GET /api/history?from=…&to=…&n=…` | Whether history is on and, if so, CPU and RAM over that range |
| `POST /api/history` | Turns history on (`{"days":7}`) or off (`{"days":0}`); only works from this computer |
| `GET /api/history/at?t=…&dir=…` | One recorded moment: the nearest to `t`, or the one before (`-1`) or after (`1`) it |
| `GET /api/config` | Version, OS and intervals |
| `GET /healthz` | `{"ok":true}` |

## How it works

[docs/design.md](docs/design.md) explains the choices behind it: why it stops when nobody is looking, how the disk
scan stays fast and polite on both platforms, why container stats use Docker's one-shot mode, and what the
memory number in `docker stats` actually means.

## License

[AGPL-3.0](LICENSE) © rene-roid
