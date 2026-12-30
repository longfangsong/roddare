# Contributing to roddare

This is how the code is organised, and the rules to follow when adding to it. What the words mean is in [CONTEXT.md](CONTEXT.md), why the cluster works as it does is in [docs/adr/](docs/adr/), and how to build and test is in the [README](README.md).

When a rule here makes the code harder to follow, say so in the pull request and change the rule. Do not work around it silently.

## Layers

The `roddare` crate follows the standard domain driven design layered architecture:

| Layer | What does it contain | May use | Must not |
|---|---|---|---|
| `domain/` | Encapsulate core business logic, invariants, and domain concepts (such as entities, value objects, aggregates, domain services, and domain events) | itself, plain types of `roddare-sdk` | do IO, know HTTP, read the clock |
| `application/` | Orchestrating use cases and transaction boundaries; validating invocation permissions and external inputs | `domain`, `infra` | decide a cluster rule |
| `infra/` | Provides general technical capabilities and external integration implementations for the upper layers (such as database persistence, repository implementations, message queues, caching, and third-party API clients) | the shared vocabulary re-exported by `domain` | call a rule, know `application` |

`main.rs` sits on top: it parses and checks the command line, then calls a role's entry point or the API client.

### Where does it go?

1. Could it be wrong while every system call works? It is a rule: `domain/`.
2. Does it run a command, touch a file or the kernel, or parse an external format? It is a mechanism: `infra/`.
3. Does it hold state between steps, or put the two above in order? It is orchestration: `application/`.

If a function is several of these, split it.

## Roles

The Coordinator and the Keeper are two programs that happen to share a binary. `domain/` and `application/` are both divided by role first, and only then by subject.

- **Neither role uses the other's code**, in either layer. A test may start both.
- **What both know is in `domain/model.rs`**, the shared vocabulary.
- **What they say to each other is in `application/protocol.rs`.** A message type belongs to neither side.
- **Each role has one entry point:** `coordinator::start` and `keeper::run`, each with its own `Config`. `main.rs` does not assemble a role from its parts.

## Crates

| Crate | Holds | Uses |
|---|---|---|
| `roddare-sdk` | The public API: its types and an async client | no other crate here |
| `roddare` | The cluster: both roles and the command line | `roddare-sdk` |
| `roddare-gateway` | The ingress gateway, an ordinary Service | `roddare-sdk` |
| `roddare-certs` | The certificate Service: ACME issuance, renewal, and handing certificates out | `roddare-sdk` |

- A type an operator or a tool sees belongs in `roddare-sdk`.
- Make a new crate for a separate program or a public contract. To group code, a module is enough.

## Modules

### One level per directory

The files in a directory should be the same kind of thing. If some are channels, one is a process and others are what that process works on, a level is missing. The Keeper is the example:

```
keeper/
├── mod.rs                 what both halves share, and what starts them
├── coordinator_client/    the conversation with the Coordinator
│   ├── mod.rs
│   ├── heartbeat.rs
│   ├── inbox.rs
│   └── stream.rs
└── reconcile/             bringing the Machine in line
    ├── mod.rs             the pass and its order
    ├── instance.rs
    ├── volume.rs
    └── host_network.rs
```

- **A caller sits above what it calls**, not beside it.
- **Do not nest for its own sake.** `coordinator/` stays mostly flat, because its files all sit directly around one service.
- **Split by subject and reason to change, not by length.** A long file about one thing is fine.

### What goes in `mod.rs`

`mod.rs` holds what the module is about: its central type, what its children share, and the order of the steps. Reading it should be enough to know what the module does. Details go into the children.

- Start it with a `//!` comment: what the module is for, what it does not do, and one line per child.
- Put a type where its methods are. When `impl` blocks are spread over children, the type goes in their common parent.

### One subject, one place

- Everything about one thing is in one module. A Volume's creation, first initialisation and deletion are all in `volume.rs`, not with the Instances that mount it, because the Volume outlives them.
- A sequence is written out once. All steps of a reconciliation pass are listed in `reconcile()`.
- A helper with one caller lives next to that caller.

### Visibility

Give each item the smallest visibility that works: private, then `pub(super)`, then `pub(in crate::path)`. A child can already see its ancestors' private items, so shared state in `mod.rs` needs no `pub`. Keep the files of a role private and re-export what callers need; the parts of `infra/` and `domain/keeper/` are public modules, because callers name them (`network::ensure_route`).

## Names

- **Use the words of `CONTEXT.md`**, in code, comments and messages, and none it says to avoid. A new concept gets an entry there first.
- **Name a thing for what it is in the cluster**, not for its technique: `Keeper`, `Assignment`, `Inbox`. Avoid `Manager`, `Helper`, `Util` and `State` when a more exact word exists.
- **A file is named for its subject.** Usually that is a noun (`volume.rs`, `keeper_streams.rs`); a process may be a verb (`reconcile/`).
- **Tell similar things apart by name.** `infra/network.rs` is the mechanism, `reconcile/host_network.rs` is when to use it. A `stream.rs` with several possible streams should say whose.
- **Do not repeat the path.** It is `keeper::Config`, not `keeper::KeeperConfig`.
- **A function says what it achieves:** `apply_volumes`, `forget_lost_rules`. The prefixes in use have fixed meanings:

| Prefix | Meaning |
|---|---|
| `apply_` | in the Keeper: bring the Machine in line with the assignment, without repeating work already done. In the domain: take in what an operator submitted |
| `ensure_` | the same for one mechanism in `infra`; safe to repeat |
| `detect_` | find out a fact about the Machine |
| `validate_` | check a declaration and refuse it if it is wrong |

- **A test's name is the sentence it proves:** `a_volume_whose_initialisation_failed_is_initialised_again`.

## Tests

- Rules are tested in `domain/`, with plain values.
- Unit tests sit at the end of the file they test, and move along with it. When they outgrow it, they get a `tests.rs` beside it.
- What needs runc, nftables or several Machines gets an end-to-end scenario. A fix there comes with a scenario that fails without it.
