package dockerstats

import (
	"context"
	"sort"
	"time"
)

// /containers/json says nothing of a container's history: how often it has
// been restarted, whether the kernel killed it for memory, why it exited, how
// long its health check has been failing. Only GET /containers/{id}/json has
// those, one request per container, so asking for all of them every tick would
// double the calls a sample makes.
//
// Instead each container's answer is cached and refreshed on a stagger: a
// container is inspected again when its listing entry changes, and otherwise
// about once a minute, with a tick taking at most 1/inspectShare of the
// running containers so the requests are spread over the minute rather than
// bunched into one tick.
const (
	inspectEvery = time.Minute
	inspectShare = 12
)

// listKey is the part of a listing entry that says an inspect has gone stale.
// The Status text is not in it: "Up 3 hours" changes every hour and means
// nothing new, whereas leaving "Up" altogether is a restart or a stop.
type listKey struct {
	state  string
	up     bool
	health string
}

func keyOf(meta containerMeta) listKey {
	k := listKey{state: meta.State, up: len(meta.Status) >= 2 && meta.Status[:2] == "Up"}
	if h := health(meta.Status); h != nil {
		k.health = *h
	}
	return k
}

// lifecycle is what one inspect told us, with the listing it was taken against.
type lifecycle struct {
	key      listKey
	at       time.Time
	restarts int
	oom      bool
	exit     int
	failing  int
}

// inspectJSON decodes only the numbers and flags. State.Error and the health
// check's own output are deliberately not read: there is no login, and a check
// that curls a URL can print one with a token in it.
type inspectJSON struct {
	RestartCount int `json:"RestartCount"`
	State        struct {
		OOMKilled bool `json:"OOMKilled"`
		ExitCode  int  `json:"ExitCode"`
		Health    *struct {
			FailingStreak int `json:"FailingStreak"`
		} `json:"Health"`
	} `json:"State"`
}

// planInspects picks the containers to inspect this tick. Ones whose listing
// changed since the last inspect go at once, however many there are, since a
// changed container is the case the cache exists to catch. The rest compete
// for the tick's share: never-seen first, then the longest-unrefreshed running
// ones that are due. A container that has exited does not change on its own,
// so it is inspected once and then only when its listing changes.
func (c *Client) planInspects(listing []containerMeta, running int, now time.Time) map[string]bool {
	// Due a tick early, so that with a poll interval that divides a minute the
	// next refresh lands on the minute rather than just past it.
	due := max(0, inspectEvery-c.cfg.PollInterval)

	type candidate struct {
		id  string
		age time.Duration
	}
	var queue []candidate
	want := make(map[string]bool)

	c.mu.Lock()
	defer c.mu.Unlock()
	for _, meta := range listing {
		e, seen := c.life[meta.ID]
		switch {
		case !seen:
			queue = append(queue, candidate{meta.ID, time.Duration(1<<63 - 1)})
		case e.key != keyOf(meta):
			want[meta.ID] = true
		case meta.State == "running" && now.Sub(e.at) >= due:
			queue = append(queue, candidate{meta.ID, now.Sub(e.at)})
		}
	}
	sort.SliceStable(queue, func(i, j int) bool { return queue[i].age > queue[j].age })
	for _, cand := range queue[:min(len(queue), max(1, (running+inspectShare-1)/inspectShare))] {
		want[cand.id] = true
	}
	return want
}

// inspect refreshes one container's entry. A request that fails, or misses the
// tick's deadline, leaves the old entry as it was.
func (c *Client) inspect(ctx context.Context, meta containerMeta, now time.Time) {
	var in inspectJSON
	if err := c.get(ctx, "/containers/"+meta.ID+"/json", &in); err != nil {
		return
	}
	e := lifecycle{
		key: keyOf(meta), at: now,
		restarts: in.RestartCount, oom: in.State.OOMKilled, exit: in.State.ExitCode,
	}
	if in.State.Health != nil {
		e.failing = in.State.Health.FailingStreak
	}
	c.mu.Lock()
	c.life[meta.ID] = e
	c.mu.Unlock()
}

// addLifecycle copies the cached inspect into a container row. An exit code
// only means something for a container that has exited, and a failing streak
// for one that is unhealthy now, so the listing decides, not the cache.
func (c *Client) addLifecycle(out *Container, meta containerMeta) {
	e, ok := c.life[meta.ID]
	if !ok {
		return
	}
	out.Restarts, out.OOMKilled = e.restarts, e.oom
	if meta.State == "exited" {
		code := e.exit
		out.ExitCode = &code
	}
	if out.Health != nil && *out.Health == "unhealthy" {
		out.Failing = e.failing
	}
}
