# How kanshi works

Kanshi is deliberately small: a glance-and-go dashboard, not a monitoring platform. There is no alerting and no
login, and history is off unless asked for — dashboards and queries over it are Grafana or netdata territory. What
it does do, it tries to do at close to zero cost, because it usually runs on the same small box it is watching.

## It stops working when you stop looking

After `KANSHI_IDLE_TIMEOUT` (30 s) with no browser attached, the live poller stops entirely: no `/proc` reads,
no Docker API calls. It sleeps until a page connects again, then takes a one-second baseline so the first numbers
it shows are real rather than zeros.

A browser that vanishes without closing its stream, like a phone dropping off Wi-Fi, has to stop counting as a
viewer too. Every frame has 15 seconds to leave, and on Linux every connection carries a 30-second
`TCP_USER_TIMEOUT`, so the kernel gives up on the missing phone in half a minute rather than the ~15 minutes TCP
retransmission takes by default.

The storage map follows the same rule, one folder at a time. Nothing is walked at startup. Opening a folder reads
that one directory, and each subfolder's size comes from a small cache file. Only a subfolder the cache has
never seen, or has not measured for `KANSHI_STORAGE_INTERVAL` (six hours), is walked, and only its own subtree.
Only the folder someone opened is ever refreshed, so a disk nobody is looking at is never read. The one exception
is asked for by name: [keeping opened folders fresh](#keeping-opened-folders-fresh-if-asked).

Refreshing stops with the viewer too. After six hours every folder in `/` is stale, so opening the page queues a
walk of each one: the whole root filesystem, 3.9 million inodes on the homeserver. A ten-second glance used to
leave that running for minutes. Now, when the poller goes idle, walks that would only replace a size already on
screen are dropped from the queue, and one that is running is stopped without recording anything, so the old size
stays and is found stale again next time. A folder that has no size at all, and a rescan asked for by hand, are
still finished: someone asked for those. So are background refreshes, which are meant for an empty room.

This matters more than it sounds. On the homeserver this was written for, the previous version scanned every
30 minutes whether or not anyone was watching: each scan read ~2.8 GB of directory metadata from disk (the 96 MB
memory limit lets the kernel drop that cache between scans) and used ~42 CPU-seconds. That added up to ~130 GB of
disk reads and half an hour of CPU a day, for nobody. Now an unwatched kanshi reads nothing from disk, and used
88 ms of CPU over two measured minutes.

Moving from one whole-disk walk to per-folder walks took the rest of the waste out. Every restart or image update
used to cost a full 100-second walk before the map was back. Now the cache survives it: after a restart, the
1.6 TB `/mnt/data` listing came back fully sized in 2 ms, with nothing walked.

## Folder sizes live in a small cache file

A folder's size needs everything under it read, so a plain directory listing is not enough on its own. The listing
is live (names, files and their sizes are always current), and the subfolder sizes are the cached part: one entry
per folder, grouped by parent so a folder's subfolders are a single map lookup. Opening a folder is one directory
read and that lookup, ~1 ms on the homeserver.

A walk records every folder within `KANSHI_TREE_DEPTH` levels of where it started, so drilling further in is
usually instant. It first drops everything cached below its starting point, so nothing older than the walk
survives under it. The exception is another configured root: `/mnt/data` sits under `/` but is its own filesystem,
and a walk of `/mnt` must not wipe it. A folder deeper than any walk reached has no entry. It is walked when it is
opened, so there is no depth limit on drilling in. A listing that finds a cached subfolder gone forgets it and
everything under it.

Walks go through one queue on one low-priority thread. The folders a listing is waiting on go to the front, stale
ones to the back. A folder inside one that is already queued or being walked is left to that walk, and the page
shows it as "sizing…" until then. Each finished walk bumps a timestamp on the live stream, which is the page's cue
to re-read the folder on screen.

The queue is held under the same lock every live frame takes to report it, so adding to it has to be quick however
wide the folder. The queued paths are also kept as a set: whether a folder is already covered is a lookup for each
of its ancestors, and folders made redundant by a new one are dropped in a single pass. A folder with 20,000
subfolders queues in 40 ms. Comparing every new folder against every queued one took over a minute, with the
dashboard frozen for all of it, and happened again each time the page re-read the folder.

The whole cache sits in memory (a few thousand entries for all of `/` on the homeserver) and goes to disk as one
`encoding/gob` file: written to a temporary file, then renamed over the old one, so a crash mid-write leaves the
previous cache intact. It is written when the queue runs dry, and once a minute while it does not, rather than
after every walk: a wide folder finishes thousands of walks in a row, and each write is the whole file. A crash
loses at most that minute, which the next listing queues again. Nothing here needs a database. A folder's own subfolders are the only
query, and one walk at a time is the only writer, so a map and a file do the job with no dependency. A file that is
missing, unreadable or from another version is simply started over. It lives in the user's cache folder, `/data`
in the image (a volume, since the root filesystem is read-only), or the systemd unit's `CacheDirectory`. If it
cannot be written, kanshi logs it and keeps sizes in memory instead.

**What grew.** The question a filling disk asks is where it went recently, not what is big: big and old is usually
known and fine. So each entry keeps one earlier size beside the current one, and when it was measured, and the
page shows the difference. A walk that measures a folder again moves the old size into that slot only when it is
at least an hour older than the new one. Otherwise the slot is kept, so pressing Rescan twice does not turn every
change into +0. A folder whose entry is dropped (it disappeared, or a walk went deeper than it before) starts with
nothing to compare against. The total of an open folder is not a walk of its own, so its earlier size is worked
out from its parts: its size less what its subfolders grew by, as of the oldest of their earlier measurements.
That is two more numbers an entry, about 16 bytes; a cache file from before decodes with both at zero.

## Measuring a folder again costs what changed

A folder's size goes stale after `KANSHI_STORAGE_INTERVAL`, and measuring it again used to mean doing all of it
again. Almost all of that is one `fstatat` per file, 65 to 74% of a walk's CPU, made only to read a size that has
nearly always stayed the same. On the homeserver one refresh of `/` cost 81 CPU-seconds and 7.5 GB of metadata
read from disk.

So on Linux a walk leaves an index of the folder behind, and the next walk of that folder starts from it. The
index has one record per directory under the folder, at any depth: its inode, its ctime, and what the files
directly inside it added up to. A directory's ctime moves whenever something is created in it, deleted from it or
renamed in it, and unlike mtime it cannot be set back (`rsync -a` and `tar` restore mtimes). A directory with the
inode and ctime it had last time therefore holds the same files, and their total is taken from the record. Only
its subfolders are stat'ed, to make the same check on each of them. A directory with no subfolders is not even
opened. One that changed, or that the index has never seen, is read in full exactly as before, and what comes out
is the tree a full walk would have built. Records carry no names: they are found by inode, so a folder that is
renamed or moved, with everything under it, keeps them.

Measured in a container with the production limits (one CPU, 96 MB), unthrottled:

| | Full walk | From the index |
|---|---|---|
| `/usr`, 21,000 directories and 151,000 files | 1.9 to 2.9 s of CPU, 125 to 173 MB read | 0.4 s, 10 MB |
| `/var/lib/containerd`, 366,000 directories and 3.0 million files | 102 to 120 s, 17 to 19 GB | 65 s, 13.6 GB |

`/usr` is the ordinary case: 172,000 stats become 22,000. The image store is the bad one, and the reason is hard
links, below. Both rows are slower than they would be with memory to spare, because 96 MB cannot hold the inodes
and every stat goes back to the disk. With 1 GB the same two walks of `/usr` take 0.9 s and 0.17 s.

**What it cannot see.** Writing into a file that already exists (appending to a log, a database updating its
pages, a download filling a preallocated file) changes nothing about the directory the file is in. Three things
cover that, in order:

- Files written in the 48 hours before a walk, and files of 1 GiB or more, are listed in the index by name and
  stat'ed again on every walk. That is where in-place writes nearly always land: the log being written, the
  database, the disk image, the download.
- A directory with more than 32 such files gets no list. It is simply read in full every time.
- 24 hours after a folder's last full walk, the next walk of it is a full one again and the index is rebuilt.

What is left is this: a file smaller than 1 GiB that nobody had written to for two days, and that is then written
in place, is counted at its old size until the next full walk of the folder it is in. That can be up to 24 hours,
and longer if nobody opens the storage map, since nothing is measured for an empty room. **Rescan** is the way to
see it sooner: a rescan reads every directory rather than trusting the index, and leaves a fresh one behind. A
folder that is already queued when a rescan covers it becomes a full walk too. One that is being walked from its
index right then cannot change course, so the full walk is queued to follow it.

**Hard links.** A file with several names is counted once per walk, wherever the walk meets it first, so what a
directory holding one adds up to depends on the rest of the walk. Such a directory is read in full every time. A
second name given to an old file is the awkward case: nothing changes in the directory that already counted it.
The file's own ctime shows it, so when a walk finds a hard-linked file that changed since the last walk and has
not come across every one of its names in directories it read, it throws the result away and walks the folder in
full. That costs one full walk the first time a walk meets, say, a film that was hard-linked out of a downloads
folder it does not cover.

This is what holds the image store back. Its layers are full of `node_modules` trees whose files are hard links
into a package manager's cache in the same layer: 907,000 files in 55,000 of the 366,000 directories, each read in
full on every walk. They are 1.28 of the 3.36 million stats a full walk makes, and the index saves only the rest.
Doing better means remembering each hard-linked file rather than each directory, about a million entries here.

**Timestamps that are too fresh.** ext4 with small inodes keeps whole seconds. A directory changed twice within a
second, with a walk in between, would look unchanged. A record made within two seconds of its directory's ctime is
therefore not trusted, and that directory is read once more next time. A directory the walk cannot enter is
tried again every time as well, and counted as unreadable every time it still refuses.

**Only where ctime can be trusted.** ext2/3/4, XFS, Btrfs, F2FS and tmpfs, checked once per walk with `statfs`.
FAT and exFAT may not keep directory times at all, a network or FUSE mount is some server's word, and overlayfs
can hand a directory a new inode, so on anything else every walk is a full one, as before. So is every walk on
Windows, where there was little to gain: its directory reader already gets sizes in the same batch as the names,
with no call per file.

**Where it lives.** One file per walked folder in `storage.cache.idx/`, beside the cache file, named by a hash of
the folder's path. It is a plain binary file, 25 bytes a directory plus the names of the listed files, with a
checksum, written to a temporary file and renamed. A file that is damaged, cut short, from another version or
from another filesystem is ignored, and the walk is a full one. A walk of a folder removes the index files of the
folders inside it, and files too old to be used are cleared out as others are written. The index is read when a
walk starts and dropped when it ends, so kanshi's memory at rest is what it was. While a walk runs it holds 32
bytes a directory: 12 MB for the image store, where kanshi's own memory peaked at 51 MB against 41 MB for a full
walk, and under 1 MB for `/usr`. The files are 9.9 MB and 0.5 MB. With the cache in memory there is no index and
every walk is full. If the index cannot be written, that is logged once and the walk
still counts.

## History is a line per record, in hourly files

With history on, kanshi records what the processor, memory and container cards show every
`KANSHI_HISTORY_INTERVAL` (30 s), and the page grows a timeline to scroll back through them. This is one of the
two features that break the rule above, [the other](#keeping-opened-folders-fresh-if-asked) being the storage
refresh: recording has to sample whether or not anyone is watching, so it is off by default. It is turned on from the dashboard's History button, or with `KANSHI_HISTORY_DAYS`. The button follows
the same rules as the network setting below: only from this computer, and not when the environment sets it.
Turning it off stops the recorder and keeps what was recorded; turning it back on picks it up again, minus
whatever has aged out. While a browser keeps the poller busy, a record reuses its latest frame. Once the poller is idle, the
recorder samples on its own; every rate is a delta against the previous sample, so an idle-time record averages
its whole interval.

Records go to one gzip file per clock hour, plus a new one on every start, named after its first record's time. A
record is one line: its time, CPU% and RAM% as plain text, then the frame as JSON without port mappings (most
of its bytes, and a link into the past would open the present anyway). The gzip stream is flushed after each
line, so the current file is readable as it grows and a crash loses at most the record being written. Files are
never reopened for appending, because a stream torn by a crash would hide anything written after it. A write
that fails, on a full disk say, ends its file the same way, and the next record starts a new one. Records have
to come in time order, so one dated more than five minutes ahead of the clock is refused, and on start any
already on disk are ignored: a box that boots a year ahead before NTP catches up would otherwise stop history
for a year.

The three leading numbers are all the timeline draws, so they are read into memory at startup and kept for the
whole retention window, about 16 bytes a record. A frame is only read back when someone picks a moment, from the
one file that holds it. Zoomed out past one point per pixel, each point is the busiest record in its stretch:
averaging would sand off the spike you went looking for. The storage map has no history beyond each folder's one
earlier size. Folder sizes are measured on demand, not over time.

## Keeping opened folders fresh, if asked

Refreshing only while someone looks has a price at the moment of looking: after six hours away, opening the page
starts the walks it then waits for, and the processor card shows them. With `KANSHI_STORAGE_REFRESH=on` that work
moves to when nobody is looking, a little at a time, so a page opened later finds every size fresh and queues
nothing. This is the second feature that knowingly breaks "a disk nobody is looking at is never read", after
history, and it is off by default for the same reason.

- **What.** Only folders someone listed in the last 14 days, kept as a map of folder → when, in the cache file. A
  folder nobody opened is still never read, and one not opened for two weeks is forgotten.
- **When.** Only while the poller is idle. The server tells the scanner when it goes idle and when it wakes, and
  only then does a one-minute timer exist. With the setting off there is no timer at all. Each minute it looks in
  the cache, in memory, for subfolders of those folders measured more than three quarters of
  `KANSHI_STORAGE_INTERVAL` ago, and queues them, most recently opened folder first. Usually there are none, and
  that is all a minute costs.
- **How hard.** A background walk runs on the same thread at nice 19, held to 2% of one core by the same throttle
  that carries what it owes from one pause to the next, and on Linux at the idle I/O class, which only reaches the
  disk when nothing else wants it. It walks from the index like any refresh, so a folder that has not changed costs
  a stat per directory.
- **Behind everything.** Background walks queue behind every other walk, are not given up when the last viewer
  leaves, and give way to anything else: a listing or rescan that queues a walk stops the background one under way,
  which goes back in the queue and starts over later, at the front if the new walk was inside it.
- **Not on a busy disk.** On Linux, before each background walk the scanner reads `/proc/pressure/io`. If every
  task was stalled on the disk more than 5% of the last ten seconds ("full avg10"), the walk waits for the next
  minute. A kernel without the file has no gate.

Measured in a container with the production limits, sizing `/usr` (21,000 directories) with
`KANSHI_STORAGE_INTERVAL=120`, after `/` and `/lib` were opened and the page closed. With the refresh on, the four
idle minutes after cost 403 ms of CPU: one background round of `/usr`, about 250 ms spread over 17 seconds (1.5% of
a core while it ran), and the image's health check, 35 ms once a minute, which runs either way. Opening `/` after
that queued nothing and took 1.7 ms. With it off, the same four minutes cost 152 ms, all health checks, and opening
`/` then queued all ten folders and walked them, about 270 ms at the foreground share. The interval there is far
shorter than anyone would set, to fit a round in four minutes: due at 90 s and looked for once a minute, a size can
reach 150 s before it is walked again, and the open above found its oldest at 118 s. At the default six hours
there are 90 minutes to spare.

## Listening decides who can connect

With no login, where kanshi listens is its access control. Loopback (`127.0.0.1` and `::1`) is always on. The
access mode adds listeners on specific addresses rather than on `0.0.0.0` and filtering requests afterwards, so a
port scan from a network you did not choose finds nothing.

- **Tailscale** addresses are recognised by range (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`), which works whether
  the adapter is called `tailscale0` or `Tailscale`.
- **LAN** addresses are private addresses (RFC 1918, IPv6 unique-local) on real adapters. Docker and libvirt
  bridges, veths, VPN tunnels and Hyper-V/WSL switches are skipped: listening there would only expose the
  dashboard to containers and VMs.

The set is re-checked every 30 seconds. An address that is not there yet — Tailscale still connecting at boot —
is a warning and a retry, not a crash. Only a failure to bind loopback stops kanshi, since that means the port is
taken.

Changing the mode from the dashboard is the one security-sensitive action in the API, so it is only accepted
over loopback, with a loopback `Host` header (a hostile page can point its own domain at `127.0.0.1`, but it
cannot change the `Host` its requests carry), from the page's own origin, and with a custom header that a form
or `<img>` on another site cannot send. It is refused outright when a flag or environment variable sets the mode,
because that would silently undo the change on the next start.

The same trick could read the dashboard instead of changing it: rebind a domain to this machine's address and
fetch the container list or a folder listing as same-origin. So every request must name this machine in its
`Host` header: an IP address, `localhost`, its own hostname (bare or under `.local`, `.lan`, `.home.arpa`), or a
Tailscale `*.ts.net` name, which only resolves inside the tailnet. A reverse proxy's domain goes in
`KANSHI_ALLOWED_HOSTS`. Anything else gets a 403 that says so.

## One-shot container stats

`GET /containers/{id}/stats?stream=false` makes the Docker daemon block for a full collection cycle so it can
fill in `precpu_stats` — measured at **8.3 s per tick** across 31 containers. Kanshi uses `one-shot=true`
(**0.07 s**) and computes CPU% against the previous tick itself: the same arithmetic, over a five-second window
rather than one, which is also steadier to read.

On Windows the daemon is reached over Docker Desktop's named pipe. The pipe is opened for overlapped I/O and
handed to `os.NewFile`, which since Go 1.25 puts such handles on the runtime's poller: the HTTP client gets
cancellation and deadlines without a third-party pipe library. When no daemon answers at all, kanshi only looks
again once a minute. A daemon that accepts the connection and then hangs gets five seconds (or one poll
interval, if longer) per tick, so the processor and memory cards keep updating, and the page says Docker did not
answer. A container whose own stats call fails stays in the table with its figures shown as unknown.

## Container history comes from a cache, not a request per tick

The container listing has no memory: a service that crash-looped forty times overnight but has been "Up 20
minutes" since looks perfectly healthy, and a container that ran out of memory looks like any other exit. The
restart count, the OOM flag and how long a health check has been failing are only in
`GET /containers/{id}/json`, one request per container. Asking for 31 of them every tick would double the
calls a sample makes, so each answer is kept by container ID and refreshed on a stagger:

- **At once when the listing changes**: the state, a `Status` that no longer starts with "Up", or the health
  word. The status text itself is not compared, because "Up 3 hours" changes every hour and means nothing.
- **Otherwise about once a minute**, oldest first, with a tick inspecting at most a twelfth of the running
  containers (rounded up, at least one). On 31 containers that is three requests a tick instead of 31. A container
  seen for the first time queues the same way, so a freshly started kanshi on a large host fills its badges over
  the first minute or two. One that has exited is inspected once, then only when its listing changes.
- **Through the same concurrency limit and inside the same per-tick timeout** as the stats calls. An inspect
  that fails or misses the tick leaves the previous answer in place and is tried again on the next one.

An entry goes when its container leaves the listing, not when it stops, since a stopped container's restarts
and OOM flag still say something. The exit code is not shown: Docker's own status already reads "Exited (137)". Nothing runs while nobody is watching, because all of it happens inside a tick.

Only numbers and flags are read. The health check's own output and the daemon's error text are not decoded at
all: there is no login, and a check that curls a URL can print one with a token in it.

## Reading the host cheaply

Each live tick reads a handful of kernel counters. On Linux the `/proc` files stay open and are re-read with
`pread` at offset zero, which makes the kernel regenerate them; parsing is done in place on one reused buffer. The
CPU temperature sensor is located once, not searched for every tick, and the sets of physical disks and network
adapters are refreshed once a minute. A full sample takes about **0.14 ms and 10 small allocations**, down from
3.1 ms and 600.

On Linux the processor card also says whether anything is waiting, from `/proc/pressure/{cpu,io,memory}`, which
load average only hints at: load 6 on four cores can be fine, while memory stalling a few percent of the time
never is. The files are read like the others, and what is shown is the share of wall time stalled over the last
tick, from the kernel's `total=` microsecond counters rather than its ten-second average, so the window matches
every other rate on the page. The three reads cost about 11 µs and the parse allocates nothing; the one allocation
per tick is the result, which is published and so cannot be reused. Only "full" stalls on disk and memory (every
task waiting, nothing getting done) are flagged, at 5% and 20%. CPU "some" is shown plain: a busy but healthy
four-core host sits at 40 to 60% there, and painting that amber all day would tell nobody anything. Where the
kernel has no pressure files, or boots with `psi=0`, and on Windows, the row is left out, as load average is.

Volume usage is read once a minute too, on its own goroutine. A network mount that has gone away can hang `statfs`
for good, and nothing can cancel it, so a tick waits two seconds for a fresh reading and otherwise shows the last
one. A stuck read never holds up the processor and memory numbers, and on shutdown kanshi waits at most five
seconds for its workers before it closes history and the cache anyway.

Throughput only counts physical hardware. Summing every line of `/proc/net/dev` counts a container's traffic up
to three times (its veth, the Docker bridge, the real NIC) plus loopback; summing every block device counts LVM
and dm-crypt I/O again on the disk underneath. Only adapters and disks that sysfs ties to a real device are summed.
Windows does the same with the adapters' `HardwareInterface` flag and `IOCTL_DISK_PERFORMANCE` on each physical
drive.

## The disk walk is breadth-first and depth-bounded

It goes one level at a time, so the folders that get cached are all finished before the deep, bulky part of the
tree starts. Only directories within `KANSHI_TREE_DEPTH` of where the walk started get a node of their own — ~2.3k
instead of ~96k for all of `/` on the homeserver. Deeper directories are still fully traversed and counted; their
bytes roll up into the nearest kept ancestor. Sizes are space on disk (`st_blocks` on Linux, the allocation size on
Windows), so they match `du` rather than apparent size, and hard-linked files are counted once per walk.

**The walk barely allocates.** On Linux, entries are parsed straight out of the `getdents64` buffer and stat'ed with
`fstatat` relative to the open directory, so the kernel resolves one path component rather than the whole path. On
Windows, `GetFileInformationByHandleEx` returns names, attributes, sizes and file IDs for a whole batch of entries
per call, so no file is opened or stat'ed individually. Each BFS level's paths are packed into one buffer, and the
heap goes back to the OS as soon as the walk ends.

**Nothing holds a whole directory.** The readers hand over one entry at a time and forget it. The walk adds a
file's bytes to a total and puts a subfolder's path on the next level; a listing counts the files as they go by
and keeps the 32 largest. Listing a folder of 300,000 files used to build a 136 MB slice to show 32 names, in a
container with an 80 MB soft limit. It now allocates under 0.1 MB, the same as for an empty folder.

The path to a folder is resolved the same way. Each name on the way down is looked up in the directory above it
by name alone, and only the entry that matches is stat'ed, to check it is a real directory on the root's
filesystem. Opening an empty folder whose parent holds 300,000 files went from 945 ms to 109 ms.

**It never follows links.** Symlinks on Linux, and junctions, symlinks and mounted folders on Windows (every
reparse point with the name-surrogate bit), are skipped, so nothing loops and nothing is counted twice. OneDrive
placeholders are not name surrogates and are walked normally; files that live only in the cloud take no space and
count as such. On Windows, `C:\Windows`' component store hard-links most of `System32`, so files there are counted
once by file ID; elsewhere hard links are rare enough that tracking every ID would cost more memory than it saves.

**It is throttled and runs at the lowest priority.** The walk runs on a dedicated, locked OS thread at `nice 19` and
the lowest best-effort I/O class on Linux, or in `THREAD_MODE_BACKGROUND` on Windows (which lowers CPU, I/O and
memory priority together). Both are per-thread settings, and the runtime retires that thread when the walk ends
rather than handing it to the poller. Low priority only matters when something else wants the CPU, so the walk
also measures the process's CPU time (its garbage collection included) and sleeps every couple of thousand entries
to average `KANSHI_STORAGE_CPU` (10% of one core by default), or 2% for a background refresh. Time spent waiting
on the disk counts as idle.

That count runs inside a directory as well as across them, because one directory can be most of a walk. No single
sleep is longer than two seconds, and what it does not cover is carried into the next one rather than written
off. Before both, a directory of 300,000 files was read in one go and forgiven most of what it owed: a 10% setting
measured 26.5% there. It now measures 9.8%.

**Unreadable directories are reported, not hidden.** If the walk cannot enter a directory it is counted and the
storage card says so — a silently truncated tree that under-reports by 300 GB is worse than an obviously incomplete
one.

## Serving the page

The frontend is plain HTML, CSS and JavaScript, embedded in the binary. At startup every asset is hashed and
gzipped once. `index.html` refers to each as `/static/app.js?v=<hash>`, and those URLs are served as immutable, so
a returning browser downloads nothing but a 304 for the page itself.

Live updates are one Server-Sent Events stream per browser. It is gzip-compressed for the life of the connection:
consecutive updates are nearly identical and deflate's window reaches back into the previous one, so a ~16 KB update
costs about 2 KB on the wire — a minute of watching went from 214 KB to 28 KB on the homeserver. Each stream's compressor
is about 0.7 MB, so they are pooled across reconnects, and at most 32 streams are open at once: there is no login,
and past that a newcomer gets a 503 rather than letting anyone on the network run kanshi out of memory. The containers table updates rows in place rather than rebuilding itself every
tick, and a background tab drops its stream, which is what lets the server go idle.

## Permissions

In the container kanshi runs as root with `cap_drop: ALL` plus **`DAC_READ_SEARCH`** — read and traverse bypass,
but *not* write bypass (that would be `DAC_OVERRIDE`). Without it the walk cannot enter home directories (mode 0750)
and silently under-reports the root filesystem. The root filesystem is read-only and every host mount is `:ro`. The
systemd unit grants the same single capability to a throwaway user; on Windows the equivalent is
`SeBackupPrivilege`, which kanshi enables when run as administrator.

## About kanshi's own memory number

`docker stats` shows kanshi using far more memory than the process actually has. That figure is mostly
**reclaimable kernel dentry and inode cache** charged to its cgroup — an unavoidable side effect of stat'ing every
file during a walk. Anonymous memory is **~8 MB at rest and ~20 MB at the peak of a full walk**; `mem_limit` acts as
a ceiling on the cache, and the kernel reclaims it under pressure. `GOMEMLIMIT` sits below `mem_limit` so an
unusually large filesystem makes the collector work harder instead of getting the container OOM-killed. The
standalone binaries set the same kind of budget on themselves (two scheduler threads, a 128 MB soft memory limit)
unless `GOMAXPROCS` or `GOMEMLIMIT` say otherwise.

The ceiling has a price on one very large folder. The inodes of 300,000 files do not fit in 96 MB, so the kernel
drops them as fast as kanshi stats them: listing that folder from disk took 40 s, against 1.4 s with a 1 GB
limit, with kanshi's own heap at 7 MB both times. Raising `mem_limit` is the fix where such a folder matters.
