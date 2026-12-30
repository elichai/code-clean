use std::ffi::OsStr;
use std::panic::{self, AssertUnwindSafe};
use std::sync::mpsc::{self, Receiver, Sender};
use std::{
    env::{self, current_dir},
    fmt, fs,
    io::{self, Error, Result, Write},
    path::{Path, PathBuf},
    process::{self, Command, ExitCode, Stdio},
    thread,
};

macro_rules! try_continue {
    ($manager:ident, $expr:expr, $path:ident) => {
        match $expr {
            Ok(val) => val,
            Err(err) => {
                $manager.fail(&$path, err)?;
                continue;
            }
        }
    };
}

/// Most jobs wait on I/O, so run more of them than there are CPUs, but not so many that they exhaust
/// file descriptors (macOS defaults to 256) or memory (e.g. one JVM per Gradle job).
fn default_jobs() -> usize {
    thread::available_parallelism().map_or(8, |n| n.get() * 4)
}

fn should_ignore(path: &Path) -> bool {
    // `.git` is only reachable with `--hidden`, and descending into it never finds anything to clean.
    const IGNORE_LIST: &[&str] = &["node_modules", ".git"];
    // `cargo clean` deletes a `target` next to a `Cargo.toml` while we would search it, and its build outputs
    // (e.g. a `-sys` crate's CMake build) aren't projects.
    IGNORE_LIST.iter().any(|&ignore| path.ends_with(ignore))
        || path.ends_with("target")
            && fs::symlink_metadata(path.with_file_name("Cargo.toml")).is_ok_and(|m| !m.is_dir())
}

fn is_hidden(path: &Path) -> bool {
    path.file_name().is_some_and(|name| name.as_encoded_bytes().starts_with(b"."))
}

fn log_err(path: &Path, err: impl fmt::Display) -> Result<()> {
    writeln!(io::stderr(), "Error in: {path:?} => {err}")
}

/// Why a job failed.
enum Failure {
    /// code-clean couldn't do its part, e.g. spawn the tool or delete `node_modules`. Fails the run.
    Own(Error),
    /// The tool failed or couldn't run. That's common for reasons unrelated to cleaning, so it's only logged.
    Tool(String),
}

impl From<Error> for Failure {
    fn from(err: Error) -> Self {
        Failure::Own(err)
    }
}

type JobResult = std::result::Result<(), Failure>;

/// Tools that run code from the project, so they only run when enabled.
#[derive(Clone, Copy, Default)]
struct Allowed {
    make: bool,
    gradle: bool,
    ninja: bool,
}

/// Runs jobs on worker threads, at most `max_kids` at a time.
struct ChildrenManager {
    running: usize,
    max_kids: usize,
    tx: Sender<(PathBuf, JobResult)>,
    rx: Receiver<(PathBuf, JobResult)>,
    log_command: bool,
    allowed: Allowed,
    /// Whether code-clean itself failed somewhere, so the run should fail.
    failed: bool,
}

impl ChildrenManager {
    fn new(max_kids: usize, log_command: bool, allowed: Allowed) -> Self {
        let (tx, rx) = mpsc::channel();
        Self { running: 0, max_kids, tx, rx, log_command, allowed, failed: false }
    }

    /// Logs a failure of code-clean itself.
    fn fail(&mut self, path: &Path, err: impl fmt::Display) -> Result<()> {
        self.failed = true;
        log_err(path, err)
    }

    /// Runs `job` on a new thread once a slot is free. Its error is reported against `path`.
    fn spawn(&mut self, path: PathBuf, job: impl FnOnce() -> JobResult + Send + 'static) -> Result<()> {
        self.reap(self.max_kids.saturating_sub(1))?;
        let tx = self.tx.clone();
        thread::Builder::new().spawn(move || {
            // Every job must report back, otherwise `reap` waits for it forever.
            let res = panic::catch_unwind(AssertUnwindSafe(job))
                .unwrap_or_else(|_| Err(Failure::Own(Error::other("job panicked"))));
            // Can only fail if the manager is gone, and then nobody is waiting for the result.
            let _ = tx.send((path, res));
        })?;
        self.running += 1;
        Ok(())
    }

    /// Logs finished jobs, blocking until at most `max_running` jobs are still running.
    fn reap(&mut self, max_running: usize) -> Result<()> {
        loop {
            // `self` holds a sender, so the channel never disconnects and only `try_recv` can come back empty.
            let done = if self.running > max_running { self.rx.recv().ok() } else { self.rx.try_recv().ok() };
            let Some((path, res)) = done else { return Ok(()) };
            self.running -= 1;
            match res {
                Ok(()) => {}
                Err(Failure::Own(err)) => self.fail(&path, err)?,
                Err(Failure::Tool(msg)) => log_err(&path, msg)?,
            }
        }
    }

    fn handle_path(&mut self, path: &Path, is_dir: bool, in_cmake_tree: bool) -> Result<()> {
        let Some(file_name) = path.file_name().and_then(OsStr::to_str) else { return Ok(()) };
        // Only `.git` directories trigger cleanup.
        if is_dir && file_name != ".git" {
            return Ok(());
        }
        match file_name {
            // Workspace members and crates that were never built have no `target` next to them. This also
            // skips projects with a custom target dir.
            "Cargo.toml" if fs::symlink_metadata(path.with_file_name("target")).is_ok_and(|m| m.is_dir()) => {
                self.spawn_command("cargo", &["clean".as_ref(), "--manifest-path".as_ref(), path.as_ref()], path)
            }
            "Makefile" if self.allowed.make && !in_cmake_tree => self.spawn_command("make", &["clean".as_ref()], path),
            "build.ninja" => {
                // The project's `clean` target (e.g. from CMake or Meson) can delete more than the built-in
                // `-t clean`, but runs a command from build.ninja. If there's no such target, `run` ignores
                // the error.
                let target =
                    self.allowed.ninja.then(|| self.command("ninja", &["clean".as_ref()], path)).transpose()?;
                let built_in = self.command("ninja", &["-t".as_ref(), "clean".as_ref()], path)?;
                self.spawn(project_dir(path).to_path_buf(), move || {
                    // The built-in clean runs even if the target failed.
                    let target = target.map_or(Ok(()), run);
                    let built_in = run(built_in);
                    target.and(built_in)
                })
            }
            "gradlew" if self.allowed.gradle => {
                // A relative program path is resolved against a different directory on each platform.
                #[cfg(windows)]
                let program = path.with_file_name("gradlew.bat");
                #[cfg(not(windows))]
                let program = path;
                // A daemon would keep running (and using memory) long after we exit.
                self.spawn_command(program, &["clean".as_ref(), "--no-daemon".as_ref()], path)
            }
            // Without `--git-dir`, git searches parent directories when this `.git` is broken.
            ".git" if is_dir => self.spawn_command("git", &["--git-dir".as_ref(), path.as_ref(), "gc".as_ref()], path),
            "package.json" => self.remove_node_modules(&path.with_file_name("node_modules")),
            _ => Ok(()),
        }
    }

    fn print_command(&self, program: &OsStr, args: &[&OsStr], path: &Path) -> Result<()> {
        if !self.log_command {
            return Ok(());
        }
        let mut stdout = io::stdout().lock();
        write!(stdout, "[{path}]: {program}", path = path.display(), program = program.display())?;
        for arg in args {
            write!(stdout, " {}", arg.display())?;
        }
        writeln!(stdout)
    }

    fn remove_node_modules(&mut self, path: &Path) -> Result<()> {
        assert!(path.ends_with("node_modules"));
        // `symlink_metadata` doesn't follow symlinks, so a symlinked `node_modules` is left alone.
        match fs::symlink_metadata(path) {
            Ok(metadata) if metadata.is_dir() => {}
            Err(err) if err.kind() != io::ErrorKind::NotFound => return Err(err),
            _ => return Ok(()),
        }
        if self.log_command {
            writeln!(io::stdout(), "[{path}]: rm -rf ", path = path.display())?;
        }
        let path = path.to_path_buf();
        self.spawn(path.clone(), move || Ok(fs::remove_dir_all(path)?))
    }

    /// Runs `program` in the directory of the `marker` file.
    fn spawn_command(&mut self, program: impl AsRef<OsStr>, args: &[&OsStr], marker: &Path) -> Result<()> {
        let cmd = self.command(program, args, marker)?;
        self.spawn(project_dir(marker).to_path_buf(), move || run(cmd))
    }

    /// Logs and builds a command that runs `program` in the directory of the `marker` file.
    fn command(&self, program: impl AsRef<OsStr>, args: &[&OsStr], marker: &Path) -> Result<Command> {
        let program = program.as_ref();
        self.print_command(program, args, marker)?;
        let mut cmd = Command::new(program);
        cmd.args(args)
            .current_dir(project_dir(marker))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped());
        // Otherwise rustup downloads the toolchain named in the project's `rust-toolchain.toml`.
        cmd.env("RUSTUP_AUTO_INSTALL", "0");
        Ok(cmd)
    }
}

fn project_dir(marker: &Path) -> &Path {
    marker.parent().expect("paths from `read_dir` have a parent")
}

impl Drop for ChildrenManager {
    fn drop(&mut self) {
        // Wait for all jobs. Every error return consumed a job, so this terminates.
        while self.reap(0).is_err() {}
    }
}

/// Runs `cmd` to completion and turns a failure into an error that includes its stderr.
fn run(mut cmd: Command) -> JobResult {
    const IGNORE_LIST: &[&str] = &["No rule to make target", "unknown target 'clean'"];
    // `output` reads stderr while the child runs, so the child can't block on a full pipe.
    let output = match cmd.output() {
        Ok(output) => output,
        // The tool isn't installed, or isn't executable (e.g. a `gradlew` extracted from a zip).
        Err(err) if matches!(err.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied) => {
            return Err(Failure::Tool(format!("{}: {err}", cmd.get_program().display())));
        }
        Err(err) => return Err(Failure::Own(err)),
    };
    if output.status.success() {
        return Ok(());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    if IGNORE_LIST.iter().any(|&s| stderr.contains(s)) {
        return Ok(()); // Ignore this error
    }
    Err(Failure::Tool(format!("{}, stderr: {stderr}", output.status)))
}

const USAGE: &str = "\
Usage: code-clean [OPTIONS]

Cleans every project under the current directory:
  Cargo.toml    cargo clean --manifest-path Cargo.toml (if target/ is next to it)
  Makefile      make clean                   (only with --make)
  build.ninja   ninja clean                  (only with --ninja)
                ninja -t clean
  gradlew       ./gradlew clean --no-daemon  (only with --gradle)
  .git/         git gc                       (directories only)
  package.json  deletes the node_modules directory next to it

WARNING: These tools act on each project's own files and configuration.
The ones that also run code from the project are off by default, so only
enable them where you trust every project.

Options:
  -j, --jobs <N>  Run at most N jobs at once [default: 4 per CPU]
  -H, --hidden    Also search hidden directories (never .git or node_modules)
      --make      Run `make clean` (runs project code)
      --gradle    Run `./gradlew clean` (runs project code)
      --ninja     Also run the project's own `ninja clean` (runs project code)
      --trusted   Enable all of the above that run project code
  -h, --help      Print this help

Set LOG=1 to print each command.

Exits with 1 if code-clean itself failed somewhere, e.g. to read a directory.
A tool that fails or can't run (e.g. isn't installed) is only reported.";

struct Args {
    jobs: usize,
    traverse_hidden: bool,
    allowed: Allowed,
}

fn parse_args() -> std::result::Result<Args, String> {
    let mut args = env::args_os().skip(1);
    let mut jobs = None;
    let mut traverse_hidden = false;
    let mut allowed = Allowed::default();
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("-j" | "--jobs") => {
                let value = args.next().ok_or_else(|| format!("{} needs a value", arg.display()))?;
                let parsed = value.to_str().and_then(|v| v.parse().ok()).filter(|&n| n > 0);
                jobs = Some(parsed.ok_or_else(|| format!("invalid number of jobs: {}", value.display()))?);
            }
            Some("-H" | "--hidden") => traverse_hidden = true,
            Some("--make") => allowed.make = true,
            Some("--gradle") => allowed.gradle = true,
            Some("--ninja") => allowed.ninja = true,
            Some("--trusted") => allowed = Allowed { make: true, gradle: true, ninja: true },
            Some("-h" | "--help") => {
                println!("{USAGE}");
                process::exit(0)
            }
            _ => return Err(format!("unknown argument: {}", arg.display())),
        }
    }
    Ok(Args { jobs: jobs.unwrap_or_else(default_jobs), traverse_hidden, allowed })
}

fn main() -> Result<ExitCode> {
    let Args { jobs: kids_limit, traverse_hidden, allowed } = parse_args().unwrap_or_else(|msg| {
        eprintln!("error: {msg}\nRun `code-clean --help` for usage.");
        process::exit(2)
    });
    println!("Using {kids_limit} jobs");
    let is_log_out = env::var("LOG").map(|v| v == "1" || v == "true").unwrap_or(false);
    let mut dirs = Vec::with_capacity(512);
    let mut kids_manager = ChildrenManager::new(kids_limit, is_log_out, allowed);
    let root = current_dir()?;
    // Only the filesystem of the root is measured, other mounts in the tree are not.
    let space_before = available_space(&root);
    // Each directory comes with whether it's inside a CMake build tree.
    dirs.push((root.clone(), false));
    //. Loop over subdirectories, this is a replacement of recursion. (to prevent stack overflow and smashing)
    while let Some((dir, in_cmake_tree)) = dirs.pop() {
        let subdirs = dirs.len();
        let mut is_cmake_build_dir = false;
        for entry in try_continue!(kids_manager, fs::read_dir(&dir), dir) {
            let entry = try_continue!(kids_manager, entry, dir);
            let path = entry.path();
            // Usually comes from `readdir` without another syscall, and like `symlink_metadata()` it
            // doesn't follow symlinks, so they aren't traversed.
            let file_type = try_continue!(kids_manager, entry.file_type(), path);
            is_cmake_build_dir |= path.ends_with("CMakeCache.txt");
            try_continue!(kids_manager, kids_manager.handle_path(&path, file_type.is_dir(), in_cmake_tree), path);
            if file_type.is_dir() && !should_ignore(&path) && (traverse_hidden || !is_hidden(&path)) {
                dirs.push((path, in_cmake_tree));
            }
        }
        // CMake writes a Makefile into every directory of its build tree, and the top one cleans all of them.
        // Entries come in any order, so this is only known after reading the whole directory.
        if is_cmake_build_dir {
            dirs[subdirs..].iter_mut().for_each(|(_, in_tree)| *in_tree = true);
        }
    }
    writeln!(io::stdout(), "Waiting for child processes to finish")?;
    // At the end wait for all currently running sub-processes to finish.
    kids_manager.reap(0)?;
    let failed = kids_manager.failed;
    drop(kids_manager);
    // Other disk activity during the run also changes the free space, so this is approximate.
    match (space_before, available_space(&root)) {
        (Ok(before), Ok(after)) if after >= before => println!("Freed ~{}", Bytes(after - before)),
        (Ok(before), Ok(after)) => println!("Free disk space went down by ~{} during the run", Bytes(before - after)),
        (Err(err), _) | (_, Err(err)) => eprintln!("Failed to measure free disk space: {err}"),
    }
    println!("Done");
    Ok(if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS })
}

/// Bytes available to unprivileged users on the filesystem containing `path`.
#[cfg(unix)]
fn available_space(path: &Path) -> Result<u64> {
    use std::{ffi::CString, mem::MaybeUninit, os::unix::ffi::OsStrExt};
    let path = CString::new(path.as_os_str().as_bytes())?;
    let mut st = MaybeUninit::uninit();
    // Apple's `statvfs` has 32-bit block counts, `statfs` has 64-bit ones.
    #[cfg(target_vendor = "apple")]
    let ret = unsafe { libc::statfs(path.as_ptr(), st.as_mut_ptr()) };
    #[cfg(not(target_vendor = "apple"))]
    let ret = unsafe { libc::statvfs(path.as_ptr(), st.as_mut_ptr()) };
    if ret != 0 {
        return Err(Error::last_os_error());
    }
    // SAFETY: The call succeeded, so the kernel filled the struct.
    let st = unsafe { st.assume_init() };
    #[cfg(target_vendor = "apple")]
    let (blocks, block_size) = (st.f_bavail, st.f_bsize);
    #[cfg(not(target_vendor = "apple"))]
    let (blocks, block_size) = (st.f_bavail, st.f_frsize);
    #[allow(clippy::useless_conversion, reason = "the field types differ per platform")]
    Ok(u64::from(blocks).saturating_mul(u64::from(block_size)))
}

/// Bytes available to the current user on the volume containing `path`.
#[cfg(windows)]
fn available_space(path: &Path) -> Result<u64> {
    use std::{os::windows::ffi::OsStrExt, ptr};
    unsafe extern "system" {
        fn GetDiskFreeSpaceExW(
            directory_name: *const u16,
            free_bytes_available_to_caller: *mut u64,
            total_number_of_bytes: *mut u64,
            total_number_of_free_bytes: *mut u64,
        ) -> i32;
    }
    let mut dir: Vec<u16> = path.as_os_str().encode_wide().collect();
    if dir.contains(&0) {
        return Err(Error::new(io::ErrorKind::InvalidInput, "path contains a NUL character"));
    }
    // UNC share roots require a trailing backslash, it's harmless elsewhere.
    if dir.last() != Some(&u16::from(b'\\')) {
        dir.push(u16::from(b'\\'));
    }
    dir.push(0);
    let mut free = 0;
    if unsafe { GetDiskFreeSpaceExW(dir.as_ptr(), &mut free, ptr::null_mut(), ptr::null_mut()) } == 0 {
        return Err(Error::last_os_error());
    }
    Ok(free)
}

/// Formats a byte count with binary units.
struct Bytes(u64);

impl fmt::Display for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        const UNITS: [&str; 7] = ["B", "KiB", "MiB", "GiB", "TiB", "PiB", "EiB"];
        let mut size = self.0 as f64;
        let mut unit = 0;
        // Values that round to "1024.0" are shown in the next unit.
        while size >= 1023.95 && unit < UNITS.len() - 1 {
            size /= 1024.0;
            unit += 1;
        }
        match unit {
            0 => write!(f, "{} B", self.0),
            _ => write!(f, "{size:.1} {}", UNITS[unit]),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::Bytes;

    #[test]
    fn bytes_display() {
        assert_eq!(Bytes(0).to_string(), "0 B");
        assert_eq!(Bytes(1023).to_string(), "1023 B");
        assert_eq!(Bytes(1024).to_string(), "1.0 KiB");
        assert_eq!(Bytes(1023 * 1024 + 972).to_string(), "1023.9 KiB");
        assert_eq!(Bytes(1024 * 1024 - 1).to_string(), "1.0 MiB");
        assert_eq!(Bytes(1536).to_string(), "1.5 KiB");
        assert_eq!(Bytes(5 * 1024 * 1024 * 1024).to_string(), "5.0 GiB");
        assert_eq!(Bytes(u64::MAX).to_string(), "16.0 EiB");
    }
}
