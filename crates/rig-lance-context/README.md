# rig-lance-context

[lance-context](https://github.com/AdaWorldAPI/lance-context) as Rig's store. One
store holds what an agent retrieves from and what it remembers:

| Rig asks for | Here | Replaces |
|---|---|---|
| `VectorStoreIndex`, `InsertDocuments` | `Documents` | the in-memory index, a table layout per database |
| `ConversationMemory` | `Conversations` | the in-memory conversation memory |

```rust
let options = ContextStoreOptions {
    embedding_dim: Some(model.ndims() as i32),
    distance_metric: Some(DistanceMetric::Cosine),
    ..Default::default()
};
let store = share(ContextStore::open_with_options("context.lance", options).await?);
let documents = Documents::new(store.clone(), model).await?.filter_by(["topic"])?;
let agent = client
    .agent(name)
    .dynamic_context(4, documents)
    .memory(Conversations::new(store))
    .build();
```

## The fork stays a mirror

We use lance-context the way we use a search library: as it is, through what it
offers publicly. `AdaWorldAPI/lance-context` has no commits of its own, so
GitHub's "Sync fork" is all the maintenance there is.

- What we need on top goes into an adapter on our side, like this one.
- What is wrong or missing over there goes upstream as a pull request.
- What calculates (planning, addressing, selecting, judging) is lance-graph's.
  Neither side depends on the other.

Our earlier changes are kept on the fork's branches `backup/main-2026-12-31` (25
commits) and `backup/own-work-squashed-2026-12-31`. None of them is needed here:

| Earlier change in the fork | Now |
|---|---|
| `IdLookup` seam and its design note | not needed: ids and rows are public (`search_filtered_projected`, `get_by_id`) |
| Quack lookup, rollout lanes, verdict register, exploration probes | belong to lance-graph, or to an adapter beside it |
| the SQL console as an option | the server's concern, not used here |
| the Rust version pinned | each of our workspaces pins its own |

## Where Rig is going

Read at Rig 0.48.0-rc.5 (30 December 2026); this crate is built against 0.39.

Rig is taking storage out of itself. What stays are two narrow contracts, and
lance-context fits behind both:

| Contract | 0.39, here | 0.48 | What has to change |
|---|---|---|---|
| retrieval | `VectorStoreIndex`, `InsertDocuments` | the same two; hits are named structs, embeddings a plain `Vec` | types |
| memory | `ConversationMemory`: load, append, clear | gone. `rig_memory::AsyncStore`: named logs that are appended to, and files by name | `Conversations` is replaced |

A log line of a session becomes one row, a file becomes a blob. Compaction,
branches and going back in time then come from `rig-memory`, over our rows.

One thing is missing between the two. Rig appends to a log *only if it is still as
long as it was when read*, checked and written in one step, across processes.
lance-context has no such append in its public interface. Until it has one, a
session needs a single writer that holds a lock while it checks. Offering the
conditional append upstream is the lasting answer.

`rig-lancedb` is no shortcut to this: at 0.48 it uses lancedb 0.30, and it covers
retrieval only.

## Things to know

- **A search reads every row of the store.** lance-context ranks without a vector
  index. Text and binary columns are left out and text is fetched only for what is
  shown, but the time still grows with the store.
- **A filter is refused if the store can't ask it.** Equal fields, joined with
  "and", on fields named in `filter_by`. Never silently ignored.
- **A score is a similarity**, higher is better, and a threshold is the least one.
  A store that ranks by Euclidean distance is refused.
- **Clearing a conversation hides it.** The bytes stay in older versions of the
  store until those are cleaned up.
- **The manifest copies lance-context's `[patch.crates-io]`**, because Cargo takes it
  only from the workspace that builds, and pins the three DataFusion crates it fixes
  to the version of the fix. `tests/one_lance.rs` fails when either is out of date.
- **It is one version behind us.** lance-context is on Lance 14, DataFusion 54 and
  Arrow 58; lance-graph is on 15, 55 and 59. So no Arrow or Lance type crosses this
  crate's interface, only text, numbers and ids. Cargo resolves both in one program
  (not built), but lance-context's replacement for `object_store` would then apply
  to our Lance, too. Until upstream moves to 15, a program that also calculates with
  lance-graph should reach lance-context through its server.
- lance-context reaches object stores through `aws-lc`, a C library. That comes from
  upstream; this crate therefore has a workspace of its own and nothing else here
  builds it.

## Tests

`cargo test --manifest-path crates/rig-lance-context/Cargo.toml` (needs `protoc`; no
network and no model).
