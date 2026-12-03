# Extension spec vectors

Copied unchanged from `conformance/vectors/` of
[subspace-foundation/subspace-extensions](https://github.com/subspace-foundation/subspace-extensions)
at commit `e9bc2191d2f8a6fa4bd30b770e876f5e32404c0b` (spec 0.1.0, draft; that
repository is MIT-licensed). Vendored so the tests run offline and always
check the same cases; `tests/extension.rs` checks the case count.

- `pack-format/zone-declaration.json`: the `parse_packs_setting` operation,
  which `oss_server::modules::extension::parse_packs_setting` implements.

The frame codec's own vectors run in oss-core (`oss-proto`).
