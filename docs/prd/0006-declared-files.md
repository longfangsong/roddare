# PRD 0006: Declared files

Status: Draft, requirements agreed 2026-12-18

Terms in **bold** are defined in `CONTEXT.md`.

## Problem Statement

Some **Services** need a file inside their **Instance**: the ingress gateway's `config.yaml`, a continuous deployment **Service**'s `config.yaml`, a web server's site configuration, a program's own configuration file.

Today the only way to get a file into an **Instance** is a **Volume**. That works, but it has three costs: the file sits on one **Machine**'s disk outside the **Desired state**, so it is not in the **Stack** file and not version-controlled with it; the **Service** that uses it becomes a **Pinned Service** and stops while that **Machine** is down; and exporting the **Desired state** does not carry the file, so rebuilding a lost cluster (PRD 0001 story 53) does not reproduce it.

## Solution

A **Service** or **Task** may declare a **Declared File** in its own declaration: a path inside its **Instance** and either the content of the file inline or a **Secret** whose value is the content. The cluster writes the content and mounts it read-only at that path.

A **Declared File** is part of the **Desired state**: it is written inline in the declaration file (or as a **Secret** reference), submitted with it, exported with it, and changing its content or the referenced **Secret** restarts the **Instance** like any other change. It does not bind the **Service** to a **Machine**, so a **Service** with **Declared Files** stays movable and fails over.

**Secrets** stay the way to hold sensitive values: a **Declared File** from a **Secret** is exported and shown only as the reference, never its value, and is readable only by the user its **Instance** runs as. A **Secret** referenced by a **Declared File** that does not exist yet leaves the **Service** waiting until it is created; replacing its value restarts the **Service** unless the value is unchanged. The 64 KiB limit applies to content from a **Secret** too, checked both when declaring the **Service** and when creating or replacing the **Secret**.

## User Stories

### Declaring

1. As an operator, I want to declare a file's content inline in a **Service**'s declaration, so that its configuration travels with the **Service**.
2. As an operator, I want to choose the absolute path the file is mounted at inside the **Instance**, so that the program finds it where it expects.
3. As an operator, I want a relative path rejected with a reason, so that a mistake is obvious at submission.
4. As an operator, I want to declare more than one **Declared File** in one **Service**, so that a program with several configuration files is served.
5. As an operator, I want a **Declared File** to be plain text, so that YAML, JSON, INI and shell files all work the same way.
6. As an operator, I want a **Declared File** that is too large rejected with a reason, so that the **Desired state** stays small enough to ship on every heartbeat.

### Behaviour in the Instance

7. As an operator, I want the file to exist before the **Instance** starts, so that a program can read it at startup.
8. As an operator, I want the file mounted read-only, so that the program cannot change what the declaration says.
9. As an operator, I want the parent directories to exist, so that I do not have to declare a directory tree.
10. As an operator, I want changing the content to restart the **Instance**, so that the new content takes effect with no second rule.
11. As an operator, I want removing a **Declared File** from the declaration to restart the **Instance** without it, so that removing is as simple as adding.
12. As an operator, I want a **Native Service** to get the same behaviour as a **Container Service**, so that I learn one set of rules.
13. As an operator, I want a **Task** to get the same behaviour, so that jobs need nothing new.

### Living in the Desired state

14. As an operator, I want a **Declared File** submitted with its **Stack**, so that one submission brings the file and the **Service** together.
15. As an operator, I want a changed **Declared File** to count as a change to the **Stack**, so that preview and diff work as they do for **Services**.
16. As an operator, I want exported **Desired state** to carry the content inline in the **Stack** file, so that exporting and resubmitting reproduces it exactly.
17. As an operator, I want a **Declared File** not to bind the **Service** to a **Machine**, so that the **Service** stays movable and fails over with its file.
18. As an operator, I want the content to be readable in the exported **Desired state**, so that I can see what the cluster is actually serving.
19. As an operator, I want **Secrets** to remain the way to hold passwords, so that a **Declared File** is not mistaken for one.

### Paths that clash

20. As an operator, I want a **Declared File** and a **Volume** claiming the same path in one **Instance** to be rejected at submission, so that nothing is silently overwritten.
21. As an operator, I want two **Declared Files** claiming the same path in one **Service** to be rejected at submission, so that the conflict is mine to resolve.
22. As an operator, I want a **Declared File** whose path is a parent of another's to be rejected at submission, so that the mount order is never guessed.
23. As an operator, I want a clash to leave the previous state serving, so that a bad submission does not take a **Service** down.

## Testing Plans

- **Mount**: a **Container Service** with a **Declared File** reads exactly that content at the declared path, and the file exists before the program starts.
- **Read-only**: a write to the path inside the **Instance** fails.
- **Change**: editing the content restarts the **Instance** and the new content is visible.
- **Removal**: removing it from the declaration restarts the **Instance** and the path is gone.
- **Export round trip**: exported **Desired state** carries the content inline; resubmitting it to an empty cluster reproduces the file.
- **Clashes**: a path shared with a **Volume**, shared with another **Declared File**, nested under another **Declared File**, or relative is rejected with a reason and leaves the previous state serving.
- **Native Service**: the same content appears at the same path, read-only.
- **Size**: a **Declared File** beyond the size limit is rejected with a reason, whether its content is inline or comes from a **Secret**.
- **Secret content**: a **Declared File** from a **Secret** is readable by the **Instance**'s user and no other user of the **Machine**, shows only the reference in `service show`, the API and export, waits for a missing **Secret**, and restarts with the new content when the **Secret** is replaced.
- **Movability**: a **Service** with **Declared Files** and no **Volume** is not pinned and fails over to another **Machine** with its files.

## Out of Scope

- Writable declared files: the **Instance** cannot change what the declaration says.
- Directories, empty directories and file modes as separate declarations.
- Binary content.
- Template substitution, variable expansion or merging of several declarations into one file.
- Hot reload without a restart: a change restarts the **Instance**.
- A file shared by several **Services**: each declares its own.

## Further Notes

- The gateway's `config.yaml` in a **Volume** (ADR 0009) and the continuous deployment **Service**'s `config.yaml` (PRD 0005) are the cases that motivated this.
- **Volumes** keep their current behaviour: data that outlives the **Service** stays a **Volume**; a **Declared File** is part of the declaration, not data.
- Because the content is part of the **Desired state** and is sent to every **Keeper** on every heartbeat, its size is limited; the exact limit is a design choice, and going over it is rejected with a reason.
- Inline content is visible in the exported **Desired state** and to anyone holding an **Access key**; a file whose content comes from a **Secret** shows only the reference, which is how sensitive files are kept out of exports.
- This is the prerequisite that PRD 0005 names; PRD 0001 story 63 requires **Tasks** to get the same **Secrets**, **Volumes** and **Stack** membership as **Services**, and **Declared Files** follow that rule.
