use std::fs::{self, File};
use std::path::{MAIN_SEPARATOR, Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
#[cfg(unix)]
use std::{
    io::Read,
    process::{Child, Output},
    thread::JoinHandle,
    time::{Duration, Instant},
};

/// Helper to create a directory and optionally a marker file inside it
fn create_project(base: &Path, subpath: &str, files: &[&str]) {
    let dir = base.join(subpath);
    fs::create_dir_all(&dir).unwrap();
    for file in files {
        File::create(dir.join(file)).unwrap();
    }
}

/// Creates a Cargo project that was built, i.e. has a `target` directory.
fn create_built_cargo_project(base: &Path, subpath: &str) {
    create_project(base, subpath, &["Cargo.toml"]);
    fs::create_dir(base.join(subpath).join("target")).unwrap();
}

#[test]
fn test_directory_traversal_and_detection() {
    let temp = TempDir::new();
    let root = temp.path();

    // === Setup project structures ===

    // 1. Cargo project at root
    create_built_cargo_project(root, ".");

    // 2. Nested Makefile project
    create_project(root, "subdir/make_project", &["Makefile"]);

    // 3. Ninja project
    create_project(root, "subdir/ninja_project", &["build.ninja"]);

    // 4. Gradle project
    create_project(root, "android_app", &["gradlew"]);

    // 5. Git repo
    fs::create_dir_all(root.join("my_repo/.git")).unwrap();

    // 6. Node.js project with node_modules (this will actually be deleted)
    create_project(root, "web_app", &["package.json"]);
    let node_modules = root.join("web_app/node_modules");
    fs::create_dir_all(&node_modules).unwrap();
    File::create(node_modules.join("some_package.js")).unwrap();

    // 7. Nested node_modules
    create_project(root, "another_web/frontend", &["package.json"]);
    let nested_node_modules = root.join("another_web/frontend/node_modules");
    fs::create_dir_all(nested_node_modules.join("dep")).unwrap();
    File::create(nested_node_modules.join("dep/index.js")).unwrap();

    // === Edge cases ===

    // 8. Hidden directory should NOT be traversed (but .git is special)
    create_built_cargo_project(root, ".hidden_dir"); // Should be skipped

    // 9. Project inside node_modules should be ignored (node_modules is in IGNORE_LIST)
    create_built_cargo_project(root, "ignored_path/node_modules/nested");

    // 10. Empty directories (no project files)
    fs::create_dir_all(root.join("empty_dir/nested_empty")).unwrap();

    // 11. Multiple project files in same directory
    create_project(root, "multi_project", &["Makefile"]);
    create_built_cargo_project(root, "multi_project");

    // 12. Symlink to node_modules (should NOT be deleted - it's not a real dir)
    #[cfg(unix)]
    {
        let symlink_target = root.join("real_modules");
        fs::create_dir_all(&symlink_target).unwrap();
        // Create the project directory first, then add the symlink
        create_project(root, "symlink_project", &["package.json"]);
        std::os::unix::fs::symlink(&symlink_target, root.join("symlink_project/node_modules")).unwrap();
    }

    // 13. Deeply nested project
    create_built_cargo_project(root, "a/b/c/d/e/f");

    // === Run the tool ===

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "1")
        .arg("-j")
        .arg("4") // Limit parallelism for predictable output
        .arg("--trusted")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);

    println!("=== STDOUT ===\n{stdout}");
    println!("=== STDERR ===\n{stderr}");

    // Verify exit code
    assert!(output.status.success(), "Process should exit successfully");

    // === Verify results ===

    // 1. Cargo project at root, plus the ones in 11 and 13, but not the ones in 8 and 9
    assert!(ran(&stdout, "Cargo.toml", "cargo clean --manifest-path "), "1. Should run cargo clean");
    assert_eq!(stdout.matches("]: cargo clean ").count(), 3, "1. Should run cargo clean exactly 3 times");

    // 2. Nested Makefile project
    assert!(ran(&stdout, "subdir/make_project/Makefile", "make clean"), "2. Should run make clean");

    // 3. Ninja project
    let ninja = "subdir/ninja_project/build.ninja";
    assert!(ran(&stdout, ninja, "ninja clean"), "3. Should run the clean target with --trusted");
    assert!(ran(&stdout, ninja, "ninja -t clean"), "3. Should run ninja -t clean");

    // 4. Gradle project
    assert!(ran(&stdout, "android_app/gradlew", "clean --no-daemon"), "4. Should run gradlew clean");

    // 5. Git repo
    assert!(ran(&stdout, "my_repo/.git", " gc"), "5. Should run git gc");

    // 6. Node.js project - check node_modules was deleted
    assert!(!root.join("web_app/node_modules").exists(), "6. web_app/node_modules should be deleted");
    assert!(ran(&stdout, "web_app/node_modules", "rm -rf "), "6. Should log node_modules removal");

    // 7. Nested node_modules - check it was deleted
    assert!(
        !root.join("another_web/frontend/node_modules").exists(),
        "7. another_web/frontend/node_modules should be deleted"
    );

    // 8. Hidden directory should NOT be traversed
    assert!(!stdout.contains(".hidden_dir"), "8. Hidden directories should be skipped");

    // 9. Project inside node_modules should be ignored
    assert!(
        root.join("ignored_path/node_modules/nested/Cargo.toml").exists(),
        "9. Files inside node_modules should not be touched"
    );

    // 10. Empty directories - nothing to check, just shouldn't error

    // 11. Multiple project files in same directory - both commands should be logged
    let multi_cargo = ran(&stdout, "multi_project/Cargo.toml", "cargo clean --manifest-path ");
    let multi_make = ran(&stdout, "multi_project/Makefile", "make clean");
    assert!(multi_cargo && multi_make, "11. Should handle multiple project files in same directory");

    // 12. Symlink to node_modules (Unix only)
    #[cfg(unix)]
    {
        // The symlink should still exist (we don't delete symlinks)
        assert!(root.join("symlink_project/node_modules").exists(), "12. Symlink node_modules should still exist");
        assert!(
            fs::symlink_metadata(root.join("symlink_project/node_modules")).unwrap().file_type().is_symlink(),
            "12. Should still be a symlink"
        );
        // The symlink target directory should still exist
        assert!(root.join("real_modules").exists(), "12. Symlink target should not be deleted");
    }

    // 13. Deeply nested project - check it was found
    assert!(ran(&stdout, "a/b/c/d/e/f/Cargo.toml", "cargo clean --manifest-path "), "13. Should find nested projects");

    // Verify "Waiting for child processes" message
    assert!(stdout.contains("Waiting for child processes"), "Should print waiting message");

    // Verify process completed successfully
    assert!(stdout.contains("Done"), "Should print Done at the end");
}

#[test]
fn test_jobs_argument_parsing() {
    let temp = TempDir::new();
    let root = temp.path();

    let binary = env!("CARGO_BIN_EXE_code-clean");

    // Test -j flag
    let output = Command::new(binary)
        .current_dir(root)
        .arg("-j")
        .arg("42")
        .stdout(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Using 42 jobs"), "Should parse -j argument: {stdout}");

    // Test --jobs flag
    let output = Command::new(binary)
        .current_dir(root)
        .arg("--jobs")
        .arg("100")
        .stdout(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Using 100 jobs"), "Should parse --jobs argument: {stdout}");

    // Test default (no -j flag) uses 4 jobs per CPU
    let output =
        Command::new(binary).current_dir(root).stdout(Stdio::piped()).output().expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    let jobs = thread::available_parallelism().unwrap().get() * 4;
    assert!(stdout.contains(&format!("Using {jobs} jobs")), "Should use 4 jobs per CPU: {stdout}");
}

// macOS and Windows don't allow file names that aren't valid Unicode.
#[cfg(target_os = "linux")]
#[test]
fn test_non_utf8_hidden_directory() {
    use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
    let temp = TempDir::new();
    let dir = temp.path().join(OsStr::from_bytes(b".hidden\xff"));
    fs::create_dir(&dir).unwrap();
    File::create(dir.join("Makefile")).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(temp.path())
        .env("LOG", "1")
        .arg("--make")
        .output()
        .expect("Failed to run code-clean");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("make clean"), "Hidden directories should be skipped: {stdout}");
}

#[test]
fn test_invalid_arguments() {
    let temp = TempDir::new();
    let root = temp.path();
    create_project(root, "web", &["package.json"]);
    let nm = root.join("web/node_modules");
    fs::create_dir_all(&nm).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let cases: &[&[&str]] = &[&["--dry-run"], &["-j"], &["-j", "0"], &["-j", "abc"], &["-j4"], &["-H", "extra"]];
    for args in cases {
        let output = Command::new(binary).current_dir(root).args(*args).output().expect("Failed to run code-clean");
        assert_eq!(output.status.code(), Some(2), "{args:?} should be rejected");
        assert!(String::from_utf8_lossy(&output.stderr).starts_with("error: "), "{args:?}");
        assert!(nm.exists(), "{args:?} should not clean anything");
    }

    #[cfg(unix)]
    {
        use std::{ffi::OsStr, os::unix::ffi::OsStrExt};
        let output = Command::new(binary)
            .current_dir(root)
            .arg(OsStr::from_bytes(b"\xff"))
            .output()
            .expect("Failed to run code-clean");
        assert_eq!(output.status.code(), Some(2), "Non-UTF-8 arguments should be rejected without panicking");
        assert!(nm.exists());
    }
}

#[test]
fn test_marker_directories() {
    let temp = TempDir::new();
    let root = temp.path();
    // Directories named like marker files are not projects.
    for marker in ["Cargo.toml", "Makefile", "build.ninja", "gradlew", "package.json"] {
        fs::create_dir_all(root.join("proj").join(marker)).unwrap();
    }
    let nm = root.join("proj/node_modules");
    fs::create_dir_all(&nm).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "1")
        .arg("--trusted")
        .output()
        .expect("Failed to run code-clean");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("]: "), "No commands should run: {stdout}");
    assert!(nm.exists(), "node_modules should not be deleted");
}

#[test]
fn test_gradlew_runs() {
    let temp = TempDir::new();
    let proj = temp.path().join("proj");
    // The wrapper scripts create `ran` in their working directory.
    #[cfg(unix)]
    create_script(&proj, "gradlew", "touch ran");
    #[cfg(windows)]
    {
        create_project(temp.path(), "proj", &["gradlew"]);
        fs::write(proj.join("gradlew.bat"), "@type nul > ran\r\n").unwrap();
    }

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output =
        Command::new(binary).current_dir(temp.path()).arg("--gradle").output().expect("Failed to run code-clean");
    assert!(output.status.success());
    assert!(proj.join("ran").exists(), "gradlew should run: {}", String::from_utf8_lossy(&output.stderr));
}

#[cfg(unix)]
#[test]
fn test_project_code_is_opt_in() {
    let temp = TempDir::new();
    let proj = temp.path().join("proj");
    // Both create a file in their working directory, so we can tell which ran.
    create_script(&proj, "gradlew", "touch gradle_ran");
    fs::write(proj.join("Makefile"), "clean:\n\ttouch make_ran\n").unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let cases: &[(&[&str], bool, bool)] = &[
        (&[], false, false),
        (&["--make"], true, false),
        (&["--gradle"], false, true),
        (&["--make", "--gradle"], true, true),
        (&["--trusted"], true, true),
    ];
    for &(args, make, gradle) in cases {
        let _ = fs::remove_file(proj.join("make_ran"));
        let _ = fs::remove_file(proj.join("gradle_ran"));
        let output =
            Command::new(binary).current_dir(temp.path()).args(args).output().expect("Failed to run code-clean");
        assert!(output.status.success());
        assert_eq!(proj.join("make_ran").exists(), make, "make with {args:?}");
        assert_eq!(proj.join("gradle_ran").exists(), gradle, "gradlew with {args:?}");
    }
}

#[cfg(unix)]
#[test]
fn test_ninja() {
    let temp = TempDir::new();
    let bin = temp.path().join("bin");
    // Records its arguments, and imitates ninja's error when there's no `clean` target.
    let script = r#"echo "$@" >> calls
if [ "$1" = clean ]; then
    [ -e target_fails ] && exit 1
    [ -e has_target ] || { echo "ninja: error: unknown target 'clean', did you mean 'ninja -t clean'?" >&2; exit 1; }
fi"#;
    create_script(&bin, "ninja", script);
    let path = format!("{}:{}", bin.display(), std::env::var("PATH").unwrap());
    let projects = ["has_target", "no_target", "target_fails"];
    for proj in projects {
        create_project(temp.path(), proj, &["build.ninja", proj]);
    }

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let cases: &[(&[&str], &str, usize)] = &[(&[], "-t clean\n", 0), (&["--ninja"], "clean\n-t clean\n", 1)];
    for &(args, calls, errors) in cases {
        for proj in projects {
            let _ = fs::remove_file(temp.path().join(proj).join("calls"));
        }
        let output = Command::new(binary)
            .current_dir(temp.path())
            .env("PATH", &path)
            .args(args)
            .output()
            .expect("Failed to run code-clean");
        assert!(output.status.success());
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Only a failing target is an error, a missing one isn't.
        assert_eq!(stderr.matches("Error in").count(), errors, "{args:?}: {stderr}");
        for proj in projects {
            let actual = fs::read_to_string(temp.path().join(proj).join("calls")).unwrap();
            assert_eq!(actual, calls, "{proj} with {args:?}");
        }
    }
}

#[test]
fn test_cargo_needs_target() {
    let temp = TempDir::new();
    let root = temp.path();
    // A workspace's members share the root's `target`, so only the root is cleaned.
    create_built_cargo_project(root, "workspace");
    create_project(root, "workspace/member", &["Cargo.toml"]);
    create_project(root, "never_built", &["Cargo.toml"]);
    // A symlinked `target` may point anywhere, so it isn't cleaned either.
    #[cfg(unix)]
    {
        create_project(root, "symlinked", &["Cargo.toml"]);
        std::os::unix::fs::symlink(root.join("workspace/target"), root.join("symlinked/target")).unwrap();
    }

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary).current_dir(root).env("LOG", "1").output().expect("Failed to run code-clean");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(ran(&stdout, "workspace/Cargo.toml", "cargo clean"), "{stdout}");
    assert_eq!(stdout.matches("]: cargo clean").count(), 1, "Only the workspace root should be cleaned: {stdout}");
}

#[test]
fn test_cargo_target_is_not_searched() {
    let temp = TempDir::new();
    let root = temp.path();
    create_built_cargo_project(root, "crate");
    // e.g. a `-sys` crate's CMake build in its OUT_DIR, which `cargo clean` deletes anyway.
    create_project(root, "crate/target/debug/build/foo-sys/out", &["Makefile"]);
    // A `target` that isn't Cargo's is searched.
    create_project(root, "other/target/proj", &["Makefile"]);

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "1")
        .arg("--make")
        .output()
        .expect("Failed to run code-clean");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!ran(&stdout, "crate/target/debug/build/foo-sys/out/Makefile", ""), "{stdout}");
    assert!(ran(&stdout, "other/target/proj/Makefile", "make clean"), "{stdout}");
}

#[test]
fn test_cmake_build_tree() {
    let temp = TempDir::new();
    let root = temp.path();
    // CMake writes a Makefile into every directory of the build tree, but the top one cleans all of them.
    create_project(root, "build", &["CMakeCache.txt", "Makefile"]);
    create_project(root, "build/src", &["Makefile"]);
    create_project(root, "build/src/lib", &["Makefile"]);
    create_project(root, "other", &["Makefile"]);

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "1")
        .arg("--make")
        .output()
        .expect("Failed to run code-clean");
    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(ran(&stdout, "build/Makefile", "make clean"), "{stdout}");
    assert!(ran(&stdout, "other/Makefile", "make clean"), "{stdout}");
    assert_eq!(stdout.matches("]: make clean").count(), 2, "Only the top of the build tree is cleaned: {stdout}");
}

#[test]
fn test_missing_tool_is_not_a_failure() {
    let temp = TempDir::new();
    create_built_cargo_project(temp.path(), "proj");

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(temp.path())
        .env("PATH", temp.path().join("no_such_dir"))
        .output()
        .expect("Failed to run code-clean");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("=> cargo: "), "The missing tool should be reported: {stderr}");
}

/// Failures of code-clean itself fail the run. (Failing tools don't, see e.g. `test_large_child_stderr`.)
#[cfg(unix)]
#[test]
fn test_own_failures_fail_the_run() {
    use std::os::unix::fs::PermissionsExt;
    let set_mode = |path: &Path, mode| fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let binary = env!("CARGO_BIN_EXE_code-clean");

    // A directory that can't be read.
    let temp = TempDir::new();
    let locked = temp.path().join("locked");
    fs::create_dir(&locked).unwrap();
    set_mode(&locked, 0o000);
    let readable = fs::read_dir(&locked).is_ok(); // e.g. as root
    let output = Command::new(binary).current_dir(temp.path()).output().expect("Failed to run code-clean");
    set_mode(&locked, 0o755);
    if !readable {
        assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
    }

    // A node_modules that can't be deleted.
    let temp = TempDir::new();
    create_project(temp.path(), "web", &["package.json"]);
    let pkg = temp.path().join("web/node_modules/pkg");
    create_project(&pkg, "", &["index.js"]);
    set_mode(&pkg, 0o555);
    let output = Command::new(binary).current_dir(temp.path()).output().expect("Failed to run code-clean");
    let deleted = !pkg.exists(); // e.g. as root
    if !deleted {
        set_mode(&pkg, 0o755);
        assert_eq!(output.status.code(), Some(1), "{}", String::from_utf8_lossy(&output.stderr));
    }
}

#[test]
fn test_no_toolchain_install() {
    let temp = TempDir::new();
    let root = temp.path();
    create_built_cargo_project(root, "proj");
    // This toolchain doesn't exist, so even if rustup tries to install it, nothing is downloaded.
    fs::write(root.join("proj/rust-toolchain.toml"), "[toolchain]\nchannel = \"0.0.1\"\n").unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    // Set by rustup when it runs `cargo test`, and it overrides `rust-toolchain.toml`.
    let output = Command::new(binary)
        .current_dir(root)
        .env_remove("RUSTUP_TOOLCHAIN")
        .output()
        .expect("Failed to run code-clean");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("is not installed"), "rustup should not try to install the toolchain: {stderr}");
}

#[test]
fn test_git_gc_only_for_directories() {
    let temp = TempDir::new();
    let root = temp.path();
    fs::create_dir_all(root.join("main/.git")).unwrap();
    create_project(root, "linked", &[".git", "package.json"]);
    let modules = root.join("linked/node_modules");
    fs::create_dir(&modules).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary).current_dir(root).env("LOG", "1").output().expect("Failed to run code-clean");
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(ran(&stdout, "main/.git", " gc"), "Expected GC for a .git directory: {stdout}");
    assert!(!ran(&stdout, "linked/.git", " gc"), "Unexpected GC for a .git file: {stdout}");
    assert!(!modules.exists(), "Other cleanup should still run in the linked worktree");
}

#[test]
fn test_broken_git_dir() {
    let temp = TempDir::new();
    let root = temp.path();
    let status = Command::new("git").args(["init", "-q"]).current_dir(root).status().expect("Failed to run git");
    assert!(status.success());
    // git would treat this as part of the outer repository, unless told to use this `.git`.
    fs::create_dir_all(root.join("inner/.git")).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary).current_dir(root).output().expect("Failed to run code-clean");
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("not a git repository"), "The broken .git should be reported: {stderr}");
    assert_eq!(stderr.matches("Error in").count(), 1, "Only the broken .git should fail: {stderr}");
}

#[test]
fn test_help() {
    let temp = TempDir::new();
    let root = temp.path();
    create_project(root, "web", &["package.json"]);
    let nm = root.join("web/node_modules");
    fs::create_dir_all(&nm).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    for flag in ["-h", "--help"] {
        let output = Command::new(binary).current_dir(root).arg(flag).output().expect("Failed to run code-clean");
        assert!(output.status.success());
        assert!(String::from_utf8_lossy(&output.stdout).starts_with("Usage: "), "{flag} should print usage");
        assert!(nm.exists(), "{flag} should not clean anything");
    }
}

#[test]
fn test_hidden_flag() {
    let temp = TempDir::new();
    let root = temp.path();

    // A project inside a hidden directory, only reachable with --hidden.
    create_project(root, ".hidden_dir/proj", &["Makefile"]);
    // A project inside a `.git` directory: `.git` is never traversed, even with --hidden.
    create_project(root, "repo/.git/proj", &["Makefile"]);

    let binary = env!("CARGO_BIN_EXE_code-clean");
    for flag in ["-H", "--hidden"] {
        let output = Command::new(binary)
            .current_dir(root)
            .env("LOG", "1")
            .args([flag, "--make"])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .output()
            .expect("Failed to run code-clean");

        assert!(output.status.success());
        let stdout = String::from_utf8_lossy(&output.stdout);
        assert!(
            ran(&stdout, ".hidden_dir/proj/Makefile", "make clean"),
            "{flag} should traverse hidden dirs: {stdout}"
        );
        assert!(!ran(&stdout, "repo/.git/proj/Makefile", ""), "{flag} should not traverse into .git: {stdout}");
        // `.git` itself is still handled (git gc), it's just not descended into.
        assert!(ran(&stdout, "repo/.git", " gc"), "{flag} should still run git gc: {stdout}");
    }

    // Without the flag, the hidden directory is skipped.
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "1")
        .arg("--make")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains(".hidden_dir"), "Hidden directories should be skipped by default: {stdout}");
}

#[test]
fn test_empty_directory() {
    let temp = TempDir::new();
    let root = temp.path();

    // Just an empty directory
    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    assert!(output.status.success(), "Should succeed on empty directory");
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Done"), "Should complete successfully");
}

#[test]
fn test_node_modules_variations() {
    let temp = TempDir::new();
    let root = temp.path();

    // 1. node_modules without package.json (should NOT be deleted - no trigger)
    let orphan_nm = root.join("orphan/node_modules");
    fs::create_dir_all(&orphan_nm).unwrap();
    File::create(orphan_nm.join("file.js")).unwrap();

    // 2. package.json without node_modules (should not error)
    create_project(root, "no_modules", &["package.json"]);

    // 3. package.json with node_modules
    create_project(root, "with_modules", &["package.json"]);
    let nm = root.join("with_modules/node_modules");
    fs::create_dir_all(&nm).unwrap();
    File::create(nm.join("pkg.js")).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    assert!(output.status.success());

    // 1. Orphan node_modules should still exist (no package.json to trigger deletion)
    assert!(orphan_nm.exists(), "1. Orphan node_modules should NOT be deleted");

    // 2. package.json without node_modules - nothing to check, just shouldn't error

    // 3. node_modules with package.json should be deleted
    assert!(!nm.exists(), "3. node_modules with package.json should be deleted");
}

#[test]
fn test_freed_space_summary() {
    let temp = TempDir::new();
    let root = temp.path();

    create_project(root, "web", &["package.json"]);
    let nm = root.join("web/node_modules");
    fs::create_dir_all(&nm).unwrap();
    fs::write(nm.join("big.js"), vec![1u8; 8 * 1024 * 1024]).unwrap();

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let output = Command::new(binary)
        .current_dir(root)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    assert!(output.status.success());
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!nm.exists());
    assert!(!stderr.contains("Failed to measure free disk space"), "{stderr}");
    // The exact amount depends on other disk activity, so only check that a summary is printed.
    assert!(stdout.contains("Freed ~") || stdout.contains("Free disk space went down"), "{stdout}");
}

#[test]
fn test_log_environment_variable() {
    let temp = TempDir::new();
    let root = temp.path();

    // Create a simple project
    create_built_cargo_project(root, ".");

    let binary = env!("CARGO_BIN_EXE_code-clean");

    // Test LOG=1 shows commands
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "1")
        .stdout(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cargo clean --manifest-path "), "LOG=1 should show space-separated commands: {stdout}");

    // Test LOG=true also works
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "true")
        .stdout(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("cargo") && stdout.contains("clean"), "LOG=true should show commands");

    // Test without LOG env var - should NOT show commands
    let output = Command::new(binary)
        .current_dir(root)
        .env_remove("LOG")
        .stdout(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("cargo clean"), "Without LOG should not show command details");
    assert!(stdout.contains("Using"), "Should still show jobs info");
    assert!(stdout.contains("Done"), "Should still show Done");

    // Test LOG=0 - should NOT show commands
    let output = Command::new(binary)
        .current_dir(root)
        .env("LOG", "0")
        .stdout(Stdio::piped())
        .output()
        .expect("Failed to run code-clean");

    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(!stdout.contains("cargo clean"), "LOG=0 should not show command details");
}

#[cfg(unix)]
#[test]
fn test_children_do_not_inherit_stdin() {
    let temp = TempDir::new();
    // The test keeps the tool's stdin open, so this blocks forever if the child inherits it.
    create_script(&temp.path().join("proj"), "gradlew", "read -r line || true");

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let child = Command::new(binary)
        .current_dir(temp.path())
        .arg("--gradle")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to run code-clean");
    assert!(wait_with_timeout(child).status.success());
}

#[cfg(unix)]
#[test]
fn test_large_child_stderr() {
    let temp = TempDir::new();
    // More than a pipe buffer holds, followed by a byte that isn't valid UTF-8.
    let script = r"head -c 200000 /dev/zero | tr '\0' x >&2; printf 'end\377' >&2; exit 1";
    create_script(&temp.path().join("proj"), "gradlew", script);

    let binary = env!("CARGO_BIN_EXE_code-clean");
    let child = Command::new(binary)
        .current_dir(temp.path())
        .arg("--gradle")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to run code-clean");
    let output = wait_with_timeout(child);
    assert!(output.status.success());
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("xxxxend\u{FFFD}"), "The child's stderr should be reported");
}

#[cfg(unix)]
#[test]
fn test_unrelated_child_process() {
    let temp = TempDir::new();
    create_script(&temp.path().join("proj"), "gradlew", "sleep 2");

    // `exec` makes the background `sleep` a child of code-clean that it didn't spawn.
    let binary = env!("CARGO_BIN_EXE_code-clean");
    let child = Command::new("sh")
        .args(["-c", r#"sleep 1 & exec "$0" -j 1 --gradle"#, binary])
        .current_dir(temp.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("Failed to run code-clean");
    let output = wait_with_timeout(child);
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
}

/// Whether code-clean logged a command containing `command` for the `/`-separated `marker` path.
fn ran(stdout: &str, marker: &str, command: &str) -> bool {
    let marker: PathBuf = marker.split('/').collect();
    let marker = format!("{MAIN_SEPARATOR}{}]: ", marker.display());
    stdout.lines().any(|line| line.split_once(&marker).is_some_and(|(_, cmd)| cmd.contains(command)))
}

/// Creates an executable shell script.
#[cfg(unix)]
fn create_script(dir: &Path, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    fs::create_dir_all(dir).unwrap();
    let path = dir.join(name);
    fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
}

/// Waits for `child` to exit, killing it and panicking if it takes too long.
#[cfg(unix)]
fn wait_with_timeout(mut child: Child) -> Output {
    // Read the pipes on threads, so the child can't block on a full pipe.
    let stdout = read_on_thread(child.stdout.take());
    let stderr = read_on_thread(child.stderr.take());
    let deadline = Instant::now() + Duration::from_secs(30);
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if Instant::now() > deadline {
            child.kill().unwrap();
            panic!("code-clean did not exit in time");
        }
        thread::sleep(Duration::from_millis(20));
    };
    Output { status, stdout: stdout.join().unwrap(), stderr: stderr.join().unwrap() }
}

#[cfg(unix)]
fn read_on_thread(pipe: Option<impl Read + Send + 'static>) -> JoinHandle<Vec<u8>> {
    thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            pipe.read_to_end(&mut buf).unwrap();
        }
        buf
    })
}

/// A simple temporary directory guard that removes the directory on drop.
struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static COUNTER: AtomicUsize = AtomicUsize::new(0);
        use std::time::SystemTime;
        let ts = SystemTime::now().duration_since(SystemTime::UNIX_EPOCH).unwrap().as_nanos();
        let tempdir = std::env::temp_dir();
        let pid = std::process::id();
        loop {
            let ctr = COUNTER.fetch_add(1, Ordering::Relaxed);
            let dir_name = format!("code_clean_test_{pid}_{ts}_{ctr}");
            let path = tempdir.join(dir_name);
            if fs::create_dir(&path).is_ok() {
                return Self(path);
            }
        }
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        if let Err(e) = fs::remove_dir_all(&self.0) {
            eprintln!("Failed to remove temp dir {:?}: {}", self.0, e);
        }
    }
}
