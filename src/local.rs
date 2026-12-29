use crate::volumes::descriptor;
use rustix::{
    fs::{
        AtFlags, Dir, FileType, Mode, OFlags, ResolveFlags, chmod, fcntl_setfl, fstat, openat,
        openat2, renameat, statat, unlinkat,
    },
    io::{Errno, retry_on_intr},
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
    ffi::OsStr,
    fs::{self, File},
    io::{self, ErrorKind, Read},
    os::{
        fd::{AsFd, AsRawFd, BorrowedFd},
        unix::process::CommandExt,
        unix::{ffi::OsStrExt, fs::symlink},
    },
    path::Path,
    process::Command,
    time::{Duration, SystemTime, UNIX_EPOCH},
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

// Folders nested deeper than this are moved up, which bounds the stack and the open files.
const DEPTH: usize = 32;
const PASSES: usize = 4;
pub const PATIENCE: Duration = Duration::from_secs(if cfg!(test) { 2 } else { 10 });

// Pin a folder without following links or entering a mount.
fn pin(parent: impl AsFd, name: &OsStr) -> rustix::io::Result<File> {
    let dir = openat2(
        parent,
        name,
        OFlags::PATH | OFlags::DIRECTORY | OFlags::CLOEXEC,
        Mode::empty(),
        ResolveFlags::NO_XDEV | ResolveFlags::NO_SYMLINKS | ResolveFlags::BENEATH,
    )?;
    Ok(dir.into())
}

/// Every backend deletes guest files through `openat2`. Without it, deletions would fail later.
pub fn check_kernel() -> io::Result<()> {
    pin(File::open("/")?, ".".as_ref()).map(drop).map_err(|e| {
        let release = rustix::system::uname().release().to_string_lossy().into_owned();
        io::Error::other(format!(
            "Sandport requires Linux 5.6 or later. The openat2 system call failed on Linux {release}: {e}. If the kernel is new enough, allow openat2 in the seccomp filter of the container or service that runs Sandport"
        ))
    })
}

// Pin a folder, then restore the owner access that a guest can remove.
fn unlock(parent: impl AsFd, name: &OsStr) -> rustix::io::Result<File> {
    let dir = pin(parent, name)?;
    let mode = Mode::from_raw_mode(fstat(&dir)?.st_mode);
    if !mode.contains(Mode::RWXU) {
        chmod(descriptor(&dir), mode | Mode::RWXU)?;
    }
    Ok(dir)
}

struct Removal {
    top: File,
    prefix: String,
    moved: usize,
    started: SystemTime,
    patience: Duration,
}

impl Removal {
    // One pass over a folder. A live guest can change any entry, so leave those to the next pass.
    fn folder(&mut self, parent: BorrowedFd, name: &OsStr, depth: usize) -> rustix::io::Result<()> {
        let flags = OFlags::RDONLY | OFlags::DIRECTORY | OFlags::CLOEXEC;
        let mut dir = Dir::new(openat(unlock(parent, name)?, ".", flags, Mode::empty())?)?;
        while let Some(item) = dir.read() {
            let item = item?;
            let child = OsStr::from_bytes(item.file_name().to_bytes());
            if child == "." || child == ".." {
                continue;
            }
            match self.entry(dir.fd()?, child, item.file_type(), depth) {
                Err(
                    Errno::NOTEMPTY | Errno::NOENT | Errno::ISDIR | Errno::NOTDIR | Errno::LOOP,
                ) => {}
                result => result?,
            }
        }
        unlinkat(parent, name, AtFlags::REMOVEDIR)
    }

    fn entry(
        &mut self,
        dir: BorrowedFd,
        name: &OsStr,
        kind: FileType,
        depth: usize,
    ) -> rustix::io::Result<()> {
        self.check_writer(dir, name)?;
        if kind != FileType::Directory {
            // Some filesystems do not report the type of an entry.
            match unlinkat(dir, name, AtFlags::empty()) {
                Err(Errno::ISDIR) => {}
                result => return result,
            }
        }
        if depth < DEPTH {
            self.folder(dir, name, depth + 1)
        } else {
            self.lift(dir, name)
        }
    }

    // Writers can keep a single listing going forever. An idle tree has no recent changes except
    // the folders moved here, so it can take as long as it needs.
    fn check_writer(&self, dir: BorrowedFd, name: &OsStr) -> rustix::io::Result<()> {
        let elapsed = self.started.elapsed().unwrap_or_default();
        if elapsed < self.patience || name.as_bytes().starts_with(self.prefix.as_bytes()) {
            return Ok(());
        }
        let changed = statat(dir, name, AtFlags::SYMLINK_NOFOLLOW)?.st_ctime;
        let started = self.started.duration_since(UNIX_EPOCH).unwrap_or_default();
        if changed > started.as_secs() as i64 {
            return Err(Errno::TIMEDOUT);
        }
        Ok(())
    }

    fn lift(&mut self, parent: BorrowedFd, name: &OsStr) -> rustix::io::Result<()> {
        // Moving a folder to a new parent requires write access to the folder itself.
        unlock(parent, name)?;
        renameat(
            parent,
            name,
            &self.top,
            format!("{}{}", self.prefix, self.moved),
        )?;
        self.moved += 1;
        Ok(())
    }

    fn run(&mut self, parent: BorrowedFd, name: &OsStr) -> rustix::io::Result<()> {
        let mut next = 0;
        for _ in 0..PASSES {
            match self.folder(parent, name, 0) {
                Err(Errno::NOTEMPTY) => {}
                result => return result,
            }
            let top = self.top.try_clone().map_err(|_| Errno::MFILE)?;
            while next < self.moved {
                let name = format!("{}{next}", self.prefix);
                next += 1;
                match self.folder(top.as_fd(), name.as_ref(), 1) {
                    Err(Errno::NOTEMPTY | Errno::NOENT) => {}
                    result => result?,
                }
            }
        }
        Err(Errno::NOTEMPTY)
    }
}

/// Delete a private directory holding guest files, without entering mounts. Fails with
/// `DirectoryNotEmpty` if a guest keeps writing to it. What is left can be removed later.
pub fn remove_tree(path: &Path) -> io::Result<()> {
    remove_within(path, PATIENCE)
}

// The one folder that a cleanup helper sees, and its exit code while files are left in it.
pub const TRASH: &str = "/trash";
pub const UNFINISHED: i32 = 75;
// Deleted files stay deleted, so a larger tree continues in the next turn of its folder.
pub const TURN: Duration = Duration::from_secs(300);

/// Delete what a folder holds, but not the folder, which can be a mount point.
pub fn empty(dir: &Path) -> io::Result<()> {
    let (mut busy, mut failed) = (false, None);
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let removed = if entry.file_type()?.is_dir() {
            remove_tree(&entry.path())
        } else {
            fs::remove_file(entry.path())
        };
        // One bad entry must not keep the others.
        match removed {
            Err(e) if e.kind() == ErrorKind::DirectoryNotEmpty => busy = true,
            Err(e) => failed = Some(e),
            Ok(()) => {}
        }
    }
    match failed {
        Some(e) => Err(e),
        None if busy => Err(ErrorKind::DirectoryNotEmpty.into()),
        None => Ok(()),
    }
}

fn remove_within(path: &Path, patience: Duration) -> io::Result<()> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Err(ErrorKind::InvalidInput.into());
    };
    let remove = || -> io::Result<()> {
        let parent = File::open(Path::new(".").join(parent))?;
        let mut removal = Removal {
            top: unlock(&parent, name)?,
            prefix: crate::id(),
            moved: 0,
            started: SystemTime::now(),
            patience,
        };
        removal.run(parent.as_fd(), name)?;
        Ok(())
    };
    match remove() {
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(()),
        Err(e) if e.kind() == ErrorKind::TimedOut => Err(ErrorKind::DirectoryNotEmpty.into()),
        result => result,
    }
}

#[cfg(test)]
use std::{fs::Permissions, os::unix::fs::PermissionsExt};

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

#[test]
fn emptying_a_folder_keeps_it_and_everything_outside() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir(&outside).unwrap();
    fs::write(outside.join("file"), b"keep").unwrap();
    let trash = dir.path().join("trash");
    let deep = trash.join("0").join(["d"; DEPTH * 3].join("/"));
    fs::create_dir_all(&deep).unwrap();
    for name in [&b"new\nline"[..], b"-rf", b"\xff", b" "] {
        fs::write(deep.join(OsStr::from_bytes(name)), b"").unwrap();
        fs::create_dir(trash.join(OsStr::from_bytes(name))).unwrap();
    }
    fs::write(trash.join("1"), b"").unwrap();
    symlink(&outside, trash.join("2")).unwrap();
    symlink(&outside, deep.join("link")).unwrap();
    fs::hard_link(outside.join("file"), trash.join("3")).unwrap();
    fs::set_permissions(&deep, Permissions::from_mode(0o0)).unwrap();
    empty(&trash).unwrap();
    assert_eq!(fs::read_dir(&trash).unwrap().count(), 0);
    assert_eq!(fs::read(outside.join("file")).unwrap(), b"keep");
}

// Run a removal while several threads keep changing the tree through a held descriptor, as a guest
// with an open folder can.
#[cfg(test)]
fn remove_while(change: fn(&File, usize)) -> io::Result<()> {
    use std::sync::{Arc, atomic::AtomicBool, atomic::Ordering, mpsc};
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    fs::create_dir_all(tree.join("busy")).unwrap();
    let stop = Arc::new(AtomicBool::new(false));
    let writers: Vec<_> = (0..4)
        .map(|id| {
            let (held, stop) = (File::open(tree.join("busy")).unwrap(), stop.clone());
            std::thread::spawn(move || {
                while !stop.load(Ordering::Relaxed) {
                    change(&held, id);
                }
            })
        })
        .collect();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || tx.send(remove_within(&tree, Duration::from_secs(1))));
    let result = rx.recv_timeout(Duration::from_secs(10));
    stop.store(true, Ordering::Relaxed);
    for writer in writers {
        writer.join().unwrap();
    }
    result.expect("removal never returned")
}

#[cfg(test)]
fn settled(result: io::Result<()>) {
    if let Err(e) = result {
        assert_eq!(e.kind(), ErrorKind::DirectoryNotEmpty, "{e}");
    }
}

#[test]
fn removal_returns_while_a_guest_keeps_writing() {
    settled(remove_while(|dir, _| {
        let _ = rustix::fs::mkdirat(dir, crate::id(), Mode::RWXU);
    }));
}

#[test]
fn slow_removal_of_an_idle_tree_still_finishes() {
    let dir = tempfile::tempdir().unwrap();
    let tree = dir.path().join("tree");
    let deep = tree.join(["d"; DEPTH * 3].join("/"));
    fs::create_dir_all(&deep).unwrap();
    fs::write(deep.join("file"), b"").unwrap();
    std::thread::sleep(Duration::from_millis(1100));
    remove_within(&tree, Duration::ZERO).unwrap();
    assert!(!tree.exists());

    // A change after the call began means that someone is still writing.
    fs::create_dir_all(&tree).unwrap();
    fs::write(tree.join("file"), b"").unwrap();
    let earlier = SystemTime::now() - Duration::from_secs(60);
    let mut removal = Removal {
        top: File::open(&tree).unwrap(),
        prefix: crate::id(),
        moved: 0,
        started: earlier,
        patience: Duration::ZERO,
    };
    let parent = File::open(dir.path()).unwrap();
    assert_eq!(
        removal.run(parent.as_fd(), "tree".as_ref()),
        Err(Errno::TIMEDOUT)
    );
    assert!(tree.join("file").exists());
}

#[test]
fn removal_tolerates_entries_that_vanish_or_change_type() {
    for _ in 0..20 {
        settled(remove_while(|dir, id| {
            for i in 0..32 {
                let name = format!("{}", (id * 7 + i) % 32);
                let _ = rustix::fs::mkdirat(dir, &name, Mode::RWXU);
                let _ = unlinkat(dir, &name, AtFlags::REMOVEDIR);
                let _ = rustix::fs::symlinkat("/", dir, &name);
                let _ = unlinkat(dir, &name, AtFlags::empty());
            }
        }));
    }
}

#[test]
#[ignore = "run in unshare --user --map-root-user --mount --propagation private"]
fn isolated_mount_points_survive_removal() {
    let dir = tempfile::tempdir().unwrap();
    let outside = dir.path().join("outside");
    fs::create_dir_all(outside.join("sub")).unwrap();
    fs::write(outside.join("sub/file"), b"keep").unwrap();
    fs::set_permissions(&outside, Permissions::from_mode(0o500)).unwrap();
    let tree = dir.path().join("tree");
    let point = tree.join("a/point");
    fs::create_dir_all(&point).unwrap();
    mount_bind(&outside, &point).unwrap();
    let result = remove_tree(&tree);
    unmount(&point, UnmountFlags::DETACH).unwrap();
    assert!(result.is_err());
    assert_eq!(fs::read(outside.join("sub/file")).unwrap(), b"keep");
    assert_eq!(
        outside.metadata().unwrap().permissions().mode() & 0o777,
        0o500
    );
    remove_tree(&tree).unwrap();
}
