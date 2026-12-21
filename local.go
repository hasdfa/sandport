//go:build linux

package main

import (
	"context"
	"encoding/json"
	"fmt"
	"os"
	"os/exec"
	"runtime"
	"syscall"
)

type localRequest struct {
	Args []string
	Env  map[string]string
}

func localCommand(ctx context.Context, workspace string, env map[string]string, argv []string) *exec.Cmd {
	payload, _ := json.Marshal(localRequest{Args: argv, Env: env})
	cmd := exec.CommandContext(ctx, "/proc/self/exe", "--local-init")
	if workspace == "" || os.Geteuid() == 0 {
		cmd.Err = fmt.Errorf("local backend requires a workspace and an unprivileged user")
		return cmd
	}
	cmd.Dir = workspace
	// No host environment or user-controlled loader settings during setup.
	cmd.Env = []string{"SANDPORT_EXEC=" + string(payload)}
	cmd.SysProcAttr = &syscall.SysProcAttr{
		Cloneflags: syscall.CLONE_NEWUSER | syscall.CLONE_NEWNS | syscall.CLONE_NEWNET |
			syscall.CLONE_NEWPID | syscall.CLONE_NEWIPC | syscall.CLONE_NEWUTS,
		UidMappings: []syscall.SysProcIDMap{{ContainerID: 0, HostID: os.Geteuid(), Size: 1}},
		GidMappings: []syscall.SysProcIDMap{{ContainerID: 0, HostID: os.Getegid(), Size: 1}},
		Pdeathsig:   syscall.SIGKILL,
		Setsid:      true,
	}
	return cmd
}

func init() {
	if len(os.Args) != 2 || os.Args[1] != "--local-init" {
		return
	}
	runtime.LockOSThread()
	var req localRequest
	if os.Getpid() != 1 || json.Unmarshal([]byte(os.Getenv("SANDPORT_EXEC")), &req) != nil || len(req.Args) == 0 {
		os.Exit(126)
	}
	if err := localRoot(); err != nil {
		fmt.Fprintln(os.Stderr, "local sandbox setup:", err)
		os.Exit(126)
	}
	os.Clearenv()
	os.Setenv("HOME", "/workspace")
	os.Setenv("PATH", "/usr/bin:/bin")
	for key, value := range req.Env {
		if err := os.Setenv(key, value); err != nil {
			os.Exit(126)
		}
	}
	// Executing as PID 1 makes the kernel kill all descendants on exit or cancellation.
	path, err := exec.LookPath(req.Args[0])
	if err == nil {
		err = syscall.Exec(path, req.Args, os.Environ())
	}
	fmt.Fprintln(os.Stderr, err)
	os.Exit(127)
}

func localRoot() error {
	if err := syscall.Mount("", "/", "", syscall.MS_REC|syscall.MS_PRIVATE, ""); err != nil {
		return err
	}
	if err := syscall.Sethostname([]byte("sandbox")); err != nil {
		return err
	}
	// Reopen on this mount namespace's copy before /tmp hides a test binary.
	path, err := os.Executable()
	if err != nil {
		return err
	}
	bin, err := os.Open(path)
	if err != nil {
		return err
	}
	defer bin.Close()
	// The cwd still references the original workspace, even if it lives under /tmp.
	const safe = syscall.MS_NOSUID | syscall.MS_NODEV
	if err := syscall.Mount("tmpfs", "/tmp", "tmpfs", safe, "size=64m,mode=755"); err != nil {
		return err
	}
	for _, path := range []string{"dev", "proc", "tmp", "workspace"} {
		if err := os.MkdirAll("/tmp/"+path, 0755); err != nil {
			return err
		}
	}
	for _, dir := range []string{"/usr/bin", "/usr/lib", "/usr/lib64", "/etc/alternatives"} {
		if _, err := os.Stat(dir); os.IsNotExist(err) && (dir == "/usr/lib64" || dir == "/etc/alternatives") {
			continue
		}
		if err := os.MkdirAll("/tmp"+dir, 0755); err != nil {
			return err
		}
		if err := localBind(dir, "/tmp"+dir, safe|syscall.MS_RDONLY); err != nil {
			return err
		}
	}
	for _, name := range []string{"bin", "lib", "lib64"} {
		if err := os.Symlink("usr/"+name, "/tmp/"+name); err != nil {
			return err
		}
	}
	if err := os.WriteFile("/tmp/.sandport", nil, 0500); err != nil {
		return err
	}
	if err := localBind(fmt.Sprintf("/proc/self/fd/%d", bin.Fd()), "/tmp/.sandport", safe|syscall.MS_RDONLY); err != nil {
		return err
	}
	for _, dev := range []string{"/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"} {
		if err := os.WriteFile("/tmp"+dev, nil, 0600); err != nil {
			return err
		}
		if err := localBind(dev, "/tmp"+dev, syscall.MS_NOSUID|syscall.MS_NOEXEC|syscall.MS_RDONLY); err != nil {
			return err
		}
	}
	if err := syscall.Mount("proc", "/tmp/proc", "proc", safe|syscall.MS_NOEXEC|syscall.MS_RDONLY, "subset=pid"); err != nil {
		return err
	}
	if err := localBind(".", "/tmp/workspace", safe); err != nil {
		return err
	}
	if err := os.Chdir("/tmp"); err != nil {
		return err
	}
	if err := syscall.PivotRoot(".", "."); err != nil {
		return err
	}
	if err := syscall.Unmount(".", syscall.MNT_DETACH); err != nil {
		return err
	}
	if err := os.Chdir("/workspace"); err != nil {
		return err
	}
	// Disable uid 0's special privileges on exec and prevent setuid/file capabilities.
	const noRootLocked, prSetNoNewPrivs = 3, 38
	if _, _, errno := syscall.Syscall(syscall.SYS_PRCTL, syscall.PR_SET_SECUREBITS, noRootLocked, 0); errno != 0 {
		return errno
	}
	if _, _, errno := syscall.Syscall(syscall.SYS_PRCTL, prSetNoNewPrivs, 1, 0); errno != 0 {
		return errno
	}
	return nil
}

func localBind(source, target string, flags uintptr) error {
	if err := syscall.Mount(source, target, "", syscall.MS_BIND, ""); err != nil {
		return fmt.Errorf("mount %s: %w", source, err)
	}
	if err := syscall.Mount("", target, "", syscall.MS_BIND|syscall.MS_REMOUNT|flags, ""); err != nil {
		return fmt.Errorf("remount %s: %w", source, err)
	}
	return nil
}
