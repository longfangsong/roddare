# PRD 0001: roddare, a small-cluster manager

Status: Draft, requirements agreed 2026-12-11

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

I run a handful of machines (2–10) on one network and want to keep a set of long-running programs and occasional jobs running across them.

Docker Compose stops at one machine: once a second machine exists, nothing decides where things run, nothing notices that a machine died, and programs on different machines cannot find each other by name.

Kubernetes solves all of that, but operating it is too complex for this scale. It asks me to understand a large number of concepts and to run and maintain features I never use: high availability, multi-tenancy, permission models, network policy, distributed storage.

The existing tools in between do not have a future I want to depend on, and none of them can manage software that only runs natively on macOS alongside ordinary containers.

I am the only operator, or one of a small group who fully trust each other. I have no high-availability requirement: if a machine dies and everything on it is down for a while, that is acceptable, though automatic recovery is welcome.

## Solution

roddare is a cluster manager with a deliberately small vocabulary. The operator declares **Services** (things that should stay alive) and **Tasks** (things that should run to completion), and the cluster keeps reality matching that **Desired state** across all **Machines**.

- One concept per need. A **Service** has exactly one **Instance**. There are no replicas, namespaces, roles or network policies.
- A **Service** or **Task** is either container-based (**Container Service**) or a command run directly on the **Machine** (**Native Service**), so macOS-native software is managed the same way as containers.
- The cluster picks the **Machine**, guided by **Labels**, **Placement constraints** and optional resource declarations, and moves non-pinned **Services** off a failed **Machine** on a best-effort basis.
- Data is a named **Volume** on one **Machine**. Whatever uses it is bound to that **Machine**; data never moves.
- **Services** reach each other by name across **Machines**.
- The **Desired state** lives in the cluster and can be changed through four equally capable entry points: declaration files, one-line commands, a web interface, and a programmatic interface. It can be exported as a file at any time (PRD 0007).
- Setting up is one command for the first **Machine** and one command for each additional **Machine**.

## User Stories

### Cluster setup and Machines

1. As an operator, I want to create a cluster with one command on the first **Machine**, so that getting started is not an operations project.
2. As an operator, I want to add a **Machine** to the cluster with one command, so that growing the cluster is trivial.
3. As an operator, I want a Linux **Machine** to need nothing beyond the container runtime environment required for **Container Services**, so that preparing a **Machine** takes no extra manual steps.
4. As an operator, I want Linux **Machines** on x86_64 and arm64 to join the same cluster, so that I can use whatever hardware I have.
5. As an operator, I want macOS **Machines** to join the cluster and run **Native Services**, so that macOS-only software is managed together with everything else.
6. As an operator, I want each **Machine**'s CPU architecture and operating system detected as **Labels** automatically, so that nothing is ever placed where it cannot run.
7. As an operator, I want to add and remove my own **Labels** on a **Machine**, so that I can express facts such as "has a GPU" or "has Xcode installed".
8. As an operator, I want to list all **Machines** with their status, **Labels** and what runs on them, so that I can see the cluster at a glance.
9. As an operator, I want to **Drain** a **Machine** with one command, so that I can take it down for maintenance without waiting for failure detection.
10. As an operator, I want a drained **Machine** to receive no new **Services** or **Tasks** until I undo the **Drain**, so that maintenance is not disturbed.
11. As an operator, I want removing a **Machine** that still holds **Volumes** to be refused with a list of the affected **Volumes**, **Services** and **Tasks**, so that I do not orphan data by accident.
12. As an operator, I want to force that removal explicitly, so that I can retire a **Machine** whose data I no longer need.

### Declaring Services

13. As an operator, I want to declare a **Container Service** by image and configuration, so that I can run containerized software.
14. As an operator, I want to declare a **Native Service** by the command to execute, so that I can run software already installed on a **Machine**.
15. As an operator, I want a **Native Service** to get the same restart, health check, logging, status, naming, **Secret**, placement and failover behaviour as a **Container Service**, so that I learn one set of rules.
16. As an operator, I want it documented that a **Native Service** has no isolation and no enforced resource limits, so that I do not mistake these for defects.
17. As an operator, I want to start a **Service** with a single command line, so that trying something out does not require writing a file.
18. As an operator, I want a **Service** started from the command line to be an ordinary persistent **Service** in the **Desired state**, so that it is not silently removed later.
19. As an operator, I want **Service** names to be unique across the cluster and a duplicate name rejected on submission, so that a name always means one thing.
20. As an operator, I want to change a **Service**'s image or configuration and have the cluster replace its **Instance**, accepting a brief interruption, so that updates are simple and predictable.
21. As an operator, I want to remove a **Service**, so that it stops running and leaves the **Desired state**.
22. As an operator, I want to pull images from registries, including private ones that need credentials, so that I can run my own software.

### The Desired state

31. As an operator, I want the cluster to keep correcting reality towards the **Desired state** without my involvement, so that a crashed **Instance** comes back by itself.

### Placement and resources

32. As an operator, I want the cluster to choose the **Machine** for a **Service** or **Task** by default, so that I do not have to assign everything by hand.
33. As an operator, I want to add **Placement constraints** by **Machine** name or **Label**, so that software lands only where it can or should run.
34. As an operator, I want to optionally declare how much memory and CPU a **Service** or **Task** needs, so that the cluster does not overload a small **Machine**.
35. As an operator, I want a declared resource amount enforced as a limit on container-based **Instances**, so that one runaway **Service** cannot starve the rest.
36. As an operator, I want a **Service** that no **Machine** can take to stay declared in a waiting state that shows the reason, so that I understand what is missing.
37. As an operator, I want a waiting **Service** to start by itself once a suitable **Machine** becomes available, so that I do not need to resubmit it.

### Volumes and Pinned Services

38. As an operator, I want to declare a named **Volume** on a specific **Machine**, so that data has an identity independent of what uses it.
39. As an operator, I want a **Service** that uses a **Volume** to run only on that **Volume**'s **Machine**, so that it always finds its data.
40. As an operator, I want a **Volume**'s data to survive restarts, updates and removal of the **Services** that use it, so that a mistaken submission cannot destroy data.
41. As an operator, I want a newly declared **Service** to pick up an existing **Volume** by name, so that I can recreate a **Service** on its old data.
42. As an operator, I want several **Services** and **Tasks** to use the same **Volume**, so that a backup **Task** can read a database's data.
43. As an operator, I want deleting a **Volume** to be a separate explicit action, so that data loss is always deliberate.
44. As an operator, I want to list **Volumes** with their **Machine** and their users, so that I know where my data is.

### Failure handling

45. As an operator, I want an **Instance** whose process exits to be restarted, so that crashes heal themselves.
46. As an operator, I want to optionally declare a health check and have a failing **Instance** restarted, so that hung processes are also recovered.
47. As an operator, I want non-pinned **Services** on a failed **Machine** started on other **Machines** automatically, with no promised recovery time, so that most outages fix themselves.
48. As an operator, I want a **Pinned Service** on a failed **Machine** to stay down and resume when the **Machine** returns, so that its data is never split or duplicated.
49. As an operator, I want a **Service** that was moved to stay where it landed when the original **Machine** returns, so that it is not interrupted a second time.
50. As an operator, I want leftover **Instances** on a returning **Machine** cleaned up, so that no **Service** keeps running twice.
51. As an operator, I want **Instances** on a **Machine** that lost contact with the rest of the cluster to keep running, so that a management problem does not become a service outage.
52. As an operator, I want running **Services** to keep running and serving while the **Coordinator** is down, so that only changes and self-correction pause.
53. As an operator, I want to rebuild a permanently lost **Coordinator** by setting it up again and resubmitting my exported files and **Secrets**, accepting that **Services** may restart once, so that total loss is recoverable without special backups.

### Networking

54. As a **Service** author, I want to reach another **Service** by its name regardless of which **Machine** it runs on, so that configuration does not contain machine addresses.
55. As a **Service** author, I want that name to keep working after the other **Service** moves to a different **Machine**, so that failover is invisible to callers.
56. As an operator, I want every **Service** to be able to reach every other **Service**, so that there is no network policy to configure.

### Secrets

57. As an operator, I want to store a **Secret** separately from **Service** declarations and reference it by name, so that my declaration files are safe to commit.
58. As an operator, I want a **Secret**'s value to be impossible to read back through any entry point, so that an unlocked browser or leaked **Access key** does not expose passwords directly.
59. As an operator, I want to replace a **Secret**'s value and have the **Services** that reference it restarted automatically, so that rotation takes one step.
60. As an operator, I want to list **Secrets** by name with the **Services** and **Tasks** that reference them, so that I know what a rotation affects.
61. As an operator, I want a **Service** that references a missing **Secret** to wait with a clear reason, so that the mistake is obvious.

### Tasks

62. As an operator, I want to declare a **Task** that runs to completion and is not restarted on success, so that jobs are not treated as crashed services.
63. As an operator, I want a **Task** to be container-based or native, with the same **Placement constraints**, **Secrets** and **Volumes** as a **Service**, so that there is nothing new to learn.
64. As an operator, I want to start a **Task** by hand, so that I can run a job on demand.
65. As an operator, I want to give a **Task** a schedule, so that it runs periodically without me.
66. As an operator, I want a scheduled start skipped while the previous **Run** is still going, so that **Runs** never overlap.
67. As an operator, I want a scheduled start that could not happen on time to be skipped rather than made up later, so that a recovery does not trigger a burst of stale jobs.
68. As an operator, I want a failed **Run** left as failed by default, so that non-idempotent jobs are not repeated blindly.
69. As an operator, I want to declare a retry count for a **Task**, so that flaky jobs can recover by themselves.
70. As an operator, I want a **Run** interrupted by a **Machine** failure to count as a failed **Run**, so that the outcome is never ambiguous.
71. As an operator, I want the outcome, start and end times and logs of each **Task**'s most recent **Runs** kept, so that I can investigate a failure I discover days later.

### Observing and operating

72. As an operator, I want to see the status of every **Service**, **Task** and **Machine** from one place, so that I never have to log in to individual **Machines**.
73. As an operator, I want to read a **Service**'s logs without knowing which **Machine** it runs on, so that location stays the cluster's concern.
74. As an operator, I want the logs of the previous **Instance** as well as the current one, so that I can see why something crashed and restarted.
75. As an operator, I want logs capped by size, so that they never fill a **Machine**'s disk.
76. As an operator, I want to run a command inside a running **Instance** without knowing its **Machine**, so that I can debug in place.
77. As an operator, I want an **Event** history of what the cluster did and observed (restarts, moves, failed **Runs**, **Machines** lost and returned), so that self-healing does not hide recurring problems.
78. As an operator, I want each **Event** caused by an operator action to name the **Access key** used, so that I can tell who or what changed something.
79. As an operator, I want to upgrade roddare itself without any running **Instance** being restarted, so that I am never reluctant to upgrade.

### Entry points and access

80. As an operator, I want a command-line tool that runs on Linux and macOS, so that I can operate the cluster from my own computer.
81. As an operator, I want a web interface that can do everything the command line can, so that I can choose whichever is convenient.
83. As an integrator, I want to read **Events** through the programmatic interface, so that I can build my own notifications.
85. As an operator, I want joining a **Machine** to require proof of authorization, so that an unknown machine cannot attach itself.
86. As an operator, I want to create multiple named **Access keys**, one per person or automated system, so that access is attributable.
87. As an operator, I want to revoke one **Access key** without affecting the others, so that a lost laptop or leaked CI credential is a small incident.
88. As an operator, I want every **Access key** to grant the same full power, so that there is no permission model to maintain.

## Testing Plans

No testing approach has been decided yet. The behaviours below are the ones the requirements depend on and that must be covered.

- **Convergence**: after any submission, the cluster reaches the **Desired state**; an **Instance** that exits or fails its health check is restarted.
- **Entry-point parity**: each operation is available through the command line, the web interface and the programmatic interface, and gives the same result.
- **Placement**: **Labels**, **Placement constraints**, architecture, operating system and declared resources are all respected; unplaceable **Services** wait with a reason and start when a **Machine** fits.
- **Machine failure**: non-pinned **Services** are restarted elsewhere; **Pinned Services** wait; a returning **Machine**'s leftovers are cleaned up and nothing moves back.
- **Lost contact**: **Instances** on an isolated **Machine** keep running; duplicates are resolved after contact is restored.
- **Coordinator down**: running **Services** keep serving, by name; rebuilding from exported files restores the cluster.
- **Volumes**: data survives restart, update and removal of its users; sharing pins every user to the same **Machine**; removal of the **Machine** is refused unless forced.
- **Naming**: name-based access works across **Machines** and after a move; duplicate names are rejected.
- **Secrets**: values cannot be read back through any entry point; replacing one restarts exactly its referencing **Services**.
- **Tasks**: manual and scheduled starts; no overlap; no make-up of missed starts; retry count honoured; a **Machine** failure mid-**Run** yields a failed **Run**; **Run** history and logs are retained.
- **Native Services**: every behaviour above except isolation and resource enforcement, on both Linux and macOS **Machines**; **Container Services** are never placed on macOS **Machines**.
- **Access**: requests from outside the cluster without a valid **Access key** are refused; a revoked key stops working while others continue; **Events** name the key used.
- **Upgrade**: upgrading roddare restarts no **Instance**.
- **Drain**: non-pinned **Services** leave the **Machine** and nothing new is placed on it.
- **Setup**: a cluster is created with one command and a **Machine** joins with one command, on each supported platform.

## Out of Scope

- High availability of the **Coordinator**.
- More than one **Instance** per **Service**, and load spreading.
- Updates without interruption.
- Moving **Volume** data between **Machines**, replicated or shared storage.
- Permission levels, roles, quotas and multi-tenancy.
- Network isolation between **Services**.
- Declared start order or dependencies between **Services**.
- Building images from source.
- Built-in resource metrics, alerting and pushed notifications.
- Built-in change history and rollback of the **Desired state**.
- Running one copy of something on every **Machine**.
- Distributing native software to **Machines**.
- **Container Services** on macOS **Machines**.
- Clusters spanning several networks, and **Machines** that are routinely offline.
- Clusters beyond roughly ten **Machines**.

## Further Notes

- All requirements here are stated without phasing. How to split them into delivery stages is decided when implementation is planned.
- The first runnable slice is scoped in `docs/poc/0001-minimal-cluster.md`.
- The value of the product is measured as much by what an operator does not have to learn as by what it does. A proposed addition should be weighed against the number of concepts in `CONTEXT.md`.
- Recovery is best-effort throughout. No requirement here promises a recovery time or continuous availability.
- A **Service** may briefly run in two places when a **Machine** loses contact without stopping. This is acceptable for non-pinned **Services** and cannot happen to a **Pinned Service**, which never moves.
- Metrics, long-term log storage and notifications are expected to be covered by software the operator deploys as ordinary **Services**, using the programmatic interface where needed.
- Routing by domain name and certificate management has moved to PRD 0004 (the official gateway).
- Stories 82 and 84 have moved to PRD 0003 (in-cluster access to the cluster API, and an SDK); story numbers here are kept so existing references stay valid.
- Stories 23–30 have moved to PRD 0007 (declaration files); story numbers here are kept so existing references stay valid.
