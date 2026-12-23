# ADR 0011: A declaration file is a batch, not a group the cluster remembers

Status: Accepted, 2026-12-19

Terms in **bold** are defined in `CONTEXT.md`. Implements PRD 0007.

## Context

An operator keeps a **Desired state** in version control and submits it as a file. PRD 0007 asks for `apply -f`, `delete -f`, a preview and an export, and deliberately leaves the shape open: nothing says whether the cluster has to remember the file it was given.

Kubernetes is the reference most operators have, and it remembers a great deal: a `last-applied-configuration` annotation on every object, labels and annotations to mark ownership, namespaces to group things under, and a three-way merge between that record, the live object and the file. Copying it would mean copying the machinery too.

The alternatives considered:

- **A named group with a membership list** (a **Stack**): the cluster holds an object listing which **Services**, **Tasks** and **Volumes** a file declared. Submitting replaces the group's members and removes the ones that left the file. This is a second record of something each object could carry itself, it has to be kept in step from both sides (deleting a **Service** must edit every group that lists it), and a group with no members means nothing.
- **Ownership by source name**: every object records the name of the file that declared it. Submitting removes what that name no longer declares; `delete` and `export` filter by it. It buys only two things — per-file removal and per-file export — both of which the file itself already answers, and it makes a **Service** started by a one-line command a different kind of thing from one declared in a file.
- **Three-way merge with a last-applied record**: needed when a second writer changes fields of the same object (controllers, defaulting, autoscalers). In roddare the only field the cluster sets on a declaration is a **Service**'s **Machine**, and that field is not part of a declaration at all — so the third input would only ever say "this field was not in the last file either".

## Decision

**A declaration file is a batch: the cluster keeps nothing about it.** No group object, no ownership, no last-applied record.

1. **A file is one or more YAML documents, one per object**, each carrying `kind` (`service`, `volume`; `task` when **Tasks** land) and its own `name`. Order is irrelevant; a file with two objects of the same kind and name is rejected.
2. **`apply` creates what is new and replaces what it declares**, as a whole, and never removes anything. An object the file does not name is untouched; a field the file leaves out of an object it names is dropped, because a declaration is complete. Objects are applied with **Volumes** before **Services** so a file may mount what it declares.
3. **`delete` removes what the file names**, as a whole, **Services** before **Volumes**. A name the cluster no longer has is ignored; a **Volume** something outside the file still mounts is refused with its users named. A removed **Volume** takes its data with it — that is the explicit act `CONTEXT.md` reserves for it.
4. **`apply --dry-run` reports the names it would add and change**, kind-qualified (`service/web`), computed by applying the file to a copy of the **Desired state**. There is no removal column because `apply` removes nothing.
5. **`export` writes the whole Desired state as the same kind of file**, rendered by the Coordinator from the same type `apply` parses, so an export submitted to an empty cluster reproduces it. **Secrets** appear only as the references inside **Services**; a **Secret** is never a declaration in the file.
6. **Objects of different kinds may share a name.** Each kind is its own namespace.

## Consequences

- **Nothing to keep in step.** `Desired state` gains no field, `apply` is "create or update these, then place", and `delete` is "remove these". There is no membership list that can disagree with the objects.
- **Removing a line from a file does not remove anything from the cluster.** Story 24 of PRD 0001 is gone: the operator removes things with `delete -f` or `roddare service rm`. The cost is that a file describes what should exist, not what alone exists.
- **The continuous deployment Service (PRD 0005) will have to remember each file's previous content itself** to remove what a deleted file declared. That memory is a client's, not the cluster's, and it is lost when the tool restarts — the tool's design will say so.
- **A field missing from a file is dropped from the cluster**, so a hand-written file that omits `ports` closes a port a one-line command opened. This is the one rule an operator has to internalise; the alternative (three-way merge) was rejected above.
- **Submitting a file right after deleting it is refused while a Volume's data is still being deleted.** The name is free once the **Machine** confirms, usually within seconds, and not before a **Machine** that is down returns. Accepting it earlier would leave it to timing whether the new **Volume** starts with the old data.
- **Revisit** if a second writer ever sets fields of a declaration (a controller, a web interface that saves partial edits), or if a file's ownership has to be visible for something the file cannot answer.
