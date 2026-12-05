## Module boundaries

- Use another module only through its public interface. Do not import its internal
  or private code, or read its tables; add a public function on the owning module if
  you need one.
- Do not create shared `utils` or `common` packages for convenience; put a helper in
  the module that owns the concept, or duplicate a few lines.
- Do not introduce import cycles between modules, and do not dodge a cycle or
  boundary rule with a function-local or dynamic import.
- Run the project's boundary checks before finishing a change that crosses modules,
  and update boundary configuration when adding, splitting, or renaming a module.
- Prefer a module in the existing deployable over a new package or service unless an
  independent scaling, release, ownership, or isolation need is stated.
- Prefer extending an owning module's public interface over creating a parallel path;
  when internal callers migrate to a new path, switch them and delete the old one in
  the same change.
