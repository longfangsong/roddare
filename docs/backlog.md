# Backlog

Ideas and known gaps recorded during design discussions, not yet scheduled.

## IPv6-only clusters

Today a **Machine** must have an IPv4 **LAN address**; a **Machine** without IPv6 degrades to IPv4-only, but one without IPv4 cannot join. Supporting a cluster whose Machines have only IPv6 LAN addresses (instances get IPv6-only addresses, DNS returns no A records, Coordinator and Machine ports work over IPv6 only) is future work.

## LAN address drift and Coordinator address discovery

Handling a **Machine**'s LAN address changing while it runs (DHCP or IPv6 prefix renumbering): periodic re-detection of LAN addresses, re-binding the **Coordinator**'s external listener when its own LAN address changes, and a way for **Keepers** to discover a **Coordinator** whose configured address stopped working (including when the **Coordinator** moves to another **Machine**). Deferred.

## Reserving more ports of a Machine

Only the port the **Coordinator** listens on is reserved on its **Machine**. Nothing stops a **Service** from claiming a port another program on the **Machine** listens on, SSH's 22 being the one that hurts: the forwarding rules of a **Machine port** match every local address except the bridge gateways (ADR 0007), so new SSH connections should reach the **Instance** instead of the **Machine**. This follows from the rules and has not been reproduced.

Open questions: whether an operator lists the reserved ports of each **Machine**, whether a **Keeper** detects and reports ports that are in use, or whether 22 is simply reserved everywhere; and what happens to a **Service** already placed on a port that becomes reserved. `ReservedPort` holds one port today and would become a set.

## Whether a Secret's value belongs in an Instance's identity

Replacing a **Secret** restarts every **Service** that references it (ADR 0010, a stated invariant in `CONTEXT.md`): the **Coordinator** resolves references to their current values in the spec it sends to the **Keeper**, and the **Keeper** stamps that spec on the **Instance**, so a new value is a different spec and `instance_diff` says `Replace`. Two things are merged there — how values reach the **Keeper** (they must, to write **Declared Files** and set `env`) and what makes an **Instance** the same **Instance** — and only the second causes the restart.

Keeping the value in the identity is deliberate: a **Secret**'s content is declaration while a **Volume**'s content is data; an **Instance** stays immutable and self-describing, and no program can silently keep using an old value it read once (Hysteria loads its certificate only at start; Kubernetes users add `checksum/secret` annotations precisely to get this restart). It also keeps one rule for both `--env-secret` and `--file-secret`.

The alternative is a **Secret** as data referenced by name: the stamp holds the reference, the **Keeper** rewrites a **Declared File** from a **Secret** in place (it writes them once, at create, today), and the program watches or reloads. Costs: `env` from a **Secret** still has to restart, so one **Secret** would behave two ways; the **Instance** becomes mutable and its stamp no longer says what it loaded, so an **Instance** recreated later (Keeper restart, move) would run different content under the same spec; and correctness moves to the program.

What would make the present choice wrong: frequent rotation (short-lived certificates, tokens rotated hourly), consumers that cannot be restarted (long-lived connections, state), or one **Secret** referenced by many **Services**. Certificates are the first such pressure point, and ADR 0015 answered it with an API the gateway pulls from rather than by changing **Secret** semantics.

If it is ever changed, the smallest step is to split transport from identity rather than drop the value from what is sent: stamp the references plus a fingerprint of the value, keep sending the value, and choose the action by how it is used (`env` → `Replace`, **Declared File** → atomic rewrite), with an optional reload hint. That adds a concept — "a file **Secret**'s change does not change the identity" — and the question of how to know the program reloaded.

Open question: is "a **Secret**'s content is declaration, a **Volume**'s content is data" the right line, and is a **Secret** that is refreshed often (a certificate) a **Secret** at all?
