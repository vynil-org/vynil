# Package Linting

`agent package lint` analyzes a package **statically**, without deployment: structure,
Handlebars templates, and Rhai scripts. This is the tool to integrate in CI before publishing.

```bash
agent package lint -p ./my-package --format junit --junit-output-filename lint.xml
```

| Option | Default | Role |
|---|---|---|
| `-p`, `--package-dir` | `/tmp/package` | Package directory. |
| `-c`, `--config-dir` | `.` | Additional Rhai scripts. |
| `--format` | `text` | `text` or `junit`. |
| `--level` | `all` | Minimum severity displayed: `error`, `warn`, `all`. |
| `--junit-output-filename` | — | Writes a JUnit XML report. |

## Checks performed

### Structure (`package/`)

- presence and format of `package.yaml`;
- required directory structure;
- resource definitions.

### Templates Handlebars (`hbs/`)

- syntax validity;
- unknown helpers (`hbs/unknown-helper`);
- unknown partials;
- consistency of context variables with `package.yaml`;
- validity of resource and image keys;
- correct package type usage.

For `hbs/unused-option`, usage counts from templates and from Rhai scripts, either
directly (`context.values.…`) or through a simple `context.values` alias
(`let v = context.values; v.ingress.provider`).

The alias analysis is textual, with no lexical scope: two variables with the same name in
different functions merge their paths, and a string or comment containing
`let x = context.values;` counts as an alias, so an option may be considered used by mistake
(a missed warning, never a spurious one). An indexed access (`v["a"]`) is not followed and
still yields `hbs/unused-option`.

### Scripts Rhai (`rhai/`)

- syntax validity;
- unresolved imports;
- dead code, unused variables, shadowed variables;
- unused parameters and functions (`rhai/unused-function`, `rhai/unused-variable`);
- API mode validation (no full-API in core scripts);
- package type validation (no tenant access in a system package);
- context hook return value validation (`rhai/context-hook-no-return`);
- bare helper names that have a module spelling (`rhai/prefer-module`, warning): `log_info(...)` should be `host::log_info(...)`, `json_encode(...)` `core::json_encode(...)`, `semver_from(...)` `semver::from(...)`, `k8s_resource(...)` `k8s::resource(...)`, `new_http_client(...)` `http::new_client(...)`, and likewise for the `crypto`, `password`, `oci` and `s3` modules. The bare names keep working. The test engine of `agent package test` has no `s3` module, and its `http` double has no `get_yaml`, `json_subset` nor `json_equal`.

## Configuration: `.vynil-lint.yaml`

Placed at the package root, it customizes behavior.

```yaml
# `rhai/shadowed-variable`, `dead-code`, `wrong-api-mode`, `wrong-package-type`,
# `unused-variable`, `empty-catch` and `context-hook-no-return` ignore this file:
# silence them with an inline directive.
disable:
  - rhai/unused-parameter
  - hbs/unused-helper

override:
  rhai/unused-function: error
  hbs/unknown-helper: warn

files:
  - glob: "handlebars/helpers/**"
    disable:
      - rhai/unused-function
  - glob: "scripts/context_*.rhai"
    override:
      hbs/unused-partial: info
```

## Inline disabling

Disable a rule for a single line:

- Rhai: `// vynil-lint-disable rhai/unused-variable`
- Handlebars: `{{!-- vynil-lint-disable hbs/unknown-helper --}}`

Block mode support (enable/disable)

A directive applies to any rule of a file or inline script (not to an unparsable
`package.yaml` nor to `package/unexpected-dir`). A finding that has a line is silenced by a directive covering
that line; a finding about a whole file (unused partial, helper or script) is silenced by a
directive anywhere in that file. Findings carry `file:line:column` when the position is known.
Levels are `info`, `warn` and `error`.

## Exit codes

| Code | Meaning |
|---|---|
| `0` | No issues. |
| `1` | Errors detected. |
| `2` | Warnings only. |
