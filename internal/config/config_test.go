package config

import (
	"os"
	"path/filepath"
	"runtime"
	"strconv"
	"strings"
	"testing"
	"time"
)

func TestParseLine(t *testing.T) {
	cases := []struct {
		in, key, value string
		ok             bool
	}{
		{"KANSHI_PORT=8100", "KANSHI_PORT", "8100", true},
		{"  export KANSHI_ACCESS = lan,tailscale ", "KANSHI_ACCESS", "lan,tailscale", true},
		{`KANSHI_STORAGE_ROOTS="C:\,D:\"`, "KANSHI_STORAGE_ROOTS", `C:\,D:\`, true},
		{"KANSHI_ACCESS=local # only this machine", "KANSHI_ACCESS", "local", true},
		{"# KANSHI_PORT=1", "", "", false},
		{"", "", "", false},
		{"no equals sign", "", "", false},
	}
	for _, c := range cases {
		k, v, ok := parseLine(c.in)
		if k != c.key || v != c.value || ok != c.ok {
			t.Errorf("parseLine(%q) = %q, %q, %v; want %q, %q, %v", c.in, k, v, ok, c.key, c.value, c.ok)
		}
	}
}

func TestSaveValueKeepsTheRestOfTheFile(t *testing.T) {
	path := filepath.Join(t.TempDir(), "sub", FileName)
	if err := SaveValue(path, "KANSHI_ACCESS", "lan"); err != nil {
		t.Fatal(err)
	}
	os.WriteFile(path, []byte("# my settings\nKANSHI_PORT=9000\nKANSHI_ACCESS=lan\nKANSHI_ACCESS=all\n"), 0o644)
	if err := SaveValue(path, "KANSHI_ACCESS", "tailscale"); err != nil {
		t.Fatal(err)
	}
	got, _ := os.ReadFile(path)
	want := "# my settings\nKANSHI_PORT=9000\nKANSHI_ACCESS=tailscale\n# KANSHI_ACCESS=all\n"
	if string(got) != want {
		t.Errorf("file after save:\n%s\nwant:\n%s", got, want)
	}
	values, _ := ReadFile(path)
	if values["KANSHI_ACCESS"] != "tailscale" || values["KANSHI_PORT"] != "9000" {
		t.Errorf("read back %v", values)
	}
}

func TestLoadPrecedence(t *testing.T) {
	file := filepath.Join(t.TempDir(), FileName)
	os.WriteFile(file, []byte("KANSHI_ACCESS=lan\nKANSHI_PORT=9000\nKANSHI_POLL_INTERVAL=7\n"), 0o644)
	for _, k := range []string{"KANSHI_ACCESS", "KANSHI_HOST", "KANSHI_PORT", "KANSHI_POLL_INTERVAL", "KANSHI_CONFIG", "DOCKER_HOST", "KANSHI_DOCKER_SOCKET"} {
		t.Setenv(k, "")
	}

	cfg := Load(Flags{File: file})
	if cfg.Access != "lan" || cfg.AccessSource != SourceFile || cfg.Port != 9000 || cfg.PollInterval.Seconds() != 7 {
		t.Errorf("file only: access=%q (%s) port=%d poll=%v", cfg.Access, cfg.AccessSource, cfg.Port, cfg.PollInterval)
	}

	t.Setenv("KANSHI_HOST", "0.0.0.0")
	cfg = Load(Flags{File: file})
	if cfg.Access != "all" || cfg.AccessSource != SourceEnv {
		t.Errorf("legacy KANSHI_HOST in env should beat the file: %q (%s)", cfg.Access, cfg.AccessSource)
	}

	t.Setenv("KANSHI_ACCESS", "tailscale")
	cfg = Load(Flags{File: file})
	if cfg.Access != "tailscale" || cfg.AccessSource != SourceEnv {
		t.Errorf("KANSHI_ACCESS should beat KANSHI_HOST: %q (%s)", cfg.Access, cfg.AccessSource)
	}

	cfg = Load(Flags{File: file, Access: "local", Port: 8200})
	if cfg.Access != "local" || cfg.AccessSource != SourceFlag || cfg.Port != 8200 {
		t.Errorf("flags should win: %q (%s) port %d", cfg.Access, cfg.AccessSource, cfg.Port)
	}
}

func TestLoadDefaults(t *testing.T) {
	for _, k := range []string{"KANSHI_ACCESS", "KANSHI_HOST", "KANSHI_STORAGE_ROOTS", "DOCKER_HOST", "KANSHI_DOCKER_SOCKET"} {
		t.Setenv(k, "")
	}
	cfg := Load(Flags{File: filepath.Join(t.TempDir(), "missing.env")})
	if cfg.Access != "local" || cfg.AccessSource != SourceDefault {
		t.Errorf("default access = %q (%s), want local", cfg.Access, cfg.AccessSource)
	}
	if len(cfg.StorageRoots) != 1 || cfg.StorageRoots[0] != "auto" {
		t.Errorf("default roots = %v", cfg.StorageRoots)
	}
	if !strings.Contains(cfg.DockerHost, "://") {
		t.Errorf("default docker host %q has no scheme", cfg.DockerHost)
	}
	if cfg.FileLoaded {
		t.Error("a missing file must not count as loaded")
	}

	t.Setenv("KANSHI_DOCKER_SOCKET", "/run/docker.sock")
	if got := Load(Flags{}).DockerHost; got != "unix:///run/docker.sock" {
		t.Errorf("legacy socket path became %q", got)
	}
}

func TestWritable(t *testing.T) {
	if !Writable(filepath.Join(t.TempDir(), "new", FileName)) {
		t.Error("a fresh temp directory should be writable")
	}
	blocker := filepath.Join(t.TempDir(), "file")
	os.WriteFile(blocker, nil, 0o644)
	if Writable(filepath.Join(blocker, "sub", FileName)) {
		t.Error("a path under a regular file cannot be written")
	}
}

// Every numeric setting rejects what is not a sensible number of its kind and
// falls back to its default, saying so. NaN, Inf and 1e12 used to become a
// negative interval, and a poller that never sleeps.
func TestNumbersOutOfRangeFallBack(t *testing.T) {
	file := filepath.Join(t.TempDir(), FileName)
	type check struct {
		key  string
		bad  []string
		good map[string]string // value -> what Load makes of it
		get  func(Config) string
		def  string
	}
	secs := func(d time.Duration) string { return strconv.FormatFloat(d.Seconds(), 'g', -1, 64) }
	common := []string{"NaN", "Inf", "-Inf", "1e12", "1e30", "-1", "5s", "0x10"}
	checks := []check{
		{"KANSHI_POLL_INTERVAL", append(common, "0", "0.0000001", "0.5", "3601"), map[string]string{"1": "1", "2.5": "2.5", "3600": "3600"},
			func(c Config) string { return secs(c.PollInterval) }, "5"},
		{"KANSHI_IDLE_TIMEOUT", append(common, "0", "4.9", "86401"), map[string]string{"5": "5", "600": "600"},
			func(c Config) string { return secs(c.IdleTimeout) }, "30"},
		{"KANSHI_HISTORY_INTERVAL", append(common, "0", "1", "4"), map[string]string{"5": "5", "60": "60"},
			func(c Config) string { return secs(c.HistoryInterval) }, "30"},
		{"KANSHI_STORAGE_INTERVAL", append(common, "0", "59"), map[string]string{"60": "60", "86400": "86400"},
			func(c Config) string { return secs(c.StorageInterval) }, "21600"},
		{"KANSHI_STORAGE_MIN_RESCAN", append(common, "0", "0.5"), map[string]string{"1": "1", "300": "300"},
			func(c Config) string { return secs(c.StorageMinRescan) }, "30"},
		{"KANSHI_STORAGE_CPU", append(common, "0", "0.5", "101"), map[string]string{"1": "1", "25.5": "25.5", "100": "100"},
			func(c Config) string { return strconv.FormatFloat(c.StorageCPU, 'g', -1, 64) }, "10"},
		{"KANSHI_HISTORY_DAYS", append(common, "367", "-0.5"), map[string]string{"0": "0", "0.5": "0.5", "366": "366"},
			func(c Config) string { return strconv.FormatFloat(c.HistoryRetention.Hours()/24, 'g', -1, 64) }, "0"},
		{"KANSHI_DOCKER_CONCURRENCY", append(common, "0", "65", "2.5"), map[string]string{"1": "1", "64": "64"},
			func(c Config) string { return strconv.Itoa(c.DockerConcurrency) }, "8"},
		{"KANSHI_TREE_DEPTH", append(common, "0", "33"), map[string]string{"1": "1", "32": "32"},
			func(c Config) string { return strconv.Itoa(c.TreeDepth) }, "4"},
		{"KANSHI_PORT", append(common, "0", "65536"), map[string]string{"1": "1", "8200": "8200", "65535": "65535"},
			func(c Config) string { return strconv.Itoa(c.Port) }, "8100"},
	}
	for _, c := range checks {
		for _, v := range c.bad {
			t.Setenv(c.key, v)
			cfg := Load(Flags{File: file})
			if got := c.get(cfg); got != c.def {
				t.Errorf("%s=%s gives %s, want the default %s", c.key, v, got, c.def)
			}
			if len(cfg.Warnings) != 1 || !strings.Contains(cfg.Warnings[0], c.key) || !strings.HasSuffix(cfg.Warnings[0], "using "+c.def) {
				t.Errorf("%s=%s warns %q, want one warning naming it", c.key, v, cfg.Warnings)
			}
		}
		for v, want := range c.good {
			t.Setenv(c.key, v)
			cfg := Load(Flags{File: file})
			if got := c.get(cfg); got != want || len(cfg.Warnings) != 0 {
				t.Errorf("%s=%s gives %s with warnings %q, want %s and none", c.key, v, got, cfg.Warnings, want)
			}
		}
		t.Setenv(c.key, "")
	}
}

func TestSaveValueKeepsTheFileMode(t *testing.T) {
	if runtime.GOOS == "windows" {
		t.Skip("Windows has no permission bits to keep")
	}
	for _, mode := range []os.FileMode{0o644, 0o640, 0o664} {
		path := filepath.Join(t.TempDir(), FileName)
		if err := os.WriteFile(path, []byte("KANSHI_ACCESS=local\n"), mode); err != nil {
			t.Fatal(err)
		}
		if err := os.Chmod(path, mode); err != nil { // past the umask
			t.Fatal(err)
		}
		if err := SaveValue(path, "KANSHI_ACCESS", "lan"); err != nil {
			t.Fatal(err)
		}
		info, err := os.Stat(path)
		if err != nil {
			t.Fatal(err)
		}
		if got := info.Mode().Perm(); got != mode {
			t.Errorf("a %v file is %v after saving", mode, got)
		}
		if values, _ := ReadFile(path); values["KANSHI_ACCESS"] != "lan" {
			t.Errorf("saved %v", values)
		}
	}
}

func TestStorageRefreshIsAnOnOffSwitch(t *testing.T) {
	file := filepath.Join(t.TempDir(), FileName)
	if cfg := Load(Flags{File: file}); cfg.StorageRefresh {
		t.Error("the background refresh should be off unless asked for")
	}
	for v, want := range map[string]bool{"on": true, "ON": true, "true": true, "1": true, "yes": true, "off": false, "false": false, "0": false, "no": false} {
		t.Setenv("KANSHI_STORAGE_REFRESH", v)
		if cfg := Load(Flags{File: file}); cfg.StorageRefresh != want || len(cfg.Warnings) != 0 {
			t.Errorf("KANSHI_STORAGE_REFRESH=%s gives %v with warnings %q, want %v", v, cfg.StorageRefresh, cfg.Warnings, want)
		}
	}
	t.Setenv("KANSHI_STORAGE_REFRESH", "sometimes")
	cfg := Load(Flags{File: file})
	if cfg.StorageRefresh || len(cfg.Warnings) != 1 || !strings.HasSuffix(cfg.Warnings[0], "using off") {
		t.Errorf("KANSHI_STORAGE_REFRESH=sometimes gives %v with warnings %q, want off and one warning", cfg.StorageRefresh, cfg.Warnings)
	}
}
