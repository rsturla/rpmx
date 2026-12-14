# Building, locks and artifacts

## Building

```console
rpmx build                       # defaults to ./package.yaml
rpmx build hello/package.yaml
rpmx build --output /tmp/out                 # /tmp/out/<arch>/
rpmx build --arch x86_64,aarch64 --arch-jobs 2
rpmx build --arch all --arch-jobs all
rpmx build --jobs 32
rpmx build --no-tests              # skip the tests a build runs by default
rpmx build                       # writes run-report.json and run-report.xml
rpmx build --stage /tmp/stage    # package an existing tree, skip the pipeline
rpmx build --locked
rpmx build --offline
rpmx build --no-index
rpmx build --signing-key key.asc
```

`--output ROOT` is an artifacts root; every architecture writes to
`ROOT/<arch>/`, so the default is `packages/<arch>/`. `--arch-jobs` defaults to
the number of architectures (capped by available parallelism) for bwrap/binfmt
and to 1 for `--runner qemu`. `--jobs` is divided across the active
architectures.

`--stage DIR` packages a staged tree; it does not run source assembly, SRPM
creation or builds. It verifies the lock when `--locked` is given.

A build runs mandatory `build.tests` source cases. Cases marked `optional: true`
run with `--include-optional-tests`; `--no-tests` skips all source cases.
Package acceptance is a separate operation against existing artifacts:

```console
rpmx build package.yaml --output packages
rpmx test package.yaml --install-dir packages/x86_64 --junit acceptance.xml
```

A production release gate must require both reports to pass. See [testing](testing.md).

The full build runs:

```
root -> fetch -> source snapshot -> SRPM -> extract SRPM -> build steps
     -> source tests -> package -> SBOM -> sign -> repodata
```

Progress goes to stderr as leveled lines, with guest stdout labelled `INFO` and
guest stderr labelled `WARN`:

```text
INFO plan     [x86_64] hello 0.1.0-1.fc44
INFO root     [x86_64] fedora-44-build · 209 packages · cache hit
INFO root     [x86_64] builder registry.fedoraproject.org/fedora:44
INFO root     [x86_64] repositories fedora, updates
INFO source   [x86_64] assembling RPMX-SOURCE.tar.gz
INFO source   [x86_64] step [1/1] runs
INFO source   [x86_64] RPMX-SOURCE.tar.gz · 0.4s
INFO srpm     [x86_64] hello-0.1.0-1.fc44.src.rpm · 0.2s
INFO wrote    [x86_64] packages/x86_64/src/hello-0.1.0-1.fc44.src.rpm
INFO build    [x86_64] 3 steps
INFO build    [x86_64] step [1/3] runs
INFO build    [x86_64] step [2/3] make
INFO [x86_64] gcc -O2 -Wall -Wextra -Werror -o hello hello.c
INFO build    [x86_64] step [3/3] strip
INFO package  [x86_64] hello · 9 files · 41.2 KiB
INFO package  [x86_64] hello · 0.1s
INFO wrote    [x86_64] packages/x86_64/hello-0.1.0-1.fc44.x86_64.rpm
INFO index    [x86_64] 1 package in packages/x86_64
INFO done     [x86_64] 4 artifacts in packages/x86_64 · 12.4s
```

Every line carries the stage it belongs to: step headers, guest output, and the
tool's own events.

stdout carries only the artifact list, one path per line, or the single
`--json` document. A first build reports each package entering the root as
`INFO install <name>-<evr>.<arch>`. `--verbose` lists every resolved root
package and each step's duration; `--color=auto|always|never` controls ANSI
color; `--debug` runs `runs:` scripts with `set -x` and echoes the command.
A failing step adds the command, cwd, a hint, and `--keep-workdir` leaves the
workspace. Packaging reports every output's file count and payload size. If the
main package receives development headers, static libraries, pkg-config/CMake
files, documentation or locale source data, the package lint warns and names
the matching `@dev`, `@static`, `@pkgconfig`, `@doc` or `@locales` preset.

Package lint also enforces output conventions as errors: `-dev` and `-common`
names, static archives outside `-static` (compiler runtime archives in the
compiler's main output are the exception), headers or unversioned `.so` links
in `-static`, missing `-devel` dependencies on `-static`, and the wrong
dependency direction between a command package and its `-libs` output. A
private helper directly under `/usr/libexec` is rejected; put it in
`/usr/libexec/<component>/`.

### Artifacts

| Path | Meaning |
|---|---|
| `packages/<arch>/<name>-<ver>-<rel>.<arch>.rpm` | Binary RPMs. |
| `packages/<arch>/src/<name>-<ver>-<rel>.src.rpm` | Native source RPM. |
| `packages/<arch>/<name>-<ver>-<rel>.build.spdx.json` | Build-level SPDX 2.3. |
| `packages/<arch>/repodata/` | Repository metadata. |
| `packages/<arch>/repodata/repomd.xml.asc` | Present when signed. |

Each binary RPM embeds an SPDX document at
`/usr/share/sbom/<name>-<version>-<release>.spdx.json` when `sbom: true`.
`--sbom FILE` overrides only the build-level path.

### Signing

```console
rpmx keygen --output key.asc
rpmx build --signing-key key.asc
rpmx repo --rpms packages/x86_64 --output repo --signing-key key.asc
rpmx sign --signing-key key.asc packages/x86_64/*.rpm
```

New RSA keys use the prime order required by [RFC 9580](https://www.rfc-editor.org/rfc/rfc9580.html#section-5.5.5.1),
including passphrase-protected keys. Loading an existing key does not rewrite it.

rpmx never stores or discovers keys. `--signing-passphrase-env VAR` reads a
passphrase from the environment. `--signing-timestamp` defaults to the source
date epoch (then now); signed reproducible builds need a deterministic epoch.

---

## The package lock

```console
rpmx lock
rpmx lock --check
rpmx build --locked
rpmx source --locked
```

`package.lock.json` records:

- the recipe bundle digest and every recipe file with its digest;
- the context directory path and its tree digest, when the recipe declares one;
- the effective source date epoch;
- policy (dist tag, build release);
- sources (name and digest);
- every cell (id, package, version, release, outputs);
- step digests for source-assembly, build and every test, with a `scope`;
- the root requirement digest, architecture and, when known,
  `closure_digest` and `root_digest`;
- the root closure, including the package that supplies compiler policy, so a
  policy change is visible as lock drift.

`rpmx lock --root-lock FILE` records the exact resolved closure even when the
recipe does not declare a root. `--check` exits 3 on drift. `build --locked`
verifies the recipe, sources, steps, policy and epoch before resolving the root,
then verifies the active root closure. A lock that pins a closure cannot be used
with the host root or a different root; `--stage` verifies everything except
the root because no root is used.

To update: `rpmx lock`, review the diff, then `--locked`.

---

## Updating a package

```console
rpmx bump 1.5.8                 # downloads sources, updates version/URLs/digests
rpmx bump 1.5.8 --dry-run
rpmx bump 1.5.8 --no-fetch      # version, release and URLs only
rpmx bump 1.5.8 --json --dry-run
```

A version change resets `package.release` to `1`. For archive-only recipes,
`bump` updates literal block-style source URLs and evaluates source templates.
It downloads the candidate sources and refreshes their digests. File locators
remain relative to the original recipe directory. Review flow-style literal
URLs manually. A failed download leaves the original recipe unchanged.

Use `${package.version}` for each reference to the changing version.
For example, use `v${package.version}/tool-${package.version}.tar.gz`.
A bump rejects a templated name or URL path that also contains the old
version literally. Review fixed strings that happen to match it and update
such recipes manually. This check also applies to `--no-fetch`. That flag
leaves the previous digests in place. Refresh them before using the recipe.

### Update Git sources

Verify the upstream release and resolve the full commit before running
`bump`. rpmx checks the supplied commit and computes the deterministic
archive digest. The caller selects the tag and verifies its signer.

A single source accepts `--git-commit COMMIT`. For multiple sources,
repeat `--git-commit NAME=COMMIT` for each Git source to change. Use
the **current resolved name** before the version changes. For example,
to update `app-${package.version}` from 1.0 and a separate vendor tree,
set `APP` and `VENDOR` to the two verified full IDs and run

```sh
rpmx bump 1.1 package.yaml --git-commit "app-1.0=$APP" --git-commit "vendor=$VENDOR" --dry-run
```

Remove `--dry-run` after review. To refresh only the vendor at the same
package version, supply its new commit and the current version. A refresh
increments the numeric release once, regardless of the number of updates.

- Use block-style commit and digest fields for every source, including
  those you leave unchanged. Git mirrors must all pin
  the same old commit. They receive the same new commit. Fetch uses
  the first available locator. It does not certify mirror availability.
- Only the selected sources are fetched and rehashed. If a version change
  would change an unselected source name or URL, the bump stops.
  Literal archive names and URLs stay fixed even if they contain the old
  version. For example, `extra-1.0.tar.gz` stays at 1.0 when the app moves
  to 1.1. If the archive follows the app, use `${package.version}` and
  update the archive and Git source together manually.
- Ambiguous names, duplicate selectors, abbreviated or unchanged pins
  and `--no-fetch` are errors. Git archives exclude submodule contents.
  Declare required submodules as separate pinned sources.
- Check literal source names for obsolete versions. Git archive prefixes
  depend on the source name. Versions accept ASCII letters, digits and
  `.`, `_`, `+`, `~` or `^`. A lone dot and versions containing `..` are invalid.

### Recover an interrupted bump

rpmx stages and validates the complete candidate before replacing files.
It checks the original bundle digest again under an exclusive lock on
the root recipe directory. Readers of that directory take a shared lock.
Use a local filesystem that supports directory locks, rename and fsync.
External editors and Git do not participate in the lock.

A single file needs one atomic rename. For a split update, rpmx first
syncs an undo journal named `.rpmx-bump.pending` beside the root recipe.
It syncs each replacement and its parent directory before removing the
journal. A write error triggers rollback. After a crash, a pending journal
blocks reads and updates for every root recipe in that directory.
A crash or failed cleanup can leave `.rpmx-bump-*.tmp` files.
Exclude these temporary files from commits.

For a transaction you started, run `rpmx bump --recover package.yaml`
with the original root recipe. This restores the old files even if both
renames finished before the crash. It needs no network access. Retry
the bump after recovery. Never commit a journal or recover one from an
untrusted checkout.

If recovery refuses to overwrite edits or cannot parse the recipe, back
up the whole directory, including the journal, outside the checkout.
Undo only the edits made after the interruption. Restore the affected
files to their original or staged contents and permissions, then rerun
`rpmx bump --recover package.yaml`. Reapply saved edits after recovery.
If you cannot establish the correct contents, keep the backup and start
from a clean checkout. Deleting the journal can expose a partial update.

---

## Repositories, keys and the cache

```console
rpmx repo --rpms out/ --output repo/
rpmx repo --rpms out/ --output repo/ --signing-key key.asc
rpmx cache gc --lock root.lock.yaml --recipe package.yaml --dry-run
rpmx cache gc --lock root.lock.yaml --recipe package.yaml
```

`repo` copies RPMs into the output directory and writes `repodata/`. If a
signing key is given it also writes `repomd.xml.asc`.

`cache gc` keeps blobs referenced by the given locks and recipes and deletes
unreferenced blobs older than `--older-than-hours` (default 24). Always run
`--dry-run` first.

Source downloads have separate resolve, connect, response, per-read and body
timeouts. Transport failures are retried three times with backoff; a digest
mismatch is not. List several `https` locators for the same digest so a slow
mirror is an alternate path, not a failed build.

Cache locations:

- CAS: `$XDG_CACHE_HOME/rpmx/cas` (or `~/.cache/rpmx/cas`).
- Roots: beside it, `$XDG_CACHE_HOME/rpmx/roots/`.
- Override with `--cache DIR`.

---

## SRPM-first plumbing

These commands are useful for debugging and CI:

```console
rpmx fetch package.yaml
rpmx source package.yaml --output snapshot/
rpmx srpm package.yaml --sources snapshot/ --output out/
rpmx rebuild out/hello-0.1.0-1.fc44.src.rpm
```

`source` writes `RPMX-SOURCE.tar.gz`; `srpm` packages a flat snapshot directory.
`build` runs both internally.

`rebuild` extracts the SRPM, reads its authoritative `package.lock.json`, and
uses the embedded `root.lock.json`. If the root is not
cached, it assembles it from the CAS automatically. `--offline` fails if the
root or a source is missing. `--root` or `--root-image` override the embedded
root.

The SRPM embeds the recipe and every included fragment, the package lock,
resolved step definitions, sources and patches. It does not need the original checkout. A rebuild uses the embedded
step definitions and rejects a digest mismatch (`RPMX-SRPM-011`).

---

## Shared sources and separate target inputs

Use `srpm --arch all` to prepare one source package per matrix cell for all
architectures declared by a profile:

```console
rpmx srpm package.yaml --arch all --output prepared
rpmx rebuild prepared/hello-1-1.src.rpm --arch x86_64 \
  --inputs prepared/inputs/x86_64.json --output packages
```

Sources are assembled once on the native host. The shared SRPM has a `noarch`
header and a schema-2 package index. Each target entry records its expanded
build declarations and pipeline inputs. A complete dependency record for each
target is written to `inputs/<arch>.json`. It includes the build root, sysroot,
selected source-test extensions and a complete `payloads` inventory.
The older `locks/root-<arch>.lock.json` files remain available for compatibility.

The source package does not bind its identity to assembled filesystem or RPM
database digests. A binary worker imports the target dependency CAS payloads,
materializes its environments from that record, and writes local assembly
receipt. Dependency resolution on the source worker does not install foreign
architecture RPMs. Source assembly that needs commands assembles only its
native environment.

Transfer the SRPM, target record and every dependency CAS payload to a native
worker. Rebuild uses exact inputs without resolving source-test dependencies or
accessing the preparation worker's repositories. Offline materialization also
requires the pinned installer image locally. Package acceptance remains a
separate `rpmx test` operation; rebuild still runs `build.tests`.

Single-target SRPMs with a selected root embed the complete input record.
Bare source packages can still defer root selection to legacy preparation.
Shared preparation requires online automatic resolution, matching matrix-cell
identities, and identical source-assembly plans across targets. Cross profiles
use the existing single-target source format. Architecture-dependent source
assembly fails instead of silently publishing one target's sources for another.
