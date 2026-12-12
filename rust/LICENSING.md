# Licensing

Jack's own source code is licensed under GPL-2.0-or-later.

The Rust implementation uses permissive third-party dependencies — a mix of MIT, Apache-2.0, BSD, ISC and similar. The Apache-2.0 ones are GPLv3-compatible (rather than GPLv2-only), so the combined executable can be distributed under GPLv3 terms, which Jack's GPL-2.0-or-later license already permits.

This does not change the license of Jack's own source code or the original Python implementation.

Third-party components retain their respective licenses and copyright notices.

Dependency licenses are checked using cargo-deny. Native libraries and non-code assets fall outside cargo-deny and are reviewed separately: the in-process backend dynamically links the system libparanoia (LGPL-2.1-or-later, so relinking stays possible), and rusqlite's bundled SQLite is public-domain.

## Check

```bash
cargo install cargo-deny --locked  # (once)
cargo deny check licenses          # (every time dependencies are added)
```

Must report "licenses ok".

## CI

```yaml
- name: Check dependency licenses
  run: cargo deny check licenses
  working-directory: rust
```
