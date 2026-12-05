# Strict flags, TypeScript 6/7 rules, and boundary decoding

Read this reference when working under strict TSConfig flags
(`exactOptionalPropertyTypes`, `noUncheckedIndexedAccess`, `erasableSyntaxOnly`,
`verbatimModuleSyntax`), TypeScript 6.0/7.0 changes, or non-trivial boundary
decoders and custom type guards. Verified on 2026-12-04.

## Strict TSConfig flags in practice

- **`exactOptionalPropertyTypes`**: an optional property `theme?: "dark" | "light"`
  means the key may be omitted or hold `"dark" | "light"` — assigning explicit
  `undefined` is a compile error unless the type explicitly writes
  `theme?: "dark" | "light" | undefined`. When building patch or update objects
  from maybe-undefined inputs, omit absent keys conditionally (`if (theme !==
  undefined) patch.theme = theme`) instead of writing `{ theme }` so `"theme" in
  patch` and `Object.keys(patch)` stay accurate.
- **`noUncheckedIndexedAccess`**: indexing an array (`items[i]`) or index
  signature (`table[key]`) produces `T | undefined`. Narrow with an explicit
  `!== undefined` check or destructuring rather than `!` or `as T`. When looking
  up an untrusted string key in a plain object table, guard with
  `Object.hasOwn(table, key)` (ES2022+ `lib`/`target`) rather than `key in
  table` so inherited prototype keys (`toString`, `constructor`, `__proto__`)
  cannot match; because `Object.hasOwn` returns plain `boolean` and does not
  narrow `key` to `keyof typeof table`, index through a `Readonly<Record<string,
  V>>` with a `!== undefined` check or use a `ReadonlyMap`.
- **`erasableSyntaxOnly` and `verbatimModuleSyntax`**: Node.js (v23.6+) and
  type-stripping runners execute `.ts` files by erasing type-only syntax without
  transforming runtime code. `erasableSyntaxOnly` (TypeScript 5.8+) rejects
  TypeScript syntax with runtime emit: `enum`, runtime `namespace`, constructor
  parameter properties (`constructor(public x: number)`), `import =` / `export =`,
  and `<T>x` prefix casts. Use string-literal unions or `as const satisfies
  Record<...>` lookup tables instead, and pair with `verbatimModuleSyntax` using
  explicit `import type` / `export type` for type-only bindings.
- **TypeScript 6.0 and 7.0 defaults and removals**: both default `strict: true`,
  `module: "esnext"`, `types: []` (list `"node"` / test globals explicitly when
  needed), `rootDir: "./"`, and `noUncheckedSideEffectImports: true`. TypeScript
  7.0 (native Go port) turns 6.0 deprecations into hard errors: `target: "es5"`,
  `downlevelIteration`, `baseUrl`, `moduleResolution: "node" | "node10" |
  "classic"`, `module: "amd" | "umd" | "systemjs" | "none"`, `import ... assert`
  (use `with`), and passing file paths to `tsc` alongside a `tsconfig.json`
  without `--ignoreConfig`.

## Hand-rolled boundary decoders and type guards

- **Validate and reconstruct, never cast the raw input**:
  1. Check plain objects with `typeof v === "object" && v !== null && !Array.isArray(v)`.
  2. Read own properties safely: copy into `new Map<string, unknown>(Object.entries(v))`
     so `.get(key)` yields `unknown` with no implicit `any` and no `Object.prototype`
     lookup (avoid unannotated `Object.fromEntries(Object.entries(v))`, which
     infers `{ [k: string]: any }` and still inherits `Object.prototype`), or
     explicitly type `: Record<string, unknown>` and guard every lookup with
     `Object.hasOwn(obj, key)`.
  3. Validate every nested element and discriminated-union branch, throwing an
     error that names the invalid field path (`db.replicas[0].port`,
     `cancelledAt`).
  4. Construct and return a fresh object from the validated local variables so the
     compiler verifies the return shape without `as TargetType`.
- **Type predicates `(x: unknown): x is T` are unchecked promises**: TypeScript
  does not verify that a predicate body actually checked every property `T`
  claims. If a predicate checks only `status` and omits required variant fields,
  it behaves like an unsafe cast. Prefer returning a parsed `T` (or `{ ok: true;
  value: T } | { ok: false; error: string }`) over wide type predicates on
  complex shapes.
- **Structural subtyping and `Object.keys`**: objects at runtime may hold extra
  properties beyond what an interface declares, which is why `Object.keys(x)` and
  `Object.entries(x)` return `string` keys. Do not cast `Object.keys(x) as
  Array<keyof T>` unless you control the object's construction or validate each
  key.

## Proving compile-time claims cleanly

- `tsc -p .` checks only files covered by `tsconfig.json`'s `include` (and files
  imported by them). A negative test placed under an excluded `tests/` directory
  is never seen by `tsc -p .`.
- To verify a compile-time rejection (swapped arguments, contradictory state
  literal, unhandled union member, or malformed `satisfies` entry), place a
  temporary `.ts` probe inside `include`, run `tsc -p .`, confirm the expected
  `TSxxxx` error points at the probe, delete the probe, and re-run `tsc -p .` and
  the runtime test suite cleanly.
