# PRD 0002: Machine ports

Status: Draft, requirements agreed 2026-12-16

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

A **Service** is reachable from other **Services** by its name, but from outside the cluster nothing is reachable at all. An **Instance** lives on a private bridge address that only the cluster's own **Machines** route, and the only thing listening on a **Machine**'s **LAN address** is the **Coordinator**'s API. There is no port to connect to.

So anything that people or machines outside the cluster talk to cannot be served: a browser UI on my laptop, an agent on another computer calling a gateway, a proxy that fronts the rest. To reach one today I would have to write firewall rules on the **Machine** by hand, remember which **Machine** it is, and remember to redo it after the **Service** moves or is removed.

## Solution

A **Service** declares one or more **Machine ports**: a port on the **Machine** that runs it, which the cluster forwards to its **Instance**. A client outside the cluster connects to the **Machine**'s address and that port.

roddare forwards, it does not proxy. Whether a **Machine port** fronts the **Service** itself or an nginx **Service** standing in front of others is my configuration, not the cluster's business.

A **Machine port** belongs to its **Service** and exists on the **Machine** running it: it opens where the **Service** lands, follows it when it moves, is open while its **Instance** runs, and goes away with the **Service** or with the **Machine**. It is the same declaration for a **Container Service** and a **Native Service**, and the port number is the **Service**'s own.

## User Stories

### Declaring a Machine port

1. As an operator, I want to declare a **Machine port** on a **Service**, so that a client outside the cluster can reach it.
2. As an operator, I want to declare several **Machine ports** on one **Service**, so that software listening on more than one port — a gateway and its browser UI — is reachable on each.
3. As an operator, I want to name one number, the **Service**'s own port, and have the **Machine port** be that same number, so that I do not keep a mapping between two numbers in my head.
4. As an operator, I want to declare a **Machine port** as TCP or UDP, with TCP when I say nothing, so that a UDP **Service** is reachable the same way as a TCP one.
5. As an operator, I want the declaration to look the same for a **Container Service** and a **Native Service**, so that I learn one rule.
6. As an operator, I want the **Machine port** to live in the **Desired state** with its **Service**, so that it is exported and resubmitted with everything else and needs no second act to keep in step.
7. As an operator, I want to change a **Service**'s **Machine ports** by resubmitting it, so that adding or dropping one is an ordinary update.
8. As an operator, I want a **Machine port** I dropped from a **Service** to be closed, so that a port I no longer want is not left answering.

### Where it is reachable

9. As a client outside the cluster, I want to reach the **Service** at the **Machine**'s address and the **Machine port**, so that I do not have to know the **Instance**'s bridge address.
10. As an operator, I want a **Machine port** to exist only on the **Machine** running the **Service**, so that I do not have to reason about every **Machine** in the cluster.
11. As an operator, I want to see which **Machine** a **Machine port** is on, so that I know what address to give clients.
12. As an operator, I want to bind a **Machine port** to the **Machine**'s loopback address only, so that only the **Machine** itself reaches it — an SSH tunnel to a browser UI, for instance.
13. As an operator, I want a loopback-bound **Machine port** to be unreachable from other **Machines** and from the LAN, so that "loopback" means what it says.
14. As an operator, I want the same port number to be usable on two different **Machines**, so that each **Machine** has its own numbering and one cluster does not run out of numbers.
15. As a client outside the cluster, I want to need no name resolution from roddare, so that `.roddare` names stay an in-cluster matter.

### Following the Service

16. As an operator, I want a **Machine port** to open on the **Machine** the **Service** lands on, so that placement and reachability always agree.
17. As an operator, I want a **Machine port** to follow a **Service** that moves — open on the new **Machine**, closed on the old one — so that failover leaves no stale port behind.
18. As an operator, I want the new address after a move to be visible to me, so that I can point clients at it, accepting that the address changes.
19. As an operator, I want a **Machine port** to be open only while its **Instance** runs, so that a client gets connection refused rather than a connection that never answers while an image is pulling or an **Instance** is restarting.
20. As an operator, I want a **Machine port** to disappear with the **Machine** that holds it and come back with it, so that nothing pretends to be reachable on a **Machine** that is gone.
21. As an operator, I want removing a **Service** to close its **Machine ports** and leave nothing behind on the **Machine**, so that a **Machine** does not accumulate leftovers.

### Conflicts

22. As an operator, I want two **Services** on the same **Machine** claiming the same **Machine port** to be a conflict, so that one never silently takes the other's traffic.
23. As an operator, I want the later **Service** to wait with a reason I can read, so that I see the conflict and can fix it.
24. As an operator, I want the waiting **Service** to start by itself once the port is free, so that I do not have to resubmit it.
25. As an operator, I want a conflict that is knowable at submission — both **Services** pinned to one **Machine** — to surface at submission, so that I catch the mistake before it runs.

### Seeing and operating

26. As an operator, I want the **Machine ports** of every **Service** listed with its status, so that I know what to connect to without logging into a **Machine**.
27. As an operator, I want to tell whether a refused connection is expected, so that a **Machine port** that is closed because its **Instance** is not running does not read as a fault.
28. As an operator, I want a **Service** with a **Machine port** to stay movable, so that declaring a port does not cost me failover.
29. As an operator, I want a **Machine port** to be reachable from the cluster's own **Machines** too, so that I can test it from a **Machine** without going to another device.
30. As an operator, I want a **Machine port** to be reachable from the **Machine** itself on its **LAN address**, so that a client on the **Machine** behaves like a client anywhere on the LAN.

## Testing Plans

- **Reachability**: a client on the LAN reaches an **Instance** through its **Machine port**, with no hand-written firewall rule on the **Machine** and no static route on the client.
- **Loopback**: a loopback-bound **Machine port** accepts from the **Machine** itself and refuses from other **Machines** and from the LAN.
- **Moving**: after a **Service** moves, the new **Machine** answers on the **Machine port** and the old one refuses; a **Service** with a **Machine port** is still placed elsewhere when its **Machine** fails.
- **Removal**: removing a **Service** closes its **Machine ports**; removing one port from a declaration closes only that port.
- **Conflicts**: of two **Services** on one **Machine** claiming one port, one serves and the other waits with a reason and starts when the port is freed; a conflict knowable at submission is reported at submission; the same number on two **Machines** serves both.
- **Lifecycle**: the **Machine port** refuses while the **Instance** is pulling or after it exits, and answers again once it runs; it returns when a **Machine** rejoins.
- **Kinds**: a **Container Service** and a **Native Service** both declare and serve a **Machine port**; TCP and UDP both work.
- **Parity**: a **Machine port** can be declared, changed and removed through the command line, the web interface and the programmatic interface, and exported and resubmitted with the **Desired state**.

## Out of Scope

- Domain-based routing, TLS certificates and terminating TLS.
- Proxying or load balancing: a **Machine port** forwards to one **Service**'s **Instance**.
- A port reachable on every **Machine** (a cluster-wide port that any **Machine** would answer on).
- Different numbers on the two sides: the **Machine port** is the **Service**'s own port.
- Name resolution for clients outside the cluster.
- Port ranges.
- Readiness gating: a **Machine port** follows whether the **Instance** runs, not whether the program inside answers.
- Access control, allow-lists or rate limits on a **Machine port**.
- Configuring routers, firewalls or NAT outside the **Machine**.
- IPv6.

## Further Notes

- What is required here is what an operator can rely on; how a **Machine port** is realised on the **Machine** is an implementation decision.
- Port numbers are per **Machine**, not a cluster-wide namespace, and a **Machine port** does not pin its **Service**.
- Clients outside the cluster need the **Machine**'s address and the port; `.roddare` stays an in-cluster name.
- A **Machine port** answers on the **Machine**'s **LAN address**; a loopback-bound one answers only on the **Machine** itself.
