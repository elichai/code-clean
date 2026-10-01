# code-clean

Frees disk space by cleaning every project under the current directory.

| Found          | Action                                          |
| -------------- | ----------------------------------------------- |
| `Cargo.toml`   | `cargo clean --manifest-path Cargo.toml`        |
| `Makefile`     | `make clean`                                    |
| `build.ninja`  | `ninja clean`                                   |
| `gradlew`      | `./gradlew clean --no-daemon`                   |
| `.git`         | `git gc`                                        |
| `package.json` | deletes the `node_modules` directory next to it |

Hidden directories are skipped unless you pass `-H`. `.git` and `node_modules` are never searched.
Symlinks are never followed.

## Security

code-clean runs the tools above in every project it finds. These tools act on each project's own files and
configuration, and `make` and `./gradlew` run code from the project itself. Only run code-clean in directories
where you trust every project, and not in e.g. a downloads directory.

## Usage

```
code-clean [-j <N>] [-H]
```

- `-j, --jobs <N>`: run at most N jobs at once (default: 4 per CPU).
- `-H, --hidden`: also search hidden directories.
- `LOG=1`: print each command.

## License

Licensed under either of [Apache License, Version 2.0](LICENSE-APACHE) or [MIT license](LICENSE-MIT) at your option.
