# Contributing to roddare

This is how the code is organised, and the rules to follow when adding to it. What the words mean is in [CONTEXT.md](CONTEXT.md), why the cluster works as it does is in [docs/adr/](docs/adr/), and how to build and test is in the [README](README.md).

When a rule here makes the code harder to follow, say so in the pull request and change the rule. Do not work around it silently.

## Layers

The `roddare` crate has three layers. Each one answers a different question:

| Layer | Question | May use | Must not |
|---|---|---|---|
| `domain/` | What should happen? | itself, plain types of `roddare-sdk` | do IO, know HTTP, read the clock |
| `application/` | In what order, and with what state? | `domain`, `infra` | decide a cluster rule |
| `infra/` | How is it done on this Machine? | the shared vocabulary re-exported by `domain` | call a rule, know `application` |

`main.rs` sits on top: it parses and checks the command line, then calls a role's entry point or the API client. Its `image` and `network` commands try out a single mechanism and call `infra` directly.

- **The domain decides, the application carries out.** `domain/keeper/instance_diff.rs` returns `InstanceAction`s; `application/keeper/reconcile/` executes them. A rule written this way can be tested without runc, a network or a server.
- **Pass in what a rule needs.** The domain takes `now: Instant` as a parameter instead of asking for the time, and gets observations as values.
- **A refusal is a domain value.** `Refusal` says why the cluster will not do something and whose move is next. Only the HTTP module turns it into a status code.
- **Infra reports facts and does what it is told.** `rules_present()` says whether the firewall rules are there. That they must be restored is the application's business.

There are no port or adapter traits. `application` calls `infra` directly, because each mechanism has one implementation. Add a trait when a second one exists, not before.

### Where does it go?

1. Could it be wrong while every system call works? It is a rule: `domain/`.
2. Does it run a command, touch a file or the kernel, or parse an external format? It is a mechanism: `infra/`.
3. Does it hold state between steps, or put the two above in order? It is orchestration: `application/`.
4. Does it only change the shape of data for a caller? It is an adapter or a view, at the edge of `application/`.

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

- A type an operator or a tool sees belongs in `roddare-sdk`. A type only Keepers and the Coordinator exchange belongs in `protocol.rs`.
- Do not define the same shape twice and copy it field by field. Convert only where the two sides really differ.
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

- Everything about one thing is in one file. A Volume's creation, first initialisation and deletion are all in `volume.rs`, not with the Instances that mount it, because the Volume outlives them.
- A sequence is written out once. All steps of a reconciliation pass are listed in `reconcile()`.
- A helper with one caller lives next to that caller.

### Visibility

Give each item the smallest visibility that works: private, then `pub(super)`, then `pub(in crate::path)`. A child can already see its ancestors' private items, so shared state in `mod.rs` needs no `pub`. Keep the files of a role private and re-export what callers need; the parts of `infra/` and `domain/keeper/` are public modules, because callers name them (`network::ensure_route`).

## State and types

- **State has one owner.** The reconciliation loop owns the `Keeper`, so its fields need no lock. Share only what really crosses tasks, such as `Reports`.
- **Work from one snapshot.** A pass follows one `Assignment` from beginning to end, however many arrive meanwhile.
- **Group fields that belong together** into a named type (`Applied`, `Reports`) rather than prefixing their names.
- **Use the real type.** An address is an `Ipv4Addr`, not a `String`. Parse at the edge, and compare values rather than text.
- **"Not known yet" is not "empty".** Keep it apart, with an `Option` or a variant. Treating the first as the second would delete Instances and data.
- **An action carries what it was decided on**, as `InstanceAction::Keep(ServiceSpec)` does, so that it cannot be carried out with something newer.
- **Do not forget what may still exist.** A record goes only after the thing it describes is gone.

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

## Comments

Write down what the code cannot say: why it is done this way, what would go wrong otherwise, and which decision it follows (`ADR 0003`). When you move or rename something, check the comments that mention it, including those in other modules.

## Tests

- Rules are tested in `domain/`, with plain values.
- Unit tests sit at the end of the file they test, and move along with it. When they outgrow it, they get a `tests.rs` beside it.
- What needs runc, nftables or several Machines gets an end-to-end scenario. A fix there comes with a scenario that fails without it.

### End-to-end scenarios

CI does not run them, because they need root and runc. Run the ones your change touches, and all of them before a pull request that changes what a Keeper does to its Machine: `scripts/e2e-docker.sh`, or `scripts/e2e-docker.sh network` for one directory.

A scenario goes into the directory of `scripts/e2e/scenarios/` for what it is about:

| Directory | About |
|---|---|
| `cluster/` | joining, placement, Access keys, a Coordinator, Keeper or Machine that goes away |
| `instance/` | the life of an Instance: start, restart, update, stop, removal |
| `container/` | what a program finds inside: files, devices, Volumes, Secrets |
| `network/` | addresses, DNS, routes, Machine ports, the firewall |
| `gateway/` | `roddare-gateway` |

What scenarios share is in `scripts/e2e/`:

| Module | For |
|---|---|
| `harness.py` | waiting (`retry`), failing (`fail`), starting processes, cleaning up |
| `cluster.py` | the Machines and the Coordinator; `roddare(...)` runs the command line |
| `services.py` | declaring Services and looking at their Instances |
| `lan.py` | Machines with a network of their own, whose cable can be pulled |
| `localhost.py` | the host the scenario runs on |
| `gateway.py` | the gateway, its config and requests to it |

- **See it fail first.** Run a new check against a binary without the fix, or with the behaviour broken on purpose, and see it fail at the step you expect. A check that has never failed may not be able to.
- **Show that a "no" means something.** Before checking that a port is closed or a file unreadable, show that the same request gets through when it should.
- **Wait for the thing itself.** Use `retry` on what you are waiting for, not a fixed `sleep`. Only checking that nothing happens needs a fixed time. `running` says that a process was there, not that it is ready; `services.wait_output` waits for what it says.
- **Choose the right Machines.** `cluster.boot_two_machines()` is quick, but both Keepers share one network. What is about traffic between Machines, or losing one, needs `lan.boot()`.
- **One subject per scenario.** A failure ends the scenario, and hides every check after it.
- **Leave nothing behind**, however the scenario ends. Start processes with `harness.start_process`, and register anything else you change on the host to be undone.

## Changing the structure

- Keep moving code apart from changing what it does, in separate commits. Each commit builds and passes the tests.
- If behaviour does change along the way, however little, say so in the commit and the pull request.

## Known exceptions

These are left over, not examples to follow:

- `DnsEntry` and `InstanceReport` carry addresses as strings.
- `infra/utils.rs` is named for nothing in particular.
