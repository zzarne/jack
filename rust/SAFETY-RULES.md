Perform a filesystem safety hardening pass on the Rust implementation of Jack. Prioritize preservation of existing user data over backwards compatibility and convenience. Do not introduce unrelated features or refactoring.

Enforce the following invariants:

- Never recursively delete a user-provided or metadata-derived directory.
- Never overwrite an existing file without explicit authorization and verified ownership.
- Never allow metadata, naming templates, replacement rules, database paths or symlinks to escape the authorized workdir.
- Never assume that a pre-existing directory or file belongs to Jack.
- Use exclusively created, unique temporary directories and files for every rip.
- Encode into temporary files, validate the complete audio output, and publish atomically.
- Never delete a source WAV until its replacement has been validated and successfully published.
- Never finalize failed or aborted processing stages.
- Resume and retry must not implicitly enable overwrite.
- Cancellation must wait for all filesystem-writing workers to terminate.
- Verify artifact identity and containment before database-driven deletion.
- Bind the web interface to localhost by default.
- Never silently ignore errors from destructive filesystem operations.

Centralize filesystem mutation operations in a dedicated safety module where practical.

Add regression tests for every invariant, including filename collisions, path traversal, symlinked directories, stale database entries, failed encoders, disk-full conditions, concurrent runs and abort/restart races.

Every destructive-operation test must use an exclusively created temporary directory with sentinel files whose contents are verified unchanged after the operation.

Do not consider the work complete merely because the existing tests pass.
