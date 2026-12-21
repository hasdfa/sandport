//go:build linux

package main

import (
	"context"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

func TestLocalIsolation(t *testing.T) {
	dir := t.TempDir()
	t.Setenv("PRIVATE_HOST_VAR", "hidden")
	check := func(want string, argv ...string) {
		t.Helper()
		cmd := localCommand(t.Context(), dir, map[string]string{"MESSAGE": "test data"}, argv)
		cmd.Stdin = strings.NewReader("stdin")
		out, err := cmd.CombinedOutput()
		if err != nil || string(out) != want {
			t.Fatalf("local command %v: got %q, err %v, want %q", argv, out, err, want)
		}
	}
	check("", "sh", "-ec", `
		test -z "$PRIVATE_HOST_VAR$SANDPORT_EXEC"
		test "$PWD" = /workspace
		test ! -e /etc/passwd
		test ! -e /home
		test "$(hostname)" = sandbox
		grep -Eq '^CapEff:[[:space:]]+0+$' /proc/self/status
		grep -Eq '^NoNewPrivs:[[:space:]]+1$' /proc/self/status
		test "$(wc -l < /proc/self/net/dev)" = 3
		for p in /usr/bin /usr/lib; do
			if touch "$p/.sandport-probe" 2>/dev/null; then exit 1; fi
		done
		echo "$MESSAGE" > result
		cat >> result
		echo temporary > /tmp/ephemeral
	`)
	check("test data\nstdin", "/bin/sh", "-ec", "test ! -e /tmp/ephemeral && cat result")
	check("1", "sh", "-c", "printf %s $$")
}

func TestLocalCancel(t *testing.T) {
	dir := t.TempDir()
	ctx, cancel := context.WithTimeout(t.Context(), 250*time.Millisecond)
	defer cancel()
	cmd := localCommand(ctx, dir, nil, []string{"sh", "-ec", `touch started; (sleep 0.5; touch leaked) & wait`})
	start := time.Now()
	if err := cmd.Run(); err == nil || ctx.Err() != context.DeadlineExceeded {
		t.Fatalf("expected deadline, got %v and %v", err, ctx.Err())
	}
	if _, err := os.Stat(filepath.Join(dir, "started")); err != nil {
		t.Fatal(err)
	}
	time.Sleep(time.Until(start.Add(time.Second)))
	if _, err := os.Stat(filepath.Join(dir, "leaked")); !os.IsNotExist(err) {
		t.Fatal("sandbox child survived the deadline")
	}
}
