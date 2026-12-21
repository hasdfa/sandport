package main

import (
	"context"
	"errors"
	"fmt"
	"net"
	"os"
	"os/exec"
	"strconv"
	"strings"
	"time"
)

func (b *box) container() string { return "sandport-" + b.ID }

func docker(input string, args ...string) (string, error) {
	ctx, cancel := context.WithTimeout(context.Background(), 20*time.Second)
	defer cancel()
	cmd := exec.CommandContext(ctx, "docker", args...)
	cmd.Stdin = strings.NewReader(input)
	out, err := cmd.CombinedOutput()
	return strings.TrimSpace(string(out)), err
}

func (s *service) boot(b *box, image, entry string, env map[string]string, mounts []string, internet bool) error {
	exe, err := os.Executable()
	if err != nil || !mountFieldSafe(exe) {
		return errors.New("invalid binary path")
	}
	// Pass values through stdin so workload credentials never appear in ps or change the Docker client's environment.
	var vars strings.Builder
	for k, v := range env {
		fmt.Fprintf(&vars, "%s=%s\n", k, v)
	}
	name := b.container()
	network := []string{"network", "create", "--label", "sandport.id=" + b.ID}
	if !internet {
		network = append(network, "--internal")
	}
	if _, err = docker("", append(network, name)...); err != nil {
		return err
	}
	args := []string{"create", "--name", name, "--label", "sandport.id=" + b.ID, "--network", name, "--pull=never",
		"--init", "--cap-drop=MKNOD", "--cpus", strconv.Itoa(b.CPU), "--memory", strconv.Itoa(b.RAM) + "m", "--pids-limit", "512",
		"--log-opt", "max-size=10m", "--log-opt", "max-file=2", "--env-file", "/dev/stdin",
		"--mount", "type=bind,source=" + exe + ",target=/.sandport,readonly"}
	args = append(args, mounts...)
	switch {
	case entry != "":
		words := strings.Fields(entry)
		if len(words) == 0 {
			return errors.New("invalid entrypoint")
		}
		args = append(args, "--entrypoint", words[0], image)
		args = append(args, words[1:]...)
	case b.Template == s.template && s.template == "default":
		args = append(args, "--security-opt=no-new-privileges", "--cap-drop=ALL", "--workdir=/workspace", "--entrypoint", "/.sandport", image, "--idle")
	default:
		args = append(args, image)
	}
	if _, err = docker(vars.String(), args...); err != nil {
		return err
	}
	return b.startContainer()
}

func init() {
	if len(os.Args) == 2 && os.Args[0] == "/.sandport" && os.Args[1] == "--idle" {
		for {
			time.Sleep(time.Hour)
		}
	}
}

func (b *box) startContainer() error {
	action := "start"
	if b.Paused {
		action = "unpause"
	}
	if _, err := docker("", action, b.container()); err != nil {
		return err
	}
	if err := b.inspect(); err != nil {
		return err
	}
	if b.State != "running" {
		return errors.New("container did not stay running")
	}
	return nil
}

func (b *box) inspect() error {
	out, err := docker("", "inspect", "--type", "container", "--format", `{{index .Config.Labels "sandport.id"}} {{.State.Status}} {{range .NetworkSettings.Networks}}{{.IPAddress}}{{end}}`, b.container())
	if err != nil {
		if strings.Contains(out, "No such") {
			b.State = "lost"
			b.IP = ""
			return nil
		}
		return errors.New("cannot inspect Docker container")
	}
	parts := strings.Fields(out)
	if len(parts) < 2 || parts[0] != b.ID {
		return errors.New("unexpected container identity")
	}
	b.Paused = parts[1] == "paused"
	if parts[1] != "running" {
		b.IP = ""
		if b.State != "archived" {
			b.State = "stopped"
		}
		return nil
	}
	if len(parts) != 3 || net.ParseIP(parts[2]) == nil {
		return errors.New("missing private bridge IP")
	}
	b.State, b.IP = "running", parts[2]
	return nil
}

func (b *box) cleanup() error {
	if out, err := docker("", "rm", "-fv", b.container()); err != nil && !strings.Contains(out, "No such container") {
		return errors.New("container removal failed")
	}
	if out, err := docker("", "network", "rm", b.container()); err != nil && !strings.Contains(out, "not found") {
		return errors.New("network removal failed")
	}
	return nil
}
