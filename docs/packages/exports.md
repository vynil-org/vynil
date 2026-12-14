# Inter-package exports

A package can **publish** files for other packages, and another package can **consume**
them. The provider publishes at the end of its installation, in the `status` of its own
instance; consumers receive the files on disk, from their `context_<type>` hook onwards
(see [Consuming](#consuming-declaration-and-use)).
Nothing goes through the JukeBox: the providers are resolved exactly like services.

## Publishing: the `exports/` directory

The provider package carries an `exports/` directory and declares its key in
`package.yaml`:

```yaml
exports:
  key: auth
```

`exports.key` is required as soon as an `exports/` directory exists: an installation
without it fails. `package build` refuses `exports/` without `exports.key`,
`exports.key` without `exports/`, and `exports/` on a `system` package (only
`service` and `tenant` packages export). The key must
match `^[a-z][a-z0-9_-]{0,62}$`. Reserved keys are
refused: the static Rhai module names (`core`, `crypto`, `host`, `http`, `k8s`, `oci`,
`password`, `s3`, `semver`), the names of the shipped agent scripts (`install`,
`build`, `template`, `test`, …) and the hook-name prefixes (`context_`, `install_`,
`delete_`, `backup_`, `restore_`, `template_`, `schedule_backup`, `maintenance_`,
`update_`, `init_from`) — an import directory sits on the resolver path, so a key could
otherwise usurp a hook slot.

The key is also how consumers find the provider: resolution walks `status.services`, so
the package must advertise the key at installation — the key passed to
`instance.set_services(...)` must equal `exports.key`. A key that is exported but never
advertised there resolves to nothing.

### The four file forms

```text
exports/
├── module.rhai        # Rhai module, published as-is
├── module.rhai.hbs    # pre-templated Rhai module (rendered at publish)
├── login.hbs          # Handlebars partial, published as-is
└── login.hbs.hbs      # pre-templated Handlebars partial
```

- `<name>` must match `^[A-Za-z0-9_-]{1,100}$`.
- The directory is flat: a sub-directory is refused, and two files mapping to the same
  published name (`login.hbs` and `login.hbs.hbs`) are a duplicate error.
- The directory must not be empty.

### What happens at installation

At the end of a successful installation of a service or tenant package, the agent:

1. renders each pre-templated file with the installation context — the same context map
   the package's scripts and templates receive,
2. compiles every result — Handlebars for the `.hbs` files, Rhai syntax (without
   evaluation) for `module.rhai`,
3. publishes `{key, hash, content}` in `status.exports` of the instance (`content` is
   the map of files, compressed and base64-encoded; `hash` is the SHA-256 of its JSON).

Size limits: the compressed `content` may not exceed 256 KiB, and the published files
4 MiB once decompressed — a publication over either limit fails the installation. Any
failure — rendering, compilation, status write — fails the installation: consumers
keep the previous publication. If the `exports/` directory disappears from the package,
the next installation clears `status.exports`. A package that never had an `exports/`
directory never touches its status.

## Pre-templates and escaping

The published text is re-evaluated on the consumer side. Two syntaxes keep an expression
for later, inside a pre-templated file:

- `\{{expr}}` writes the literal `{{expr}}` in the published file — evaluated later, in
  the consumer context.
- `{{{{raw}}}} … {{{{/raw}}}}` writes its content untouched.

The values substituted in a pre-template (`{{x}}`, helper calls) are **escaped** so
that a provider value can never become code on the consumer:

- In `module.rhai`, each processed character becomes a `\xNN` sequence (`\` → `\x5C`,
  `"` → `\x22`, `{` → `\x7B`, `` ` `` → `\x60`, `$` → `\x24`, newline → `\x0A`, CR →
  `\x0D`). The output never contains a double quote, so a value cannot close its string
  — **provided you place the value inside a double-quoted string**. A substitution
  outside a string, in a raw string (`#"…"#`) or in a comment is not protected. A
  backtick string is raw: the value stays literal, without escape sequences and without
  interpolation.
- In `.hbs` files, each line of a substituted value containing `{`, `\`, `"`, `'`, a
  backtick or `$` is replaced as a whole by `{{vynil_lit "<base64>"}}`, which renders
  the line back verbatim on the consumer.

### Limits of the automatic escaping

- `{{{x}}}` and `{{&x}}` are raw: never escaped.
- Block helpers write directly (`to_json`, `from_json`, `jsonnet`): not escaped.
- Never substitute a value inside a string parameter of a `\{{…}}` expression
  (`url="{{x}}"`). If the value contains `{`, `\`, `"`, `'`, `$` or a backtick it is
  replaced by a `{{vynil_lit "…"}}` call whose quotes close your string: the consumer
  silently gets a truncated value such as `{{vynil_lit ` — no error is raised.
- Never write a literal `\` just before a substitution — package partials included. Two
  backslashes before `{{` make `package build` refuse the source; the package's own
  partials are not checked, so the rule is on the author. Use `\x5C` for a backslash in
  a Rhai string.
- A multiline value inserted into a YAML manifest can add keys to it: quote it.

## Consuming: declaration and use

The consumer declares the services it consumes, in `requirements` or `recommandations`:

```yaml
requirements:
  - system_service: auth    # or tenant_service: auth
```

The declared key is the name of the export. Also declare a minimal `vynil_version` —
`"0.9.0"`, the version that ships exports: an earlier agent ignores the exports and
places no imports, so the scripts would fail on `import "auth"`.

The imports are in place from the `context_<type>` hook (`context_tenant`,
`context_service`, `context_system`) and for the templates — **not in
`context_pre`**, which runs before them. The agent:

1. lists the `ServiceInstance`s of the cluster — plus the `TenantInstance`s of the
   tenant namespaces, for a tenant package,
2. resolves the provider of each declared key: the first instance carrying the key is
   the provider — there is no fallback if its `status.exports` does not match the key;
   a service bound to a tenant
   is skipped unless the consumer is a tenant package of that same tenant; and — for a
   tenant package — a key declared in both scopes is resolved on the tenant side first,
3. writes the provider files into the imports directory: `module.rhai` becomes
   `<imports>/<key>.rhai`, the partials `<imports>/<key>/<name>.hbs`.

It is this import step that is skipped for a package that declares neither
`system_service` nor `tenant_service`: no instance is listed for exports, and no imports
are written.

Then use the imports:

```rhai
import "auth" as auth_lib;   // the imports directory is on the resolver path
```

```yaml
# any *.yaml.hbs of the package
annotation: "{{> auth/sso}}"
```

- A missing provider is not an error: nothing is written, exactly like a missing
  service. The installation proceeds; a script or template that needs the export fails
  on its own.
- A corrupt provider export is treated as missing: a warning, and the previous imports
  of that key are removed.
- Only the imports written by the agent are removed (they carry a marker file);
  hand-placed imports are never removed.
- The imports are **not available in the backup and restore hooks** (v1 limit): those
  jobs do not load the exports.

## Re-run when a provider changes

The operator resolves the providers with the same function as the agent and injects
the combined hash of the consumed exports into the consumer Job, as the `EXPORTS_HASH`
environment variable. When a provider's exports change, that field changes and the
consumer Job is recreated: the consumer is re-run. A package that consumes nothing
gets an unchanged Job.

Providers are not watched: the change reaches the consumer at its next reconcile, so
the consumer is re-run at its next pass — up to 15 minutes after the provider changed
(the operator requeues every consumer every 15 minutes).

If the agent cannot list the instances during the consumer installation, the Job
fails: nothing is installed from a partial list, where a key provided in both scopes
would resolve to the wrong provider. Once its retries are exhausted, the failed Job is
not restarted by itself: set the `vynil.solidite.fr/force-reinstall` annotation on the
consumer instance. The same listing happens at reconfiguration and deletion, which fail
too until it succeeds.

## Outside the cluster: `VYNIL_IMPORTS_DIR`

The imports directory is `/tmp/vynil-imports` by default; the `VYNIL_IMPORTS_DIR`
environment variable overrides it. For `agent package test` and `agent package lint`,
outside a cluster, place the provider imports there (as `<key>.rhai` and
`<key>/<name>.hbs`) so that `import "<key>"` and `{{> <key>/<name>}}` resolve.

## Warnings

- `status.exports` is readable by anyone who can read the instance: **never put a
  secret in an export**.
- A non-deterministic rendering in a pre-template (`gen_password`, a date) changes the
  published hash at every reinstallation of the provider — and re-runs all of its
  consumers.

## Security

An export is untrusted code: it arrives through `status.exports` of another instance
and runs inside the agent, which holds `cluster-admin`. Inter-package exports are
therefore confined.

### The imported module runs in a confined engine

`import "<key>"` does not run the provider's module in your script's engine: the
module is compiled and evaluated in a separate engine, and only its relay
reaches your script. The confined engine provides only:

- the `core`, crypto (hashes), `semver` and `password` registrars of `vynil-core`, and
  the static `core` module.

It provides no `host::` group (environment, files, shell: `get_env`, `file_read`,
`shell_run`, …), no `http`, `k8s`, `s3` or `oci`, no instance surface, no `handlebars`,
and it resolves no `import`: a module that imports another module fails. `sleep` and
`gen_private_key` (unbounded duration) are not usable in it either, neither globally
nor through `core::`: the call raises.

Only data crosses the relay, in both directions: unit, boolean, integer, float,
character, string, blob, and arrays and maps of those types, recursively. A function or
a closure never crosses — returning one, throwing one or passing one as an argument is
an error. Any error raised by the module reaches your script as an error whose value is
a string (`E_EXPORTS_SANDBOX: …`); a value thrown by `throw` never crosses as-is. The
engine bounds sizes and depth: 1,000,000 operations, 64 call levels, strings of 1 MiB,
10,000 array and map entries — beyond that, an error.

The confinement protects rights — host, cluster, network, secrets — not availability:
neither execution time nor stack is bounded, and an exported module can still make the
consumer's Job fail (stack overflow through recursion or excessive nesting, long
computation in a native call).

### Partials only compute

A published partial may only invoke the helpers of an allow list: the built-ins and
extras of Handlebars, the string, JSON, regex, UUID, encoding, crypto and password
helpers — except `gen_private_key`, refused in partials too because its duration is
unbounded — and the Vynil context helpers. An invocation must name its helper
literally: a head that is a path or a subexpression is refused, with or without
parameters. A subexpression used as an argument or as a hash value is an invocation
too: its helper must be on the list, even without parameters. A partial name is always
literal — a computed name (`{{> (lookup this "n")}}`) is refused, because the result of
a helper would become a name copied into the render's error message. `pack` refuses a
partial that names a helper outside the list (`E_EXPORTS_HELPER`), so the provider
learns at installation time; `write_imports` re-checks every decoded partial, because a
`status` may have been written without passing through `pack`. The host helpers
(`env_var`, `render_file`, `render_template`, `jsonnet`) are refused in every position:
block, raw block, subexpression, `else`, hash parameter, partial block, `*inline`.

### Writing a status is providing code

`status.exports` carries code the agent executes: writing it hands the agent code to
run under `cluster-admin`. The `update` right on `tenantinstances/status` has been
removed from the role aggregated to `admin`: no role intended for a user writes a
status. **Existing clusters must update the `vynil` package** to get that RBAC change.

## Complete example

Provider package (`type: service`):

```text
auth-service/
├── package.yaml
├── exports/
│   ├── module.rhai
│   └── sso.hbs
├── scripts/
│   └── install_post.rhai
└── tests/
    └── default.yaml
```

`package.yaml`:

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Package
metadata:
  name: auth-service
  category: security
  type: service
  description: Publishes the SSO helpers.
  features: []
requirements: []
exports:
  key: auth
```

`exports/module.rhai`:

```rhai
fn login_url(base) {
    "https://sso." + base + "/login"
}
```

`exports/sso.hbs`:

```text
sso
```

`scripts/install_post.rhai` — the provider advertises the service key that consumers
declare (capability registry, `status.services`); the key passed to `set_services` must
equal `exports.key`, or no consumer resolves this provider:

```rhai
fn run(instance, context) {
    instance.set_services([#{ key: "auth" }]);
    context
}
```

`tests/default.yaml` — no assert: the test runs the whole installation, `install_post`
included:

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Test
metadata:
  name: default
  description: Installs auth-service; install_post publishes the auth key.
instance:
  name: auth-service
  namespace: mytest-apps
```

Consumer package:

```text
web-app/
├── package.yaml
├── others/
│   └── svc.yaml.hbs
├── scripts/
│   └── install_post.rhai
└── tests/
    └── default.yaml
```

`package.yaml`:

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Package
metadata:
  name: web-app
  category: apps
  type: service
  description: Consumes the auth exports.
  features: []
requirements:
  - system_service: auth
  - vynil_version: "0.9.0"
```

`scripts/install_post.rhai`:

```rhai
import "auth" as auth_lib;   // resolved from the imports directory

fn run(_instance, context) {
    let url = auth_lib::login_url("example.com");
    host::log_info("SSO endpoint: " + url);
    context
}
```

`others/svc.yaml.hbs` — the partial is not quoted: the published file ends with a
newline, and a newline folded inside YAML quotes would render `sso ` with a trailing
space:

```yaml
apiVersion: v1
kind: ConfigMap
metadata:
  name: web-app
  annotations:
    vynil.solidite.fr/sso: {{> auth/sso}}
data:
  mode: production
```

`tests/default.yaml`:

```yaml
---
apiVersion: vinyl.solidite.fr/v1beta1
kind: Test
metadata:
  name: default
  description: Installs web-app with the auth exports present.
instance:
  name: web-app
  namespace: mytest-apps
asserts:
  - name: ConfigMap exists
    selector:
      kind: ConfigMap
      name: web-app
    matcher:
      exact: 1
```

Outside a cluster, place the provider imports in `$VYNIL_IMPORTS_DIR` (`auth.rhai` and
`auth/sso.hbs`, as the agent writes them from the provider's publication), then run
`agent package lint -p ./web-app` and `agent package test -p ./web-app --all`.