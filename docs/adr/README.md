# Architecture decision records

Each file here records one decision about how oss-server is built: what was
decided, why, and what follows from it. They are numbered in the order they
were made and are not rewritten afterwards. A later decision that changes an
earlier one is a new record, which says which one it replaces, and the old one
gets a line pointing to it.

A record has these parts:

- **Status:** proposed, accepted, or replaced by a later record.
- **Context:** the situation and the forces behind the decision.
- **Decision:** what we will do, stated so it can be checked.
- **Consequences:** what changes because of it, good and bad, and the work it
  starts.

| No. | Decision | Status |
|---|---|---|
| [0001](0001-native-ledger.md) | A native wallet and items ledger; game features as server pack scripts | accepted |
| [0002](0002-arena-ownership.md) | Arena ownership: one arena per player, approved automatically within limits | accepted |
