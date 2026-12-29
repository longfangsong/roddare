# roddare

A cluster manager for a handful of machines on one network, operated by a single trusted person or group. It sits between Docker Compose and Kubernetes: declarative and multi-machine, with as few concepts as possible.

## Language

**Machine**:
A host that belongs to the cluster and can run **Instances**.
_Avoid_: Node, host, server

**Coordinator**:
The part of the cluster that holds the **Desired state** and decides which **Machine** runs each **Service**; it runs no **Instances** itself, and **Instances** keep running while it is down.
_Avoid_: Server, master, control plane, manager, managing part

**Keeper**:
The roddare process on each **Machine** that starts, restarts and stops that **Machine**'s **Instances** as the **Coordinator** assigns them.
_Avoid_: Agent, daemon, worker, kubelet

**Service**:
The one unit an operator declares: something to run, its configuration, and how it should run.
_Avoid_: Deployment, pod, app, workload

**Instance**:
The running copy of a **Service** on a **Machine**; never created or managed directly by the operator.
_Avoid_: Container, pod, replica

**Container Service**:
A **Service** whose **Instance** runs from an image, isolated from its **Machine**.
_Avoid_: Docker service

**Native Service**:
A **Service** whose **Instance** is a command run directly on its **Machine**, using software already installed there, with no isolation and no enforced resource limits.
_Avoid_: Process service, bare-metal service

**Desired state**:
The **Services**, **Tasks** and **Secrets** the cluster is asked to maintain, held by the cluster itself and exportable as a file at any time.
_Avoid_: Spec, manifest, config

**Declaration file**:
A file declaring one or more **Services**, **Tasks** and **Volumes**, submitted as a whole and taking effect as a whole.
_Avoid_: Stack, manifest, compose file, template

**Observed state**:
What the **Keepers** report about the cluster's **Machines** and **Instances**: each **Machine**'s last heartbeat and its **Instances**' current phases. The cluster keeps reality matching the **Desired state** by closing the gap from the **Observed state** to it.
_Avoid_: Actual state, current state, reality

**Placement constraint**:
An operator-given restriction on which **Machines** may run a **Service**.
_Avoid_: Affinity, node selector

**Volume**:
A named body of data on one **Machine**'s local disk, existing independently of whatever uses it.
_Avoid_: Disk, mount, storage

**Declared File**:
A body of content declared in a **Service** or **Task**, either inline or from a **Secret**, and mounted read-only at a path in its **Instance**, travelling with the **Desired state**.
_Avoid_: ConfigMap, config file, embedded file, inline file

**Device**:
A device node on a **Machine**'s `/dev` that a **Container Service** declares, making it available read-write at the same path inside its **Instance**.
_Avoid_: Volume, mount, hardware resource

**Pinned Service**:
A **Service** that uses a **Volume**, so it only ever runs on that **Volume**'s **Machine**.
_Avoid_: StatefulSet, stateful service

**Task**:
A declared unit that is expected to run to completion rather than stay alive, started by hand or on a schedule.
_Avoid_: Job, cron job, batch

**Run**:
One execution of a **Task**, with an outcome, start and end times, and logs.
_Avoid_: Execution, job instance

**Event**:
A record of something the cluster did or observed about a **Machine**, **Service** or **Task**, and when.
_Avoid_: Log entry, notification, alert

**Secret**:
A sensitive value managed apart from **Service** declarations and referenced from them by name.
_Avoid_: Credential, password, env var

**Label**:
A key-value fact about a **Machine** that **Placement constraints** can select on.
_Avoid_: Tag, attribute

**LAN address**:
A **Machine**'s address on the operator's network, as reported by its **Keeper**. A **Machine** has an IPv4 LAN address and an IPv6 LAN address, either absent when the network does not give it; peers route to a **Machine**'s IPv4 and IPv6 subnets through the matching one. Neither is ever a loopback or link-local address. Distinct from the **Machine**'s bridge address and from its **Instances**' bridge IPs.
_Avoid_: Host IP, node IP, external IP

**Drain**:
Moving every non-pinned **Service** off a **Machine** and keeping new ones away from it, ahead of maintenance.
_Avoid_: Cordon, evacuate

**Machine port**:
A port on a **Machine** that a **Service** declares and that the cluster forwards to that **Service**'s **Instance**; a client outside the cluster reaches the **Service** at the **Machine**'s address and this port. It exists only on the **Machine** running the **Service**, and moves with it. Whether it fronts the **Service** itself or a proxy **Service** is the operator's configuration.
_Avoid_: Published port, exposed port, host port, NodePort, port mapping

**Forwarding**:
A **Service**'s request that one of its **Machine ports** carry traffic straight to another **Service**'s **Instance**, with the cluster's kernel doing the forwarding instead of the requesting **Service**. It is an optimization, not part of a declaration file; the **Service** keeps working through its own **Instance** when it is not applied.
_Avoid_: Offload, shortcut, bypass, NAT rule

**Access key**:
A named credential that lets one person or automated system operate the cluster with full power, revocable on its own.
_Avoid_: Token, account, user, role

## Relationships

- A cluster has exactly one **Coordinator**; every **Machine** has exactly one **Keeper**
- A **Keeper** only acts on the **Instances** of its own **Machine**
- A **Keeper** always contacts the **Coordinator**, never the other way round
- A **Service** runs as exactly one **Instance**
- An **Instance** runs on exactly one **Machine**
- A **Service** is either a **Container Service** or a **Native Service**; apart from isolation and resource limits the two behave alike
- A **Machine** runs the kinds of **Service** it supports: a Linux **Machine** both kinds, a macOS **Machine** only **Native Services**
- Which **Machines** have the software a **Native Service** needs is expressed with **Labels**
- The cluster chooses the **Machine** for a **Service** unless a **Placement constraint** narrows the choice
- A **Pinned Service** is bound to exactly one **Machine** and stops while that **Machine** is down
- Submitting a declaration file creates what is new and replaces what it declares, and touches nothing else
- A declaration in a file is complete: a field the file leaves out is dropped from the **Desired state**, while an object the file leaves out is untouched
- Removing a declaration from a file does not remove it from the cluster; removing a **Service**, **Task** or **Volume** is an explicit act
- A declaration file takes effect as a whole: if one of its objects is refused, nothing changes
- The order of objects in a declaration file does not matter; a **Volume** it declares exists before the **Services** and **Tasks** that mount it
- When a **Machine** fails, its non-pinned **Services** are started on other **Machines**, with no promised recovery time
- A **Service** name is unique across the whole cluster and is the name other **Services** reach it by; a **Volume**, **Task** or **Secret** may carry the same name as a **Service**
- Any **Service** can reach any other **Service**; a declaration file does not isolate
- A **Native Service** does not resolve other **Services** by name in the first implementation
- A **Service** that no **Machine** can take stays declared and waits, showing why, until one can
- A **Service** moved off a failed **Machine** stays where it landed when that **Machine** returns
- A **Volume** outlives the **Services** and **Tasks** that use it; removing it is a separate, explicit act, which takes its data with it and is refused while something outside the file still mounts it
- A **Volume** being removed keeps its name, and nothing can mount it, until its **Machine** has deleted the data
- Several **Services** and **Tasks** may use the same **Volume**; each is thereby bound to its **Machine**
- A **Declared File** is exported inline with the **Service** that declares it, or as a **Secret** reference when its content comes from one; changing the file or the referenced **Secret** restarts the **Instance** that mounts it
- A **Declared File** whose content comes from a **Secret** is readable only by the user its **Instance** runs as
- A **Declared File** and a **Volume** never share a path inside an **Instance**
- A **Machine** that still holds **Volumes** is not removed from the cluster unless the operator forces it
- A **Task** follows the same rules as a **Service** (container or native, **Placement constraints**, **Secrets**) except that it is not kept alive
- A **Task** produces one **Run** per start; a scheduled start is skipped while the previous **Run** is still going or the cluster cannot start it, and is never made up later
- A failed **Run** is not retried unless the **Task** declares a retry count
- Changing a **Secret** restarts the **Services** that reference it, through an environment variable or a **Declared File**
- Automatic actions such as restarts and moves leave **Events**; nothing is pushed to the operator
- Every **Access key** grants the same full power; an **Event** caused by an operator names the **Access key** used
- A **Service** inside the cluster reaches the **Coordinator** by a reserved cluster-internal name, wherever the **Coordinator** runs, without an **Access key** and without a **Machine port**; an **Access key** is for operating the cluster from outside
- A **Secret**'s value can be set and replaced but never read back
- Exporting the **Desired state** yields one declaration file; a **Secret** appears in it only as a reference, never as a declaration, so a rebuilt cluster needs its **Secrets** set again
- The command line, the web interface and the programmatic interface can each do everything the others can
- Whatever was submitted last wins, whichever way it came in; a declaration file overrides changes made to its **Services** elsewhere
- A declaration file and a one-line command are two ways of changing the same **Desired state**

## Example dialogue

> **Dev:** "If I start a single thing with the one-line command, is that something different from a **Service**?"
> **Domain expert:** "No — it is a **Service** like any other. It lands in the **Desired state**, and you can export it to a file later."
> **Dev:** "And if the **Machine** running a **Pinned Service** dies?"
> **Domain expert:** "The **Service** stays down until that **Machine** returns. Its **Volume** does not move."
> **Dev:** "So a nightly backup of that database is a second **Service**?"
> **Domain expert:** "No, a **Task** — it should finish, not stay alive. It uses the same **Volume**, so it runs on the same **Machine**, and each night leaves a **Run** you can inspect."

## Flagged ambiguities

- "container" and "service" were both named as things to manage — resolved: only **Service** is declared, and its running copy is an **Instance**. "Container" is not a core term, because a **Service** may run natively on a **Machine** without one.
- "stateful service" was used for both the data and the thing using it — resolved: the data is a **Volume**; a **Service** using one is a **Pinned Service**.
