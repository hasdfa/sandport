//go:build guesthelper

package main

import (
	"context"
	"encoding/json"
	"os"
	"runtime"
	"time"
)

// The Bun executable embeds only this launcher and the shared guest and namespace code.
func main() {
	if len(os.Args) != 2 {
		os.Exit(2)
	}
	if os.Args[0] == "/.sandport" && os.Args[1] == "--idle" {
		for {
			time.Sleep(time.Hour)
		}
	}
	if os.Args[1] != "--local" && os.Args[1] != "--probe" {
		os.Exit(2)
	}
	var env map[string]string
	if json.Unmarshal([]byte(os.Getenv("SANDPORT_ENV")), &env) != nil {
		os.Exit(2)
	}
	argv := []string{"/.sandport", "--guest"}
	if os.Args[1] == "--probe" {
		argv = []string{"/bin/true"}
	}
	runtime.LockOSThread()
	cmd := localCommand(context.Background(), ".", env, argv)
	cmd.Stdin, cmd.Stdout, cmd.Stderr = os.Stdin, os.Stdout, os.Stderr
	if cmd.Run() != nil {
		os.Exit(1)
	}
}
