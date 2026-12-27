use crate::volumes::descriptor;
use rustix::{
    fs::{AtFlags, CWD, Mode, OFlags, fcntl_setfl, openat, renameat, unlinkat},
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
    env,
    fs::{self, File, Permissions},
    io::{self, ErrorKind, Read},
    os::{
        fd::{AsFd, AsRawFd},
        unix::fs::{PermissionsExt, symlink},
        unix::process::CommandExt,
    },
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

// Pin a folder without following links, then restore the owner access that a guest can remove.
fn unlock(parent: impl AsFd, name: &Path) -> io::Result<File> {
    let flags = OFlags::PATH | OFlags::DIRECTORY | OFlags::NOFOLLOW | OFlags::CLOEXEC;
    let dir = File::from(openat(parent, name, flags, Mode::empty())?);
    let mode = dir.metadata()?.permissions().mode();
    if mode & 0o700 != 0o700 {
        fs::set_permissions(descriptor(&dir), Permissions::from_mode(mode | 0o700))?;
    }
    Ok(dir)
}

/// Delete a private directory holding guest files. The guest controls the nesting depth, so move
/// nested folders to the top instead of recursing, which could exhaust the stack or descriptors.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    let top = match unlock(CWD, path) {
        Err(e) if e.kind() == ErrorKind::NotFound => return Ok(()),
        dir => dir?,
    };
    let mut empty = false;
    while !empty {
        empty = true;
        for item in fs::read_dir(descriptor(&top))? {
            let item = item?;
            empty = false;
            if !item.file_type()?.is_dir() {
                unlinkat(&top, item.file_name(), AtFlags::empty())?;
                continue;
            }
            let dir = unlock(&top, item.file_name().as_ref())?;
            for child in fs::read_dir(descriptor(&dir))? {
                let child = child?;
                if child.file_type()?.is_dir() {
                    // Moving a folder to a new parent requires write access to the folder itself.
                    unlock(&dir, child.file_name().as_ref())?;
                    renameat(&dir, child.file_name(), &top, crate::id())?;
                } else {
                    unlinkat(&dir, child.file_name(), AtFlags::empty())?;
                }
            }
            match unlinkat(&top, item.file_name(), AtFlags::REMOVEDIR) {
                // Changing a folder while listing it can skip entries. The next pass finds them.
                Ok(()) | Err(rustix::io::Errno::NOTEMPTY) => {}
                Err(e) => return Err(e.into()),
            }
        }
    }
    fs::remove_dir(path)
}

#[test]
fn removing_a_guest_tree_never_follows_links() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), b"keep").unwrap();
    fs::set_permissions(&outside, Permissions::from_mode(0o500)).unwrap();
    let tree = dir.path().join("tree");
    fs::create_dir_all(tree.join("a/b/c")).unwrap();
    for link in ["link", "a/link", "a/b/c/link"] {
        symlink(&outside, tree.join(link)).unwrap();
    }
    fs::hard_link(outside.join("file"), tree.join("a/b/file")).unwrap();
    for locked in ["a/b/c", "a/b", "a"] {
        fs::set_permissions(tree.join(locked), Permissions::from_mode(0o0)).unwrap();
    }
    remove_tree(&tree).unwrap();
    assert!(!tree.exists());
    assert_eq!(fs::read(outside.join("file")).unwrap(), b"keep");
    assert_eq!(
        outside.metadata().unwrap().permissions().mode() & 0o777,
        0o500
    );
    remove_tree(&tree).unwrap();
    symlink(&outside, &tree).unwrap();
    assert!(remove_tree(&tree).is_err());
    assert!(outside.join("file").exists());
}
