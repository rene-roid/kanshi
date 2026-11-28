package config

import (
	"bufio"
	"bytes"
	"os"
	"path/filepath"
	"strings"
	"time"
)

// FileName is the optional settings file. It uses the same KEY=VALUE format
// as a Compose .env file, so the two are interchangeable.
const FileName = "kanshi.env"

// findFile picks the settings file: an explicit path (flag, then
// KANSHI_CONFIG), else kanshi.env next to the executable, else one in the
// user's config directory. When none exists it still returns where one should
// be created, so the dashboard has somewhere to save an access change.
func findFile(explicit string) (path string, exists bool) {
	if explicit == "" {
		explicit = strings.TrimSpace(os.Getenv("KANSHI_CONFIG"))
	}
	if explicit != "" {
		return explicit, isFile(explicit)
	}
	if exe, err := os.Executable(); err == nil {
		if p := filepath.Join(filepath.Dir(exe), FileName); isFile(p) {
			return p, true
		}
	}
	dir, err := os.UserConfigDir()
	if err != nil {
		// No HOME and no XDG_CONFIG_HOME: there is nowhere to persist to.
		return "", false
	}
	p := filepath.Join(dir, "kanshi", FileName)
	return p, isFile(p)
}

func isFile(p string) bool {
	info, err := os.Stat(p)
	return err == nil && info.Mode().IsRegular()
}

// ReadFile parses a KEY=VALUE file. Blank lines and # comments are skipped, an
// "export " prefix is tolerated, and a value may be wrapped in single or double
// quotes.
func ReadFile(path string) (map[string]string, error) {
	raw, err := os.ReadFile(path)
	if err != nil {
		return nil, err
	}
	out := make(map[string]string)
	sc := bufio.NewScanner(bytes.NewReader(raw))
	for sc.Scan() {
		key, value, ok := parseLine(sc.Text())
		if ok {
			out[key] = value
		}
	}
	return out, sc.Err()
}

func parseLine(line string) (key, value string, ok bool) {
	line = strings.TrimSpace(line)
	if line == "" || line[0] == '#' {
		return "", "", false
	}
	line = strings.TrimPrefix(line, "export ")
	key, value, ok = strings.Cut(line, "=")
	if !ok {
		return "", "", false
	}
	key = strings.TrimSpace(key)
	value = strings.TrimSpace(value)
	if n := len(value); n >= 2 && (value[0] == '"' || value[0] == '\'') && value[n-1] == value[0] {
		value = value[1 : n-1]
	} else if i := strings.Index(value, " #"); i >= 0 {
		value = strings.TrimSpace(value[:i]) // trailing comment on an unquoted value
	}
	return key, value, key != ""
}

// Writable reports whether SaveValue could write path: its directory can be
// created and written to. In a container with a read-only root filesystem it
// cannot, and the dashboard says so instead of offering to save.
func Writable(path string) bool {
	dir := filepath.Dir(path)
	if err := os.MkdirAll(dir, 0o755); err != nil {
		return false
	}
	f, err := os.CreateTemp(dir, tempPatterns[0])
	if err != nil {
		return false
	}
	f.Close()
	os.Remove(f.Name())
	return true
}

// Temporary files Writable and SaveValue make next to the settings file.
var tempPatterns = []string{".kanshi-*.tmp", ".kanshi-*.env"}

// RemoveLeftovers deletes the temporary files that a save cut short by a
// crash left next to path. Only ones over a minute old go, so a save that is
// under way right now in another kanshi using the same folder is left alone.
func RemoveLeftovers(path string) {
	if path == "" {
		return
	}
	dir := filepath.Dir(path)
	entries, err := os.ReadDir(dir)
	if err != nil {
		return
	}
	for _, e := range entries {
		if !e.Type().IsRegular() || !isTemp(e.Name()) {
			continue
		}
		if info, err := e.Info(); err == nil && time.Since(info.ModTime()) > time.Minute {
			_ = os.Remove(filepath.Join(dir, e.Name()))
		}
	}
}

func isTemp(name string) bool {
	for _, p := range tempPatterns {
		if ok, _ := filepath.Match(p, name); ok {
			return true
		}
	}
	return false
}

// SaveValue sets one key in the file, keeping every other line — comments
// included — exactly as it was. The file and its directory are created if
// needed, and the write goes through a rename so a crash cannot leave half a
// file behind.
func SaveValue(path, key, value string) error {
	raw, err := os.ReadFile(path)
	if err != nil && !os.IsNotExist(err) {
		return err
	}
	var lines []string
	if len(raw) > 0 {
		lines = strings.Split(strings.TrimRight(string(raw), "\r\n"), "\n")
	}
	entry := key + "=" + value
	replaced := false
	for i, line := range lines {
		if k, _, ok := parseLine(strings.TrimRight(line, "\r")); ok && k == key {
			if !replaced {
				lines[i] = entry
				replaced = true
			} else {
				lines[i] = "# " + line // a later duplicate would win; neutralise it
			}
		}
	}
	if !replaced {
		lines = append(lines, entry)
	}

	if err := os.MkdirAll(filepath.Dir(path), 0o755); err != nil {
		return err
	}
	tmp, err := os.CreateTemp(filepath.Dir(path), tempPatterns[1])
	if err != nil {
		return err
	}
	defer os.Remove(tmp.Name())
	// A temporary file is private to its owner. The file it replaces may be
	// someone's bind-mounted .env, which they still need to read.
	if info, err := os.Stat(path); err == nil {
		if err := tmp.Chmod(info.Mode().Perm()); err != nil {
			tmp.Close()
			return err
		}
	}
	if _, err := tmp.WriteString(strings.Join(lines, "\n") + "\n"); err != nil {
		tmp.Close()
		return err
	}
	if err := tmp.Close(); err != nil {
		return err
	}
	return os.Rename(tmp.Name(), path)
}
