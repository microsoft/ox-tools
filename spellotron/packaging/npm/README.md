# The `spellotron` command on npm

This is a thin launcher, not the tool. Installing it compiles nothing and pulls
in no runtime dependencies — it is pure Node standard library. The first time you
run `spellotron`, it downloads the [GitHub release][releases] binary built for
your platform, checks it against the SHA-256 digest this package carries,
unpacks it into a per-user cache, and runs it. Every later run finds the cached
binary and starts immediately.

```console
$ npm install --save-dev spellotron
$ npx spellotron check
```

The package version is the release it fetches: `spellotron@0.1.0` runs the
`v0.1.0` binary. Nothing is downloaded during `npm install`, so installing
offline succeeds and the download happens the first time the command is used.

## Where the binary is cached

* Linux: `$XDG_CACHE_HOME/spellotron` or `~/.cache/spellotron`
* macOS: `~/.cache/spellotron`
* Windows: `%LOCALAPPDATA%\spellotron\cache`

Set `SPELLOTRON_CACHE_DIR` to override it. Removing the directory forces a fresh
download on the next run.

## What it runs on

The launcher downloads the static musl build on Linux, the native build on macOS,
and the MSVC build on Windows, for both x64 and arm64. A platform with no
published binary is reported by name rather than failing obscurely.

## Security

The archive is fetched over HTTPS with a timeout, a bounded size, and a few
retries, and is rejected unless it matches the SHA-256 digest embedded in this
package when it was published. The release workflow records those digests from
the archives whose build provenance it has just verified, so replacing an
archive on the release page, checksum sidecar and all, cannot change what the
launcher runs; the sidecar is never consulted. A platform with no embedded
digest is refused before anything is downloaded. Extraction is done with the system `tar`, invoked with an argument array
rather than a shell, into a private staging directory that is renamed into the
cache atomically once the expected binary is confirmed present.

[releases]: https://github.com/microsoft/ox-tools/releases
