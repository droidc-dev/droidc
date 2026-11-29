# droidc and proot as OCI artifacts

Issues #126 (droidc side) and droidc-dev/Selkie#157 (Selkie side). Goal, in Kepler's words: "selkie
gets droidc as an OCI artifact, rather than compiling in app. An OCI may be bundled, but updated".
On Nov 29 2026 he widened it to proot: "focus on droidc and proot delivered by OCI artifact to
selkie".

Status: spec only. Nothing below is built yet; each numbered milestone has its own issues.

## Milestones

1. **Build time.** droidc's CI publishes the engine as a signed OCI artifact, Selkie's CI publishes
   proot the same way, and Selkie's APK build pulls both by digest instead of building them from
   source. The APK still bundles everything, so nothing changes on the device. This removes the
   droidc and proot builds from Selkie's CI and makes the bundled files exactly what was signed.
2. **Run time, engine.** Selkie (GitHub and F-Droid builds) checks for a newer compatible engine,
   downloads and verifies it, and switches to it once no session is running. The bundled engine is
   the fallback.
3. **Run time, proot.** Same for proot, gated on the loader question below.

Milestone 1 doesn't depend on any of the open questions and goes first.

What exists today: `release.yml` already builds every engine file for a tagged release (bionic
`droidc-<arch>-linux-android`, static musl `droidc-<arch>-linux-musl`, and the glibc 2.28 shims
`<shim>-<arch>.so`) and attaches them to the GitHub release with build provenance. Selkie's
`android.yml` builds the same set again from `droidc.ref`. The engine artifact repackages
droidc's own build under the `jniLibs` names Selkie uses, so Selkie stops building droidc. The
bionic build uses `--platform 26`, below Selkie's `minSdk` of 29, so it runs on every device Selkie
supports.

## Artifact layout

Both artifacts follow the OCI image spec v1.1 artifact guidance, so `oras` and `crane` can push and
read them and droidc's own registry client can fetch them.

| | Engine | proot |
|---|---|---|
| Repository | `ghcr.io/droidc-dev/droidc-engine` | `ghcr.io/droidc-dev/proot-android` |
| Published from | droidc-dev/droidc | droidc-dev/Selkie (`third_party/proot`) |
| `artifactType` | `application/vnd.droidc.engine.v1` | `application/vnd.droidc.proot.v1` |
| Files per ABI | `libdroidc.so` (bionic, run by the app), `libdroidc-guest.so` (static musl, the guest's `/usr/bin/droidc`), `libcgshim.so`, `libifshim.so`, `libusbshim.so` | `libproot.so`, `libproot-loader.so`, `proot-src-<version>.tar.gz` (GPL-2.0 corresponding source) |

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
    integer; see below). Engine only.
  - `io.github.droidc.selkie.min-version`: the lowest Selkie version that can drive this engine.
  - `io.github.droidc.proot.loader-abi`: an identifier for the proot/loader interface, so a
    downloaded proot is only paired with a loader it was built against. proot only.
- **Tags.** `vX.Y.Z` for each semantic-release release, `main` and `sha-<short>` for every green
  push to main. Selkie pins a digest, never a tag.

## Signing and trust

- Each pushed index is signed keylessly with `cosign sign` from the publishing repository's
  workflow on `main` (GitHub OIDC). Signatures land as the usual `sha256-<hex>.sig` tag, which
  droidc's verifier already reads.
- droidc's default `policy.json` gains entries for both repositories, matching issuer
  `https://token.actions.githubusercontent.com` and the publishing repository's workflow identity.
  Selkie verifies a downloaded engine or proot through the bundled engine
  (`droidc artifact pull`, below), so the same verifier checks images and engines.
- Selkie's build verifies the signature before bundling, with `cosign verify` and the same identity.

## Host-link protocol version

Selkie must never run an engine it can't talk to. droidc gets a `HOST_LINK_PROTOCOL: u32` constant,
starting at 1, bumped on any breaking change to the CLI output or NDJSON events in
`docs/design-mvp.md` that Selkie parses. `droidc --json version` reports it, and release CI writes it
into the annotation. Selkie keeps the range it supports and skips engines outside it.

## Fetching: `droidc artifact pull`

A new subcommand fetches one of these artifacts for the current ABI into a directory:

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
bundled artifacts (milestone 1). GitHub and F-Droid builds get milestones 2 and 3. F-Droid's
inclusion rules on downloaded binaries still need checking.

## Open questions

- **proot's loader.** proot `execve()`s `libproot-loader.so` inside each traced process, and that
  exec has the same restriction: the loader has to stay in `nativeLibraryDir`. A downloaded proot is
  therefore only usable with the APK's loader, which is why the `loader-abi` annotation exists. Until
  someone confirms the loader interface is stable across proot updates, milestone 3 only takes a
  proot whose `loader-abi` matches the bundled loader. (Kepler's call.)
- **Registry names.** `droidc-engine` and `proot-android` leave `ghcr.io/droidc-dev/droidc` free
  for a future container image of droidc (#140). (Kepler's call; easy to change before milestone 1
  ships.)
