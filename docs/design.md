# How kanshi works

Kanshi is deliberately small: a glance-and-go dashboard, not a monitoring platform. There is no alerting and no
login; dashboards and queries over what it records are Grafana or netdata territory. What it does do, it tries to do
at close to zero cost, because it usually runs on the same small box it is watching.

It is one static executable written in Rust, with the page built in. A handful of plain threads do the work: one
accepts connections, one takes the readings, one measures folders, and each request gets a short-lived one of its
own. All of them sleep until something happens.

- [It does next to nothing when nobody is looking](#it-does-next-to-nothing-when-nobody-is-looking)
- [Containers: ask once, then listen](#containers-ask-once-then-listen)
- [History](#history)
- [The storage map](#the-storage-map)
- [Measuring a folder again costs what changed](#measuring-a-folder-again-costs-what-changed)
- [Walking inside a memory limit](#walking-inside-a-memory-limit)
- [Who can connect, and who can change settings](#who-can-connect-and-who-can-change-settings)
- [Serving the page](#serving-the-page)
- [Reading the host cheaply](#reading-the-host-cheaply)
- [Permissions](#permissions)

## It does next to nothing when nobody is looking

After `KANSHI_IDLE_TIMEOUT` (30 s) with no browser attached the live view stops: nothing is read and nothing is sent.
What is left is one reading every `KANSHI_HISTORY_INTERVAL` (30 s) for the history. With history off there is no
timer at all, and kanshi sleeps until somebody connects.

A browser that vanishes without closing its stream, like a phone dropping off Wi-Fi, has to stop counting as a
viewer too. Streams are written to without ever blocking; one that takes nothing for 15 seconds is closed, and on
Linux every connection carries a 30-second `TCP_USER_TIMEOUT`, so the kernel gives up on the missing phone in half a
minute rather than the quarter of an hour TCP retransmission takes by default.

The storage map follows the same rule, one folder at a time. Nothing is walked at startup. Opening a folder reads that
one directory, and each subfolder's size comes from a small cache file. Only a subfolder the cache has never seen, or
has not had measured for `KANSHI_STORAGE_INTERVAL` (six hours), is walked. When the last browser leaves, walks that
would only refresh a size already on screen are given up; the ones somebody asked for, or that a folder has no size
without, are finished. A disk nobody is looking at is not read, unless
[measuring ahead](#measuring-ahead) is on.

## Containers: ask once, then listen

What a dashboard costs is not only what its own process uses. Two questions make the Docker daemon do real work.
`GET /containers/json?all=true` takes it about 0.8 s of CPU on a host with 53 containers, split with containerd, and
`GET /containers/{id}/stats` 16 ms for each running one. Asked every five seconds, as kanshi used to, that came to
**30% of a core in `dockerd`** for as long as a page was open, and none of it showed up as kanshi's.

So the daemon is asked for the list once. After that it is asked for its events, on one connection that stays open,
and a container is only looked at again when something happened to it. The text `docker ps` shows ("Up 3 hours
(healthy)") is worked out here from the container's own details, since asking for it means listing everything again.
The list is taken again once an hour in case an event got lost.

What each container uses is read from the kernel. On a host with cgroups v2 its CPU and memory are two small files, and
its network counters one more, read through a process of the container's. That gives the same figures the daemon would,
by the same arithmetic: CPU against the previous reading, and memory less the cache of inactive files. The daemon is
only asked for figures where the kernel cannot be: on Windows, for a remote daemon, and on hosts still on cgroups v1.

Restarts, out-of-memory kills and failing health checks show as badges. They come with the details read after an event,
and the count of failed checks, which has no event, is asked for once a minute and only for a container that is failing.
The health check's own output is not read at all: there is no login, and a check that curls a URL can print one with a
token in it.

When there is no daemon at all, kanshi looks again once a minute. One that accepts a connection and then hangs gets five
seconds, and the page keeps its processor and memory cards and says Docker did not answer.

## History

Every `KANSHI_HISTORY_INTERVAL` (30 s) kanshi records what the processor, memory and container cards show, and the
timeline scrolls back through it. It is on by default, for 30 days, because the question it answers — what happened last
night — cannot be asked in advance. While a page is open a record is simply the latest reading; otherwise one is taken
for it, and every rate in it is the average since the one before.

- **Records** go to one file per day, and a new one on every start: a line each, with its time, CPU and RAM in plain
  text and the reading as JSON. They are gathered in memory and written every five minutes as one gzip block. That is
  288 small writes a day instead of 2,880, consecutive records compress far better together, and a crash costs five
  minutes at most.
- **An index** beside each file has 12 bytes per record: the time, the two numbers the timeline draws, and where its
  block starts. A month of it is a megabyte, read when somebody opens the timeline, so no history is kept in memory.
  Picking a moment unpacks the one block it is in. An index that is missing or damaged is made again from the records,
  which is also how files from versions before 0.6 are read. A power cut hits the end of the last file, so at every start
  the last block of the last two is compared with what their index says.
- **Zoomed out** past one point per pixel, each point is the busiest record in its stretch: averaging would sand off the
  spike you went looking for. The stretches are cut at fixed times, so the line does not shimmer as the clock moves.
- **The clock.** A record dated more than five minutes ahead is refused, and files dated in the future are ignored: a
  board that boots a year ahead before NTP catches up would otherwise stop history for a year. For the same reason nothing
  is deleted in the first hour after a start, when a wrong clock would make all of it look too old.
- **Turning it off** keeps what there is. Turning it back on picks it up again, minus what has aged out.

The storage map has no history beyond one earlier size for each folder. Folders are measured on demand, not over time.

## The storage map

A folder's size needs everything under it read, so a plain directory listing is not enough on its own. The listing is
live, and the subfolder sizes come from the cache.

**One walk remembers a lot.** A walk keeps every folder within `KANSHI_TREE_DEPTH` levels of where it started, so
drilling further in is usually instant. What is deeper is counted into the nearest folder that is kept, and measured
when somebody opens it, so there is no limit to how far in one can go.

**The walk goes depth first**, so all it holds is the folders above the one it is in, each open. Every name is looked up
in its open parent, and the kernel never resolves a whole path. On Linux names come straight out of the `getdents64`
buffer, and the entries of each batch are looked at in the order of their inode numbers: that is the order they lie in on
the disk, whereas ext4 lists them by a hash of their names. On Windows `GetFileInformationByHandleEx` returns names and
sizes together, so no file is opened at all.

**Sizes are space on disk**, so they match `du`, and a file with several names is counted once per walk. Links are never
followed, junctions on Windows included. Another filesystem mounted in a folder is not part of it. A folder of the same
one that is mounted in a second place, with `mount --bind`, looks like any other and counts in both. A folder that could
not be read, or not to its end, is counted, and the card says so: a total that is quietly 300 GB short is worse than one
that says it is incomplete.

**One queue, one thread.** Folders somebody is waiting for go first, then stale ones, then those measured ahead of time.
A folder inside one that is queued or being walked is left to that walk. Queueing 20,000 folders at once takes tens of
milliseconds, which matters because it happens under the lock every live update takes.

**It stays out of the way.** The thread runs at `nice 19` and the lowest best-effort I/O class, or in Windows' background
mode, and is held to an average of `KANSHI_STORAGE_CPU` (10% of one core) by sleeping. Time spent waiting for the disk
counts as rest.

**What grew.** The question a filling disk asks is where it went recently, not what is big. So each folder keeps one
earlier size, at least an hour older than the current one, and the page shows the difference.

The cache is one file of a few hundred kilobytes, written whole and renamed into place, when the queue runs dry or once a
minute while it does not. Between walks it is only on disk.

### Measuring ahead

Refreshing only while someone looks has a price at the moment of looking. With `KANSHI_STORAGE_REFRESH=on`, folders
opened in the last 14 days are measured again while nobody watches, so they are there at once. Such a walk may take 5% of
the *time*, disk included, runs in the idle I/O class, and waits while everything on the machine is stalled on the disk
for more than a tenth of the time (`/proc/pressure/io`). It stops for anything somebody asks for.

How often is up to the size of the folder. A small one is measured again before it goes stale, and one with hundreds of
thousands of folders in it once a day: walking a whole image store every four hours, for nobody, is what this feature
used to spend 30 GB of disk reads a day on.

## Measuring a folder again costs what changed

Nearly all of a walk is one `fstatat` per file, made to read a size that has almost always stayed the same. So on Linux a
walk leaves an index behind, and the next one starts from it.

The index has a record per directory: its inode, its ctime, and what the files directly in it added up to. A directory's
ctime moves whenever something is created, deleted or renamed in it, and unlike mtime it cannot be set back. One with the
inode and ctime it had last time holds the same files, and its total is taken from the record. Only the folders in it are
looked at, for the same check. A directory with none is not even opened.

It is a stream in the order folders are walked, read alongside the disk while the next one is written, a block at a time.
Neither is ever in memory whole, whatever the number of folders.

**Hard links** have a list of their own in each record, by inode, so a package manager's cache full of them does not have
to be read again either. Each walk counts a file at the first of its names it meets, with one byte per inode to keep
track, and a name that turns up again is not even looked at, since a listing comes with the inode numbers.

**What it cannot see** is a file being written to in place, which changes nothing about its folder. Files written in the
last 48 hours, those over 64 MB, and those over 1 GB with their holes counted, as disk images are, get listed by name and
looked at every time: that is where such writes nearly always land. A folder with more than 32 of them is read in full.
What is left — a small file untouched for two days and then written in place — is counted at its old size until the next
full walk, at most seven days later. **Rescan** always reads everything, and has the next walk of the folders above do
the same.

A second name given to an old file is the other awkward case, because the folder that already counted it does not change.
The file's own ctime gives it away. When more than 0.5% of the size, or 1 GB, may have been counted twice since the last
full walk, the walk is done again in full. A file that had several names before is not in doubt, since it is in the lists
of its folders. That spares a row of hard-linked backups, where every file gets another name every night.

A folder changed within two seconds of being read is not trusted, since old ext4 filesystems keep whole seconds. The
index is only used where ctime can be relied on: ext2/3/4, XFS, Btrfs, F2FS and tmpfs. Every block of it carries a
checksum, and anything that does not add up means a full walk.

## Walking inside a memory limit

Anyone who runs a disk scanner in a container with a memory limit may want to read this.

The kernel remembers every file a walk looks at (a dentry and an inode, about 1.3 KB together for ext4) and charges it to
the container. The limit fills with these in seconds. That should be harmless, since they can be dropped at any time. But
most of what ext4 allocates on the way, it allocates in a context that must not call back into the filesystem
(`GFP_NOFS`), and there the kernel is not allowed to drop them. It takes what else there is, in this order:

1. **the disk blocks it has just read**, which it then reads again;
2. **the program's own memory**, if there is swap. The previous version wrote 2 GB to swap during a single full walk of
   a disk with 7 million files, and in 25 days came to 96 GB written and 818 GB read, mostly this;
3. **the program.** Without swap, a walk that itself used 6 MB was killed at a limit of 64 MB, 60 of which were inodes.

So kanshi makes room before it comes to that. When there is little left, counting the file cache as free, it asks for half
of the limit itself, an ordinary request that does allow the kernel to drop inodes, and gives it straight back. Two things
make that less simple than it sounds. The kernel only turns to inodes when there is hardly anything else to take, and it
gets the memory back with a delay, after a grace period of RCU; if a request finds nothing in between, it kills. Kanshi
therefore keeps a small reserve marked `MADV_FREE`, which can be taken at any moment, watches with `mincore` how much of it
is left, and only asks for more while there is some. When it is gone it sleeps a few milliseconds until the rest comes in.

This needs a limit *without* swap (`memswap_limit` equal to `mem_limit`): with swap, the memory asked for would be written
to disk, so there kanshi leaves it to the kernel.

`docker stats` counts inodes as memory the container uses, which is why it can show 40 MB during a walk. Kanshi's own is
what `RssAnon` in `/proc/<pid>/status` says.

## Who can connect, and who can change settings

With no login, where kanshi listens is its access control. Loopback is always on. The access mode adds listeners on
specific addresses, rather than listening on `0.0.0.0` and filtering afterwards, so a port scan from a network you did not
choose finds nothing.

- **Tailscale** addresses are recognised by range (`100.64.0.0/10`, `fd7a:115c:a1e0::/48`).
- **LAN** addresses are private ones (RFC 1918, IPv6 unique-local) on real adapters. Docker and libvirt bridges, veths,
  VPN tunnels and Hyper-V/WSL switches are skipped.

On Linux the kernel says when an address comes or goes, and kanshi follows within a second. On Windows it looks every 30
seconds. An address that is not there yet is a warning and another try, not a crash.

**Settings can be changed from the page** by this machine and by devices on a private network or the tailnet: the
same people the access mode already let in. `KANSHI_SETTINGS=local` narrows that to the machine itself, `off` to nobody.
What a request has to pass:

- The address it comes from is loopback, private or Tailscale's. On `all`, a visitor from the internet can look but not
  touch.
- It names this machine in its `Host` header: an IP address, `localhost`, its own hostname (bare or under `.local`,
  `.lan`, `.home.arpa`…), or a `*.ts.net` name. This applies to every request, reads included. It is what stops a hostile
  page from pointing its own domain at the dashboard (DNS rebinding). A reverse proxy's domain goes in
  `KANSHI_ALLOWED_HOSTS`.
- It comes from kanshi's own page: same origin, and a header no form on another site can send. The page itself refuses to
  change anything from inside a frame.
- It does not come through a proxy, since that hides who is asking. A proxy shows by the headers it adds, or by speaking
  HTTP/1.0, which browsers do not. One that shows by neither cannot be told apart, so the README asks for a header.
  `KANSHI_SETTINGS=all` allows proxies, for one that has a login of its own.

Changing the access mode so that the page would lose its own connection asks first. What is saved goes to `dashboard.env`,
next to `kanshi.env`, and wins over the environment: the Compose file sets every variable, so the other way round nothing
could be changed from the page. Only a command-line flag wins over it. Every change is logged with where it came from.

## Serving the page

The frontend is plain HTML, CSS and JavaScript. The build hashes and compresses every file and puts it in the executable,
so a request costs one copy. `index.html` refers to the others as `/static/app.js?v=<hash>`, which are cached for good, and
a returning phone downloads nothing.

Live updates are one server-sent event per reading. Streams have no thread of their own: the thread that takes the
readings writes to all of them. They also share one compressor. Consecutive readings are nearly the same, so each shrinks
to a few hundred bytes against the ones before it, and since a deflate stream cut at a flush is just bytes, the result can
go to everybody as it is. When a page joins, the compressor forgets the earlier readings, which the newcomer does not
have, and the others do not notice. At most 32 pages can be connected at once, and 64 requests in progress.

## Reading the host cheaply

The files in `/proc` stay open and are read again with `pread`, into one buffer. A full reading takes a fraction of a
millisecond. The temperature sensor is located once, and the lists of disks and network adapters are refreshed once a
minute.

The processor card also says whether anything is waiting, from `/proc/pressure/{cpu,io,memory}`, which load average only
hints at. What is shown is the share of the last interval, from the kernel's running totals, so it matches every other rate
on the page. Only "full" stalls on disk and memory are flagged, at 5% and 20%: a busy but healthy four-core host sits at
40 to 60% of CPU "some", and painting that amber all day would tell nobody anything. Kernels without pressure files, and
Windows, leave the row out.

Throughput only counts physical hardware. Summing every line of `/proc/net/dev` counts a container's traffic up to three
times, and summing every block device counts LVM and dm-crypt again on the disk underneath.

How full each volume is, is read once a minute by a thread of its own. A network mount that has gone away can hang `statfs`
for good, and a reading waits two seconds for it at most.

## Permissions

In the container kanshi runs as root with `cap_drop: ALL` plus **`DAC_READ_SEARCH`** — read and traverse bypass, but *not*
write bypass (that would be `DAC_OVERRIDE`). Without it the walk cannot enter home directories (mode 0750) and silently
under-reports the root filesystem. The root filesystem is read-only and every host mount is `:ro`. The systemd unit grants
the same single capability to a throwaway user; on Windows the equivalent is `SeBackupPrivilege`, which kanshi enables when
run as administrator.
