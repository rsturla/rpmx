# Build-input provenance

Normal build requirements select packages. rpmx records the resolved build and
sysroot RPMs automatically. Consumer recipes need no second toolchain list.

A provider can add portable capabilities with the existing dependency syntax:

```yaml
outputs:
  - name: example-compiler
    dependencies:
      provides:
        - rpmx(toolchain:example:1) = ${package.version}
        - rpmx(component:example-stdlib:1) = ${package.version}
```

Names identify a stable capability and optional compatibility stream. They do
not have to match the provider's RPM name. Values use RPM version ordering.
Use a separate capability generation when a repair has no upstream version
change, or set a provider EVR floor in the distribution's repair policy.

Each production binary RPM contains
`/usr/share/rpmx/buildinfo/<output>.json`. The receipt records the source RPM,
output architecture, exact input names, EVRs, root roles, checksums, source
RPM identities and provider capabilities. It stays with the signed payload
and published RPM. It does not depend on retention of CI artifacts.

Run `rpmx provenance FILE.rpm` to read it as JSON. Legacy or stage-only RPMs
return `null`; malformed receipts fail. Root reuse without cached input RPMs
retains locked identities but sets `roots_complete` to false. Repair checks
must treat missing or incomplete coverage conservatively. Corrupt cached RPMs
fail the build. Keep the input CAS when exporting roots for audited builds.

For each advertised `rpmx(...)` capability, a consumer gets a potential-influence
provide such as `buildinput(toolchain:example:1) = 1.2.3`. This is not proof that
the compiler ran or that a component is bundled. Exact input revisions remain
in the receipt, including revisions that only change a backported fix.

## Component coverage

A trusted shared build step can refine potential influence for one output and
one exact provider. The build can read `${provenance.dir}/inputs.json`. Write
one JSON report per output/provider under `${provenance.dir}/reports/`, or use
`provenance/record` with `file` and a unique `name` to copy a generated report.

```json
{
  "schema": 1,
  "output": "example-app",
  "root": "build",
  "checksum": "sha512:<exact-provider-RPM-checksum>",
  "complete": true,
  "used": ["rpmx(component:example-core:1)"]
}
```

`complete: true` asserts coverage of **all** `rpmx(component:*)` capabilities
advertised by that provider for that output. Only then can absent components,
such as crypto, be excluded. A partial report cannot remove any component.
Toolchain capabilities cannot be removed by component coverage. Unknown
outputs, unknown providers, unadvertised components and duplicate reports
fail the build. Reports are assertions by trusted recipe/build-step code.
rpmx validates their scope; it cannot prove the external analysis is correct.

The current built-in steps do not infer fine-grained component use. A shared
step can implement a compiler-specific analysis and emit this general format.
A negative grep result alone is not complete coverage. The provider must first
advertise the component identities that the analysis reports.

Source-carried reports are cleared before production steps. Inputs are
captured on the host, so a build cannot rewrite the authoritative inventory.
Reports are captured before build tests. Test mutations cannot change the
packaged receipt. The SRPM contains no resolved native build receipt, so the
same shared SRPM remains usable on every target architecture.

Coverage concerns the locked binary build roots. It does not attest source
assembly tools, execution of individual commands, or downstream runtime
vulnerability status. Stage-only packaging makes no build-input claim.

## Provider invalidation policy

The default policy is `abi`. rpmx compares the SONAMEs and symbol versions
that a previous consumer requires with the capabilities each provider exports.
A new, unused symbol version leaves the build key unchanged. Removing a
required version changes the key. There is no manual ABI number.

Declare exceptions on the provider output. Consumers keep their usual
package lists. For example, a code generator can require exact tracking.

```yaml
outputs:
  - name: generator
    invalidate-on: release
    files:
      include: [/usr/bin/generator]
```

The planner adds `rpmx(invalidate-on:release)` to the RPM's virtual provides.
Use either the field or a manual provide. Existing `rpmx(toolchain:...)`
provides always force exact tracking. Mark compilers and toolchains explicitly.
rpmx does not guess their role from package names. `rpmx(component:...)`
continues to describe component coverage.

| Output setting | What changes the downstream build key |
| --- | --- |
| `abi` (default) | A change to the ELF capabilities used by the previous outputs |
| `release` | Any change to the exact RPM identity, including its checksum |
| `version` | A different epoch or upstream version |
| `never` | No version or release change alone, even without previous outputs |

All policies track membership, name, architecture and module. Each dependency
has its own policy. A provider recipe change still affects its own build.

For a script that invokes jq, the output usually has no ELF requirement on
jq. With previous outputs, a jq upgrade alone then leaves the build key
unchanged. A binary linked to libjq can require `libjq.so.1()(64bit)`.
Removing that capability changes its key.

ELF requirements cannot prove that CLI behavior, data layouts, headers,
static archives or generated files are compatible. Use `release` when
these changes must invalidate a build. Keep the exact receipt for audits.
