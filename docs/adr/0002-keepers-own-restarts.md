# ADR 0002: Keepers own restarts; runtime restart policies are not used

Status: Accepted, 2026-12-12

Terms in **bold** are defined in `CONTEXT.md`.

## Context

An **Instance** whose process exits has to be restarted (story 45). Container runtimes already offer this. Docker's `--restart always` would bring a crashed container back without roddare doing anything, so letting Docker handle it looks like the obvious simplification.

But restarting is not only about **Container Services**:

- A **Native Service** gets the same restart behaviour as a **Container Service** (story 15), and no container runtime is involved in running it.
- A failing health check also triggers a restart (story 46), and Docker does not restart on its own health checks.
- Restarts must leave **Events** (story 79). Operators must see restart counts and exit codes to notice recurring problems.
- **Tasks** are deliberately not restarted on success, and are retried only up to a declared count (stories 64, 70, 71).

## Decision

Each **Keeper** runs a reconciliation loop. The loop compares the **Services** assigned to its **Machine** with the **Instances** actually running there, and closes the gap by creating, replacing, restarting or removing **Instances**. Restarts use exponential back-off: 1 s, doubling, capped at 30 s, and reset after 60 s of stable running. An **Instance** that cannot be created at all, because its image cannot be pulled for example, is retried with the same back-off, and the reason is reported to the operator. One **Service** that fails does not stop the **Keeper** from tending the others.

Containers are created with no restart policy (`no`). The runtime only starts and stops processes; deciding when to restart is the **Keeper**'s job.

An **Instance** that is replaced or removed is first asked to end, with the stop signal its image names or else `SIGTERM`, and is killed if it still runs after 10 seconds.

A restarted **Instance** keeps what it wrote to its own filesystem, unless its tag names another image by then: it starts from that image without the old changes. **Volumes** are not affected.

## Consequences

- One restart implementation serves **Container Services**, **Native Services**, health checks and **Task** retries. The kind of **Service** only changes how an **Instance** is started and stopped.
- Every restart passes through roddare. Restart counts, last exit codes and future **Events** are therefore always available.
- A crashed **Instance** is not restarted while its **Keeper** is not running. A **Keeper** restart is short and rare, so this gap is accepted. It also means a stopped **Keeper** leaves its **Machine** in a predictable state.
- Back-off and restart rules are roddare's to define and test. They do not vary across runtimes and versions.
- Do not "simplify" by turning on a runtime restart policy. Doing so creates a second actor that restarts **Instances** behind the **Keeper**'s back, which breaks restart accounting and **Task** semantics.
