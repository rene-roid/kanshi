package dockerstats

import (
	"context"
	"encoding/json"
	"fmt"
	"net/http"
	"net/http/httptest"
	"strings"
	"sync"
	"testing"
	"time"

	"github.com/rene-roid/kanshi/internal/config"
)

// fakeCtr is one container as the fake daemon keeps it: what the listing says
// and what an inspect adds.
type fakeCtr struct {
	id, name, state, status string
	restarts                int
	oom                     bool
	exit                    int
	health                  string // "" for no health check
	failing                 int
	checkOutput             string
}

type fakeEngine struct {
	mu       sync.Mutex
	ctrs     []*fakeCtr
	inspects map[string]int
	broken   bool // every inspect answers 500
}

func (f *fakeEngine) ServeHTTP(w http.ResponseWriter, r *http.Request) {
	f.mu.Lock()
	defer f.mu.Unlock()
	switch {
	case strings.HasSuffix(r.URL.Path, "/containers/json"):
		var list []map[string]any
		for _, c := range f.ctrs {
			list = append(list, map[string]any{"Id": c.id, "Names": []string{"/" + c.name}, "State": c.state, "Status": c.status})
		}
		json.NewEncoder(w).Encode(list)
	case strings.HasSuffix(r.URL.Path, "/json"):
		parts := strings.Split(r.URL.Path, "/")
		id := parts[len(parts)-2]
		f.inspects[id]++
		if f.broken {
			http.Error(w, "boom", http.StatusInternalServerError)
			return
		}
		for _, c := range f.ctrs {
			if c.id != id {
				continue
			}
			state := map[string]any{"Status": c.state, "OOMKilled": c.oom, "ExitCode": c.exit, "Error": "secret-error-text"}
			if c.health != "" {
				state["Health"] = map[string]any{"Status": c.health, "FailingStreak": c.failing,
					"Log": []map[string]any{{"Output": c.checkOutput}}}
			}
			json.NewEncoder(w).Encode(map[string]any{"Id": c.id, "RestartCount": c.restarts, "State": state})
			return
		}
		http.NotFound(w, r)
	default:
		fmt.Fprint(w, `{}`) // stats
	}
}

// engine starts a fake daemon and a client whose clock the test moves.
func engine(t *testing.T, ctrs ...*fakeCtr) (*fakeEngine, *Client, *time.Time) {
	t.Helper()
	f := &fakeEngine{ctrs: ctrs, inspects: map[string]int{}}
	srv := httptest.NewServer(f)
	t.Cleanup(srv.Close)
	c := New(config.Config{DockerHost: "tcp://" + srv.Listener.Addr().String(),
		DockerConcurrency: 4, PollInterval: 5 * time.Second})
	clock := time.Date(2026, 1, 1, 12, 0, 0, 0, time.UTC)
	c.now = func() time.Time { return clock }
	return f, c, &clock
}

// settle samples 5 s ticks until every listed container has been inspected
// once, which a small host takes a few ticks to do: a tick's share is a
// twelfth of the running containers, and at least one.
func settle(t *testing.T, c *Client, clock *time.Time, want int) {
	t.Helper()
	for i := 0; len(c.life) < want; i++ {
		if i > 100 {
			t.Fatalf("%d of %d containers inspected after 100 ticks", len(c.life), want)
		}
		c.Sample(context.Background())
		*clock = clock.Add(5 * time.Second)
	}
}

func (f *fakeEngine) total() (n int) {
	for _, v := range f.inspects {
		n += v
	}
	return n
}

func byName(r Result, name string) Container {
	for _, c := range r.Containers {
		if c.Name == name {
			return c
		}
	}
	return Container{}
}

// A tick inspects at most a twelfth of the running containers, rounded up, and
// every container still gets looked at again within a minute.
func TestInspectsAreSpreadOverTheMinute(t *testing.T) {
	var ctrs []*fakeCtr
	for i := 0; i < 31; i++ {
		ctrs = append(ctrs, &fakeCtr{id: fmt.Sprintf("%064d", i), name: fmt.Sprintf("c%02d", i),
			state: "running", status: "Up 2 hours", restarts: i})
	}
	f, c, clock := engine(t, ctrs...)

	last := map[string]time.Time{}
	var longest time.Duration
	for tick := 0; tick < 36; tick++ { // three minutes of 5 s ticks
		before := map[string]int{}
		for id, n := range f.inspects {
			before[id] = n
		}
		r := c.Sample(context.Background())
		if r.Running != 31 {
			t.Fatalf("tick %d: %d running", tick, r.Running)
		}
		done := 0
		for id, n := range f.inspects {
			if n == before[id] {
				continue
			}
			done++
			if n != before[id]+1 {
				t.Errorf("tick %d: %s inspected %d times in one tick", tick, id[len(id)-2:], n-before[id])
			}
			if prev, ok := last[id]; ok {
				longest = max(longest, clock.Sub(prev))
			}
			last[id] = *clock
		}
		if done > 3 {
			t.Errorf("tick %d: %d inspects, want at most 3", tick, done)
		}
		if tick == 11 && len(last) != 31 {
			t.Errorf("after a minute only %d of 31 containers were ever inspected", len(last))
		}
		*clock = clock.Add(5 * time.Second)
	}
	if longest > time.Minute {
		t.Errorf("a container went %v between inspects, want at most a minute", longest)
	}
	// Every container carries its own restart count by now.
	r := c.Sample(context.Background())
	for i := 0; i < 31; i++ {
		if got := byName(r, fmt.Sprintf("c%02d", i)).Restarts; got != i {
			t.Errorf("c%02d restarts = %d, want %d", i, got, i)
		}
	}
}

// A listing that no longer reads like the last inspect is inspected on the
// spot, not when its turn comes round. Text that only counts up is not a change.
func TestChangedListingInspectsAtOnce(t *testing.T) {
	web := &fakeCtr{id: "aaaaaaaaaaaaaaaa", name: "web", state: "running", status: "Up 1 hour", restarts: 1}
	db := &fakeCtr{id: "bbbbbbbbbbbbbbbb", name: "db", state: "running", status: "Up 1 hour", health: "healthy"}
	f, c, clock := engine(t, web, db)

	c.Sample(context.Background())
	if f.total() != 1 {
		t.Fatalf("a tick with two running containers made %d inspects, want 1", f.total())
	}
	settle(t, c, clock, 2)
	if f.total() != 2 {
		t.Fatalf("first sight made %d inspects, want 2", f.total())
	}

	web.status = "Up 2 hours"
	if c.Sample(context.Background()); f.total() != 2 {
		t.Errorf("Up 1 hour -> Up 2 hours made %d more inspects, want none", f.total()-2)
	}

	// web crashes and is restarted by its policy: the status stops reading "Up".
	*clock = clock.Add(5 * time.Second)
	web.state, web.status, web.restarts = "restarting", "Restarting (1) 2 seconds ago", 2
	r := c.Sample(context.Background())
	if f.inspects[web.id] != 2 || f.inspects[db.id] != 1 {
		t.Errorf("inspects after the change: web %d, db %d; want 2 and 1", f.inspects[web.id], f.inspects[db.id])
	}
	if got := byName(r, "web").Restarts; got != 2 {
		t.Errorf("web restarts = %d, want 2", got)
	}

	// The health word is part of the listing too.
	db.status, db.health, db.failing = "Up 1 hour (unhealthy)", "unhealthy", 6
	r = c.Sample(context.Background())
	if f.inspects[db.id] != 2 {
		t.Errorf("db inspected %d times, want 2 after going unhealthy", f.inspects[db.id])
	}
	if got := byName(r, "db").Failing; got != 6 {
		t.Errorf("db failing = %d, want 6", got)
	}
}

func TestLifecycleFieldsFollowTheListing(t *testing.T) {
	_, c, clock := engine(t,
		&fakeCtr{id: "aaaaaaaaaaaaaaaa", name: "crashed", state: "exited", status: "Exited (1) 2 days ago", exit: 1, restarts: 14},
		&fakeCtr{id: "bbbbbbbbbbbbbbbb", name: "clean", state: "exited", status: "Exited (0) 2 days ago"},
		&fakeCtr{id: "cccccccccccccccc", name: "oom", state: "exited", status: "Exited (137) 1 hour ago", exit: 137, oom: true},
		&fakeCtr{id: "dddddddddddddddd", name: "sick", state: "running", status: "Up 3 hours (unhealthy)", health: "unhealthy",
			failing: 6, exit: 3, checkOutput: "curl: (22) https://x.example/hook?token=abc123"},
		&fakeCtr{id: "eeeeeeeeeeeeeeee", name: "fine", state: "running", status: "Up 3 hours (healthy)", health: "healthy", failing: 2},
	)
	settle(t, c, clock, 5)
	r := c.Sample(context.Background())

	crashed := byName(r, "crashed")
	if crashed.Restarts != 14 || crashed.ExitCode == nil || *crashed.ExitCode != 1 || crashed.OOMKilled || crashed.Failing != 0 {
		t.Errorf("crashed = restarts %d exit %v oom %v failing %d", crashed.Restarts, crashed.ExitCode, crashed.OOMKilled, crashed.Failing)
	}
	if clean := byName(r, "clean"); clean.ExitCode == nil || *clean.ExitCode != 0 {
		t.Errorf("a clean exit must still report its code of 0, got %v", clean.ExitCode)
	}
	if oom := byName(r, "oom"); !oom.OOMKilled || oom.ExitCode == nil || *oom.ExitCode != 137 {
		t.Errorf("oom = %+v", oom)
	}
	sick := byName(r, "sick")
	if sick.Failing != 6 || sick.ExitCode != nil {
		t.Errorf("sick: failing %d (want 6), exit code %v (want none: it is running)", sick.Failing, sick.ExitCode)
	}
	if fine := byName(r, "fine"); fine.Failing != 0 {
		t.Errorf("a healthy container reports %d failing checks", fine.Failing)
	}

	// Content stays on the daemon: no health-check output, no error text.
	raw, err := json.Marshal(r)
	if err != nil {
		t.Fatal(err)
	}
	for _, leak := range []string{"token=abc123", "x.example", "secret-error-text"} {
		if strings.Contains(string(raw), leak) {
			t.Errorf("the frame carries %q", leak)
		}
	}
	// Fields that say nothing are not sent at all.
	var plain map[string]any
	var frame struct{ Containers []map[string]any }
	json.Unmarshal(raw, &frame)
	for _, ct := range frame.Containers {
		if ct["name"] == "fine" {
			plain = ct
		}
	}
	for _, k := range []string{"restarts", "oom_killed", "exit_code", "failing"} {
		if _, ok := plain[k]; ok {
			t.Errorf("a healthy container carries %q", k)
		}
	}
}

// A container that is removed takes its entry with it; one that is merely
// stopped keeps it, since the exit code is all there is to show for it.
func TestVanishedContainerLeavesTheCache(t *testing.T) {
	gone := &fakeCtr{id: "aaaaaaaaaaaaaaaa", name: "gone", state: "running", status: "Up 1 hour"}
	stopped := &fakeCtr{id: "bbbbbbbbbbbbbbbb", name: "stopped", state: "running", status: "Up 1 hour"}
	f, c, clock := engine(t, gone, stopped)
	settle(t, c, clock, 2)
	if len(c.life) != 2 {
		t.Fatalf("cache = %d entries, want 2", len(c.life))
	}

	*clock = clock.Add(5 * time.Second)
	stopped.state, stopped.status, stopped.exit = "exited", "Exited (2) 1 second ago", 2
	f.mu.Lock()
	f.ctrs = f.ctrs[1:]
	f.mu.Unlock()
	r := c.Sample(context.Background())
	if _, ok := c.life[gone.id]; ok {
		t.Error("the removed container is still cached")
	}
	if e, ok := c.life[stopped.id]; !ok || e.exit != 2 {
		t.Errorf("the stopped container's entry = %+v, %v", e, ok)
	}
	if got := byName(r, "stopped").ExitCode; got == nil || *got != 2 {
		t.Errorf("stopped exit code = %v, want 2", got)
	}

	// An exited container is inspected once, not once a minute.
	n := f.inspects[stopped.id]
	for i := 0; i < 20; i++ {
		*clock = clock.Add(10 * time.Second)
		c.Sample(context.Background())
	}
	if f.inspects[stopped.id] != n {
		t.Errorf("an unchanged exited container was inspected %d more times", f.inspects[stopped.id]-n)
	}
}

// An inspect that fails leaves what was known, and is tried again, rather than
// blanking the badges or waiting a minute.
func TestFailedInspectKeepsTheOldValue(t *testing.T) {
	web := &fakeCtr{id: "aaaaaaaaaaaaaaaa", name: "web", state: "running", status: "Up 1 hour", restarts: 3}
	f, c, clock := engine(t, web)
	settle(t, c, clock, 1)

	*clock = clock.Add(5 * time.Second)
	web.state, web.status, web.restarts = "restarting", "Restarting (1) 1 second ago", 4
	f.broken = true
	r := c.Sample(context.Background())
	if got := byName(r, "web").Restarts; got != 3 {
		t.Errorf("restarts after a failed inspect = %d, want the cached 3", got)
	}

	*clock = clock.Add(5 * time.Second)
	f.broken = false
	if got := byName(c.Sample(context.Background()), "web").Restarts; got != 4 {
		t.Errorf("restarts after the retry = %d, want 4", got)
	}
}
