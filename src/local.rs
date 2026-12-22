use rustix::{
    fs::{OFlags, fcntl_setfl},
    io::retry_on_intr,
    mount::{
        MountFlags as Mount, MountPropagationFlags as Propagation, UnmountFlags, mount, mount_bind,
        mount_change, mount_remount, unmount,
    },
    process::{self, Pid, Signal, WaitOptions},
    system::sethostname,
    thread::{self, CapabilitiesSecureBits as Caps, UnshareFlags as Ns},
};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{self, Read},
    os::{fd::AsRawFd, unix::fs::symlink, unix::process::CommandExt},
    path::Path,
    process::Command,
};

/// Run only in a fresh, single-threaded launcher with the workspace as its cwd.
pub fn run(probe: bool) -> io::Result<()> {
    let uid = process::geteuid().as_raw();
    let gid = process::getegid().as_raw();
    if uid == 0 {
        return Err(io::Error::other("Local mode requires an unprivileged user"));
    }
    let vars: BTreeMap<String, String> =
        serde_json::from_str(&env::var("SANDPORT_ENV").map_err(io::Error::other)?)?;
    let server = process::getppid();
    let namespaces = Ns::NEWUSER | Ns::NEWNS | Ns::NEWNET | Ns::NEWPID | Ns::NEWIPC | Ns::NEWUTS;
    // SAFETY: this process has no other threads or shared descriptor table.
    unsafe { thread::unshare_unsafe(namespaces)? };
    process::set_parent_process_death_signal(Some(Signal::KILL))?;
    if process::getppid() != server {
        return Err(io::Error::other("Server exited during setup"));
    }
    fs::write("/proc/self/uid_map", format!("0 {uid} 1\n"))?;
    fs::write("/proc/self/setgroups", "deny\n")?;
    fs::write("/proc/self/gid_map", format!("0 {gid} 1\n"))?;

    let (mut alive, guard) = io::pipe()?;
    fcntl_setfl(&alive, OFlags::NONBLOCK)?;
    // SAFETY: the single-threaded launcher forks once to enter the new PID namespace.
    let child = unsafe { libc::fork() };
    if child < 0 {
        return Err(io::Error::last_os_error());
    }
    if let Some(pid) = Pid::from_raw(child) {
        let status = retry_on_intr(|| process::waitpid(Some(pid), WaitOptions::empty()))?;
        return match status {
            Some((_, status)) if status.exit_status() == Some(0) => Ok(()),
            _ => Err(io::Error::other("Local guest failed")),
        };
    }

    // PID 1 cannot see its parent. The pipe detects cancellation before the death signal was armed.
    process::set_parent_process_death_signal(Some(Signal::KILL))?;
    drop(guard);
    if !process::getpid().is_init()
        || !matches!(alive.read(&mut [0]), Err(e) if e.kind() == io::ErrorKind::WouldBlock)
    {
        return Err(io::Error::other("Local launcher unavailable"));
    }
    drop(alive);
    process::setsid()?;
    // SAFETY: mark inherited descriptors close-on-exec, leaving the three protocol streams open.
    if unsafe {
        libc::syscall(
            libc::SYS_close_range,
            3u32,
            u32::MAX,
            libc::CLOSE_RANGE_CLOEXEC,
        )
    } < 0
    {
        return Err(io::Error::last_os_error());
    }
    setup_root()?;
    thread::set_capabilities_secure_bits(Caps::NO_ROOT | Caps::NO_ROOT_LOCKED)?;
    thread::set_no_new_privs(true)?;
    let mut guest = if probe {
        Command::new("/bin/true")
    } else {
        let mut cmd = Command::new("/.sandport");
        cmd.arg("--guest");
        cmd
    };
    Err(guest
        .env_clear()
        .env("HOME", "/workspace")
        .env("PATH", "/usr/bin:/bin")
        .envs(vars)
        .exec())
}

fn bind(source: &str, target: &str, flags: Mount) -> io::Result<()> {
    mount_bind(source, target)?;
    mount_remount(target, Mount::BIND | flags, "")?;
    Ok(())
}

fn setup_root() -> io::Result<()> {
    mount_change("/", Propagation::PRIVATE | Propagation::REC)?;
    sethostname(b"sandbox")?;
    // Keep references to the executable and workspace even when /tmp covers their paths.
    let binary = fs::File::open(env::current_exe()?)?;
    let safe = Mount::NOSUID | Mount::NODEV;
    mount("tmpfs", "/tmp", "tmpfs", safe, c"size=64m,mode=755")?;
    for dir in ["dev", "proc", "tmp", "workspace"] {
        fs::create_dir(format!("/tmp/{dir}"))?;
    }
    fs::create_dir("/tmp/dev/pts")?;
    mount(
        "devpts",
        "/tmp/dev/pts",
        "devpts",
        Mount::NOSUID | Mount::NOEXEC,
        c"newinstance,ptmxmode=0666,mode=0620",
    )?;
    symlink("pts/ptmx", "/tmp/dev/ptmx")?;
    for dir in ["/usr/bin", "/usr/lib", "/usr/lib64", "/etc/alternatives"] {
        if matches!(dir, "/usr/lib64" | "/etc/alternatives") && !Path::new(dir).try_exists()? {
            continue;
        }
        let target = format!("/tmp{dir}");
        fs::create_dir_all(&target)?;
        bind(dir, &target, safe | Mount::RDONLY)?;
    }
    for name in ["bin", "lib", "lib64"] {
        symlink(format!("usr/{name}"), format!("/tmp/{name}"))?;
    }
    fs::File::create("/tmp/.sandport")?;
    bind(
        &format!("/proc/self/fd/{}", binary.as_raw_fd()),
        "/tmp/.sandport",
        safe | Mount::RDONLY,
    )?;
    for dev in ["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"] {
        let target = format!("/tmp{dev}");
        fs::File::create(&target)?;
        bind(dev, &target, Mount::NOSUID | Mount::NOEXEC | Mount::RDONLY)?;
    }
    mount(
        "proc",
        "/tmp/proc",
        "proc",
        safe | Mount::NOEXEC | Mount::RDONLY,
        c"subset=pid",
    )?;
    bind(".", "/tmp/workspace", safe)?;
    env::set_current_dir("/tmp")?;
    process::pivot_root(".", ".")?;
    unmount(".", UnmountFlags::DETACH)?;
    env::set_current_dir("/workspace")
}
