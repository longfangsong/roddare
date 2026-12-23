# ADR 0003: Instances outlive the Coordinator and the Keeper

Status: Accepted, 2026-12-12

Terms in **bold** are defined in `CONTEXT.md`.

## Context

PRD 0001 promises that problems in the management of the cluster do not turn into service outages:

- **Instances** on a **Machine** that lost contact with the cluster keep running (story 51).
- Running **Services** keep serving while the **Coordinator** is down (story 52).
- Upgrading roddare restarts no **Instance** (story 81).
- A lost **Coordinator** can be rebuilt, accepting that **Services** may restart once (story 53).

All four require that an **Instance**'s life does not depend on any roddare process being up, and that a restarted roddare process can find out what is already running.

## Decision

1. **The Machine is the source of truth for what is running.** The **Coordinator** persists only the **Desired state**. Observed state, meaning which **Instances** exist and how they are doing, lives in the **Coordinator**'s memory and is rebuilt from **Keeper** heartbeats after a restart. Until a **Machine** has sent one, the **Coordinator** says so instead of leaving its **Services** and its subnet out without a word: a **Keeper** keeps the addresses it already knows for those, so a **Coordinator** restart does not make running **Services** unresolvable.
2. **A Keeper that cannot reach the Coordinator changes nothing.** It keeps its **Instances** running and keeps restarting them as before (ADR 0002). It does not stop them because their assignment can no longer be confirmed. Each **Keeper** keeps the last assignment it received in its state directory, so a **Machine** that restarts while the **Coordinator** is down starts its **Instances** from that and keeps trying to join.
3. **A Keeper adopts what it finds.** On start, a **Keeper** discovers the **Instances** already on its **Machine** and takes them over without recreating them. Only those that differ from the assignment are replaced.
4. **Instances carry their identity with them.** Container **Instances** are created with these identifiers:
   - the label `roddare.machine=<machine name>`, which says which **Keeper** owns them;
   - the name `roddare-<service name>`.

   These identifiers are a compatibility contract with every running cluster. **Native Services** will need an equivalent, decided when they are designed.

## Consequences

- A **Coordinator** crash, restart or upgrade interrupts only changes and self-correction. Nothing that is serving stops.
- A **Keeper** upgrade does not restart **Instances**, which is what story 81 requires.
- Losing the **Coordinator**'s observed state costs nothing. Losing its **Desired state** is recoverable by resubmitting exported files (story 53).
- A rebuilt **Coordinator** does not know a **Volume** until it is declared again, so a **Keeper** never reads a missing **Volume** as a removed one. It deletes data only when the **Coordinator** names the **Volume** as removed; a **Coordinator** that loses its state before that happens leaves the data on disk, for the operator to delete by hand.
- The label and naming scheme cannot be changed casually. A newer **Keeper** must still recognise **Instances** created by an older one, or ship an explicit migration. Otherwise the first upgrade would orphan or duplicate every **Instance**.
- Containers named `roddare-*` or labelled `roddare.machine` that were created outside roddare will be treated as roddare's own. This is acceptable for a single trusted operator.
- Because a **Keeper** keeps running what it has, a **Machine** that loses contact while the **Coordinator** moves its **Services** elsewhere can briefly run a **Service** twice. PRD 0001 accepts this for non-pinned **Services**. The returning **Keeper** must clean up the leftovers (story 50), a rule decided with failure handling.
