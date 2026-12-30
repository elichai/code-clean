# code-clean

Frees disk space by cleaning every project under the current directory.

| Found          | Action                                          | Runs project code |
| -------------- | ----------------------------------------------- | ----------------- |
| `Cargo.toml`   | `cargo clean --manifest-path Cargo.toml`        |                   |
| `Makefile`     | `make clean`                                    | yes, `--make`     |
| `build.ninja`  | `ninja clean`                                   | yes, `--ninja`    |
|                | then `ninja -t clean`                           |                   |
| `gradlew`      | `./gradlew clean --no-daemon`                   | yes, `--gradle`   |
| `.git/`        | `git gc`                                        |                   |
| `package.json` | deletes the `node_modules` directory next to it |                   |

`cargo clean` only runs where a `target` directory is next to `Cargo.toml`. This skips workspace members (the root
cleans the whole workspace), crates that were never built, and projects with a custom target directory. The `target` directory itself isn't
searched.

In a CMake build tree, only the `Makefile` next to `CMakeCache.txt` runs, since it cleans the whole tree.

`git gc` only runs when `.git` is a directory. Linked worktrees share the main repository's object database,
so this avoids running GC again for each worktree. This also skips GC for submodules and other checkouts
that use a `.git` file. Other cleanup still runs in these checkouts.

Hidden directories are skipped unless you pass `-H`. `.git` and `node_modules` are never searched.
Symlinks are never followed.

## Security

code-clean runs the tools above in every project it finds. These tools act on each project's own files and
configuration. Tools that also run code from the project only run when you enable them with their flag (or
`--trusted` for all of them). Only enable them in directories where you trust every project, and not in e.g. a
downloads directory.

## Usage

```
code-clean [-j <N>] [-H] [--make] [--gradle] [--ninja] [--trusted]
```

- `-j, --jobs <N>`: run at most N jobs at once (default: 4 per CPU).
- `-H, --hidden`: also search hidden directories.
- `--make`, `--gradle`, `--ninja`: enable that tool's project code. `--trusted`: enable all of them.
- `LOG=1`: print each command.

The exit code is 1 if code-clean itself failed somewhere, e.g. to read a directory or delete a `node_modules`. A tool
that fails or can't run (e.g. isn't installed) is only reported, since that's common for reasons unrelated to
cleaning.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
