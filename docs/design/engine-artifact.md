# droidc as an OCI artifact

Issues #126 (droidc side) and droidc-dev/Selkie#157 (Selkie side). Goal, in Kepler's words: "selkie
gets droidc as an OCI artifact, rather than compiling in app. An OCI may be bundled, but updated".

Status: the OCI layout and publishing workflow are implemented; the remaining milestones have
their own issues.

proot is not part of this. On Nov 29 2026 Kepler said: "We can skip proot if if doesn't make sense out
of band". It doesn't: proot `execve()`s `libproot-loader.so` inside every traced process, and that
exec has the same restriction as any other, so the loader has to stay in the APK's
`nativeLibraryDir`. A downloaded proot could only ever run with the bundled loader, and proot is
built in Selkie's own repository anyway. proot stays built in Selkie's `proot.yml` and bundled in
the APK.

## Milestones

1. **Build time.** droidc's CI publishes the engine as a signed OCI artifact, and Selkie's APK
   build pulls it by digest instead of building droidc from source. The APK still bundles
   everything, so nothing changes on the device. This removes the droidc build from Selkie's CI and
   makes the bundled engine exactly what was signed.
2. **Run time.** Selkie (GitHub and F-Droid builds) checks for a newer compatible engine, downloads
   and verifies it, and switches to it once no session is running. The bundled engine is the
   fallback.

What exists today: `release.yml` already builds every engine file for a tagged release (bionic
`droidc-<arch>-linux-android`, static musl `droidc-<arch>-linux-musl`, and the glibc 2.28 shims
`<shim>-<arch>.so`) and attaches them to the GitHub release with build provenance. Selkie's
`android.yml` builds the same set again from `droidc.ref`. The engine artifact repackages
droidc's own build under the `jniLibs` names Selkie uses, so Selkie stops building droidc. The
bionic build uses `--platform 26`, below Selkie's `minSdk` of 29, so it runs on every device Selkie
supports.

## Artifact layout

The artifact follows the OCI image spec v1.1 artifact guidance, so `oras` and `crane` can push and
read it and droidc's own registry client can fetch it.

- **Repository:** `ghcr.io/droidc-dev/droidc-engine`, published from this repository.
- **`artifactType`:** `application/vnd.droidc.engine.v1`.
- **Files per ABI:** `libdroidc.so` (bionic, run by the app), `libdroidc-guest.so` (static musl,
  the guest's `/usr/bin/droidc`), `libcgshim.so`, `libifshim.so`, `libusbshim.so`, `libprocshim.so`, `libbufshim.so`, `libxrshim.so`. The 64-bit ABIs
  also carry the direct launcher `libdroidc-launch.so` and its hook `libguesthook.so`
  ([`direct-launcher.md`](direct-launcher.md)), and `libportal.so`, which is no library but the portal
  frontend for images without one (a `.tar.zst`, `bundles/portal`); there is none of these for 32-bit ARM.

- **Index.** Each tag points at an OCI image index with one manifest per ABI. Index descriptors
  carry `platform` `{"os": "android", "architecture": "arm64"}` or `"amd64"`, so Selkie picks its ABI
  the same way droidc picks an image platform.
- **Manifests.** `config` is the empty descriptor (`application/vnd.oci.empty.v1+json`). Each file
  is its own layer, media type `application/octet-stream`, named by the
  `org.opencontainers.image.title` annotation, as `oras push` does. File modes aren't carried; the
  consumer sets them.
- **Annotations,** on the index and on each manifest:
  - `org.opencontainers.image.version`, `.revision`, `.source`, `.created`, `.licenses`.
  - `io.github.droidc.host-link.protocol`: the host-link protocol version the engine speaks (an
    integer; see below).
  - `io.github.droidc.selkie.min-version`: the lowest Selkie version that can drive this engine.
- **Tags.** `vX.Y.Z` for each semantic-release release, `main` and `sha-<short>` for every green
  push to main. Selkie pins a digest, never a tag.

The publishing workflow currently sets the minimum Selkie version to `0.1.0-mvp.1`; update that
value in both the CI layout and release build when the minimum compatible Selkie version changes.
The `main` tag is advanced only if the tested commit is still the head of main; every green push
also gets its own SHA tag. After the first push, a maintainer must make the GHCR package public for
unauthenticated Selkie builds and devices to pull it.

## Signing and trust

- Each pushed index is signed keylessly with `cosign sign` from the publishing repository's
  workflow on `main` (GitHub OIDC). Signatures land as the usual `sha256-<hex>.sig` tag, which
  droidc's verifier already reads.
- droidc's default `policy.json` gains an entry for the repository, matching issuer
  `https://token.actions.githubusercontent.com` and exact identity
  `https://github.com/droidc-dev/droidc/.github/workflows/release.yml@refs/heads/main`.
  Selkie verifies a downloaded engine through the bundled engine
  (`droidc artifact pull`, below), so the same verifier checks images and engines.
- Selkie's build verifies the signature before bundling, with `cosign verify` and the same identity.

## Host-link protocol version

Selkie must never run an engine it can't talk to. droidc gets a `HOST_LINK_PROTOCOL: u32` constant,
starting at 1, bumped on any breaking change to the CLI output or NDJSON events in
`docs/design-mvp.md` that Selkie parses. `droidc --json version` reports it, and release CI writes it
into the annotation. Selkie keeps the range it supports and skips engines outside it.

## Fetching: `droidc artifact pull`

A new subcommand fetches an engine artifact for the current ABI into a directory:

```
droidc artifact pull <ref> --dest <dir> [--platform android/arm64] [--json]
```

It resolves the index, picks the platform, verifies the signature against `policy.json` exactly like
an image, downloads each layer to `<dir>/<title>` (digest-checked, resumable), and prints the
manifest's annotations. It refuses an artifact whose `artifactType` it doesn't know. Selkie runs it
with the bundled engine, so the engine that's trusted already does the checking.

## Running a downloaded engine on Android

Android won't `exec()` a file from app storage for apps targeting API 29+ (Selkie targets 35), but
it will map one. So a downloaded `libdroidc.so` starts as `/system/bin/linker64 <path> <args>`
(`/system/bin/linker64` on arm64 and x86_64 alike). `libdroidc.so` is a dynamically linked bionic
PIE, which the linker can load; it must stay one.

Under the linker, `current_exe()` and `/proc/self/exe` name the linker, not droidc. droidc reads
`DROIDC_SELF` (its real path) and `DROIDC_LAUNCHER` (the program to run it with, if any) and
re-executes itself through them. Selkie sets both when it starts a downloaded engine. Only the
host-side paths matter: inside the guest `/usr/bin/droidc` runs under proot, where `exec()` works.

The downloaded files live in `filesDir/engines/<digest>/`, are made read-only once verified, and a
`current` file names the active digest. A start failure (no `Ready`, wrong protocol) falls back to
the bundled engine and marks that digest bad.

## Distribution builds

Google Play forbids downloading executable code outside Play, so the Play build uses only the
bundled engine (milestone 1). GitHub and F-Droid builds get milestone 2. F-Droid's
inclusion rules on downloaded binaries still need checking.

## Open questions

- **Registry name.** `droidc-engine` leaves `ghcr.io/droidc-dev/droidc` free for a future container
  image of droidc (#140). Easy to change before milestone 1 ships.
