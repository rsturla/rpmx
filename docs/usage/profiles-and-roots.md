# Profiles and build roots

Root resolution reuses public remote repository metadata from
`<CAS>/dnf-metadata-v1`. Each resolver gets private copies and refreshes
`repomd.xml`; changed repositories still produce a fresh package resolution.
Local repositories, authenticated repositories, downloaded RPMs and previous
transactions are not shared through this metadata cache. Corrupt snapshots
cause a cold resolution and are repaired after a successful download.

Resolution prefers the newest compatible versions within repository policy.
A generic package request can select an older version when another package
requires it exactly. Exact requests and all package dependencies remain
mandatory. An unsatisfiable profile fails; the resolver does not skip broken
packages to produce a partial root. This policy is explicit and does not depend
on the builder image's DNF defaults.

## Profiles

A profile is root policy, not a recipe:

```yaml
document: rpmx-profile
version: 1
name: fedora-44
releasever: "44"
dist-tag: .fc44
archs: [x86_64]
builder:
  image: registry.fedoraproject.org/fedora:44
repositories:
  - id: fedora
    metalink: https://mirrors.fedoraproject.org/metalink?repo=fedora-$releasever&arch=$basearch
  - id: updates
    metalink: https://mirrors.fedoraproject.org/metalink?repo=updates-released-f$releasever&arch=$basearch
packages:
  install: [bash, coreutils, gcc, make]
  reinstall: []
options:
  weak_deps: false
  docs: false
paths:
  prefix: /usr
  libdir: /usr/lib64
  libdir-by-arch:
    aarch64: /usr/lib
sbom: true
```

A repository sets exactly one of `baseurl`, `metalink`, `mirrorlist`, plus an
optional `gpgkey`. `dist-tag` is appended to every release. `sbom` is
recorded in the root lock and applied at build time. `paths.prefix`
and `paths.libdir` set the install layout: the executor exports them as
`PREFIX` and `LIBDIR`, substitutes them for `${prefix}` and `${libdir}`, and
records them in the root lock. `libdir-by-arch` overrides `libdir` for the
listed target architectures; keys use canonical RPM architecture names. Each
library directory must be inside `prefix`. Module streams and `reinstall` are
rejected today.

A profile does not contain compiler or linker flags. Distribution build
policy belongs in a package in the root: the package installs compiler specs
or wrapper scripts, and every build that installs it inherits that policy.
This keeps the profile a description of *where packages come from and which
ones are installed*, not a second place where hardening or optimisation is
configured. Cross-only toolchain quirks still live in `cross.cflags`,
`cross.cxxflags` and `cross.ldflags`.

### Local repositories

`baseurl` may point at a host directory. A `file://` path may be absolute, or
relative to the profile file; rpmx resolves it when it loads the profile:

```yaml
repositories:
  - id: local
    baseurl: file:///srv/rpmx/packages
    gpgkey: file:///srv/rpmx/keys/repo.asc
  - id: toolchain
    baseurl: file://../.work/toolchain-repo
```

rpmx mounts the directory read-only into the resolver container and rewrites
the URL inside the container. A local `gpgkey` is copied into the resolver work
directory. This lets a package built locally satisfy another package's build
dependency:

```console
rpmx repo --rpms out/ --output /srv/rpmx/packages
# profile has local + distro repositories, and package A is in `packages.install`
rpmx build B/package.yaml
```

The path must exist on the resolve host and be absolute. The resulting lock
records the original repository id; for another machine, use `--root-lock` and
`root assemble` from the CAS, or publish the repository over HTTPS.

### Authenticated repositories

A repository that needs a login can authenticate with a TLS client certificate
(RHEL CDN), basic auth (Satellite or a private mirror), or a proxy. The profile
holds only references, never the secret itself:

```yaml
repositories:
  - id: rhel-baseos
    baseurl: https://cdn.redhat.com/content/dist/rhel9/$releasever/$basearch/baseos/os
    gpgkey: file:///etc/pki/rpm-gpg/RPM-GPG-KEY-redhat-release
    repo-gpgcheck: true
    auth:
      ca: /etc/pki/entitlement/...-ca.pem
      cert: env:RHEL_CLIENT_CERT
      key: env:RHEL_CLIENT_KEY
```

Basic auth and proxy credentials use the same block:

```yaml
    auth:
      username: builder
      password: env:RHEL_PASSWORD
      proxy: http://proxy.example:3128
      proxy-username: builder
      proxy-password: env:PROXY_PASSWORD
```

Rules:

- `ca`, `cert`, `key`, `password` and `proxy-password` take an `env:NAME`
  reference or an absolute path. `file:///absolute/path` is also accepted.
  Passwords must not be literals.
- `cert` and `key` are set together; `username` and `password` are set together;
  `proxy-username` and `proxy-password` are set together.
- Credentials are honoured only in a profile the user controls: one passed with
  `--profile FILE` or found under `$XDG_CONFIG_HOME/rpmx/profiles`. A profile
  selected by the recipe itself cannot carry `auth`; pass the profile explicitly
  or move it into the config directory.
- Do not put `user:password@` in a repository or proxy URL. Use the `auth` block.
- Credential files are copied into a private temporary directory, mounted
  read-only into the resolver container, and removed when resolution finishes.
  The build sandbox still has no network and no credentials.
- `repo-gpgcheck: true` verifies signed repository metadata as well as package
  signatures. RHEL repositories usually need it.

Resolve normally:

```console
RHEL_CLIENT_CERT=... RHEL_CLIENT_KEY=... \
  rpmx root resolve profiles/rhel-9.yaml --output root.lock.yaml
```

The lock and the SRPM do not contain the `auth` block. `root assemble` and
`rebuild` use the content-addressed cache, so they do not need the credentials.
A host without entitlement can build from a cache populated by an entitled
host. Authentication problems are reported as `RPMX-ROOT-019`.

---

## Roots

### Automatic root (normal use)

With `build.root` or `--profile`, production source/build operations select a
build environment automatically:

1. Merge the profile packages with the plan's dependencies and step needs.
2. Hash the requirement.
3. Look under `$XDG_CACHE_HOME/rpmx/roots/<requirement-digest>/`.
4. On a miss, resolve with dnf5, assemble offline, verify the digest and record
   `root.lock.yaml`.
5. Reuse the root on the next build.

Package acceptance uses its own minimal environments through `rpmx test
--install-dir`; it does not prepare a build root. `rpmx lock` records the
declared requirement and available verified cache evidence without resolving
or assembling a root.

`--profile FILE` wins over a profile the recipe names in `build.root`, and its
policy (dist tag) follows the same profile. An inline `build.root` cannot be
combined with `--profile`; remove one.

`--offline` never resolves or assembles; it fails with the missing digest.
`--cache DIR` changes the CAS (roots live beside it).

Root assembly uses the builder's platform manifest digest recorded in the lock.
A moving image tag does not change an existing lock. The pinned image must
remain available locally or in its registry, and its architecture must match
the locked root.

### Explicit root

For debugging or a prebuilt root:

```console
rpmx root resolve profile.yaml --output root.lock.yaml
rpmx root assemble root.lock.yaml --root ./root --output root.assembled.yaml
rpmx build package.yaml --root-lock root.assembled.yaml --root ./root
```

Version 2 root locks bind the exact package closure. Assembly checks the installed
package set, then records both the filesystem tree digest and authoritative RPM
database digest. Explicit roots and cache hits verify those digests without an
image pull or network access. Changing only package database headers or erasing
their records invalidates the root too.

`rpmx root digest ROOT` computes the deterministic tree digest. On a root
with mode-000 files it re-enters a user namespace via `unshare` or `podman
unshare`.

### QEMU appliance

A QEMU build does not boot the build root. It boots a separate transport
appliance containing the kernel, initramfs, systemd-networkd, `openssh-server`,
`dbus-broker` and `tar`. The appliance is resolved from the profile's repositories, but its
package list is owned by rpmx; do not add those packages to
`packages.install`.

The appliance is a runner asset, not part of the root lock. A QEMU build
resolves and assembles it on demand and caches it under
`$XDG_CACHE_HOME/rpmx/appliances/<identity>/root`. Use
`rpmx runner resolve|assemble|inspect` to manage it explicitly, or pass
`--runner-asset-root DIR` to `build`, `source`, `test` or `rebuild` to use a
preassembled one.

Payload commands run in private systemd services with separate PID and network
namespaces. Input and stage mounts stay read-only when policy requires it.
The runner stops the payload service and verifies quiescence before exporting
workspace changes or collecting artifacts. The transport appliance remains
separate from the package environment.

`--offline` never resolves an appliance; an uncached one is
`RPMX-ROOT-020`.

The appliance can also be handled on its own:

```console
rpmx runner resolve profiles/fedora-44.yaml --output appliance.yaml
rpmx runner assemble appliance.yaml --root ./appliance
rpmx runner inspect --asset-lock appliance.yaml
rpmx build package.yaml --runner qemu --runner-asset-root ./appliance
```

`--runner-asset-root` bypasses the appliance cache for `build`, `source`, `test`
and `rebuild`; the directory must already contain a bootable appliance.

`root export` and `root import` translate a lock to and from a libpkgmanifest
`rpm-package-manifest`.

---

## Build requirement capabilities

Build requirements name RPM capabilities. They do not have to match package
names or executable names. For example, a package named `gcc-16-default` can
provide `gcc-c++ = 16.2-1`. A recipe can require `gcc-c++ >= 16`.

Assembly, requirement checks, and provenance share a verified input inventory.
It validates the lock and checks each available RPM checksum, name, EVR, and
architecture. Header metadata comes from those verified bytes. Before execution,
rpmx checks names, versioned provides, and file capabilities from this inventory. The same check applies to local
builds, embedded source RPM inputs, and shared source RPM input records. Native
builds check both tool and target requirements in the build root. Cross builds
check tools in the host root and target requirements in the target sysroot.
Explicit external SDKs retain their link-input checks. Unsafe host builds retain
executable probing.

Keep the cached input RPMs when reusing an assembled root. Without their headers,
rpmx can verify package names and versions from the verified root lock, but cannot
prove virtual capabilities. Each requirement is satisfied, unsatisfied, or unknown.
Unknown means no known provider and incomplete header coverage. Both unsatisfied
and unknown requirements stop the build, with separate diagnostics. Adding an
assembly receipt never changes these results. Assembly requires all RPMs;
provenance records incomplete coverage when headers are unavailable.
Simple RPM dependency operators are supported. Rich dependency expressions remain
unsupported, as they are for package declarations.

## Resolved inputs and assembled roots

Dependency resolution produces exact build and sysroot locks without an
assembled filesystem. Source preparation for all targets uses the same resolver
as a local build. Packaging an existing source snapshot needs only those inputs.

Execution materializes the locked inputs through the common root cache.
Resolution records and assembly receipts have separate cache identities.
Existing verified roots remain usable. A cached resolution alone does not imply
that its filesystem or runner assets are available for offline execution.

Complete target records also include isolated source-test extensions. Ordinary
SRPMs embed their record; shared SRPMs keep one external record per target.
Assembly receipts stay local and do not constrain portable dependency inputs.
Offline materialization requires the exact RPM payloads and pinned installer
image locally, rather than a previously assembled filesystem.

## Resolve recipe inputs without execution

`rpmx inputs package.yaml --arch x86_64 --output resolved --json` resolves the
same build, sysroot and enabled source-test dependencies as source preparation.
It writes a portable record under `resolved/inputs/` and a run report. It does
not fetch recipe sources, assemble roots, execute steps or write an SRPM.
Use `--profile` to resolve against a repository snapshot and
`--include-optional-tests` to include optional source-test inputs. Dependency
payloads are cached normally. This command checks input resolution, not whether
a source or binary build will succeed.

### Compare resolved inputs

Use the same immutable policy ID on the PR and the proposed merge. For example,
set `POLICY_ID` to a digest of the pinned rpmx revision and the execution
settings outside the recipe. Include the runner and its assets, job count,
timestamp overrides and any external build flags. Change the ID when these
inputs change. A branch name or a repository generation is unsuitable.

```sh
rpmx inputs package.yaml --arch x86_64 --output resolved \
  --fingerprint "${POLICY_ID:?set the execution policy digest}"
```

Read `resolved/fingerprints/x86_64.json` after a successful command. The
`rpmx-fingerprints` version 1 document contains SHA-512 digests.

- `build` covers the merged recipe without tests or opaque metadata, the
  expanded build plan, source pins, patches, step files, context tree, policy,
  build root, target sysroot and cross toolchain. It covers all matrix cells.
  Compare `components` to locate a change.
- `exact_build` keeps the full identity of every dependency even when a
  provider permits reuse.
- `tests` uses `exact_build` and also covers the full recipe bundle, test plans, optional test
  selection and resolved source-test environments. A test edit can require
  fresh tests while leaving the build key unchanged. Even a comment in the
  bundle can invalidate this conservative test key.

The root keys ignore repository generations, download locations, local
assembly receipts and package order. The [provider policy](build-provenance.md#provider-invalidation-policy)
can relax the `build` key for individual RPMs. Exact keys retain the name,
architecture, epoch, version, release and checksum of every RPM.

For ABI comparison, supply the same trusted binary RPMs when computing the
baseline and the proposed keys. Run this once after building the candidate
against the original snapshot and again against the proposed snapshot.

```sh
rpmx inputs package.yaml --arch x86_64 --output resolved \
  --fingerprint "${POLICY_ID:?set the execution policy digest}" \
  --consumer-rpm app.rpm --consumer-rpm app-libs.rpm
```

Supply every planned output for the target, including all matrix cells.
rpmx checks names, epochs, versions, releases and architectures. Verify
the RPMs and their origin before use. If the output set changes, build a
fresh candidate. Partial, duplicate and unexpected inputs fail comparison.

Without previous outputs, ABI providers use exact tracking. A complete set
with zero ELF requirements is valid. Cross builds apply the target ELF
requirements only to the sysroot. Missing provider headers in the local
cache force exact tracking. Corrupt cached RPMs fail verification.

Use the keys to find candidate artifacts. Verify their signed provenance and
content digests separately. Bind test results to the actual artifacts, installed
test environment and harness before reuse. This command does not resolve
installed-package test roots, verify a cache entry or authorize publication.
Keep the portable input record for replay. Treat a missing or unknown
fingerprint version as a cache miss.
